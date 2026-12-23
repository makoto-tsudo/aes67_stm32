//! 利用者が変更できる設定。
//!
//! シリアル、Web画面、フラッシュ保存のどれも、同じ「名前と文字列値」の形で扱う。

use core::fmt::{self, Write};
use core::net::{Ipv4Addr, SocketAddrV4};
use core::str::FromStr;

use heapless::String;

use crate::ptp::MasterMode;
use crate::sip;
use crate::stream::{AudioFormat, ConfigError, RxConfig, SampleFormat, StreamSource, TxConfig};

/// `encode` の結果の最大長
pub const MAX_ENCODED: usize = 1000;

pub struct Field {
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
}

const fn field(key: &'static str, label: &'static str, hint: &'static str) -> Field {
    Field { key, label, hint }
}

pub const GATEWAY: &str = "gateway";
pub const PASSWORD: &str = "password";

pub const FIELDS: [Field; 19] = [
    field("ip", "IPアドレス", "例: 192.168.1.10/24。空ならDHCP"),
    field(GATEWAY, "ゲートウェイ", "例: 192.168.1.1。固定IPで別のサブネットと通信するときだけ必要"),
    field("rx_group", "受信するマルチキャスト", "例: 239.69.0.1。空なら本機宛てのユニキャスト"),
    field("rx_port", "受信ポート", "通常は5004"),
    field("rx_sender", "受信を許可する送信元IP", "空なら制限しない"),
    field("rx_format", "受信形式", "L24 または L16"),
    field("rx_payload_type", "受信ペイロードタイプ", "96〜127"),
    field("rx_session", "受信するSAPセッション名", "指定すると、上の受信設定の代わりに使う"),
    field("tx", "送信先", "例: 239.69.0.1:5004。空なら常時送信しない"),
    field("tx_ttl", "送信TTL", "1〜255"),
    field("tx_format", "送信形式", "L24 または L16"),
    field("tx_payload_type", "送信ペイロードタイプ", "96〜127"),
    field("tx_session", "送信セッション名", "SAPとSIPで相手に見せる名前"),
    field("sip_user", "SIPユーザー名", "英数字と - _ ."),
    field("sip_call", "SIP発信先", "例: sip:mixer@192.168.1.20。空なら発信しない"),
    field("latency", "再生までの遅延 [サンプル]", "97〜960。48で1 ms"),
    field("ptp_domain", "PTPドメイン", "0〜127"),
    field(
        "ptp_master",
        "PTPマスター",
        "off: 他のマスターに従うだけ / auto: 他にいなければマスターになる / prefer: 優先してマスターになる",
    ),
    field(PASSWORD, "Web画面のパスワード", "半角8〜32文字。空ならWeb画面は無効"),
];

