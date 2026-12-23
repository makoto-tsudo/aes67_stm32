//! PTPv2（IEEE 1588-2008）のスレーブ。UDP/IPv4、E2E遅延測定、AES67メディアプロファイル向け。
//!
//! 時刻はすべて、PTPエポックからのナノ秒を `i64` で表す（2262年まで表現可能）。

const HEADER_LEN: usize = 34;
pub const DELAY_REQ_LEN: usize = 44;

const SYNC: u8 = 0x0;
const DELAY_REQ: u8 = 0x1;
const FOLLOW_UP: u8 = 0x8;
const DELAY_RESP: u8 = 0x9;
const ANNOUNCE: u8 = 0xb;

const FLAG_TWO_STEP: u8 = 0x02;

pub type ClockIdentity = [u8; 8];
type PortIdentity = [u8; 10];

/// MACアドレスからクロックIDを作る（EUI-64形式）。
pub const fn clock_identity(mac: [u8; 6]) -> ClockIdentity {
    [mac[0], mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]]
}

/// マスターの優劣。先に並ぶ要素ほど優先され、小さいほど良い。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Dataset {
    priority1: u8,
    class: u8,
    accuracy: u8,
    variance: u16,
    priority2: u8,
    grandmaster: ClockIdentity,
    steps_removed: u16,
    port: PortIdentity,
}

#[derive(Clone, Copy, Debug)]
struct Master {
    dataset: Dataset,
    expires_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingSync {
    sequence: u16,
    t2: i64,
    correction: i64,
}

#[derive(Clone, Copy, Debug)]
struct PendingDelay {
    sequence: u16,
    t3: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// マスターが決まった、または切り替わった
    MasterSelected(ClockIdentity),
    /// マスターからのAnnounceが途絶えた
    MasterLost,
    /// `ローカル時刻 - マスター時刻`。`local` は測定時のローカル時刻
    Offset { offset: i64, local: i64 },
}

/// 受信メッセージからマスターとの時刻差を求める状態機械。
///
/// マスター選択は、受信したAnnounceのうち最良のものに従う簡易版。本機がマスターになることはない。
#[derive(Debug)]
pub struct Slave {
    port: PortIdentity,
    domain: u8,
    master: Option<Master>,
    sync: Option<PendingSync>,
    delay: Option<PendingDelay>,
    /// 直近の `t2 - t1`（補正込み）
    master_to_slave: Option<i64>,
    path_delay: Option<i64>,
    delay_sequence: u16,
    next_delay_ms: u64,
    delay_interval_ms: u64,
}

impl Slave {
    pub fn new(identity: ClockIdentity, domain: u8) -> Self {
        let mut port = [0; 10];
        port[..8].copy_from_slice(&identity);
        port[9] = 1;
        Self {
            port,
            domain,
            master: None,
            sync: None,
            delay: None,
            master_to_slave: None,
            path_delay: None,
            delay_sequence: 0,
            next_delay_ms: 0,
            delay_interval_ms: 1000,
        }
    }

    pub fn grandmaster(&self) -> Option<ClockIdentity> {
        self.master.map(|m| m.dataset.grandmaster)
    }

    /// 片道遅延 [ns]
    pub fn path_delay(&self) -> Option<i64> {
        self.path_delay
    }

    /// ローカル時計を飛ばした後に呼ぶ。古い時刻が混ざった測定を捨てる。
    pub fn clock_stepped(&mut self) {
        self.sync = None;
        self.delay = None;
        self.master_to_slave = None;
    }

