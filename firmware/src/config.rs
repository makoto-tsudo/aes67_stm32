//! 環境ごとに変更する設定。

use core::net::{Ipv4Addr, SocketAddrV4};

use aes67_core::stream::{AudioFormat, DEFAULT_RTP_PORT, RxConfig, StreamSource, TxConfig};
use embassy_net::{Ipv4Cidr, StaticConfigV4};

/// 固定IP。`None` ならDHCPを使う。
pub const STATIC_IP: Option<(Ipv4Addr, u8)> = None;

/// SIPを使わないときの受信設定。SIPで接続している間は、その内容が優先される。
///
/// マルチキャストにする場合は `StreamSource::Multicast { group, port }` を使う。
pub const RX: RxConfig = RxConfig {
    source: StreamSource::Unicast { port: DEFAULT_RTP_PORT },
    sender: None,
    format: AudioFormat::STEREO_48K_L24,
};

/// SAPでこの名前のセッションが告知されたら、`RX` の代わりにその内容で受信する。
pub const RX_SESSION: Option<&str> = None;

/// 常時送信する宛先。SIPで接続した相手だけに送るなら `None`。
///
/// 239.x.x.xにするとマルチキャストになる。仮のアドレスなので環境に合わせること。
pub const TX: Option<TxConfig> = Some(TxConfig {
    destination: SocketAddrV4::new(Ipv4Addr::new(239, 69, 0, 1), DEFAULT_RTP_PORT),
    ttl: 16,
    format: AudioFormat::STEREO_48K_L24,
});

/// 本機のSIP URIのユーザー名（`sip:<ユーザー名>@<本機のIP>`）。
pub const SIP_USER: &str = "bridge";

/// 起動時に接続し、その相手から受信するSIP URI。例: `Some("sip:mixer@192.168.1.20")`
///
/// ホスト名は使えず、IPアドレスで指定する。
pub const SIP_CALL: Option<&str> = None;

/// SDP/SAPで告知するセッション名。
pub const TX_SESSION: &str = "STM32 AES67 bridge";

/// 送信側の先頭サンプル時刻から本機のI2S出力までの遅延 [フレーム]（144 = 3 ms）
///
/// 1パケット分の1 msとI2S出力バッファの1 msを含むため、96より大きくする。
pub const LINK_OFFSET: u32 = 144;

pub const PTP_DOMAIN: u8 = 0;

pub fn ip() -> embassy_net::Config {
    match STATIC_IP {
        None => embassy_net::Config::dhcpv4(Default::default()),
        Some((address, prefix)) => embassy_net::Config::ipv4_static(StaticConfigV4 {
            address: Ipv4Cidr::new(address, prefix),
            gateway: None,
            dns_servers: Default::default(),
        }),
    }
}
