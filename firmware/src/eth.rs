//! PTPハードウェアタイムスタンプに対応したEthernetドライバ（RMII）。
//!
//! embassy-stm32 0.6のドライバはタイムスタンプ付きの記述子を捨てるため、その構成に倣って自作した。
//! 記述子とバッファはAXI SRAMに置く。Dキャッシュは無効であることが前提。

use core::cell::RefCell;
use core::pin::pin;
use core::ptr;
use core::sync::atomic::{Ordering, fence};
use core::task::Context;

use aes67_core::arp;
use aes67_core::ptp;
use aes67_core::udp_frame::{self, DSCP_AF41, DSCP_EF, PTP_EVENT_PORT, PTP_GENERAL_PORT};
use core::net::Ipv4Addr;
use embassy_net_driver::{Capabilities, Driver, HardwareAddress, LinkState};
use embassy_stm32::Peri;
use embassy_stm32::eth::{GenericPhy, Phy, Sma};
use embassy_stm32::gpio::{AfType, Flex, OutputType, Speed};
use embassy_stm32::interrupt::typelevel::{Binding, ETH as EthInterrupt, Handler, Interrupt};
use embassy_stm32::pac;
use embassy_stm32::pac::syscfg::vals::EthSelPhy;
use embassy_stm32::peripherals::{ETH, ETH_SMA, PA1, PA2, PA7, PB13, PC1, PC4, PC5, PG11, PG13};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::waitqueue::AtomicWaker;
use embassy_time::{Duration, Instant, Timer};
use static_cell::ConstStaticCell;

use aes67_core::stream::RTP_SOURCE_PORTS;

const MTU: usize = 1514;
const BUFFER_SIZE: usize = 1536;
const TX_COUNT: usize = 8;
/// タイムスタンプ付きの受信は記述子を2つ使う。
const RX_COUNT: usize = 16;
const PTP_MAX_LEN: usize = 128;
/// PHYの接続状態を読む間隔。1回に約33 µsかかり、その間は通信処理が止まる。
const LINK_CHECK_INTERVAL: Duration = Duration::from_millis(500);

/// 受信したPTPメッセージ。
pub struct PtpMessage {
    /// イベントメッセージのハードウェア受信時刻
    pub time: Option<i64>,
    len: usize,
    data: [u8; PTP_MAX_LEN],
}

