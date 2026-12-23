//! 受信・送信ストリームの設定。

use core::net::{Ipv4Addr, SocketAddrV4};

use crate::udp_frame::{PTP_EVENT_PORT, PTP_GENERAL_PORT};
use crate::{sap, sip};

/// AES67で一般的なRTPポート。
pub const DEFAULT_RTP_PORT: u16 = 5004;

/// RTPの送信元ポート。順に常時送信用とSIP用
pub const RTP_SOURCE_PORTS: [u16; 2] = [16384, 16386];
/// 本機が他の用途で使うUDPポート
const RESERVED_PORTS: [u16; 7] =
    [68, PTP_EVENT_PORT, PTP_GENERAL_PORT, sip::PORT, sap::PORT, RTP_SOURCE_PORTS[0], RTP_SOURCE_PORTS[1]];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    ReservedPort,
    ZeroPort,
    NotMulticast,
    Destination,
    Ttl,
    PayloadType,
    Channels,
    SampleRate,
    SamplesPerPacket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    L16,
    L24,
}

impl SampleFormat {
    pub const fn bytes(self) -> usize {
        match self {
            Self::L16 => 2,
            Self::L24 => 3,
        }
    }
}

/// 受信・送信で共通の音声形式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    /// 動的ペイロードタイプ（96〜127）
    pub payload_type: u8,
    pub sample: SampleFormat,
    pub channels: u8,
    pub sample_rate: u32,
    /// 1パケットあたりのチャンネルごとのサンプル数
    pub samples_per_packet: u16,
}

impl AudioFormat {
    /// 2ch、48 kHz、L24、1 msパケット。
    pub const STEREO_48K_L24: Self = Self {
        payload_type: 96,
        sample: SampleFormat::L24,
        channels: 2,
        sample_rate: 48_000,
        samples_per_packet: 48,
    };

    /// RTPヘッダーを除いた音声データのバイト数。
    pub const fn payload_len(&self) -> usize {
        self.samples_per_packet as usize * self.channels as usize * self.sample.bytes()
    }

    /// 現在の実装が対応する範囲（2ch、48 kHz、1 ms）かを検証する。
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !(96..=127).contains(&self.payload_type) {
            return Err(ConfigError::PayloadType);
        }
        if self.channels != 2 {
            return Err(ConfigError::Channels);
        }
        if self.sample_rate != 48_000 {
            return Err(ConfigError::SampleRate);
        }
        if self.samples_per_packet != 48 {
            return Err(ConfigError::SamplesPerPacket);
        }
        Ok(())
    }
}

/// 受信元。設定でどちらかに切り替え、同時に受信するのは1ストリーム。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamSource {
    /// 本機のIP宛て
    Unicast { port: u16 },
    /// IGMPで参加するグループ宛て
    Multicast { group: Ipv4Addr, port: u16 },
}

impl StreamSource {
    pub const fn port(&self) -> u16 {
        match *self {
            Self::Unicast { port } | Self::Multicast { port, .. } => port,
        }
    }

    /// 参加すべきマルチキャストグループ。
    pub const fn group(&self) -> Option<Ipv4Addr> {
        match *self {
            Self::Unicast { .. } => None,
            Self::Multicast { group, .. } => Some(group),
        }
    }
}

/// 受信（AES67 → I2S）の設定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxConfig {
    pub source: StreamSource,
    /// 指定時は、この送信元IP以外のパケットを捨てる。
    pub sender: Option<Ipv4Addr>,
    pub format: AudioFormat,
}

impl RxConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.source.port() == 0 {
            return Err(ConfigError::ZeroPort);
        }
        if RESERVED_PORTS.contains(&self.source.port()) {
            return Err(ConfigError::ReservedPort);
        }
        if self.source.group().is_some_and(|g| !g.is_multicast()) {
            return Err(ConfigError::NotMulticast);
        }
        self.format.validate()
    }
}

/// 送信（I2S → AES67）の設定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxConfig {
    /// 宛先。ユニキャストかマルチキャストかはアドレスで決まる。
    pub destination: SocketAddrV4,
    pub ttl: u8,
    pub format: AudioFormat,
}

impl TxConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        let ip = self.destination.ip();
        if self.destination.port() == 0 {
            return Err(ConfigError::ZeroPort);
        }
        if ip.is_unspecified() || ip.is_broadcast() {
            return Err(ConfigError::Destination);
        }
        if self.ttl == 0 {
            return Err(ConfigError::Ttl);
        }
        self.format.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMAT: AudioFormat = AudioFormat::STEREO_48K_L24;
    const GROUP: Ipv4Addr = Ipv4Addr::new(239, 69, 1, 2);
    const HOST: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 2);

    fn rx(source: StreamSource) -> RxConfig {
        RxConfig { source, sender: None, format: FORMAT }
    }

    fn tx(ip: Ipv4Addr, port: u16, ttl: u8) -> TxConfig {
        TxConfig { destination: SocketAddrV4::new(ip, port), ttl, format: FORMAT }
    }

    #[test]
    fn default_payload_is_288_bytes() {
        assert_eq!(FORMAT.payload_len(), 288);
    }

    #[test]
    fn rx_accepts_unicast_and_multicast() {
        let unicast = StreamSource::Unicast { port: DEFAULT_RTP_PORT };
        let multicast = StreamSource::Multicast { group: GROUP, port: DEFAULT_RTP_PORT };
        assert_eq!(rx(unicast).validate(), Ok(()));
        assert_eq!(unicast.group(), None);
        assert_eq!(rx(multicast).validate(), Ok(()));
        assert_eq!(multicast.group(), Some(GROUP));
    }

    #[test]
    fn rx_rejects_invalid_sources() {
        let not_group = StreamSource::Multicast { group: HOST, port: DEFAULT_RTP_PORT };
        assert_eq!(rx(not_group).validate(), Err(ConfigError::NotMulticast));
        assert_eq!(rx(StreamSource::Unicast { port: 0 }).validate(), Err(ConfigError::ZeroPort));
        for port in [319, 320, 5060, 9875] {
            assert_eq!(rx(StreamSource::Unicast { port }).validate(), Err(ConfigError::ReservedPort));
        }
    }

    #[test]
    fn tx_accepts_unicast_and_multicast() {
        assert_eq!(tx(HOST, DEFAULT_RTP_PORT, 64).validate(), Ok(()));
        assert_eq!(tx(GROUP, DEFAULT_RTP_PORT, 16).validate(), Ok(()));
    }

    #[test]
    fn tx_rejects_invalid_destinations() {
        assert_eq!(tx(HOST, 0, 64).validate(), Err(ConfigError::ZeroPort));
        assert_eq!(tx(GROUP, DEFAULT_RTP_PORT, 0).validate(), Err(ConfigError::Ttl));
        for ip in [Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST] {
            assert_eq!(tx(ip, DEFAULT_RTP_PORT, 64).validate(), Err(ConfigError::Destination));
        }
    }

    #[test]
    fn unsupported_formats_are_rejected() {
        let cases = [
            (AudioFormat { payload_type: 10, ..FORMAT }, ConfigError::PayloadType),
            (AudioFormat { channels: 8, ..FORMAT }, ConfigError::Channels),
            (AudioFormat { sample_rate: 44_100, ..FORMAT }, ConfigError::SampleRate),
            (AudioFormat { samples_per_packet: 6, ..FORMAT }, ConfigError::SamplesPerPacket),
        ];
        for (format, error) in cases {
            assert_eq!(format.validate(), Err(error));
        }
    }
}
