//! RTPの送受信とSAPによる告知・検出。

use core::cell::Cell;
use core::future::{pending, poll_fn};
use core::net::{Ipv4Addr, SocketAddrV4};
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::Poll;

use aes67_core::arp::{self, NextHop};
use aes67_core::ptp::ClockIdentity;
use aes67_core::rtp::{HEADER_LEN, Packet, Packetizer};
use aes67_core::status::Origin;
use aes67_core::stream::{AudioFormat, RTP_SOURCE_PORTS, RxConfig, TxConfig};
use aes67_core::{sap, sdp};
use defmt::{Debug2Format, info, warn};
use embassy_futures::select::{Either, Either3, select, select3};
use embassy_net::udp::{PacketMetadata, UdpMetadata, UdpSocket};
use embassy_net::{IpAddress, Runner, Stack};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Ticker, Timer, with_timeout};

use crate::eth::{Ethernet, ptp_clock};
use crate::{audio, config, eth, sync};

/// 受信設定とRTPタイムスタンプのオフセット。
type RxStream = (RxConfig, u32);

/// 受信中のマルチキャストグループ。
static RX_GROUP: Mutex<CriticalSectionRawMutex, Cell<Option<Ipv4Addr>>> = Mutex::new(Cell::new(None));
/// 前回の点検以降に、対象のRTPパケットを受信したか。
static RX_ACTIVE: AtomicBool = AtomicBool::new(false);
/// 前回の点検以降に、SAPの告知を受信したか。
static SAP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 受信対象と、それを決めたもの。状態表示用
static RX_SOURCE: Mutex<CriticalSectionRawMutex, Cell<Option<(RxConfig, Origin)>>> =
    Mutex::new(Cell::new(None));
/// 最後にRTPパケットを受信した時刻
static RX_LAST: Mutex<CriticalSectionRawMutex, Cell<Option<Instant>>> = Mutex::new(Cell::new(None));

pub fn source() -> Option<(RxConfig, Origin)> {
    RX_SOURCE.lock(Cell::get)
}

/// 直近1秒以内に受信したか。
pub fn is_receiving() -> bool {
    RX_LAST.lock(Cell::get).is_some_and(|t| t.elapsed() < Duration::from_secs(1))
}

/// SAPで見つけたストリームへの切り替え要求。
static RX_CHANGE: Signal<CriticalSectionRawMutex, RxStream> = Signal::new();
/// SIPで成立した受信。`None` なら通常の受信設定に戻る。
pub static RX_SIP: Signal<CriticalSectionRawMutex, Option<RxStream>> = Signal::new();
/// SIPで成立した送信。
pub static TX_SIP: Mutex<CriticalSectionRawMutex, Cell<Option<TxConfig>>> = Mutex::new(Cell::new(None));

#[embassy_executor::task]
pub async fn stack(mut runner: Runner<'static, Ethernet>) -> ! {
    runner.run().await
}