impl PtpMessage {
    pub fn data(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

/// PTPメッセージはネットワークスタックを通さず、受信時刻とともにここへ渡す。
pub static PTP_RECEIVED: Channel<CriticalSectionRawMutex, PtpMessage, 8> = Channel::new();
/// 送信したイベントメッセージ（Sync、Delay_Req）の番号とハードウェア送信時刻。
pub static PTP_SENT: Channel<CriticalSectionRawMutex, (ptp::MessageId, i64), 2> = Channel::new();

/// 送信するARP要求の、本機のIPアドレスと問い合わせるアドレス。
static ARP_REQUESTS: Channel<CriticalSectionRawMutex, (Ipv4Addr, Ipv4Addr), 4> = Channel::new();

/// 相手のMACアドレスを問い合わせる。応答はネットワークスタックが処理し、記憶の期限を延ばす。
pub fn request_arp(ip: Ipv4Addr, target: Ipv4Addr) {
    let _ = ARP_REQUESTS.try_send((ip, target));
    WAKER.wake();
}

/// 本機の問い合わせに、最近応答した機器
static NEIGHBORS: Mutex<CriticalSectionRawMutex, RefCell<arp::Neighbors>> =
    Mutex::new(RefCell::new(arp::Neighbors::new()));

pub fn is_reachable(ip: Ipv4Addr) -> bool {
    NEIGHBORS.lock(|n| n.borrow().is_reachable(ip, Instant::now().as_millis()))
}

static WAKER: AtomicWaker = AtomicWaker::new();

pub struct InterruptHandler;

impl Handler<EthInterrupt> for InterruptHandler {
    unsafe fn on_interrupt() {
        WAKER.wake();
        let dma = pac::ETH.ethernet_dma();
        // 1を書いたフラグだけがクリアされる。
        dma.dmacsr().write(|w| {
            w.set_ti(true);
            w.set_ri(true);
            w.set_nis(true);
        });
        // 書き込みが周辺回路に届いてから割り込みを抜ける。
        dma.dmacsr().read();
        dma.dmacsr().read();
    }
}

const OWN: u32 = 1 << 31;
const CONTEXT: u32 = 1 << 30;
const FIRST: u32 = 1 << 29;
const LAST: u32 = 1 << 28;

const TX_INTERRUPT: u32 = 1 << 31;
const TX_TIMESTAMP_ENABLE: u32 = 1 << 30;
const TX_TIMESTAMP_CAPTURED: u32 = 1 << 17;

const RX_INTERRUPT: u32 = 1 << 30;
const RX_STATUS1_VALID: u32 = 1 << 26;
const RX_BUFFER1_VALID: u32 = 1 << 24;
const RX_ERROR: u32 = 1 << 15;
const RX_LENGTH: u32 = 0x7fff;
/// RDES1: 次の記述子にタイムスタンプがある
const RX_TIMESTAMP_AVAILABLE: u32 = 1 << 14;

/// 送受信共通のDMA記述子。DMAと共有するため、必ずvolatileで読み書きする。
#[repr(C, align(16))]
struct Descriptor([u32; 4]);

impl Descriptor {
    const EMPTY: Self = Self([0; 4]);

    fn get(&self, word: usize) -> u32 {
        unsafe { ptr::read_volatile(&self.0[word]) }
    }

    fn set(&mut self, word: usize, value: u32) {
        unsafe { ptr::write_volatile(&mut self.0[word], value) }
    }

    fn owned_by_dma(&self) -> bool {
        self.get(3) & OWN != 0
    }

    /// 書き戻された記述子のタイムスタンプ（ワード0がns、ワード1が秒）。
    fn timestamp(&self) -> Option<i64> {
        let (nanos, seconds) = (self.get(0), self.get(1));
        // 破損時は全ビット1になる。
        (nanos < 1_000_000_000).then(|| seconds as i64 * 1_000_000_000 + nanos as i64)
    }
}

#[repr(C, align(32))]
struct Buffer([u8; BUFFER_SIZE]);

#[repr(C)]
struct Rings {
    tx: [Descriptor; TX_COUNT],
    rx: [Descriptor; RX_COUNT],
    tx_buffers: [Buffer; TX_COUNT],
    rx_buffers: [Buffer; RX_COUNT],
}

static RINGS: ConstStaticCell<Rings> = ConstStaticCell::new(Rings {
    tx: [const { Descriptor::EMPTY }; TX_COUNT],
    rx: [const { Descriptor::EMPTY }; RX_COUNT],
    tx_buffers: [const { Buffer([0; BUFFER_SIZE]) }; TX_COUNT],
    rx_buffers: [const { Buffer([0; BUFFER_SIZE]) }; RX_COUNT],
});

pub struct TxRing {
    descriptors: &'static mut [Descriptor; TX_COUNT],
    buffers: &'static mut [Buffer; TX_COUNT],
    index: usize,
    /// 送信時刻を待っているPTPメッセージの記述子番号とメッセージの番号
    awaiting_time: Option<(usize, ptp::MessageId)>,
}

impl TxRing {
    /// 送信が終わったPTPメッセージの時刻を回収する。記述子を再利用する前に呼ぶ。
    fn collect_timestamp(&mut self) {
        let Some((index, id)) = self.awaiting_time else { return };
        let descriptor = &self.descriptors[index];
        if descriptor.owned_by_dma() {
            return;
        }
        fence(Ordering::Acquire);
        self.awaiting_time = None;
        if descriptor.get(3) & TX_TIMESTAMP_CAPTURED != 0
            && let Some(time) = descriptor.timestamp()
        {
            let _ = PTP_SENT.try_send((id, time));
        }
    }

    fn is_available(&self) -> bool {
        !self.descriptors[self.index].owned_by_dma()
    }

    fn transmit(&mut self, len: usize) {
        let buffer = &mut self.buffers[self.index].0;
        let mut flags = TX_INTERRUPT;
        let udp = udp_frame::parse(&buffer[..len])
            .map(|udp| (udp.port, udp.source_port, ptp::message_id(udp.payload)));
        match udp {
            Some((PTP_EVENT_PORT, _, id)) => {
                udp_frame::set_dscp(&mut buffer[..len], DSCP_EF);
                if let Some(id) = id {
                    flags |= TX_TIMESTAMP_ENABLE;
                    self.awaiting_time = Some((self.index, id));
                }
            }
            Some((_, source, _)) if RTP_SOURCE_PORTS.contains(&source) => {
                udp_frame::set_dscp(&mut buffer[..len], DSCP_AF41);
            }
            _ => {}
        }

        let address = buffer.as_ptr() as u32;
        let descriptor = &mut self.descriptors[self.index];
        descriptor.set(0, address);
        descriptor.set(1, 0);
        descriptor.set(2, flags | len as u32);
        fence(Ordering::Release);
        descriptor.set(3, OWN | FIRST | LAST | len as u32);
        fence(Ordering::SeqCst);
        // リング外のアドレスを指すと、DMAはOWNビットだけを見て進む。
        let tail = self.descriptors.as_ptr_range().end as u32;
        pac::ETH.ethernet_dma().dmactx_dtpr().write(|w| w.0 = tail);
        self.index = (self.index + 1) % TX_COUNT;
    }
}

pub struct RxRing {
    descriptors: &'static mut [Descriptor; RX_COUNT],
    buffers: &'static mut [Buffer; RX_COUNT],
    index: usize,
}

impl RxRing {
    fn give_to_dma(&mut self, index: usize) {
        let address = self.buffers[index].0.as_mut_ptr() as u32;
        let descriptor = &mut self.descriptors[index];
        descriptor.set(0, address);
        descriptor.set(1, 0);
        descriptor.set(2, 0);
        fence(Ordering::Release);
        descriptor.set(3, OWN | RX_INTERRUPT | RX_BUFFER1_VALID);
    }

    fn release(&mut self) {
        self.give_to_dma(self.index);
        self.index = (self.index + 1) % RX_COUNT;
        fence(Ordering::SeqCst);
        let tail = self.descriptors.as_ptr_range().end as u32;
        pac::ETH.ethernet_dma().dmacrx_dtpr().write(|w| w.0 = tail);
    }

    /// 次の通常フレームが先頭に来るまで進め、その長さを返す。PTPメッセージは途中で抜き取る。
    fn next_frame(&mut self) -> Option<usize> {
        loop {
            let descriptor = &self.descriptors[self.index];
            if descriptor.owned_by_dma() {
                return None;
            }
            fence(Ordering::Acquire);
            let status = descriptor.get(3);
            let len = (status & RX_LENGTH) as usize;
            let complete = status & (CONTEXT | FIRST | LAST | RX_ERROR) == FIRST | LAST;
            if complete && len <= BUFFER_SIZE && !self.take_ptp(status, len) {
                if let Some(ip) = arp::reply_sender(&self.buffers[self.index].0[..len]) {
                    NEIGHBORS.lock(|n| n.borrow_mut().replied(ip, Instant::now().as_millis()));
                }
                return Some(len);
            }
            self.release();
        }
    }

    fn take_ptp(&self, status: u32, len: usize) -> bool {
        let Some(udp) = udp_frame::parse(&self.buffers[self.index].0[..len]) else { return false };
        if udp.port != PTP_EVENT_PORT && udp.port != PTP_GENERAL_PORT {
            return false;
        }
        if udp.payload.len() <= PTP_MAX_LEN {
            let mut data = [0; PTP_MAX_LEN];
            data[..udp.payload.len()].copy_from_slice(udp.payload);
            let time = self.timestamp(status);
            let _ = PTP_RECEIVED.try_send(PtpMessage { time, len: udp.payload.len(), data });
        }
        true
    }

    /// 直後のコンテキスト記述子から受信時刻を読む。
    fn timestamp(&self, status: u32) -> Option<i64> {
        let status1 = self.descriptors[self.index].get(1);
        if status & RX_STATUS1_VALID == 0 || status1 & RX_TIMESTAMP_AVAILABLE == 0 {
            return None;
        }
        let context = &self.descriptors[(self.index + 1) % RX_COUNT];
        // フレーム本体の直後に書かれるので、待つとしてもごく短い。
        for _ in 0..1_000 {
            if !context.owned_by_dma() {
                fence(Ordering::Acquire);
                return if context.get(3) & CONTEXT != 0 { context.timestamp() } else { None };
            }
        }
        None
    }
}

pub struct Pins {
    pub ref_clk: Peri<'static, PA1>,
    pub crs_dv: Peri<'static, PA7>,
    pub rxd0: Peri<'static, PC4>,
    pub rxd1: Peri<'static, PC5>,
    pub txd0: Peri<'static, PG13>,
    pub txd1: Peri<'static, PB13>,
    pub tx_en: Peri<'static, PG11>,
    pub mdio: Peri<'static, PA2>,
    pub mdc: Peri<'static, PC1>,
}

pub struct Ethernet {
    tx: TxRing,
    rx: RxRing,
    phy: GenericPhy<Sma<'static, ETH_SMA>>,
    link_up: bool,
    next_link_check: Instant,
    mac: [u8; 6],
    _pins: [Flex<'static>; 7],
}

impl Ethernet {
    pub fn new(
        _eth: Peri<'static, ETH>,
        sma: Peri<'static, ETH_SMA>,
        _irq: impl Binding<EthInterrupt, InterruptHandler>,
        pins: Pins,
        mac: [u8; 6],
    ) -> Self {
        critical_section::with(|_| {
            pac::RCC.ahb1enr().modify(|w| {
                w.set_ethen(true);
                w.set_ethtxen(true);
                w.set_ethrxen(true);
            });
            pac::SYSCFG.pmcr().modify(|w| w.set_eth_sel_phy(EthSelPhy::RMII));
        });
        let mut flex = [
            Flex::new(pins.ref_clk),
            Flex::new(pins.crs_dv),
            Flex::new(pins.rxd0),
            Flex::new(pins.rxd1),
            Flex::new(pins.txd0),
            Flex::new(pins.txd1),
            Flex::new(pins.tx_en),
        ];
        for pin in &mut flex {
            pin.set_as_af_unchecked(11, AfType::output(OutputType::PushPull, Speed::VeryHigh));
        }

        let dma = pac::ETH.ethernet_dma();
        let regs = pac::ETH.ethernet_mac();
        let mtl = pac::ETH.ethernet_mtl();
        dma.dmamr().modify(|w| w.set_swr(true));
        while dma.dmamr().read().swr() {}

        regs.maccr().modify(|w| {
            w.set_acs(true);
            w.set_fes(true);
            w.set_dm(true);
        });
        // マルチキャストはすべて受け、参加していないグループはスタックが捨てる。
        regs.macpfr().modify(|w| w.set_pm(true));
        // Lを書いた時点でHとともに反映される。
        regs.maca0hr().modify(|w| w.set_addrhi(u16::from_le_bytes([mac[4], mac[5]])));
        regs.maca0lr().write(|w| w.set_addrlo(u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]])));
        // 使わない統計カウンタの割り込みを止める。
        regs.mmc_rx_interrupt_mask().write(|w| {
            w.set_rxcrcerpim(true);
            w.set_rxalgnerpim(true);
            w.set_rxucgpim(true);
            w.set_rxlpiuscim(true);
            w.set_rxlpitrcim(true);
        });
        regs.mmc_tx_interrupt_mask().write(|w| {
            w.set_txscolgpim(true);
            w.set_txmcolgpim(true);
            w.set_txgpktim(true);
            w.set_txlpiuscim(true);
            w.set_txlpitrcim(true);
        });
        mtl.mtlrx_qomr().modify(|w| w.set_rsf(true));
        mtl.mtltx_qomr().modify(|w| w.set_tsf(true));
        dma.dmactx_cr().modify(|w| w.set_txpbl(1));
        dma.dmacrx_cr().modify(|w| {
            w.set_rxpbl(1);
            w.set_rbsz(BUFFER_SIZE as u16);
        });
        ptp_clock::init();

        let rings = RINGS.take();
        let tx = TxRing {
            descriptors: &mut rings.tx,
            buffers: &mut rings.tx_buffers,
            index: 0,
            awaiting_time: None,
        };
        let mut rx = RxRing { descriptors: &mut rings.rx, buffers: &mut rings.rx_buffers, index: 0 };
        for index in 0..RX_COUNT {
            rx.give_to_dma(index);
        }
        dma.dmactx_dlar().write(|w| w.0 = tx.descriptors.as_ptr() as u32);
        dma.dmactx_rlr().write(|w| w.set_tdrl(TX_COUNT as u16 - 1));
        dma.dmacrx_dlar().write(|w| w.0 = rx.descriptors.as_ptr() as u32);
        dma.dmacrx_rlr().write(|w| w.set_rdrl(RX_COUNT as u16 - 1));
        fence(Ordering::SeqCst);

        regs.maccr().modify(|w| {
            w.set_re(true);
            w.set_te(true);
        });
        mtl.mtltx_qomr().modify(|w| w.set_ftq(true));
        dma.dmactx_cr().modify(|w| w.set_st(true));
        dma.dmacrx_cr().modify(|w| w.set_sr(true));
        dma.dmacrx_dtpr().write(|w| w.0 = rx.descriptors.as_ptr_range().end as u32);
        dma.dmacier().modify(|w| {
            w.set_nie(true);
            w.set_rie(true);
            w.set_tie(true);
        });

        let mut phy = GenericPhy::new_auto(Sma::new(sma, pins.mdio, pins.mdc));
        phy.phy_reset();
        phy.phy_init();

        EthInterrupt::unpend();
        unsafe { EthInterrupt::enable() };
        Self { tx, rx, phy, link_up: false, next_link_check: Instant::MIN, mac, _pins: flex }
    }
}

