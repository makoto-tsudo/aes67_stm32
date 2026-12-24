//! SAI1による全二重I2S。
//!
//! ブロックAが出力（マスター）、ブロックBが入力（Aに内部同期）。入出力とも32ビット左詰め。

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicU32, Ordering};

use aes67_core::level;
use aes67_core::receiver::Receiver;
use defmt::{info, warn};
use embassy_futures::select::{Either, select};
use embassy_stm32::peripherals::{DMA1_CH0, DMA1_CH1, PE2, PE3, PE4, PE5, PE6, SAI1};
use embassy_stm32::sai::{self, Sai};
use embassy_stm32::{Peri, bind_interrupts, dma};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::Timer;
use static_cell::ConstStaticCell;

use crate::sample_clock;

bind_interrupts!(struct Irqs {
    DMA1_STREAM0 => dma::InterruptHandler<DMA1_CH0>;
    DMA1_STREAM1 => dma::InterruptHandler<DMA1_CH1>;
});

/// 1回に処理するフレーム数（0.5 ms）
const BLOCK: usize = 24;
/// DMAバッファは2ブロック分。半分ごとの割り込みで1ブロックずつ進む。
const RING_FRAMES: usize = BLOCK * 2;
const RING_WORDS: usize = RING_FRAMES * 2;

pub const PACKET_FRAMES: usize = 48;

/// I2S入力から取り込んだ1パケット分の音声。
pub struct Captured {
    /// 先頭フレームのRTPタイムスタンプ
    ///
    /// SAIの再開後に取り出されても正しいよう、取り込んだ時点で決める。
    pub timestamp: u32,
    pub samples: [[i32; 2]; PACKET_FRAMES],
}

/// I2S入力 → RTP送信
pub static CAPTURED: Channel<CriticalSectionRawMutex, Captured, 4> = Channel::new();

/// RTP受信 → I2S出力
pub static RECEIVER: Mutex<CriticalSectionRawMutex, RefCell<Receiver<1024>>> =
    Mutex::new(RefCell::new(Receiver::new(PACKET_FRAMES as u32 * 3)));

/// `メディアクロック値 - フレーム番号`。PTP同期前は `None`。
static MEDIA_OFFSET: Mutex<CriticalSectionRawMutex, Cell<Option<u32>>> = Mutex::new(Cell::new(None));

/// SAIを開始した回数。変わったらフレーム番号は不連続になっている。
static SESSION: AtomicU32 = AtomicU32::new(0);

pub fn media_offset() -> Option<u32> {
    MEDIA_OFFSET.lock(Cell::get)
}

pub fn set_media_offset(offset: Option<u32>) {
    MEDIA_OFFSET.lock(|m| m.set(offset));
    RECEIVER.lock(|r| r.borrow_mut().set_media_offset(offset));
}

/// 入出力したブロックの数。進んでいれば音声処理は動いている。
static BLOCKS: AtomicU32 = AtomicU32::new(0);

pub fn blocks() -> u32 {
    BLOCKS.load(Ordering::Relaxed)
}

/// 前回読んでからの最大振幅。順に、入力の左右と出力の左右。
static PEAKS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

/// 最大振幅を取り出し、測り直す。
pub fn take_peaks() -> [u32; 4] {
    PEAKS.each_ref().map(|p| p.swap(0, Ordering::Relaxed))
}

fn measure(input: &[[i32; 2]], output: &[[i32; 2]]) {
    let peaks = [level::peak(input), level::peak(output)];
    for (stored, peak) in PEAKS.iter().zip(peaks.as_flattened()) {
        stored.fetch_max(*peak, Ordering::Relaxed);
    }
}

pub fn session() -> u32 {
    SESSION.load(Ordering::Acquire)
}

pub struct Peripherals {
    pub sai: Peri<'static, SAI1>,
    pub mclk: Peri<'static, PE2>,
    pub sd_in: Peri<'static, PE3>,
    pub fs: Peri<'static, PE4>,
    pub sck: Peri<'static, PE5>,
    pub sd_out: Peri<'static, PE6>,
    pub dma_out: Peri<'static, DMA1_CH0>,
    pub dma_in: Peri<'static, DMA1_CH1>,
}

type Ring = [u32; RING_WORDS];

/// DMA1が読み書きできるAXI SRAMに置かれる（DTCMは不可）。
static OUT_RING: ConstStaticCell<Ring> = ConstStaticCell::new([0; RING_WORDS]);
static IN_RING: ConstStaticCell<Ring> = ConstStaticCell::new([0; RING_WORDS]);

