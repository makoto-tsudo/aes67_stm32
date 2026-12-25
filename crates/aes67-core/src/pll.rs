//! オーディオ用PLLの小数分周（FRACN）の計算。

/// FRACNの分母（13ビット）。
pub const FRACN_DENOM: u32 = 1 << 13;

/// `out = ref_hz * (n + FRACN / 8192) / div` で表されるPLL。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioPll {
    /// DIVM後の基準周波数 [Hz]
    pub ref_hz: u32,
    /// 整数逓倍数
    pub n: u32,
    /// 出力分周比
    pub div: u32,
}

impl AudioPll {
    /// `target_hz` に最も近いFRACN。整数逓倍数 `n` のままでは届かない場合は `None`。
    pub const fn fracn_for(&self, target_hz: u32) -> Option<u16> {
        let vco = target_hz as u64 * self.div as u64;
        let base = self.ref_hz as u64 * self.n as u64;
        if vco < base {
            return None;
        }
        let ref_hz = self.ref_hz as u64;
        let fracn = ((vco - base) * FRACN_DENOM as u64 + ref_hz / 2) / ref_hz;
        if fracn < FRACN_DENOM as u64 { Some(fracn as u16) } else { None }
    }

    /// 指定したFRACNでの出力周波数 [mHz]
    pub const fn output_millihz(&self, fracn: u16) -> u64 {
        let mult = self.n as u64 * FRACN_DENOM as u64 + fracn as u64;
        self.ref_hz as u64 * mult * 1000 / (FRACN_DENOM as u64 * self.div as u64)
    }
}

/// 小数のFRACN指令を整数列に変換する。丸め誤差を次回に繰り越し、平均値を指令に一致させる。
#[derive(Clone, Debug, Default)]
pub struct FracnDither {
    residual: f64,
}

impl FracnDither {
    /// 公称周波数 `nominal_hz` から `ppm` だけずらすためのFRACN。範囲外は端に制限する。
    pub fn next(&mut self, pll: &AudioPll, nominal_hz: u32, ppm: f64) -> u16 {
        let target = nominal_hz as f64 * (1.0 + ppm * 1e-6);
        let mult = target * pll.div as f64 / pll.ref_hz as f64;
        let wanted = (mult - pll.n as f64) * FRACN_DENOM as f64 + self.residual;
        let fracn = (wanted + 0.5).clamp(0.0, (FRACN_DENOM - 1) as f64) as u16;
        self.residual = (wanted - fracn as f64).clamp(-1.0, 1.0);
        fracn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLL: AudioPll = AudioPll { ref_hz: 2_083_333, n: 389, div: 66 };
    const MCLK: u32 = 12_288_000;

    #[test]
    fn nominal_mclk_is_within_half_step() {
        let fracn = PLL.fracn_for(MCLK).unwrap();
        assert_eq!(fracn, 2326);
        let error = PLL.output_millihz(fracn).abs_diff(MCLK as u64 * 1000);
        let step = PLL.output_millihz(fracn + 1) - PLL.output_millihz(fracn);
        assert!(error <= step / 2 + 1, "error={error} step={step}");
    }

    #[test]
    fn one_step_is_below_one_ppm() {
        let step = PLL.output_millihz(2327) - PLL.output_millihz(2326);
        assert!(step * 1_000_000 < MCLK as u64 * 1000);
    }

    #[test]
    fn out_of_range_targets_are_rejected() {
        assert_eq!(PLL.fracn_for(12_275_000), None);
        assert_eq!(PLL.fracn_for(12_400_000), None);
    }

    #[test]
    fn dither_averages_to_the_target() {
        let mut dither = FracnDither::default();
        let sum: f64 =
            (0..1000).map(|_| PLL.output_millihz(dither.next(&PLL, MCLK, 10.25)) as f64 / 1000.0).sum();
        let ppm = (sum / 1000.0 / MCLK as f64 - 1.0) * 1e6;
        assert!((ppm - 10.25).abs() < 0.01, "ppm={ppm}");
    }

    #[test]
    fn dither_clamps_to_the_register_range() {
        let mut dither = FracnDither::default();
        assert_eq!(dither.next(&PLL, MCLK, -1000.0), 0);
        assert_eq!(FracnDither::default().next(&PLL, MCLK, 1e5), 8191);
    }
}