/// 選択式の項目なら、その選択肢。
pub fn options(key: &str) -> &'static [&'static str] {
    match key {
        "rx_format" | "tx_format" => &["L24", "L16"],
        "ptp_master" => &["off", "auto", "prefer"],
        _ => &[],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// 固定IP。`None` ならDHCPを使う。
    pub ip: Option<(Ipv4Addr, u8)>,
    /// 固定IPのときのゲートウェイ。DHCPでは使わない。
    pub gateway: Option<Ipv4Addr>,
    /// SIPを使わないときの受信設定。SIPで接続している間は、その内容が優先される。
    pub rx: RxConfig,
    /// 空でなければ、この名前のSAPセッションを `rx` の代わりに受信する。
    pub rx_session: String<64>,
    /// 常時送信する宛先。マルチキャストかどうかはアドレスで決まる。
    pub tx_destination: Option<SocketAddrV4>,
    pub tx_ttl: u8,
    pub tx_format: AudioFormat,
    /// SDP/SAPで告知するセッション名
    pub tx_session: String<64>,
    /// 本機のSIP URIのユーザー名（`sip:<ユーザー名>@<本機のIP>`）
    pub sip_user: String<32>,
    /// 空でなければ、起動時に接続して受信するSIP URI
    pub sip_call: String<128>,
    /// 送信側の先頭サンプル時刻からI2S出力までの遅延 [フレーム]
    ///
    /// 1パケット分の1 msとI2S出力バッファの1 msを含むため、96より大きくする。
    pub latency: u32,
    pub ptp_domain: u8,
    pub ptp_master: MasterMode,
    /// Web画面のパスワード。空ならWeb画面を動かさない。
    pub password: String<32>,
}

impl Settings {
    pub fn tx(&self) -> Option<TxConfig> {
        let destination = self.tx_destination?;
        Some(TxConfig { destination, ttl: self.tx_ttl, format: self.tx_format })
    }

    pub fn rx_session(&self) -> Option<&str> {
        Some(self.rx_session.as_str()).filter(|s| !s.is_empty())
    }

    pub fn sip_call(&self) -> Option<&str> {
        Some(self.sip_call.as_str()).filter(|s| !s.is_empty())
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        self.rx.validate().and_then(|()| self.tx().map_or(Ok(()), |tx| tx.validate())).map_err(describe)
    }

    /// 項目どうしの組み合わせを確かめる。問題があれば項目名と理由を返す。
    ///
    /// 1項目ずつ変更する途中では満たさないことがあるので、保存する前に呼ぶ。
    pub fn check_combination(&self) -> Result<(), (&'static str, &'static str)> {
        let (Some((ip, prefix)), Some(gateway)) = (self.ip, self.gateway) else { return Ok(()) };
        let same_subnet = (ip.to_bits() ^ gateway.to_bits()) >> (32 - prefix) == 0;
        if !same_subnet || gateway == ip || !is_host(gateway, prefix) {
            return Err((GATEWAY, "IPアドレスと同じサブネットにある、別の機器を指定してください"));
        }
        Ok(())
    }

    /// 1項目を変更する。値が不正なら何も変えずに理由を返す。
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), &'static str> {
        let mut next = self.clone();
        next.assign(key, value.trim())?;
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn assign(&mut self, key: &str, value: &str) -> Result<(), &'static str> {
        match key {
            "ip" => self.ip = optional(value, parse_ip)?,
            GATEWAY => self.gateway = optional(value, parse)?,
            "rx_group" => {
                let port = self.rx.source.port();
                self.rx.source = match optional(value, parse)? {
                    None => StreamSource::Unicast { port },
                    Some(group) => StreamSource::Multicast { group, port },
                }
            }
            "rx_port" => {
                let port = number(value, 1, 65535)? as u16;
                self.rx.source = match self.rx.source.group() {
                    None => StreamSource::Unicast { port },
                    Some(group) => StreamSource::Multicast { group, port },
                }
            }
            "rx_sender" => self.rx.sender = optional(value, parse)?,
            "rx_format" => self.rx.format.sample = parse_format(value)?,
            "rx_payload_type" => self.rx.format.payload_type = number(value, 96, 127)? as u8,
            "rx_session" => self.rx_session = text(value)?,
            "tx" => self.tx_destination = optional(value, parse)?,
            "tx_ttl" => self.tx_ttl = number(value, 1, 255)? as u8,
            "tx_format" => self.tx_format.sample = parse_format(value)?,
            "tx_payload_type" => self.tx_format.payload_type = number(value, 96, 127)? as u8,
            "tx_session" => {
                if value.is_empty() {
                    return Err("空にはできません");
                }
                self.tx_session = text(value)?;
            }
            "sip_user" => {
                let allowed = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
                if value.is_empty() || !value.bytes().all(allowed) {
                    return Err("使えるのは英数字と - _ . だけです");
                }
                self.sip_user = text(value)?;
            }
            "sip_call" => {
                let allowed = |b: u8| b.is_ascii_graphic() && !b"<>\"".contains(&b);
                if !value.is_empty() && !(value.bytes().all(allowed) && sip::is_callable(value)) {
                    return Err("sip:名前@IPアドレス の形で指定してください");
                }
                self.sip_call = text(value)?;
            }
            "latency" => self.latency = number(value, 97, 960)?,
            "ptp_domain" => self.ptp_domain = number(value, 0, 127)? as u8,
            "ptp_master" => {
                self.ptp_master = match value {
                    "off" => MasterMode::Off,
                    "auto" => MasterMode::Auto,
                    "prefer" => MasterMode::Prefer,
                    _ => return Err("off、auto、prefer のどれかを指定してください"),
                }
            }
            PASSWORD => {
                let valid = value.len() >= 8 && value.bytes().all(|b| b.is_ascii_graphic());
                if !value.is_empty() && !valid {
                    return Err("空白を含まない半角8〜32文字で指定してください");
                }
                self.password = text(value)?;
            }
            _ => return Err("その名前の項目はありません"),
        }
        Ok(())
    }

    /// `set` に渡せる形で値を書く。
    pub fn write_value(&self, key: &str, out: &mut impl Write) -> fmt::Result {
        match key {
            "ip" => match self.ip {
                Some((ip, prefix)) => write!(out, "{ip}/{prefix}"),
                None => Ok(()),
            },
            GATEWAY => write_optional(out, self.gateway),
            "rx_group" => write_optional(out, self.rx.source.group()),
            "rx_port" => write!(out, "{}", self.rx.source.port()),
            "rx_sender" => write_optional(out, self.rx.sender),
            "rx_format" => out.write_str(format_name(self.rx.format.sample)),
            "rx_payload_type" => write!(out, "{}", self.rx.format.payload_type),
            "rx_session" => out.write_str(&self.rx_session),
            "tx" => write_optional(out, self.tx_destination),
            "tx_ttl" => write!(out, "{}", self.tx_ttl),
            "tx_format" => out.write_str(format_name(self.tx_format.sample)),
            "tx_payload_type" => write!(out, "{}", self.tx_format.payload_type),
            "tx_session" => out.write_str(&self.tx_session),
            "sip_user" => out.write_str(&self.sip_user),
            "sip_call" => out.write_str(&self.sip_call),
            "latency" => write!(out, "{}", self.latency),
            "ptp_domain" => write!(out, "{}", self.ptp_domain),
            "ptp_master" => out.write_str(match self.ptp_master {
                MasterMode::Off => "off",
                MasterMode::Auto => "auto",
                MasterMode::Prefer => "prefer",
            }),
            PASSWORD => out.write_str(&self.password),
            _ => Err(fmt::Error),
        }
    }

    /// `名前=値` を1行ずつ並べた形にする。
    pub fn encode(&self) -> Result<String<MAX_ENCODED>, fmt::Error> {
        let mut out = String::new();
        for field in &FIELDS {
            write!(out, "{}=", field.key)?;
            self.write_value(field.key, &mut out)?;
            out.write_char('\n')?;
        }
        Ok(out)
    }

    /// `encode` の結果を反映する。
    ///
    /// 別の版で保存した内容も読めるよう、知らない項目や使えない値は無視して元の値を残す。
    pub fn decode(&mut self, text: &str) {
        for (key, value) in text.lines().filter_map(|l| l.split_once('=')) {
            let _ = self.set(key, value);
        }
    }
}