#[embassy_executor::task]
pub async fn rtp_receive(stack: Stack<'static>) {
    let (mut rx_meta, mut rx_buf) = ([PacketMetadata::EMPTY; 8], [0; 4096]);
    let (mut tx_meta, mut tx_buf) = ([PacketMetadata::EMPTY; 1], [0; 1]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    stack.wait_config_up().await;

    let mut base = match config::get().rx_session() {
        None => Some((config::get().rx, 0)),
        Some(name) => {
            info!("SAPで「{}」を探しています", name);
            None
        }
    };
    let mut sip = None;
    loop {
        let active = sip.or(base);
        let origin = match (sip, config::get().rx_session()) {
            (Some(_), _) => Origin::Sip,
            (None, Some(_)) => Origin::Sap,
            (None, None) => Origin::Settings,
        };
        RX_SOURCE.lock(|s| s.set(active.map(|(rx, _)| (rx, origin))));
        RX_LAST.lock(|t| t.set(None));
        match active {
            Some(stream) => open(stack, &mut socket, stream),
            None => info!("受信待機中"),
        }
        // 実際に受信するストリームが変わるまで続ける。
        while sip.or(base) == active {
            let receive = async {
                let Some((rx, _)) = &active else { return pending().await };
                socket
                    .recv_from_with(|data, meta| {
                        if accepts(rx, &meta)
                            && let Ok(packet) = Packet::parse(data, &rx.format)
                        {
                            RX_ACTIVE.store(true, Ordering::Relaxed);
                            RX_LAST.lock(|t| t.set(Some(Instant::now())));
                            audio::RECEIVER.lock(|r| r.borrow_mut().push(&packet));
                        }
                    })
                    .await
            };
            match select3(receive, RX_CHANGE.wait(), RX_SIP.wait()).await {
                Either3::First(()) => {}
                Either3::Second(found) => base = Some(found),
                Either3::Third(connected) => sip = connected,
            }
        }
        if let Some(group) = active.and_then(|(rx, _)| rx.source.group()) {
            RX_GROUP.lock(|g| g.set(None));
            let _ = stack.leave_multicast_group(group);
        }
        socket.close();
    }
}

fn open(stack: Stack<'static>, socket: &mut UdpSocket<'_>, (rx, rtp_offset): RxStream) {
    audio::RECEIVER.lock(|r| r.borrow_mut().restart(rtp_offset));
    socket.bind(rx.source.port()).unwrap();
    RX_GROUP.lock(|g| g.set(rx.source.group()));
    if let Some(group) = rx.source.group()
        && let Err(e) = stack.join_multicast_group(group)
    {
        warn!("受信グループに参加できません: {}", e);
    }
    info!("受信開始: {}", Debug2Format(&rx.source));
}

/// マルチキャストの参加状態を保つ。
///
/// smoltcpは参加時に一度だけ報告を送り、以後は問い合わせに答えるだけ。リンクの確立前に参加したとき、
/// リンクが切れたとき、クエリアがなくスイッチが登録を忘れたときのために、参加し直して報告を送る。
#[embassy_executor::task]
pub async fn membership(stack: Stack<'static>) {
    const CHECK_INTERVAL: Duration = Duration::from_secs(30);
    // 固定IPでは、リンクの確立前に送った報告が失われている。
    let mut link_restored = true;
    loop {
        // アドレスが決まる前の報告は送られないので、確定を待つ。
        stack.wait_link_up().await;
        stack.wait_config_up().await;
        if !link_restored && with_timeout(CHECK_INTERVAL, stack.wait_link_down()).await.is_ok() {
            link_restored = true;
            continue;
        }
        // 届いているグループは、止めてしまわないよう触らない。
        let stale = |active: &AtomicBool| !active.swap(false, Ordering::Relaxed) || link_restored;
        let rtp = RX_GROUP.lock(Cell::get).filter(|_| stale(&RX_ACTIVE));
        let ptp = stale(&sync::PTP_ACTIVE).then_some(sync::PTP_GROUP);
        let sap = stale(&SAP_ACTIVE).then_some(sap::GROUP);
        link_restored = false;

        let groups = [rtp, ptp, sap];
        for group in groups.into_iter().flatten() {
            let _ = stack.leave_multicast_group(group);
        }
        // 離脱が処理されてから参加しないと、報告は送られない。
        Timer::after_millis(200).await;
        for group in groups.into_iter().flatten() {
            // 待つ間に受信対象が変わっていれば、元のグループには戻らない。
            let wanted = rtp != Some(group) || RX_GROUP.lock(Cell::get) == Some(group);
            if wanted && let Err(e) = stack.join_multicast_group(group) {
                warn!("マルチキャストに参加できません: {}", e);
            }
        }
    }
}

/// ユニキャストの送信先が応答するかを確認し続ける。
///
/// smoltcpの記憶は60秒で切れ、受信するだけの相手からは更新されない。切れると再確認の間、送信が止まる。
#[embassy_executor::task]
pub async fn neighbors(stack: Stack<'static>) {
    let mut ticker = Ticker::every(Duration::from_secs(1));
    let mut count = 0u32;
    loop {
        ticker.next().await;
        count = count.wrapping_add(1);
        for tx in [config::get().tx(), TX_SIP.lock(Cell::get)].into_iter().flatten() {
            let to = *tx.destination.ip();
            // 応答のない相手には、復帰したらすぐ送れるよう毎秒問い合わせる。
            if count.is_multiple_of(5) || !is_reachable(stack, to) {
                query(stack, to);
            }
        }
    }
}

/// `to` に届ける直接の相手。
fn next_hop(stack: Stack<'static>, to: Ipv4Addr) -> Option<(Ipv4Addr, NextHop)> {
    let ip = stack.config_v4()?;
    let own = ip.address.address();
    Some((own, arp::next_hop((own, ip.address.prefix_len()), ip.gateway, to)))
}

/// `to` へ送れるか。
///
/// smoltcpの問い合わせは全宛先の合計で1秒に1回までなので、応答のない宛先へ送ろうとすると、
/// 他の宛先への問い合わせを妨げ、Web画面なども使えなくなる。先に確かめ、送れる相手にだけ送る。
fn is_reachable(stack: Stack<'static>, to: Ipv4Addr) -> bool {
    match next_hop(stack, to) {
        Some((_, NextHop::Everyone)) => true,
        Some((_, NextHop::Neighbor(ip))) => eth::is_reachable(ip),
        Some((_, NextHop::Unreachable)) | None => false,
    }
}

/// `to` に届ける相手のMACアドレスを問い合わせる。smoltcpの制限を受けないよう、ドライバから直接送る。
pub fn query(stack: Stack<'static>, to: Ipv4Addr) {
    if let Some((own, NextHop::Neighbor(ip))) = next_hop(stack, to) {
        eth::request_arp(own, ip);
    }
}

/// `to` へ送れるようになるまで、短時間だけ待つ。
pub async fn wait_reachable(stack: Stack<'static>, to: Ipv4Addr) -> bool {
    if is_reachable(stack, to) {
        return true;
    }
    query(stack, to);
    for _ in 0..25 {
        Timer::after_millis(2).await;
        if is_reachable(stack, to) {
            return true;
        }
    }
    false
}

/// 同じポートに届いた別のストリームを除く。
fn accepts(rx: &RxConfig, meta: &UdpMetadata) -> bool {
    let destination_ok = match (rx.source.group(), meta.local_address) {
        (Some(group), Some(IpAddress::Ipv4(to))) => to == group,
        (None, Some(IpAddress::Ipv4(to))) => !to.is_multicast() && !to.is_broadcast(),
        _ => false,
    };
    destination_ok && rx.sender.is_none_or(|s| meta.endpoint.addr == IpAddress::Ipv4(s))
}

/// 1つの宛先への送信。
///
/// 応答のない宛先が他の送信を止めないよう、宛先ごとに別のソケットを使う。
struct Sender<'a> {
    stack: Stack<'static>,
    socket: UdpSocket<'a>,
    ssrc: u32,
    active: Option<(TxConfig, Packetizer)>,
}