    /// 受信したPTPメッセージを処理する。`rx_time` はハードウェアによる受信時刻。
    pub fn receive(&mut self, msg: &[u8], rx_time: Option<i64>, now_ms: u64) -> Option<Event> {
        let len = u16::from_be_bytes([*msg.get(2)?, *msg.get(3)?]) as usize;
        let msg = msg.get(..len)?;
        if msg.len() < DELAY_REQ_LEN || msg[1] & 0x0f != 2 || msg[4] != self.domain {
            return None;
        }
        let source: PortIdentity = array(msg, 20);
        if source[..8] == self.port[..8] {
            return None;
        }
        let kind = msg[0] & 0x0f;
        if kind == ANNOUNCE {
            return self.announce(msg, source, now_ms);
        }
        if self.master?.dataset.port != source {
            return None;
        }
        let sequence = u16::from_be_bytes(array(msg, 30));
        // 1/65536 ns単位の補正値
        let correction = i64::from_be_bytes(array(msg, 8)) >> 16;
        let time = timestamp(msg);
        match kind {
            SYNC => {
                let t2 = rx_time?;
                if msg[6] & FLAG_TWO_STEP != 0 {
                    self.sync = Some(PendingSync { sequence, t2, correction });
                    None
                } else {
                    self.sync = None;
                    self.measure(time?, t2, correction)
                }
            }
            FOLLOW_UP => {
                let sync = self.sync.filter(|s| s.sequence == sequence)?;
                self.sync = None;
                self.measure(time?, sync.t2, sync.correction.checked_add(correction)?)
            }
            DELAY_RESP => {
                if msg.len() < 54 || array::<10>(msg, 44) != self.port {
                    return None;
                }
                let pending = self.delay.filter(|d| d.sequence == sequence)?;
                let t3 = pending.t3?;
                self.delay = None;
                self.delay_interval_ms = interval_ms(msg[33]).clamp(1000, 32_000);
                let slave_to_master = time?.checked_sub(correction)?.checked_sub(t3)?;
                let sample = self.master_to_slave?.checked_add(slave_to_master)? / 2;
                // 時計を合わせる途中では負になり得るので使わない
                if sample >= 0 {
                    self.path_delay = Some(match self.path_delay {
                        Some(delay) => delay + (sample - delay) / 8,
                        None => sample,
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn announce(&mut self, msg: &[u8], port: PortIdentity, now_ms: u64) -> Option<Event> {
        if msg.len() < 64 {
            return None;
        }
        let dataset = Dataset {
            priority1: msg[47],
            class: msg[48],
            accuracy: msg[49],
            variance: u16::from_be_bytes(array(msg, 50)),
            priority2: msg[52],
            grandmaster: array(msg, 53),
            steps_removed: u16::from_be_bytes(array(msg, 61)),
            port,
        };
        let expires_ms = now_ms + (interval_ms(msg[33]) * 3).clamp(3000, 48_000);
        let previous = self.master;
        if previous.is_some_and(|m| m.dataset.port != port && m.dataset <= dataset) {
            return None;
        }
        self.master = Some(Master { dataset, expires_ms });
        match previous {
            Some(m) if m.dataset.port == port && m.dataset.grandmaster == dataset.grandmaster => None,
            _ => {
                self.clock_stepped();
                self.path_delay = None;
                Some(Event::MasterSelected(dataset.grandmaster))
            }
        }
    }

    fn measure(&mut self, t1: i64, t2: i64, correction: i64) -> Option<Event> {
        let master_to_slave = t2.checked_sub(t1.checked_add(correction)?)?;
        self.master_to_slave = Some(master_to_slave);
        let offset = master_to_slave.checked_sub(self.path_delay.unwrap_or(0))?;
        Some(Event::Offset { offset, local: t2 })
    }

    /// Announceの途絶を調べる。定期的に呼ぶ。
    pub fn check_timeout(&mut self, now_ms: u64) -> Option<Event> {
        if now_ms < self.master?.expires_ms {
            return None;
        }
        self.master = None;
        self.clock_stepped();
        self.path_delay = None;
        Some(Event::MasterLost)
    }

    /// 送信すべきDelay_Reqがあれば返す。定期的に呼ぶ。
    pub fn poll_delay_request(&mut self, now_ms: u64) -> Option<[u8; DELAY_REQ_LEN]> {
        self.master_to_slave?;
        if now_ms < self.next_delay_ms {
            return None;
        }
        self.next_delay_ms = now_ms + self.delay_interval_ms;
        self.delay_sequence = self.delay_sequence.wrapping_add(1);
        self.delay = Some(PendingDelay { sequence: self.delay_sequence, t3: None });

        let mut msg = [0; DELAY_REQ_LEN];
        msg[0] = DELAY_REQ;
        msg[1] = 2;
        msg[3] = DELAY_REQ_LEN as u8;
        msg[4] = self.domain;
        msg[20..30].copy_from_slice(&self.port);
        msg[30..32].copy_from_slice(&self.delay_sequence.to_be_bytes());
        msg[32] = 1;
        msg[33] = 0x7f;
        Some(msg)
    }

    /// Delay_Reqの、ハードウェアによる送信時刻を伝える。
    pub fn delay_request_sent(&mut self, sequence: u16, t3: i64) {
        if let Some(delay) = self.delay.as_mut().filter(|d| d.sequence == sequence) {
            delay.t3 = Some(t3);
        }
    }
}

/// メッセージのシーケンス番号。送信時刻との対応付けに使う。
pub fn sequence_id(msg: &[u8]) -> Option<u16> {
    (msg.len() >= HEADER_LEN).then(|| u16::from_be_bytes(array(msg, 30)))
}

fn array<const N: usize>(msg: &[u8], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&msg[at..at + N]);
    out
}

fn timestamp(msg: &[u8]) -> Option<i64> {
    let high = u16::from_be_bytes(array(msg, 34)) as i64;
    let low = u32::from_be_bytes(array(msg, 36)) as i64;
    let nanos = u32::from_be_bytes(array(msg, 40)) as i64;
    if nanos >= 1_000_000_000 {
        return None;
    }
    (high << 32 | low).checked_mul(1_000_000_000)?.checked_add(nanos)
}

fn interval_ms(log: u8) -> u64 {
    match log as i8 {
        log @ 0..=10 => 1000 << log,
        log @ -10..=-1 => 1000 >> -log,
        _ => 1000,
    }
}

/// ローカル時計への操作。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClockAction {
    None,
    /// 時刻を `ns` だけ進め、周波数補正を `ppb` にする
    Step {
        ns: i64,
        ppb: f64,
    },
    /// 周波数補正を `ppb` にする
    Slew {
        ppb: f64,
    },
}

const MAX_PPB: f64 = 500_000.0;
/// これを超える時刻差は、続いた場合に時刻を合わせ直す [ns]
const STEP_THRESHOLD: i64 = 100_000;
/// 同期とみなす時刻差 [ns]。約1サンプル（48 kHz）に当たる。
///
/// PTP非対応スイッチでは個々の測定が数µs揺らぐが、制御後の時計の誤差はそれより十分小さい。
const LOCK_THRESHOLD: i64 = 20_000;
/// 同期・非同期の判定を変えるのに必要な連続回数
const LOCK_COUNT: u8 = 8;
const OUTLIER_LIMIT: u8 = 3;

/// 時刻差からローカル時計の周波数を決めるPI制御。
#[derive(Clone, Debug, Default)]
pub struct ClockServo {
    first: Option<(i64, i64)>,
    last_local: Option<i64>,
    integral: f64,
    locked: bool,
    /// 現在の判定と食い違う測定が続いた回数
    contrary: u8,
    outliers: u8,
}

impl ClockServo {
    /// ローカル時計がマスターに追従しているか。
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// 同期をやり直す。周波数補正の推定値は保つ。
    ///
    /// 次の周波数測定は推定値だけを適用した状態を前提とするので、返した操作を必ず時計に反映する。
    #[must_use]
    pub fn restart(&mut self) -> ClockAction {
        *self = Self { integral: self.integral, ..Self::default() };
        ClockAction::Slew { ppb: self.integral }
    }

    pub fn update(&mut self, offset: i64, local: i64) -> ClockAction {
        let Some(last) = self.last_local else {
            let Some((offset0, local0)) = self.first else {
                self.first = Some((offset, local));
                return ClockAction::None;
            };
            // 周波数差を十分な精度で測れるまで待つ
            let elapsed = local - local0;
            if elapsed < 900_000_000 {
                if elapsed <= 0 {
                    self.first = Some((offset, local));
                }
                return ClockAction::None;
            }
            let drift = (offset - offset0) as f64 / elapsed as f64 * 1e9;
            self.integral = (self.integral - drift).clamp(-MAX_PPB, MAX_PPB);
            self.last_local = Some(local - offset);
            return ClockAction::Step { ns: -offset, ppb: self.integral };
        };

        if offset.abs() > STEP_THRESHOLD {
            self.outliers += 1;
            if self.outliers >= OUTLIER_LIMIT {
                let action = self.restart();
                self.first = Some((offset, local));
                return action;
            }
            return ClockAction::None;
        }
        self.outliers = 0;
        if (offset.abs() < LOCK_THRESHOLD) == self.locked {
            self.contrary = 0;
        } else {
            self.contrary += 1;
            if self.contrary >= LOCK_COUNT {
                self.locked = !self.locked;
                self.contrary = 0;
            }
        }

        let dt = ((local - last) as f64 * 1e-9).clamp(0.0, 2.0);
        self.last_local = Some(local);
        self.integral = (self.integral - 0.3 * offset as f64 * dt).clamp(-MAX_PPB, MAX_PPB);
        let kp = if dt > 1.0 { 0.7 / dt } else { 0.7 };
        ClockAction::Slew { ppb: (self.integral - kp * offset as f64).clamp(-MAX_PPB, MAX_PPB) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const GM: ClockIdentity = [1; 8];
    const ME: ClockIdentity = [9; 8];
    const EPOCH: i64 = 1_790_000_000_000_000_000;

    fn message(kind: u8, len: usize, id: ClockIdentity, seq: u16, time: i64) -> Vec<u8> {
        let mut m = std::vec![0; len];
        m[0] = kind;
        m[1] = 2;
        m[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        m[20..28].copy_from_slice(&id);
        m[29] = 1;
        m[30..32].copy_from_slice(&seq.to_be_bytes());
        let secs = (time / 1_000_000_000) as u64;
        m[34..40].copy_from_slice(&secs.to_be_bytes()[2..]);
        m[40..44].copy_from_slice(&((time % 1_000_000_000) as u32).to_be_bytes());
        m
    }

    fn announce(id: ClockIdentity, priority1: u8) -> Vec<u8> {
        let mut m = message(ANNOUNCE, 64, id, 0, 0);
        m[47] = priority1;
        m[53..61].copy_from_slice(&id);
        m
    }

    fn with_master() -> Slave {
        let mut slave = Slave::new(ME, 0);
        assert_eq!(slave.receive(&announce(GM, 128), None, 0), Some(Event::MasterSelected(GM)));
        slave
    }

    #[test]
    fn two_step_offset_and_delay() {
        let mut slave = with_master();
        let (offset, delay) = (5_000, 700);

        let mut sync = message(SYNC, 44, GM, 1, 0);
        sync[6] = FLAG_TWO_STEP;
        sync[8..16].copy_from_slice(&(100i64 << 16).to_be_bytes()); // 経路上の補正100 ns
        assert_eq!(slave.receive(&sync, Some(EPOCH + offset + delay + 100), 0), None);
        let follow = message(FOLLOW_UP, 44, GM, 1, EPOCH);
        let local = EPOCH + offset + delay + 100;
        assert_eq!(slave.receive(&follow, None, 0), Some(Event::Offset { offset: 5_700, local }));

        let request = slave.poll_delay_request(0).unwrap();
        assert_eq!(slave.poll_delay_request(500), None);
        let seq = sequence_id(&request).unwrap();
        slave.delay_request_sent(seq, EPOCH + offset);
        let mut response = message(DELAY_RESP, 54, GM, seq, EPOCH + delay);
        response[44..54].copy_from_slice(&request[20..30]);
        slave.receive(&response, None, 0);
        assert_eq!(slave.path_delay(), Some(700));

        let sync = message(SYNC, 44, GM, 2, EPOCH);
        let local = EPOCH + offset + delay;
        assert_eq!(slave.receive(&sync, Some(local), 0), Some(Event::Offset { offset, local }));
    }

    #[test]
    fn best_master_wins_and_times_out() {
        let mut slave = with_master();
        let better = [2; 8];
        assert_eq!(slave.receive(&announce([3; 8], 200), None, 0), None);
        assert_eq!(slave.receive(&announce(better, 10), None, 0), Some(Event::MasterSelected(better)));
        assert_eq!(slave.receive(&announce(GM, 128), None, 0), None);
        assert_eq!(slave.check_timeout(2999), None);
        assert_eq!(slave.check_timeout(3000), Some(Event::MasterLost));
        assert_eq!(slave.grandmaster(), None);
        assert_eq!(slave.receive(&announce(GM, 128), None, 3001), Some(Event::MasterSelected(GM)));
    }

    #[test]
    fn ignores_other_domains_masters_and_mismatched_sequences() {
        let mut slave = with_master();
        let mut other_domain = message(SYNC, 44, GM, 1, EPOCH);
        other_domain[4] = 5;
        assert_eq!(slave.receive(&other_domain, Some(EPOCH), 0), None);
        assert_eq!(slave.receive(&message(SYNC, 44, [7; 8], 1, EPOCH), Some(EPOCH), 0), None);
        assert_eq!(slave.receive(&message(SYNC, 44, GM, 1, EPOCH), None, 0), None);
        assert_eq!(slave.receive(&message(FOLLOW_UP, 44, GM, 9, EPOCH), None, 0), None);
    }

    #[test]
    fn malformed_messages_do_not_panic() {
        let mut slave = with_master();
        for kind in 0..16 {
            let full = message(kind, 64, GM, 1, i64::MAX);
            for len in 0..64 {
                slave.receive(&full[..len], Some(EPOCH), 0);
                let mut short = full.clone();
                short[2..4].copy_from_slice(&(len as u16).to_be_bytes());
                slave.receive(&short, Some(i64::MIN), 0);
            }
            let mut extreme = full.clone();
            extreme[8..16].copy_from_slice(&i64::MIN.to_be_bytes());
            extreme[34..40].fill(0xff);
            slave.receive(&extreme, Some(i64::MIN), 0);
        }
    }

    /// 周波数のずれた時計を模擬し、閉ループで収束を確かめる。
    fn simulate(drift_ppb: f64, interval_ns: i64) {
        let mut servo = ClockServo::default();
        let mut local_error = 123_456_789.0;
        let mut ppb = 0.0;
        let mut steps = 0;
        for i in 1..(120_000_000_000 / interval_ns) {
            let master = EPOCH + i * interval_ns;
            local_error += (drift_ppb + ppb) * interval_ns as f64 * 1e-9;
            let noise = if i % 2 == 0 { 40 } else { -40 };
            let offset = local_error as i64 + noise;
            match servo.update(offset, master + offset) {
                ClockAction::None => {}
                ClockAction::Slew { ppb: p } => ppb = p,
                ClockAction::Step { ns, ppb: p } => {
                    local_error += ns as f64;
                    ppb = p;
                    steps += 1;
                }
            }
            if i * interval_ns > 60_000_000_000 {
                assert!(servo.is_locked(), "drift={drift_ppb} interval={interval_ns}");
                assert!(local_error.abs() < 150.0, "error={local_error}");
            }
        }
        assert_eq!(steps, 1);
    }

    #[test]
    fn servo_converges() {
        for drift in [-100_000.0, 0.0, 25_000.0, 100_000.0] {
            for interval in [125_000_000, 1_000_000_000, 2_000_000_000] {
                simulate(drift, interval);
            }
        }
    }

    #[test]
    fn single_outlier_is_ignored_but_a_real_jump_restarts() {
        let mut servo = ClockServo::default();
        servo.update(0, 0);
        assert!(matches!(servo.update(0, 1_000_000_000), ClockAction::Step { .. }));
        for i in 2..12 {
            servo.update(0, i * 1_000_000_000);
        }
        assert!(servo.is_locked());
        assert_eq!(servo.update(5_000_000, 12_000_000_000), ClockAction::None);
        assert!(servo.is_locked());
        for i in 13..16 {
            servo.update(5_000_000, i * 1_000_000_000);
        }
        assert!(!servo.is_locked());
    }

    #[test]
    fn stays_locked_with_the_jitter_of_ordinary_switches() {
        for jitter in [1_000, 5_000, 10_000] {
            let mut servo = ClockServo::default();
            let (mut error, mut ppb, mut random) = (1e6, 0.0, 88_172_645_463_325_252u64);
            for i in 1..4800i64 {
                error += (20_000.0 + ppb) * 0.125;
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let offset = error as i64 + (random % (2 * jitter)) as i64 - jitter as i64;
                match servo.update(offset, EPOCH + i * 125_000_000 + offset) {
                    ClockAction::None => {}
                    ClockAction::Slew { ppb: p } => ppb = p,
                    ClockAction::Step { ns, ppb: p } => {
                        error += ns as f64;
                        ppb = p;
                    }
                }
                if i > 400 {
                    assert!(servo.is_locked(), "jitter={jitter} i={i}");
                    assert!(error.abs() < 6_000.0, "jitter={jitter} error={error}");
                }
            }
        }
    }

    #[test]
    fn persistent_error_unlocks() {
        let mut servo = ClockServo::default();
        for i in 0..20 {
            servo.update(0, i * 1_000_000_000);
        }
        assert!(servo.is_locked());
        for i in 20..28 {
            servo.update(50_000, i * 1_000_000_000);
        }
        assert!(!servo.is_locked());
    }

    #[test]
    fn restart_applies_the_estimate_it_keeps() {
        let mut servo = ClockServo::default();
        servo.update(0, 0);
        servo.update(0, 1_000_000_000);
        // 比例項を含む補正が適用されている状態からやり直す
        assert_eq!(servo.update(50_000, 2_000_000_000), ClockAction::Slew { ppb: -50_000.0 });
        let ClockAction::Slew { ppb } = servo.restart() else { panic!() };
        // 返された補正の下で時刻差が動かなければ、推定値も変わらない
        servo.update(0, 3_000_000_000);
        assert_eq!(servo.update(0, 4_000_000_000), ClockAction::Step { ns: 0, ppb });
    }
}
