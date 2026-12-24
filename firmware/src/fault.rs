//! 異常停止からの自動復帰。
//!
//! パニックやフォルトは内容を記録して再起動する。応答しなくなったときはウォッチドッグが再起動する。

use core::fmt;
use core::mem::MaybeUninit;
use core::panic::PanicInfo;
use core::ptr::{addr_of, addr_of_mut};
use core::sync::atomic::{AtomicBool, Ordering};

use aes67_core::fault::{Boot, CrashLog, ResetFlags, short_path};
use cortex_m::peripheral::{DCB, SCB};
use cortex_m_rt::{ExceptionFrame, exception};
use defmt::{Display2Format, error, info};
use embassy_stm32::peripherals::IWDG1;
use embassy_stm32::wdg::IndependentWatchdog;
use embassy_stm32::{Peri, pac};
use embassy_sync::once_lock::OnceLock;
use embassy_time::{Duration, Instant, Ticker};

use crate::{audio, sip};

/// フラッシュの消去（最大4秒）で処理が止まっても、リセットされない長さにする。
const WATCHDOG_US: u32 = 10_000_000;
/// これだけ動き続けたら、異常停止の連続回数を数え直す。
const STABLE: Duration = Duration::from_secs(600);
/// 音声処理がこの秒数進まなければ、全体を再起動する。
const AUDIO_STALL_S: u32 = 10;

#[unsafe(link_section = ".uninit.CRASH_LOG")]
static mut CRASH_LOG: MaybeUninit<CrashLog> = MaybeUninit::uninit();
#[unsafe(link_section = ".uninit.FLUSH")]
static mut FLUSH: MaybeUninit<u64> = MaybeUninit::uninit();

static BOOT: OnceLock<Boot> = OnceLock::new();
static FAILED: AtomicBool = AtomicBool::new(false);

/// 起動時に一度だけ、`boot` より先に呼ぶ。
pub fn init() {
    let rsr = pac::RCC.rsr().read();
    pac::RCC.rsr().modify(|w| w.set_rmvf(true));
    let flags = ResetFlags {
        power: rsr.porrstf() || rsr.borrstf(),
        watchdog: rsr.iwdg1rstf(),
        software: rsr.sftrstf(),
        pin: rsr.pinrstf(),
    };
    // SAFETY: 整数だけの型なので、どんな内容でも値として正しい。内容は `Boot::new` が確かめる。
    let log = unsafe { addr_of!(CRASH_LOG).cast::<CrashLog>().read_volatile() };
    let boot = Boot::new(flags, &log);
    if boot.is_fault() {
        error!("前回の再起動: {}", Display2Format(&boot));
    } else {
        info!("前回の再起動: {}", Display2Format(&boot));
    }
    store(CrashLog::new(boot.crashes));
    let _ = BOOT.init(boot);
}

/// 今回の起動の理由。
pub fn boot() -> &'static Boot {
    BOOT.try_get().unwrap()
}

fn store(log: CrashLog) {
    critical_section::with(|_| unsafe {
        addr_of_mut!(CRASH_LOG).cast::<CrashLog>().write_volatile(log);
        cortex_m::asm::dsb();
        // AXI SRAMは最後の書き込みを保留することがあり、リセットで失われる。別の番地に書いて確定させる。
        addr_of_mut!(FLUSH).cast::<u64>().write_volatile(0);
        cortex_m::asm::dsb();
    });
}

/// 利用者の操作による再起動。
pub async fn reboot() -> ! {
    sip::close().await;
    SCB::sys_reset()
}

/// ウォッチドッグを動かし始める。以後は止められない。
pub fn start_watchdog(iwdg: Peri<'static, IWDG1>) -> IndependentWatchdog<'static, IWDG1> {
    // デバッガで止めている間は数えない。
    pac::DBGMCU.apb4fzr1().modify(|w| w.set_iwdg1(true));
    let mut watchdog = IndependentWatchdog::new(iwdg, WATCHDOG_US);
    watchdog.unleash();
    watchdog
}

/// 割り込み以外の処理が回っている間だけ、ウォッチドッグを延長する。
#[embassy_executor::task]
pub async fn watchdog(mut watchdog: IndependentWatchdog<'static, IWDG1>) {
    let mut ticker = Ticker::every(Duration::from_secs(1));
    let mut unstable = boot().crashes > 0;
    loop {
        watchdog.pet();
        if unstable && Instant::now() >= Instant::MIN + STABLE {
            unstable = false;
            store(CrashLog::new(0));
        }
        ticker.next().await;
    }
}

/// SAIをやり直しても音声が進まないときに、全体を再起動する。
#[embassy_executor::task]
pub async fn audio_monitor() {
    let mut ticker = Ticker::every(Duration::from_secs(1));
    let (mut last, mut stalled) = (audio::blocks(), 0);
    loop {
        ticker.next().await;
        let blocks = audio::blocks();
        stalled = if blocks == last { stalled + 1 } else { 0 };
        last = blocks;
        if stalled >= AUDIO_STALL_S {
            panic!("音声処理が停止しました");
        }
    }
}

/// 最初の異常だけを記録する。記録やログ出力の途中で再び異常が起きたら `false`。
fn record(text: fmt::Arguments) -> bool {
    if FAILED.swap(true, Ordering::Relaxed) {
        return false;
    }
    let mut log = CrashLog::new(BOOT.try_get().map_or(0, |b| b.crashes));
    log.record(Instant::now().as_secs() as u32, text);
    store(log);
    error!("異常停止: {}", Display2Format(&text));
    true
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    cortex_m::interrupt::disable();
    let (file, line) = info.location().map_or(("?", 0), |l| (short_path(l.file()), l.line()));
    let first = record(format_args!("{file}:{line}: {}", info.message()));
    if first && DCB::is_debugger_attached() {
        // HardFaultにして、デバッガに停止と呼び出し履歴の表示をさせる。止めなければ再起動する。
        cortex_m::asm::udf();
    }
    SCB::sys_reset()
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    let cfsr = unsafe { &*SCB::PTR }.cfsr.read();
    record(format_args!("HardFault pc={:08x} lr={:08x} cfsr={cfsr:08x}", frame.pc(), frame.lr()));
    SCB::sys_reset()
}