fn write_optional<T: fmt::Display>(out: &mut impl Write, value: Option<T>) -> fmt::Result {
    value.map_or(Ok(()), |v| write!(out, "{v}"))
}

fn optional<T>(
    value: &str,
    parse: impl Fn(&str) -> Result<T, &'static str>,
) -> Result<Option<T>, &'static str> {
    if value.is_empty() { Ok(None) } else { parse(value).map(Some) }
}

fn parse<T: FromStr>(value: &str) -> Result<T, &'static str> {
    value.parse().map_err(|_| "書式が正しくありません")
}

fn number(value: &str, min: u32, max: u32) -> Result<u32, &'static str> {
    parse(value).ok().filter(|n| (min..=max).contains(n)).ok_or("数値が範囲外です")
}

fn parse_ip(value: &str) -> Result<(Ipv4Addr, u8), &'static str> {
    let (ip, prefix) = value.split_once('/').ok_or("192.168.1.10/24 の形で指定してください")?;
    let (ip, prefix) = (parse::<Ipv4Addr>(ip)?, number(prefix, 1, 30)? as u8);
    if !is_host(ip, prefix) {
        return Err("機器のアドレスとして使えません");
    }
    Ok((ip, prefix))
}

/// 機器に割り当てられるアドレスか。
fn is_host(ip: Ipv4Addr, prefix: u8) -> bool {
    let host_mask = u32::MAX >> prefix;
    let host = ip.to_bits() & host_mask;
    let reserved = ip.octets()[0] == 0 || ip.octets()[0] >= 224 || ip.is_loopback();
    !reserved && host != 0 && host != host_mask
}

fn parse_format(value: &str) -> Result<SampleFormat, &'static str> {
    match value {
        "L16" => Ok(SampleFormat::L16),
        "L24" => Ok(SampleFormat::L24),
        _ => Err("L24 か L16 を指定してください"),
    }
}

fn format_name(format: SampleFormat) -> &'static str {
    match format {
        SampleFormat::L16 => "L16",
        SampleFormat::L24 => "L24",
    }
}

fn text<const N: usize>(value: &str) -> Result<String<N>, &'static str> {
    if value.chars().any(char::is_control) {
        return Err("使えない文字が含まれています");
    }
    String::try_from(value).map_err(|_| "長すぎます")
}