impl Ethernet {
    fn send_arp_requests(&mut self) {
        while self.tx.is_available()
            && let Ok((ip, target)) = ARP_REQUESTS.try_receive()
        {
            let frame = arp::request(self.mac, ip, target);
            self.tx.buffers[self.tx.index].0[..frame.len()].copy_from_slice(&frame);
            self.tx.transmit(frame.len());
            // 記述子を再利用する前に、待っている送信時刻を回収する。
            self.tx.collect_timestamp();
        }
    }
}

impl Driver for Ethernet {
    type RxToken<'a> = RxToken<'a>;
    type TxToken<'a> = TxToken<'a>;

    fn receive(&mut self, cx: &mut Context) -> Option<(RxToken<'_>, TxToken<'_>)> {
        WAKER.register(cx.waker());
        self.tx.collect_timestamp();
        self.send_arp_requests();
        let len = self.rx.next_frame()?;
        self.tx.is_available().then_some((RxToken { ring: &mut self.rx, len }, TxToken(&mut self.tx)))
    }

    fn transmit(&mut self, cx: &mut Context) -> Option<TxToken<'_>> {
        WAKER.register(cx.waker());
        self.tx.collect_timestamp();
        self.tx.is_available().then_some(TxToken(&mut self.tx))
    }

    fn link_state(&mut self, cx: &mut Context) -> LinkState {
        let now = Instant::now();
        if now >= self.next_link_check {
            self.link_up = self.phy.poll_link(cx);
            self.next_link_check = now + LINK_CHECK_INTERVAL;
        }
        // 通信がなくても、次に読む時刻に呼ばれるようにする。
        let _ = pin!(Timer::at(self.next_link_check)).poll(cx);
        if self.link_up { LinkState::Up } else { LinkState::Down }
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::default();
        caps.max_transmission_unit = MTU;
        caps.max_burst_size = Some(TX_COUNT);
        caps
    }

    fn hardware_address(&self) -> HardwareAddress {
        HardwareAddress::Ethernet(self.mac)
    }
}

