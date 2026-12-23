//! 設定用のWeb画面。パスワードが設定されているときだけ動かす。

use core::cell::Cell;

use aes67_core::status::Status;
use aes67_core::web::{self, MAX_REQUEST, MAX_RESPONSE, Reply, Request, RequestError};
use cortex_m::peripheral::SCB;
use defmt::warn;
use embassy_net::Stack;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use heapless::String;

use crate::{audio, config, fault, net, sync};

const PORT: u16 = 80;
/// ブラウザが先回りで開く接続に占有されないよう、短めにする。
const TIMEOUT: Duration = Duration::from_secs(5);

/// 同時に受け付ける接続の数
pub const CONNECTIONS: usize = 2;

#[embassy_executor::task(pool_size = CONNECTIONS)]
pub async fn run(stack: Stack<'static>, mac: [u8; 6]) {
    let (mut rx_buf, mut tx_buf) = ([0; 1024], [0; 2048]);
    let mut request = [0; MAX_REQUEST];
    let mut response = String::<MAX_RESPONSE>::new();
    loop {
        let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
        socket.set_timeout(Some(TIMEOUT));
        if socket.accept(PORT).await.is_err() {
            continue;
        }
        let Ok(Some(reply)) = with_timeout(TIMEOUT, receive(&mut socket, &mut request)).await else {
            socket.abort();
            let _ = socket.flush().await;
            continue;
        };
        if reply == Reply::Unauthorized {
            // パスワードの総当たりを遅くする。
            Timer::after_secs(1).await;
        }
        let reply = match reply {
            Reply::Save(settings) => match config::save(&settings).await {
                Ok(()) => Reply::Saved(settings),
                Err(_) => Reply::SaveFailed,
            },
            Reply::ShowStatus => Reply::Status(status(stack, mac)),
            other => other,
        };
        response.clear();
        if reply.write(&mut response).is_err() {
            warn!("Web画面がバッファに入りません");
        }
        send(&mut socket, response.as_bytes()).await;
        if matches!(reply, Reply::Saved(_)) {
            SCB::sys_reset();
        }
    }
}

fn status(stack: Stack<'static>, mac: [u8; 6]) -> Status {
    let ip = stack.config_v4();
    let measured = sync::measured();
    let (stats, ptp_playout) = audio::RECEIVER.lock(|r| {
        let r = r.borrow();
        (r.stats, r.is_ptp_aligned())
    });
    Status {
        uptime_s: Instant::now().as_secs(),
        boot: fault::boot().clone(),
        mac,
        address: ip.as_ref().map(|c| (c.address.address(), c.address.prefix_len())),
        gateway: ip.and_then(|c| c.gateway),
        ptp_locked: sync::is_locked(),
        ptp_master: sync::is_master(),
        grandmaster: sync::selected_grandmaster(),
        ptp_offset_ns: measured.offset_ns,
        path_delay_ns: measured.path_delay_ns,
        audio_aligned: audio::media_offset().is_some(),
        audio_ppm: sync::audio_ppm(),
        source: net::source(),
        receiving: net::is_receiving(),
        ptp_playout,
        stats,
        destinations: [config::get().tx(), net::TX_SIP.lock(Cell::get)],
    }
}

/// 途中で切断されたら `None`。
async fn receive(socket: &mut TcpSocket<'_>, buffer: &mut [u8; MAX_REQUEST]) -> Option<Reply> {
    let mut len = 0;
    loop {
        match Request::parse(&buffer[..len]) {
            Ok(Some(request)) => return Some(web::handle(&request, config::get())),
            Ok(None) if len == buffer.len() => return Some(RequestError::TooLarge.into()),
            Ok(None) => {}
            Err(e) => return Some(e.into()),
        }
        match socket.read(&mut buffer[len..]).await {
            Ok(n) if n > 0 => len += n,
            _ => return None,
        }
    }
}

async fn send(socket: &mut TcpSocket<'_>, mut data: &[u8]) {
    while !data.is_empty() {
        match socket.write(data).await {
            Ok(n) if n > 0 => data = &data[n..],
            _ => break,
        }
    }
    socket.close();
    // 相手が受け取り終えるのを待つ。
    let _ = with_timeout(TIMEOUT, socket.flush()).await;
    socket.abort();
    let _ = with_timeout(TIMEOUT, socket.flush()).await;
}
