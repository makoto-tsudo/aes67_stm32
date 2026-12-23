//! NUCLEO-H753ZIのクロック設定。
//!
//! - HSE: ST-LINKのMCOから8 MHz（バイパス）
//! - PLL1: SYSCLK 400 MHz、HCLK 200 MHz（PTP時計の基準でもある）、APB 100 MHz
//! - PLL3: オーディオ専用。P出力がSAIのMCLK 12.288 MHz（256 fs）になる

use aes67_core::pll::AudioPll;
use embassy_stm32::Config;
use embassy_stm32::pac;
use embassy_stm32::rcc::*;
use embassy_stm32::time::Hertz;

pub const HCLK_HZ: u32 = 200_000_000;
pub const MCLK_HZ: u32 = 12_288_000;

/// PLL3の構成。`config()` のprediv/mul/divpと一致させること。
pub const AUDIO_PLL: AudioPll = AudioPll { ref_hz: 2_000_000, n: 172, div: 28 };

/// 公称周波数でのFRACN。PTP同期時はこの値を中心に調整する。
pub const NOMINAL_FRACN: u16 = match AUDIO_PLL.fracn_for(MCLK_HZ) {
    Some(fracn) => fracn,
    None => panic!("PLL3ではMCLKを生成できない"),
};

const PLL3: usize = 2;

pub fn config() -> Config {
    let mut config = Config::default();
    let rcc = &mut config.rcc;

    rcc.hse = Some(Hse { freq: Hertz(8_000_000), mode: HseMode::Bypass });
    // 400 MHzならVOS1で動作し、全シリコンリビジョンで使える。
    rcc.voltage_scale = VoltageScale::Scale1;
    rcc.pll1 = Some(Pll {
        source: PllSource::HSE,
        prediv: PllPreDiv::DIV1,
        mul: PllMul::MUL100,
        divp: Some(PllDiv::DIV2),
        divq: None,
        divr: None,
    });
    rcc.pll3 = Some(Pll {
        source: PllSource::HSE,
        prediv: PllPreDiv::DIV4,
        mul: PllMul::MUL172,
        divp: Some(PllDiv::DIV28),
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
