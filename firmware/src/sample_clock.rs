//! SAI1のフレーム同期をTIM2で数える、32ビットのフレームカウンタ。
//!
//! FS_Aはチップ内部でTIM2のETRに接続できるため、外部配線は不要。

use embassy_stm32::pac;
use embassy_stm32::pac::timer::vals::Etp;
use embassy_stm32::peripherals::TIM2;
use embassy_stm32::{Peri, rcc};

use crate::eth::ptp_clock;

/// TIM2_AF1.ETRSELで、SAI1のブロックAのFSを選ぶ値（RM0433）。
const ETRSEL_SAI1_FS_A: u8 = 4;

pub fn init(_tim: Peri<'static, TIM2>) {
    rcc::enable_and_reset::<TIM2>();
    pac::TIM2.af1().write(|w| w.set_etrsel(ETRSEL_SAI1_FS_A));
    pac::TIM2.arr().write_value(u32::MAX);
    // I2Sのフレームは立ち下がりで始まる。
    pac::TIM2.smcr().write(|w| {
        w.set_etp(Etp::INVERTED);
        w.set_ece(true);
    });
    pac::TIM2.cr1().modify(|w| w.set_cen(true));
}

/// 0から数え直す。SAIのクロックを止めた状態で呼ぶ。
pub fn reset() {
    pac::TIM2.cnt().write_value(0);
}

/// これまでに始まったフレームの数。次に始まるフレームの番号に等しい。
pub fn frames_started() -> u32 {
    pac::TIM2.cnt().read()
}

/// 次のフレーム境界を待ち、始まったフレームの番号とPTP時刻を返す。
///
/// 測定精度のため、最長で約1フレーム（21 µs）割り込みを止める。SAIが停止中なら `None`。
pub fn capture() -> Option<(u32, i64)> {
    critical_section::with(|_| {
        let start = frames_started();
        // 1回の読み出しは数十ns以上かかるので、停止中でも数百µs以内に抜ける。
        for _ in 0..5_000 {
            let count = frames_started();
            if count != start {
                return Some((count.wrapping_sub(1), ptp_clock::now()));
            }
        }
        None
    })
}
