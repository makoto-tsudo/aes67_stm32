//! NUCLEO-H753ZIのクロック設定。
//!
//! - HSE: `OSCILLATOR` で選んだ発振器
//! - PLL1: SYSCLK 400 MHz、HCLK 200 MHz（PTP時計の基準でもある）、APB 100 MHz
//! - PLL3: オーディオ専用。P出力がSAIのMCLK 12.288 MHz（256 fs）になる

use aes67_core::pll::AudioPll;
use embassy_stm32::Config;
use embassy_stm32::pac;
use embassy_stm32::rcc::*;
use embassy_stm32::time::Hertz;

pub const HCLK_HZ: u32 = 200_000_000;
pub const MCLK_HZ: u32 = 12_288_000;

/// 使用する発振器。基板に合わせてここだけを変える。
const OSCILLATOR: Oscillator = ST_LINK;

/// ST-LINKのMCO。25 MHz水晶の3分周で8.333 MHz。
///
/// 出荷時の8 MHzは内蔵RC発振器から作られ、誤差が大きくPTPに同期できない。切り替え手順はREADME。
#[allow(dead_code)]
const ST_LINK: Oscillator = Oscillator {
    hz: 8_333_333,
    mode: HseMode::Bypass,
    cpu: (PllPreDiv::DIV1, PllMul::MUL96),
    audio: (PllPreDiv::DIV4, PllMul::MUL389, PllDiv::DIV66),
};

/// PH0に入力する25 MHzの温度補償型発振器（TCXO）
#[allow(dead_code)]
const TCXO_25MHZ: Oscillator = Oscillator {
    hz: 25_000_000,
    mode: HseMode::Bypass,
    cpu: (PllPreDiv::DIV3, PllMul::MUL96),
    audio: (PllPreDiv::DIV12, PllMul::MUL389, PllDiv::DIV66),
};

/// 発振器と、それに合わせたPLLの構成。
struct Oscillator {
    hz: u32,
    /// 発振器の信号を入力するなら `Bypass`、水晶をつなぐなら `Oscillator`
    mode: HseMode,
    /// PLL1の前置分周と逓倍。出力は800 MHz
    cpu: (PllPreDiv, PllMul),
    /// PLL3の前置分周、逓倍、出力分周。逓倍の小数部で12.288 MHzに合わせる
    audio: (PllPreDiv, PllMul, PllDiv),
}

impl Oscillator {
    const fn audio_pll(&self) -> AudioPll {
        let (prediv, mul, div) = self.audio;
        AudioPll {
            ref_hz: self.hz / prediv.to_bits() as u32,
            n: mul.to_bits() as u32 + 1,
            div: div.to_bits() as u32 + 1,
        }
    }

    /// 目的の周波数を作れない構成なら、ビルドを失敗させる。
    const fn check(&self) {
        let (prediv, mul) = self.cpu;
        let vco = self.hz as u64 * (mul.to_bits() as u64 + 1) / prediv.to_bits() as u64;
        assert!(vco.abs_diff(4 * HCLK_HZ as u64) < 1_000, "PLL1が800 MHzにならない");

        // クロックのずれを補正できるよう、上下に500 ppm以上の余裕を求める。
        let pll = self.audio_pll();
        let margin = MCLK_HZ / 2_000;
        assert!(pll.fracn_for(MCLK_HZ - margin).is_some(), "PLL3の下側の余裕が足りない");
        assert!(pll.fracn_for(MCLK_HZ + margin).is_some(), "PLL3の上側の余裕が足りない");
    }
}

const _: () = {
    ST_LINK.check();
    TCXO_25MHZ.check();
    OSCILLATOR.check();
};

pub const AUDIO_PLL: AudioPll = OSCILLATOR.audio_pll();

/// 公称周波数でのFRACN。PTP同期時はこの値を中心に調整する。
pub const NOMINAL_FRACN: u16 = match AUDIO_PLL.fracn_for(MCLK_HZ) {
    Some(fracn) => fracn,
    None => panic!("PLL3ではMCLKを生成できない"),
};

const PLL3: usize = 2;

pub fn config() -> Config {
    let mut config = Config::default();
    let rcc = &mut config.rcc;

    rcc.hse = Some(Hse { freq: Hertz(OSCILLATOR.hz), mode: OSCILLATOR.mode });
    // 400 MHzならVOS1で動作し、全シリコンリビジョンで使える。
    rcc.voltage_scale = VoltageScale::Scale1;
    rcc.pll1 = Some(Pll {
        source: PllSource::HSE,
        prediv: OSCILLATOR.cpu.0,
        mul: OSCILLATOR.cpu.1,
        divp: Some(PllDiv::DIV2),
        divq: None,
        divr: None,
    });
    rcc.pll3 = Some(Pll {
        source: PllSource::HSE,
        prediv: OSCILLATOR.audio.0,
        mul: OSCILLATOR.audio.1,
        divp: Some(OSCILLATOR.audio.2),
        divq: None,
        divr: None,
    });
    rcc.sys = Sysclk::PLL1_P;
    rcc.ahb_pre = AHBPrescaler::DIV2;
    rcc.apb1_pre = APBPrescaler::DIV2;
    rcc.apb2_pre = APBPrescaler::DIV2;
    rcc.apb3_pre = APBPrescaler::DIV2;
    rcc.apb4_pre = APBPrescaler::DIV2;
    rcc.mux.sai1sel = mux::Saisel::PLL3_P;
    config
}

/// PLL3のFRACNを変更する。PLLは停止しない。
///
/// embassy-stm32 0.6はH753のFRACNに対応していないため、レジスタを直接操作する。
/// FRACENの0→1で新しい値が反映される。
pub fn set_audio_fracn(fracn: u16) {
    critical_section::with(|_| {
        pac::RCC.pllcfgr().modify(|w| w.set_pllfracen(PLL3, false));
        pac::RCC.pllfracr(PLL3).modify(|w| w.set_fracn(fracn));
        pac::RCC.pllcfgr().modify(|w| w.set_pllfracen(PLL3, true));
    });
}