fn describe(error: ConfigError) -> &'static str {
    match error {
        ConfigError::ReservedPort => "本機が他の用途で使うポートです",
        ConfigError::ZeroPort => "ポート番号が不正です",
        ConfigError::NotMulticast => "マルチキャストアドレスではありません",
        ConfigError::Destination => "宛先として使えないアドレスです",
        ConfigError::Ttl => "TTLが不正です",
        ConfigError::PayloadType => "ペイロードタイプが不正です",
        ConfigError::Channels | ConfigError::SampleRate | ConfigError::SamplesPerPacket => {
            "未対応の音声形式です"
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn defaults() -> Settings {
        Settings {
            ip: None,
            gateway: None,
            rx: RxConfig {
                source: StreamSource::Unicast { port: 5004 },
                sender: None,
                format: AudioFormat::STEREO_48K_L24,
            },
            rx_session: String::new(),
            tx_destination: None,
            tx_ttl: 16,
            tx_format: AudioFormat::STEREO_48K_L24,
            tx_session: String::try_from("bridge").unwrap(),
            sip_user: String::try_from("bridge").unwrap(),
            sip_call: String::new(),
            latency: 144,
            ptp_domain: 0,
            ptp_master: MasterMode::Off,
            password: String::new(),
        }
    }

    /// すべての項目が最長の設定
    pub(crate) fn longest() -> Settings {
        let mut s = defaults();
        let call = std::format!("sip:{}@192.168.100.200:65535", "x".repeat(128 - 26));
        for (key, value) in [
            ("ip", "192.168.100.200/24"),
            (GATEWAY, "192.168.100.254"),
            ("rx_group", "239.255.255.255"),
            ("rx_port", "65535"),
            ("rx_sender", "192.168.100.201"),
            ("rx_format", "L16"),
            ("rx_payload_type", "127"),
            ("rx_session", &"&".repeat(64)),
            ("tx", "239.255.255.254:65535"),
            ("tx_ttl", "255"),
            ("tx_format", "L16"),
            ("tx_payload_type", "126"),
            ("tx_session", &"\"".repeat(64)),
            ("sip_user", &"u".repeat(32)),
            ("sip_call", &call),
            ("latency", "960"),
            ("ptp_domain", "127"),
            ("ptp_master", "prefer"),
            ("password", &"p".repeat(32)),
        ] {
            assert_eq!(s.set(key, value), Ok(()), "{key}");
        }
        s
    }

    #[test]
    fn every_field_survives_encoding() {
        for settings in [defaults(), longest()] {
            let mut decoded = if settings == defaults() { longest() } else { defaults() };
            decoded.decode(&settings.encode().unwrap());
            assert_eq!(decoded, settings);
        }
    }

    #[test]
    fn invalid_values_change_nothing() {
        for (key, value) in [
            ("ip", "192.168.1.10"),
            ("ip", "192.168.1.0/24"),
            ("ip", "192.168.1.255/24"),
            ("ip", "239.0.0.1/24"),
            ("ip", "192.168.1.10/33"),
            ("rx_group", "192.168.1.1"),
            ("rx_port", "0"),
            ("rx_port", "65536"),
            ("rx_format", "L20"),
            ("rx_payload_type", "95"),
            ("tx", "239.69.0.1"),
            ("tx", "239.69.0.1:0"),
            ("tx", "255.255.255.255:5004"),
            ("tx_ttl", "0"),
            ("tx_session", ""),
            ("tx_session", "a\nm=audio"),
            ("sip_user", "a@b"),
            ("sip_call", "mixer"),
            ("sip_call", "sip:mixer@example.com"),
            ("sip_call", "sip:a b@192.168.1.2"),
            ("latency", "96"),
            ("latency", "961"),
            ("ptp_domain", "128"),
            ("ptp_master", "on"),
            ("password", "short"),
            ("unknown", "1"),
        ] {
            let mut s = defaults();
            assert!(s.set(key, value).is_err(), "{key}={value}");
            assert_eq!(s, defaults());
        }
        assert_eq!(defaults().set("rx_session", &"あ".repeat(22)), Err("長すぎます"));
    }

    #[test]
    fn gateway_must_be_another_host_in_the_subnet() {
        let mut s = defaults();
        s.set("ip", "192.168.1.10/24").unwrap();
        assert_eq!(s.check_combination(), Ok(()));
        for (gateway, ok) in [
            ("192.168.1.1", true),
            ("192.168.1.10", false),
            ("192.168.1.0", false),
            ("192.168.1.255", false),
            ("192.168.2.1", false),
        ] {
            s.set(GATEWAY, gateway).unwrap();
            assert_eq!(s.check_combination().is_ok(), ok, "{gateway}");
        }
        // DHCPでは使わないので問わない
        s.set("ip", "").unwrap();
        assert_eq!(s.check_combination(), Ok(()));
    }

    #[test]
    fn empty_clears_optional_fields() {
        let mut s = longest();
        for key in ["ip", GATEWAY, "rx_group", "rx_sender", "rx_session", "tx", "sip_call", "password"] {
            assert_eq!(s.set(key, " "), Ok(()), "{key}");
        }
        assert_eq!((s.ip, s.rx.source.group(), s.rx.sender), (None, None, None));
        assert_eq!((s.rx_session(), s.tx(), s.sip_call()), (None, None, None));
        assert!(s.password.is_empty());
        assert_eq!(s.rx.source.port(), 65535);
    }

    #[test]
    fn decoding_ignores_unknown_and_unusable_lines() {
        let mut s = defaults();
        s.decode("future=1\nlatency=5\nptp_domain=3\ngarbage");
        assert_eq!((s.latency, s.ptp_domain), (144, 3));
    }
}