pub struct RxToken<'a> {
    ring: &'a mut RxRing,
    len: usize,
}

impl embassy_net_driver::RxToken for RxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, f: F) -> R {
        let result = f(&mut self.ring.buffers[self.ring.index].0[..self.len]);
        self.ring.release();
        result
    }
}

pub struct TxToken<'a>(&'a mut TxRing);

impl embassy_net_driver::TxToken for TxToken<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let result = f(&mut self.0.buffers[self.0.index].0[..len]);
        self.0.transmit(len);
        result
    }
}

/// Ethernet MACが持つPTP時計。
pub mod ptp_clock {
    use super::pac;
    use crate::clock::HCLK_HZ;

    /// 時計の1刻み [ns]。HCLK（5 ns周期）の半分の頻度で進めることで、速め・遅めの両方に調整できる。
    const INCREMENT_NS: u8 = 10;
    const NOMINAL_ADDEND: f64 =
        (1u64 << 32) as f64 * (1_000_000_000 / INCREMENT_NS as u32) as f64 / HCLK_HZ as f64;

    pub(super) fn init() {
        let mac = pac::ETH.ethernet_mac();
        mac.mactscr().write(|w| {
            w.set_tsena(true);
            w.set_tscfupdt(true);
            w.set_tsctrlssr(true); // 秒の繰り上がりを10^9 nsにする
            w.set_tsver2ena(true);
            w.set_tsipv4ena(true);
            // SyncとDelay_Reqの両方に受信時刻が付き、スレーブとマスターのどちらでも使える。
            w.set_tsevntena(false);
        });
        mac.macssir().write(|w| w.set_ssinc(INCREMENT_NS));
        set_ppb(0.0);
        set(0);
    }

