#![no_std]
#![no_main]

mod audio;
mod clock;
mod config;
mod console;
mod eth;
mod fault;
mod flash;
mod net;
mod sample_clock;
mod sip;
mod sync;
mod web;

use defmt::{info, warn};
use defmt_rtt as _;
use embassy_executor::{InterruptExecutor, Spawner};
use embassy_net::StackResources;
use embassy_stm32::gpio::{Level, Output, Speed};
use embassy_stm32::interrupt::{self, InterruptExt, Priority};
use embassy_stm32::rng::{self, Rng};
use embassy_stm32::{bind_interrupts, peripherals, uid};
use embassy_time::{Duration, Ticker, Timer};
use static_cell::StaticCell;

bind_interrupts!(struct Irqs {
    ETH => eth::InterruptHandler;
    HASH_RNG => rng::InterruptHandler<peripherals::RNG>;
});

/// 音声処理用。ネットワーク処理に割り込めるよう、未使用のUART8割り込みで動かす。
static AUDIO_EXECUTOR: InterruptExecutor = InterruptExecutor::new();

#[embassy_stm32::interrupt]
unsafe fn UART8() {
    unsafe { AUDIO_EXECUTOR.on_interrupt() }
}

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    // リセット後は無効になっている。DMAとは無関係なので、Dキャッシュと違い常に安全に使える。
    // SAFETY: 起動直後で、SCBを使う処理はまだ他にない。
    unsafe { cortex_m::Peripherals::steal() }.SCB.enable_icache();
    let p = embassy_stm32::init(clock::config());
    clock::set_audio_fracn(clock::NOMINAL_FRACN);

    info!("AES67 <-> I2S bridge 起動");
    fault::init();
    spawner.spawn(fault::watchdog(fault::start_watchdog(p.IWDG1)).unwrap());
    config::init(p.FLASH);
    if let Err(e) = config::get().validate() {
        panic!("設定が不正: {e:?}");
    }
    audio::RECEIVER.lock(|r| r.borrow_mut().set_link_offset(config::get().latency));
    // 以降の初期化に失敗しても設定を直せるよう、先に動かす。
    spawner.spawn(console::run(console::open(p.USART3, p.PD9, p.PD8)).unwrap());

    // LD1（緑）
    let led = Output::new(p.PB0, Level::Low, Speed::Low);
    spawner.spawn(heartbeat(led).unwrap());

    if fault::boot().is_repeated() {
        // 設定が原因なら、シリアルから直せるようにする。直らなくても、待った後にもう一度試す。
        warn!("異常停止を繰り返しているため、1分待ってから起動します");
        Timer::after_secs(60).await;
    }

    // SIPの通話IDなどは、再起動のたびに変わる必要がある。
    let mut random = Rng::new(p.RNG, Irqs);

    // 個体ごとに異なる値をチップ固有IDから作る。
    let id = uid::uid().iter().fold(0x811c_9dc5u32, |h, b| (h ^ *b as u32).wrapping_mul(0x0100_0193));
    let [a, b, c, d] = id.to_be_bytes();
    let mac = [0x02, 0x00, a, b, c, d]; // ローカル管理アドレス
    info!("MACアドレス: {:02x}", mac);

    let pins = eth::Pins {
        ref_clk: p.PA1,
        crs_dv: p.PA7,
        rxd0: p.PC4,
        rxd1: p.PC5,
        txd0: p.PG13,
        txd1: p.PB13,
        tx_en: p.PG11,
        mdio: p.PA2,
        mdc: p.PC1,
    };
    let ethernet = eth::Ethernet::new(p.ETH, p.ETH_SMA, Irqs, pins, mac);

    // 計数器はPTP時計（Ethernet）と組で使うので、その後、SAIより先に用意する。
    sample_clock::init(p.TIM2);
    interrupt::UART8.set_priority(Priority::P6);
    let audio_spawner = AUDIO_EXECUTOR.start(interrupt::UART8);
    audio_spawner.spawn(
        audio::run(audio::Peripherals {
            sai: p.SAI1,
            mclk: p.PE2,
            sd_in: p.PE3,
            fs: p.PE4,
            sck: p.PE5,
            sd_out: p.PE6,
            dma_out: p.DMA1_CH0,
            dma_in: p.DMA1_CH1,
        })
        .unwrap(),
    );

    spawner.spawn(fault::audio_monitor().unwrap());

    static RESOURCES: StaticCell<StackResources<{ 8 + web::CONNECTIONS }>> = StaticCell::new();
    let resources = RESOURCES.init(StackResources::new());
    let (stack, runner) = embassy_net::new(ethernet, config::ip(), resources, random.next_u64());
    spawner.spawn(net::stack(runner).unwrap());
    spawner.spawn(sync::ptp(stack, mac).unwrap());
    spawner.spawn(sync::media_clock().unwrap());
    spawner.spawn(net::rtp_receive(stack).unwrap());
    spawner.spawn(net::rtp_transmit(stack, random.next_u32()).unwrap());
    spawner.spawn(net::discovery(stack, mac).unwrap());
    spawner.spawn(sip::run(stack, mac, random.next_u64()).unwrap());
    spawner.spawn(net::membership(stack).unwrap());
    spawner.spawn(net::neighbors(stack).unwrap());
    if config::get().password.is_empty() {
        warn!("パスワードが未設定のため、Web画面は無効です");
    } else {
        for _ in 0..web::CONNECTIONS {
            spawner.spawn(web::run(stack, mac).unwrap());
        }
    }
    spawner.spawn(net::report().unwrap());

    stack.wait_config_up().await;
    if let Some(ip) = stack.config_v4() {
        info!("IPアドレス: {}", ip.address);
    }
}

/// 1秒周期の点滅。HSEやPLL1の設定が誤っていれば周期がずれる。
#[embassy_executor::task]
async fn heartbeat(mut led: Output<'static>) {
    let mut ticker = Ticker::every(Duration::from_millis(500));
    loop {
        led.toggle();
        ticker.next().await;
    }
}