#[embassy_executor::task]
pub async fn run(mut p: Peripherals) {
    let out_ring = OUT_RING.take();
    let in_ring = IN_RING.take();
    loop {
        match select(stream(&mut p, out_ring, in_ring), stalled()).await {
            Either::First(error) => warn!("SAIエラー: {}。再開します", error),
            Either::Second(()) => warn!("SAIが止まりました。再開します"),
        }
        Timer::after_millis(1).await;
    }
}

/// エラーを出さずに音声が止まるまで待つ。
async fn stalled() {
    let mut last = blocks();
    loop {
        Timer::after_millis(100).await;
        let now = blocks();
        if now == last {
            return;
        }
        last = now;
    }
}

/// 標準I2S: 32ビット×2スロット、FSは左がLow、データはFSの1クロック後から。
fn sai_config(tx_rx: sai::TxRx) -> sai::Config {
    let mut c = sai::Config::new();
    c.mode = sai::Mode::Master;
    c.tx_rx = tx_rx;
    c.slot_size = sai::SlotSize::Channel32;
    c.data_size = sai::DataSize::Data32;
    c.bit_order = sai::BitOrder::MsbFirst;
    c.frame_sync_offset = sai::FrameSyncOffset::BeforeFirstBit;
    c.frame_sync_polarity = sai::FrameSyncPolarity::ActiveLow;
    c.frame_sync_definition = sai::FrameSyncDefinition::ChannelIdentification;
    c.frame_sync_active_level_length = sai::word::U7(32);
    c.frame_length = 64;
    c.clock_strobe = sai::ClockStrobe::Rising;
    c.fifo_threshold = sai::FifoThreshold::Half;
    // カーネルクロック12.288 MHzをそのままMCLK（256 fs）にする。
    c.master_clock_divider = sai::MasterClockDivider::DIV1;
    c
}

/// エラーが起きるまで音声を流す。
async fn stream(p: &mut Peripherals, out_ring: &mut Ring, in_ring: &mut Ring) -> sai::Error {
    set_media_offset(None);
    sample_clock::reset();
    let (block_a, block_b) = sai::split_subblocks(p.sai.reborrow());

    // 従属側のBを先に待機させ、Aがクロックを出した瞬間から両者を揃える。
    let mut config = sai_config(sai::TxRx::Receiver);
    config.sync_input = sai::SyncInput::Internal;
    let mut input =
        Sai::new_synchronous(block_b, p.sd_in.reborrow(), p.dma_in.reborrow(), in_ring, Irqs, config);
    if let Err(e) = input.start() {
        return e;
    }
    let mut output = Sai::new_asynchronous_with_mclk(
        block_a,
        p.sck.reborrow(),
        p.sd_out.reborrow(),
        p.fs.reborrow(),
        p.mclk.reborrow(),
        p.dma_out.reborrow(),
        out_ring,
        Irqs,
        sai_config(sai::TxRx::Transmitter),
    );
    // 最初の書き込みで無音を満たし、DMAを開始する。
    if let Err(e) = output.write(&[0; RING_WORDS]).await {
        return e;
    }
    // 無音の後に出る最初のフレームの番号。開始の瞬間により1〜2フレームの誤差があり得るが、以後は一定。
    let mut play_frame = sample_clock::frames_started().wrapping_add(RING_FRAMES as u32);
    let mut capture_frame = 0u32;
    SESSION.fetch_add(1, Ordering::Release);
    info!("SAI開始");

    let mut captured = [[0; 2]; PACKET_FRAMES];
    let mut filled = 0;
    let mut words = [0u32; BLOCK * 2];
    let mut frames = [[0i32; 2]; BLOCK];
    loop {
        if let Err(e) = input.read(&mut words).await {
            return e;
        }
        for (dst, src) in captured[filled..].iter_mut().zip(words.as_chunks::<2>().0) {
            *dst = src.map(|w| w as i32);
        }
        let input_block = filled..filled + BLOCK;
        filled += BLOCK;
        if filled == PACKET_FRAMES {
            // 送信が追いつかないときは捨てる。タイムスタンプで欠落が分かる。
            // PTP同期前は、フレーム番号そのものを自走のメディアクロックとして使う。
            let timestamp = capture_frame.wrapping_add(media_offset().unwrap_or(0));
            let _ = CAPTURED.try_send(Captured { timestamp, samples: captured });
            capture_frame = capture_frame.wrapping_add(PACKET_FRAMES as u32);
            filled = 0;
        }

        RECEIVER.lock(|r| r.borrow_mut().pull(play_frame, &mut frames));
        measure(&captured[input_block], &frames);
        play_frame = play_frame.wrapping_add(BLOCK as u32);
        for (dst, src) in words.as_chunks_mut::<2>().0.iter_mut().zip(&frames) {
            *dst = src.map(|s| s as u32);
        }
        if let Err(e) = output.write(&words).await {
            return e;
        }
        BLOCKS.fetch_add(1, Ordering::Relaxed);
    }
}
