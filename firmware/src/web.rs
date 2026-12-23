//! 設定用のWeb画面。パスワードが設定されているときだけ動かす。

use aes67_core::web::{self, MAX_REQUEST, MAX_RESPONSE, Reply, Request, RequestError};
use cortex_m::peripheral::SCB;
use defmt::warn;
use embassy_net::Stack;
use embassy_net::tcp::TcpSocket;
use embassy_time::{Duration, Timer, with_timeout};
use heapless::String;

use crate::config;

const PORT: u16 = 80;
/// ブラウザが先回りで開く接続に占有されないよう、短めにする。
const TIMEOUT: Duration = Duration::from_secs(5);

/// 同時に受け付ける接続の数
pub const CONNECTIONS: usize = 2;

#[embassy_executor::task(pool_size = CONNECTIONS)]
pub async fn run(stack: Stack<'static>) {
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
