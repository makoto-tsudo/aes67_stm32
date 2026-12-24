//! SIPによるユニキャスト接続。成立した内容をRTPの送受信に反映する。

use core::net::{Ipv4Addr, SocketAddrV4};
use core::sync::atomic::{AtomicBool, Ordering};

use aes67_core::sip::{Agent, MAX_LEN, Media, Outgoing, PORT, Settings};
use aes67_core::stream::DEFAULT_RTP_PORT;
use defmt::{Debug2Format, info, warn};
use embassy_futures::select::{Either, select};
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpAddress, Stack};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Ticker, with_timeout};

use crate::{config, net, sync};

/// 再起動に備えて、すべての接続を切断するよう求められているか。
static CLOSING: AtomicBool = AtomicBool::new(false);
static CLOSED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// 相手に切断を伝える。再起動の直前に呼ぶ。応答がなければ1秒であきらめる。
pub async fn close() {
    CLOSING.store(true, Ordering::Relaxed);
    let _ = with_timeout(Duration::from_secs(1), CLOSED.wait()).await;
}

#[embassy_executor::task]
pub async fn run(stack: Stack<'static>, mac: [u8; 6], mut seed: u64) {
    let (mut rx_meta, mut rx_buf) = ([PacketMetadata::EMPTY; 4], [0; 4096]);
    let (mut tx_meta, mut tx_buf) = ([PacketMetadata::EMPTY; 4], [0; MAX_LEN * 2]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    socket.bind(PORT).unwrap();

    loop {
        stack.wait_config_up().await;
        let Some(ip) = address(stack) else { continue };
        serve(stack, &socket, ip, mac, seed).await;
        // アドレスが変わると既存の接続は使えない。
        apply(Media::default());
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    }
}

fn address(stack: Stack<'static>) -> Option<Ipv4Addr> {
    stack.config_v4().map(|c| c.address.address())
}

/// 本機のIPアドレスが変わるまで動く。
///
/// DHCPではリンクが切れるとアドレスが消えるが、同じアドレスに戻れば、接続はそのまま使える。
async fn serve(stack: Stack<'static>, socket: &UdpSocket<'_>, ip: Ipv4Addr, mac: [u8; 6], seed: u64) {
    let settings = Settings {
        local: SocketAddrV4::new(ip, PORT),
        user: &config::get().sip_user,
        session_name: &config::get().tx_session,
        mac,
        ptp_domain: config::get().ptp_domain,
        rtp_port: DEFAULT_RTP_PORT,
        ttl: 64,
        call: config::get().sip_call(),
    };
    let mut agent = Agent::new(settings, seed);
    let mut media = Media::default();
    let mut buffer = [0; 1472];
    let mut ticker = Ticker::every(Duration::from_millis(50));
    info!("SIP待ち受け: sip:{}@{}", config::get().sip_user.as_str(), ip);

    while address(stack).is_none_or(|now| now == ip) {
        match select(socket.recv_from(&mut buffer), ticker.next()).await {
            Either::First(Ok((len, meta))) => {
                let IpAddress::Ipv4(from) = meta.endpoint.addr;
                let from = SocketAddrV4::new(from, meta.endpoint.port);
                let now = Instant::now().as_millis();
                if let Some(out) = agent.receive(&buffer[..len], from, now, sync::grandmaster()) {
                    send(stack, socket, &out).await;
                }
            }
            Either::First(Err(_)) => {}
            // 送れない間は時間切れの処理も止め、アドレスが戻ってから続ける。
            Either::Second(()) if address(stack).is_none() => {}
            Either::Second(()) => {
                let now = Instant::now().as_millis();
                if media.receive.is_some() && net::is_receiving() {
                    agent.media_received(now);
                }
                let closing = CLOSING.load(Ordering::Relaxed);
                if closing {
                    agent.close();
                }
                while let Some(out) = agent.poll(now, sync::grandmaster()) {
                    send(stack, socket, &out).await;
                }
                if closing && agent.is_idle() {
                    CLOSED.signal(());
                }
            }
        }
        if let Some(code) = agent.take_call_failure() {
            warn!("SIP発信に失敗: {}。後で再試行します", code);
        }
        if agent.media() != media {
            media = agent.media();
            info!("SIP接続: {}", Debug2Format(&media));
            apply(media);
            // 音声の宛先は、SIPの相手と別の機器のことがある。
            if let Some(tx) = media.send {
                net::query(stack, *tx.destination.ip());
            }
        }
    }
}

/// 失われても再送されるので、送れないときは捨てる。
async fn send(stack: Stack<'static>, socket: &UdpSocket<'_>, out: &Outgoing) {
    if net::wait_reachable(stack, *out.to.ip()).await {
        net::send_now(socket, out.text.as_bytes(), out.to).await;
    }
}

fn apply(media: Media) {
    net::RX_SIP.signal(media.receive);
    net::TX_SIP.lock(|tx| tx.set(media.send));
}
