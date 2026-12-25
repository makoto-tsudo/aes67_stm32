//! PTP時刻とメディアクロックの変換、およびI2Sクロックの追従制御。

/// PTP時刻 [ns] をメディアクロック値に変換する。単位は1/65536サンプル。
///
/// AES67のメディアクロックはPTPエポックで0なので、時刻だけから一意に決まる。
pub fn media_position_q16(ptp_ns: i64, sample_rate: u32) -> i64 {
    (ptp_ns as i128 * ((sample_rate as i128) << 16) / 1_000_000_000) as i64
}

/// 2^32サンプルで一周する値同士の差 [1/65536サンプル]。
fn wrapped_diff_q16(a: i64, b: i64) -> i64 {
    (a.wrapping_sub(b) << 16) >> 16
}

const KP_PPM: f64 = 12.5;
const KI_PPM_PER_S: f64 = 1.9;
/// 水晶どうしの差には十分な範囲。PLLのFRACN調整範囲（下側約-729 ppm）にも収まる。
const MAX_PPM: f64 = 180.0;
/// これを超える位置誤差は追い込まずに合わせ直す [サンプル]
const MAX_ERROR: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    Idle,
    /// 周波数のずれを測定中
    Measuring {
        frame: u32,
        position: i64,
    },
    Locked {
        offset: u32,
        last_ns: i64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Correction {
    /// I2Sクロックを公称値からずらす量
    pub ppm: f64,
    /// 同期中は `メディアクロック値 - フレーム番号`
    pub media_offset: Option<u32>,
    /// 位置誤差 [サンプル]
    pub error: f64,
}

/// I2SのフレームをPTP由来のメディアクロックに合わせるPI制御。
#[derive(Clone, Debug)]
pub struct AudioServo {
    sample_rate: u32,
    state: State,
    integral: f64,
    ppm: f64,
    /// 周波数のずれを測定済みか
    calibrated: bool,
}

impl AudioServo {
    pub const fn new(sample_rate: u32) -> Self {
        Self { sample_rate, state: State::Idle, integral: 0.0, ppm: 0.0, calibrated: false }
    }

    /// 一度でも同期したか。
    pub fn is_calibrated(&self) -> bool {
        self.calibrated
    }

    /// フレーム番号が不連続になったときに呼ぶ。周波数の補正値は保つ。
    ///
    /// 測定済みなら、次の `update` だけで同期に戻る。
    pub fn restart(&mut self) {
        self.state = State::Idle;
    }

    /// フレーム `frame` の開始時刻が `ptp_ns` だったことを伝え、次の補正値を得る。
    pub fn update(&mut self, frame: u32, ptp_ns: i64) -> Correction {
        let position = media_position_q16(ptp_ns, self.sample_rate);
        let mut error = 0.0;
        let nearest = ((position + 0x8000) >> 16) as u32;
        let locked = State::Locked { offset: nearest.wrapping_sub(frame), last_ns: ptp_ns };
        match self.state {
            State::Idle if self.calibrated => {
                self.ppm = self.integral;
                self.state = locked;
            }
            State::Idle => self.state = State::Measuring { frame, position },
            State::Measuring { frame: frame0, position: position0 } => {
                let frames = frame.wrapping_sub(frame0);
                if frames >= self.sample_rate {
                    let media = position.wrapping_sub(position0) as f64 / 65536.0;
                    let measured = (media / frames as f64 - 1.0) * 1e6;
                    let ppm = self.ppm + measured;
                    if ppm.abs() <= MAX_PPM {
                        self.integral = ppm;
                        self.ppm = ppm;
                        self.calibrated = true;
                        self.state = locked;
                    } else {
                        // 測定中に時刻が飛んだ。最初からやり直す。
                        self.state = State::Measuring { frame, position };
                    }
                }
            }
            State::Locked { offset, last_ns } => {
                let expected = (frame.wrapping_add(offset) as i64) << 16;
                error = wrapped_diff_q16(position, expected) as f64 / 65536.0;
                if error.abs() > MAX_ERROR {
                    self.state = State::Measuring { frame, position };
                    self.ppm = self.integral;
                } else {
                    let dt = ((ptp_ns - last_ns) as f64 * 1e-9).clamp(0.0, 1.0);
                    self.integral = (self.integral + KI_PPM_PER_S * error * dt).clamp(-MAX_PPM, MAX_PPM);
                    self.ppm = (self.integral + KP_PPM * error).clamp(-MAX_PPM, MAX_PPM);
                    self.state = State::Locked { offset, last_ns: ptp_ns };
                }
            }
        }
        let media_offset = match self.state {
            State::Locked { offset, .. } => Some(offset),
            _ => None,
        };
        Correction { ppm: self.ppm, media_offset, error }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pll::{AudioPll, FracnDither};

    const START_NS: i64 = 1_790_000_000_123_456_789;

    #[test]
    fn media_position_matches_the_definition() {
        assert_eq!(media_position_q16(0, 48_000), 0);
        assert_eq!(media_position_q16(1_500_000_000, 48_000) >> 16, 72_000);
        let ts = (media_position_q16(START_NS, 48_000) >> 16) as u32;
        assert_eq!(ts, (START_NS as i128 * 48_000 / 1_000_000_000) as u32);
    }

    /// 水晶が `crystal_ppm` ずれた実機を模擬し、FRACNの量子化も含めて閉ループで動かす。
    struct Plant {
        servo: AudioServo,
        dither: FracnDither,
        frames: f64,
        ns: f64,
        rate: f64,
        crystal_ppm: f64,
    }

    impl Plant {
        const PLL: AudioPll = AudioPll { ref_hz: 2_083_333, n: 389, div: 66 };
        const MCLK: u32 = 12_288_000;

        fn new(crystal_ppm: f64) -> Self {
            let rate = 48_000.0 * (1.0 + crystal_ppm * 1e-6);
            let servo = AudioServo::new(48_000);
            Self { servo, dither: FracnDither::default(), frames: 0.0, ns: 0.0, rate, crystal_ppm }
        }

        fn step(&mut self) -> Correction {
            // 次のフレーム境界まで進めて測る
            let next = (self.frames + self.rate * 0.1).ceil();
            self.ns += (next - self.frames) / self.rate * 1e9;
            self.frames = next;
            let c = self.servo.update(next as u64 as u32, START_NS + self.ns as i64);
            let fracn = self.dither.next(&Self::PLL, Self::MCLK, c.ppm);
            let mclk = Self::PLL.output_millihz(fracn) as f64 / 1000.0;
            self.rate = mclk / 256.0 * (1.0 + self.crystal_ppm * 1e-6);
            c
        }
    }

    #[test]
    fn locks_and_stays_within_a_small_fraction_of_a_sample() {
        for crystal_ppm in [-100.0, -20.0, 0.0, 37.0, 100.0] {
            let mut plant = Plant::new(crystal_ppm);
            let mut offset = None;
            for i in 0..6000 {
                let c = plant.step();
                if i == 20 {
                    offset = c.media_offset;
                    assert!(offset.is_some());
                }
                if i > 20 {
                    assert_eq!(c.media_offset, offset, "crystal={crystal_ppm} step={i}");
                }
                if i > 600 {
                    assert!(c.error.abs() < 0.02, "crystal={crystal_ppm} error={}", c.error);
                }
            }
        }
    }

    #[test]
    fn time_step_causes_reacquisition() {
        let mut plant = Plant::new(10.0);
        for _ in 0..600 {
            plant.step();
        }
        let before = plant.step().media_offset.unwrap();
        plant.ns += 1e9; // 時刻が1秒飛ぶ
        assert_eq!(plant.step().media_offset, None);
        for _ in 0..20 {
            plant.step();
        }
        let after = plant.step().media_offset.unwrap();
        assert!(after.wrapping_sub(before).abs_diff(48_000) <= 1);
    }

    #[test]
    fn calibrated_servo_relocks_at_once_after_a_restart() {
        // 公称より100 ppm速く進むPTP時計に合わせる
        let time = |frame: u32| (frame as f64 / 48_000.0 * 1e9 * 1.0001) as i64 + 5_000_000_000;
        let mut servo = AudioServo::new(48_000);
        assert!(!servo.is_calibrated());
        servo.update(0, time(0));
        assert!(servo.update(48_000, time(48_000)).media_offset.is_some());
        let ppm = servo.integral;

        servo.restart();
        let c = servo.update(10, 9_000_000_000);
        assert_eq!(c.media_offset, Some(9 * 48_000 - 10));
        assert_eq!(c.ppm, ppm);
    }
}