    pub fn now() -> i64 {
        let mac = pac::ETH.ethernet_mac();
        loop {
            let seconds = mac.macstsr().read().0;
            let nanos = mac.macstnr().read().tsss();
            if mac.macstsr().read().0 == seconds {
                return seconds as i64 * 1_000_000_000 + nanos as i64;
            }
        }
    }

    fn set(ns: i64) {
        let mac = pac::ETH.ethernet_mac();
        mac.macstsur().write(|w| w.0 = (ns / 1_000_000_000) as u32);
        mac.macstnur().write(|w| w.set_tsss((ns % 1_000_000_000) as u32));
        mac.mactscr().modify(|w| w.set_tsinit(true));
        while mac.mactscr().read().tsinit() {}
    }

    /// 時刻を `ns` だけ動かす。読み書きの間の1 µs未満の遅れは、その後の周波数制御で吸収する。
    pub fn step(ns: i64) {
        critical_section::with(|_| set((now() + ns).max(0)));
    }

    /// 進む速さを公称値から `ppb` だけ変える。
    pub fn set_ppb(ppb: f64) {
        let mac = pac::ETH.ethernet_mac();
        let addend = (NOMINAL_ADDEND * (1.0 + ppb * 1e-9)) as u32;
        while mac.mactscr().read().tsaddreg() {}
        mac.mactsar().write(|w| w.set_tsar(addend));
        mac.mactscr().modify(|w| w.set_tsaddreg(true));
    }
}