impl Sender<'_> {
    async fn send(&mut self, target: Option<TxConfig>, timestamp: u32, samples: &[i32]) {
        if self.active.as_ref().map(|(tx, _)| *tx) != target {
            self.active = target.map(|tx| {
                self.socket.set_hop_limit(Some(tx.ttl));
                info!("送信開始: {}", Debug2Format(&tx.destination));
                (tx, Packetizer::new(tx.format, self.ssrc, self.ssrc as u16))
            });
            // 新しい送信として区別できるよう、次はSSRCを変える。
            self.ssrc = self.ssrc.wrapping_add(1);
        }
        let Some((tx, packetizer)) = &mut self.active else { return };
        let mut packet = [0; MAX_PACKET];
        match packetizer.write(timestamp, samples, &mut packet) {
            Ok(len) if is_reachable(self.stack, *tx.destination.ip()) => {
                send_now(&self.socket, &packet[..len], tx.destination).await
            }
            // 番号だけを進める。受信側は欠落として扱える。
            Ok(_) => {}
            Err(e) => panic!("RTP生成エラー: {e:?}"),
        }
    }
}

const MAX_PACKET: usize = HEADER_LEN + AudioFormat::STEREO_48K_L24.payload_len();

/// 送信待ちが一杯なら、待たずに捨てる。
pub async fn send_now(socket: &UdpSocket<'_>, data: &[u8], to: SocketAddrV4) {
    poll_fn(|cx| {
        let _ = socket.poll_send_to(data, to, cx);
        Poll::Ready(())
    })
    .await
}

#[embassy_executor::task]
pub async fn rtp_transmit(stack: Stack<'static>, ssrc: u32) {
    let mut rx_meta = [[PacketMetadata::EMPTY; 1]; 2];
    let mut rx_buf = [[0; 1]; 2];
    let mut tx_meta = [[PacketMetadata::EMPTY; 4]; 2];
    let mut tx_buf = [[0; MAX_PACKET * 4]; 2];
    let [rm0, rm1] = &mut rx_meta;
    let [rb0, rb1] = &mut rx_buf;
    let [tm0, tm1] = &mut tx_meta;
    let [tb0, tb1] = &mut tx_buf;
    let mut always = Sender { stack, socket: UdpSocket::new(stack, rm0, rb0, tm0, tb0), ssrc, active: None };
    let mut sip = Sender {
        stack,
        socket: UdpSocket::new(stack, rm1, rb1, tm1, tb1),
        ssrc: ssrc ^ 0x8000_0000,
        active: None,
    };
    always.socket.bind(RTP_SOURCE_PORTS[0]).unwrap();
    sip.socket.bind(RTP_SOURCE_PORTS[1]).unwrap();
    stack.wait_config_up().await;

    loop {
        let block = audio::CAPTURED.receive().await;
        let timestamp = block.timestamp;
        let samples = block.samples.as_flattened();
        always.send(config::get().tx(), timestamp, samples).await;
        sip.send(TX_SIP.lock(Cell::get), timestamp, samples).await;
    }
}

/// マルチキャスト送信をSAPで告知し、他機器の告知から受信対象を探す。
#[embassy_executor::task]
pub async fn discovery(stack: Stack<'static>, mac: [u8; 6]) {
    stack.wait_config_up().await;
    if let Err(e) = stack.join_multicast_group(sap::GROUP) {
        warn!("SAPグループに参加できません: {}", e);
    }
    let (mut rx_meta, mut rx_buf) = ([PacketMetadata::EMPTY; 4], [0; 4096]);
    let (mut tx_meta, mut tx_buf) = ([PacketMetadata::EMPTY; 1], [0; 1024]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket.bind(sap::PORT).unwrap();
    socket.set_hop_limit(config::get().tx().map(|tx| tx.ttl));

    let mut selector = config::get().rx_session().map(sap::Selector::new);
    let mut revision = sdp::Revision::default();
    let mut next_announcement = Instant::now();
    let mut ticker = Ticker::every(Duration::from_secs(1));
    loop {
        let receive = socket.recv_from_with(|data, _| {
            SAP_ACTIVE.store(true, Ordering::Relaxed);
            selector.as_mut()?.receive(data, Instant::now().as_millis(), is_receiving())
        });
        match select(receive, ticker.next()).await {
            Either::First(Some(Ok(found))) => RX_CHANGE.signal(found),
            Either::First(Some(Err(e))) => {
                warn!("見つけたセッションは未対応の形式です: {}", Debug2Format(&e))
            }
            Either::First(None) => {}
            Either::Second(()) => {
                // 受信側が同期方法を判断できるよう、グランドマスターが決まってから告知する。
                let (Some(ip), Some(grandmaster)) = (stack.config_v4(), sync::grandmaster()) else {
                    continue;
                };
                let origin = ip.address.address();
                let seconds = (ptp_clock::now() / 1_000_000_000) as u32;
                let (version, changed) = revision.update((grandmaster, origin), seconds);
                if changed || Instant::now() >= next_announcement {
                    next_announcement = Instant::now() + Duration::from_secs(30);
                    announce(&socket, mac, origin, grandmaster, version).await;
                }
            }
        }
    }
}

async fn announce(
    socket: &UdpSocket<'_>,
    mac: [u8; 6],
    origin: Ipv4Addr,
    grandmaster: ClockIdentity,
    version: u32,
) {
    let Some(tx) = config::get().tx().filter(|tx| tx.destination.ip().is_multicast()) else { return };
    let session = sdp::Session {
        name: &config::get().tx_session,
        id: u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]),
        version,
        origin,
        mac,
        grandmaster: Some(grandmaster),
        ptp_domain: config::get().ptp_domain,
    };
    let mut text = heapless::String::<512>::new();
    let written = session.write_announcement(&mut text, &tx);
    if written.is_err() {
        warn!("SDPが長すぎます");
        return;
    }
    // 内容が変わればハッシュも変わる（FNV-1a）。0は使えない。
    let hash = text.bytes().fold(0x811c_9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193));
    let hash = ((hash >> 16) ^ hash) as u16;
    let mut packet = heapless::Vec::<u8, { 512 + sap::HEADER_LEN }>::new();
    let _ = packet.extend_from_slice(&sap::header(origin, hash.max(1)));
    let _ = packet.extend_from_slice(text.as_bytes());
    let _ = socket.send_to(&packet, (sap::GROUP, sap::PORT)).await;
}

/// 受信状況を定期的にログへ出す。
#[embassy_executor::task]
pub async fn report() {
    let mut ticker = Ticker::every(Duration::from_secs(10));
    loop {
        ticker.next().await;
        let (stats, aligned) = audio::RECEIVER.lock(|r| {
            let r = r.borrow();
            (r.stats, r.is_ptp_aligned())
        });
        info!("受信: PTP基準={} {}", aligned, Debug2Format(&stats));
    }
}
