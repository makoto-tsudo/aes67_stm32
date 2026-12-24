//! AES67ストリームを表すSDPの生成と解析。

use core::fmt::{self, Write};
use core::net::{Ipv4Addr, SocketAddrV4};

use crate::ptp::ClockIdentity;
use crate::stream::{AudioFormat, RxConfig, SampleFormat, StreamSource, TxConfig};

/// SDPを書いた側から見た、メディアの向き。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    SendRecv,
    SendOnly,
    RecvOnly,
    Inactive,
}

impl Direction {
    pub const fn new(sends: bool, receives: bool) -> Self {
        match (sends, receives) {
            (true, true) => Self::SendRecv,
            (true, false) => Self::SendOnly,
            (false, true) => Self::RecvOnly,
            (false, false) => Self::Inactive,
        }
    }

    pub const fn sends(self) -> bool {
        matches!(self, Self::SendRecv | Self::SendOnly)
    }

    pub const fn receives(self) -> bool {
        matches!(self, Self::SendRecv | Self::RecvOnly)
    }

    const fn name(self) -> &'static str {
        match self {
            Self::SendRecv => "sendrecv",
            Self::SendOnly => "sendonly",
            Self::RecvOnly => "recvonly",
            Self::Inactive => "inactive",
        }
    }
}

/// 本機を表すSDPの共通項目。
#[derive(Clone, Copy, Debug)]
pub struct Session<'a> {
    pub name: &'a str,
    pub id: u32,
    pub version: u32,
    pub origin: Ipv4Addr,
    pub mac: [u8; 6],
    /// 同期中のグランドマスター。`None` なら本機のクロックで動作中と表す
    pub grandmaster: Option<ClockIdentity>,
    pub ptp_domain: u8,
}

impl Session<'_> {
    /// マルチキャスト送信を告知するSDP。向きは慣例に従い、受け取る側から見た `recvonly` とする。
    pub fn write_announcement(&self, out: &mut impl Write, tx: &TxConfig) -> fmt::Result {
        self.write(out, tx.destination, Some(tx.ttl), &[tx.format], Direction::RecvOnly)
    }

    /// 任意の向きのSDP。`formats` は優先順で、1つ以上必要。
    pub fn write(
        &self,
        out: &mut impl Write,
        address: SocketAddrV4,
        ttl: Option<u8>,
        formats: &[AudioFormat],
        direction: Direction,
    ) -> fmt::Result {
        let ip = address.ip();
        write!(out, "v=0\r\no=- {} {} IN IP4 {}\r\n", self.id, self.version, self.origin)?;
        write!(out, "s={}\r\nc=IN IP4 {ip}", self.name)?;
        if let Some(ttl) = ttl.filter(|_| ip.is_multicast()) {
            write!(out, "/{ttl}")?;
        }
        write!(out, "\r\nt=0 0\r\nm=audio {} RTP/AVP", address.port())?;
        for f in formats {
            write!(out, " {}", f.payload_type)?;
        }
        out.write_str("\r\n")?;
        for f in formats {
            let encoding = match f.sample {
                SampleFormat::L16 => "L16",
                SampleFormat::L24 => "L24",
            };
            write!(out, "a=rtpmap:{} {encoding}/{}/{}\r\n", f.payload_type, f.sample_rate, f.channels)?;
        }
        if let Some(f) = formats.first() {
            out.write_str("a=ptime:")?;
            write_ms(out, f.samples_per_packet as u32, f.sample_rate)?;
            out.write_str("\r\n")?;
        }
        write!(out, "a={}\r\na=ts-refclk:", direction.name())?;
        match self.grandmaster {
            Some(id) => {
                out.write_str("ptp=IEEE1588-2008:")?;
                write_hex(out, &id)?;
                write!(out, ":{}\r\na=mediaclk:direct=0\r\n", self.ptp_domain)
            }
            None => {
                out.write_str("localmac=")?;
                write_hex(out, &self.mac)?;
                out.write_str("\r\na=mediaclk:sender\r\n")
            }
        }
    }
}

fn write_hex(out: &mut impl Write, bytes: &[u8]) -> fmt::Result {
    for (i, byte) in bytes.iter().enumerate() {
        write!(out, "{}{byte:02X}", if i == 0 { "" } else { "-" })?;
    }
    Ok(())
}

fn write_ms(out: &mut impl Write, samples: u32, rate: u32) -> fmt::Result {
    let us = samples * 1_000_000 / rate;
    match us % 1000 {
        0 => write!(out, "{}", us / 1000),
        frac => write!(out, "{}.{frac:03}", us / 1000),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Description<'a> {
    pub name: &'a str,
    /// SDPの中で何番目のメディアか
    pub index: usize,
    pub destination: SocketAddrV4,
    pub format: AudioFormat,
    /// `mediaclk:direct=` の値。RTPタイムスタンプとメディアクロックの差
    pub rtp_offset: u32,
    /// `source-filter` で指定された送信元
    pub sender: Option<Ipv4Addr>,
    pub direction: Direction,
}

impl Description<'_> {
    pub fn rx_config(&self) -> RxConfig {
        let port = self.destination.port();
        let group = *self.destination.ip();
        let source = if group.is_multicast() {
            StreamSource::Multicast { group, port }
        } else {
            StreamSource::Unicast { port }
        };
        RxConfig { source, sender: self.sender, format: self.format }
    }
}

/// `o=` 行から、セッションを識別する値を作る。版番号だけが違うものは同じ値になる。
///
/// 発行元はホスト名のこともあるので、内容は解釈せずにハッシュ（FNV-1a）にする。
pub fn session_key(text: &str) -> Option<u64> {
    let line = text.lines().find_map(|l| l.strip_prefix("o="))?;
    let mut fields = [""; 6];
    let mut words = line.split_ascii_whitespace();
    for field in &mut fields {
        *field = words.next()?;
    }
    let [user, id, _version, net, kind, address] = fields;
    let bytes = [user, id, net, kind, address].into_iter().flat_map(|f| f.bytes().chain(*b" "));
    Some(bytes.fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3)))
}

/// 告知するSDPの版番号。内容が変わるたびに大きくする。
#[derive(Debug, Default)]
pub struct Revision {
    content: Option<(ClockIdentity, Ipv4Addr)>,
    version: u32,
}

impl Revision {
    /// 版番号と、前回から内容が変わったかを返す。
    ///
    /// 再起動しても小さくならないよう、PTP時刻の秒を下限にする。
    pub fn update(&mut self, content: (ClockIdentity, Ipv4Addr), ptp_seconds: u32) -> (u32, bool) {
        let changed = self.content != Some(content);
        if changed {
            self.content = Some(content);
            self.version = self.version.saturating_add(1).max(ptp_seconds);
        }
        (self.version, changed)
    }
}

/// 1つのメディアについて調べるペイロードタイプの上限。
const MAX_FORMATS: usize = 8;

/// 使える最初の音声メディアを読み取る。なければ `None`。
///
/// ptimeの指定がなければ、AES67の既定である1 msとみなす。
pub fn parse(text: &str) -> Option<Description<'_>> {
    parse_accepting(text, |_| true)
}

/// `accept` を満たす形式を含む最初の音声メディアと、その中で最初の形式を選ぶ。
pub fn parse_accepting(text: &str, accept: impl Fn(&AudioFormat) -> bool) -> Option<Description<'_>> {
    let mut lines = text.lines().map(str::trim_end);
    let mut session = Attributes::DEFAULT;
    let mut name = "";
    for line in lines.clone().take_while(|l| !l.starts_with("m=")) {
        if let Some(value) = line.strip_prefix("s=") {
            name = value;
        }
        session.read(line)?;
    }
    let mut index = 0;
    while let Some(line) = lines.next() {
        let Some(media) = line.strip_prefix("m=") else { continue };
        let attributes = lines.clone().take_while(|l| !l.starts_with("m="));
        if let Some(found) = parse_media(name, index, media, attributes, session, &accept) {
            return Some(found);
        }
        index += 1;
    }
    None
}

/// セッション全体に書かれ、メディアごとに上書きできる項目。
#[derive(Clone, Copy)]
struct Attributes {
    address: Option<Ipv4Addr>,
    direction: Direction,
    ptime_us: u32,
    rtp_offset: u32,
    sender: Option<Ipv4Addr>,
}

impl Attributes {
    const DEFAULT: Self =
        Self { address: None, direction: Direction::SendRecv, ptime_us: 1000, rtp_offset: 0, sender: None };

    /// 1行を反映する。解釈できない値なら `None`。
    fn read(&mut self, line: &str) -> Option<()> {
        if let Some(value) = line.strip_prefix("c=") {
            self.address = Some(value.strip_prefix("IN IP4 ")?.split('/').next()?.parse().ok()?);
        }
        let Some(value) = line.strip_prefix("a=") else { return Some(()) };
        let (key, value) = value.split_once(':').unwrap_or((value, ""));
        match key {
            "ptime" => self.ptime_us = parse_ms(value.trim())?,
            "mediaclk" => {
                if let Some(offset) = value.strip_prefix("direct=") {
                    self.rtp_offset = offset.split_ascii_whitespace().next()?.parse().ok()?;
                }
            }
            "source-filter" => {
                // " incl IN IP4 <宛先> <送信元>"
                let mut fields = value.split_ascii_whitespace();
                if fields.next() == Some("incl") {
                    self.sender = fields.nth(3).and_then(|s| s.parse().ok());
                }
            }
            "sendrecv" => self.direction = Direction::SendRecv,
            "sendonly" => self.direction = Direction::SendOnly,
            "recvonly" => self.direction = Direction::RecvOnly,
            "inactive" => self.direction = Direction::Inactive,
            _ => {}
        }
        Some(())
    }
}

/// 1つのメディアを読む。音声でないか、使える形式がなければ `None`。
fn parse_media<'a>(
    name: &'a str,
    index: usize,
    media: &str,
    lines: impl Iterator<Item = &'a str>,
    mut attributes: Attributes,
    accept: impl Fn(&AudioFormat) -> bool,
) -> Option<Description<'a>> {
    let mut fields = media.split_ascii_whitespace();
    if fields.next()? != "audio" {
        return None;
    }
    let port = fields.next()?.split('/').next()?.parse().ok()?;
    if fields.next()? != "RTP/AVP" {
        return None;
    }
    let mut payload_types = [None::<u8>; MAX_FORMATS];
    let mut encodings = [None; MAX_FORMATS];
    for (slot, pt) in payload_types.iter_mut().zip(fields) {
        *slot = pt.parse().ok();
    }
    for line in lines {
        attributes.read(line)?;
        let Some(value) = line.strip_prefix("a=rtpmap:") else { continue };
        let (pt, map) = value.split_once(' ')?;
        let pt = pt.parse().ok();
        if pt.is_some()
            && let Some(i) = payload_types.iter().position(|p| *p == pt)
        {
            encodings[i] = parse_encoding(map.trim());
        }
    }

    let format = payload_types.iter().zip(encodings).find_map(|(payload_type, encoding)| {
        let (sample, sample_rate, channels) = encoding?;
        // ptime=0.33などの丸めを吸収して最も近いサンプル数にする
        let samples = (attributes.ptime_us as u64 * sample_rate as u64 + 500_000) / 1_000_000;
        let format = AudioFormat {
            payload_type: (*payload_type)?,
            sample,
            channels,
            sample_rate,
            samples_per_packet: samples.try_into().ok()?,
        };
        accept(&format).then_some(format)
    })?;
    Some(Description {
        name,
        index,
        destination: SocketAddrV4::new(attributes.address?, port),
        format,
        rtp_offset: attributes.rtp_offset,
        sender: attributes.sender,
        direction: attributes.direction,
    })
}

/// 相手の提案への回答を書く。`answer` は、採用した `index` 番目のメディアだけを含む本機のSDP。
///
/// 回答には提案と同じ数のメディアが同じ順に必要なので、採用しないものはポート0で断る。
pub fn write_answer(out: &mut impl Write, offer: &str, index: usize, answer: &str) -> fmt::Result {
    let start = answer.find("\r\nm=").ok_or(fmt::Error)? + 2;
    let (session, accepted) = answer.split_at(start);
    out.write_str(session)?;
    for (i, media) in offer.lines().filter_map(|l| l.strip_prefix("m=")).enumerate() {
        if i == index {
            out.write_str(accepted)?;
            continue;
        }
        let mut fields = media.split_ascii_whitespace();
        write!(out, "m={} 0", fields.next().ok_or(fmt::Error)?)?;
        for field in fields.skip(1) {
            write!(out, " {field}")?;
        }
        out.write_str("\r\n")?;
    }
    Ok(())
}

fn parse_encoding(map: &str) -> Option<(SampleFormat, u32, u8)> {
    let mut fields = map.split('/');
    let sample = match fields.next()? {
        "L16" => SampleFormat::L16,
        "L24" => SampleFormat::L24,
        _ => return None,
    };
    let rate = fields.next()?.parse().ok()?;
    let channels = fields.next().map_or(Some(1), |c| c.parse().ok())?;
    Some((sample, rate, channels))
}

/// "1"、"0.125" のようなミリ秒表記をマイクロ秒にする。
fn parse_ms(text: &str) -> Option<u32> {
    let (whole, frac) = text.split_once('.').unwrap_or((text, ""));
    let mut us = whole.parse::<u32>().ok()?.checked_mul(1000)?;
    let mut unit = 100;
    for digit in frac.bytes().take(3) {
        us = us.checked_add((digit as char).to_digit(10)? * unit)?;
        unit /= 10;
    }
    Some(us)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::String;

    fn tx(ip: [u8; 4]) -> TxConfig {
        TxConfig {
            destination: SocketAddrV4::new(ip.into(), 5004),
            ttl: 16,
            format: AudioFormat::STEREO_48K_L24,
        }
    }

    const SESSION: Session = Session {
        name: "stm32",
        id: 42,
        version: 1,
        origin: Ipv4Addr::new(192, 168, 1, 5),
        mac: [2, 0, 0, 0xa, 0xb, 0xc],
        grandmaster: Some([0, 0x1d, 0xc1, 0xff, 0xfe, 1, 2, 3]),
        ptp_domain: 0,
    };

    fn sdp(tx: &TxConfig) -> String {
        let mut out = String::new();
        SESSION.write_announcement(&mut out, tx).unwrap();
        out
    }

    #[test]
    fn local_clock_is_described_without_a_grandmaster() {
        let mut out = String::new();
        let session = Session { grandmaster: None, ..SESSION };
        session.write_announcement(&mut out, &tx([239, 69, 0, 1])).unwrap();
        assert!(out.contains("a=ts-refclk:localmac=02-00-00-0A-0B-0C\r\na=mediaclk:sender\r\n"));
        assert_eq!(parse(&out).unwrap().rtp_offset, 0);
    }

    #[test]
    fn picks_the_first_acceptable_format_and_direction() {
        let l24 = AudioFormat::STEREO_48K_L24;
        let formats = [
            AudioFormat { channels: 8, ..l24 },
            AudioFormat { payload_type: 98, sample: SampleFormat::L16, ..l24 },
            AudioFormat { payload_type: 99, ..l24 },
        ];
        let mut out = String::new();
        let address = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 5004);
        SESSION.write(&mut out, address, None, &formats, Direction::SendOnly).unwrap();
        let d = parse_accepting(&out, |f| f.validate().is_ok()).unwrap();
        assert_eq!((d.format, d.direction), (formats[1], Direction::SendOnly));
        assert_eq!(parse_accepting(&out, |_| false), None);
    }

    #[test]
    fn writes_the_aes67_attributes() {
        let text = sdp(&tx([239, 69, 0, 1]));
        for line in [
            "o=- 42 1 IN IP4 192.168.1.5",
            "c=IN IP4 239.69.0.1/16",
            "m=audio 5004 RTP/AVP 96",
            "a=rtpmap:96 L24/48000/2",
            "a=ptime:1",
            "a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-01-02-03:0",
            "a=mediaclk:direct=0",
        ] {
            assert!(text.split("\r\n").any(|l| l == line), "missing {line}");
        }
        assert!(sdp(&tx([192, 168, 1, 9])).contains("c=IN IP4 192.168.1.9\r\n"));
    }

    #[test]
    fn round_trip() {
        for ip in [[239, 69, 0, 1], [192, 168, 1, 9]] {
            let tx = tx(ip);
            let text = sdp(&tx);
            let d = parse(&text).unwrap();
            assert_eq!((d.name, d.destination, d.format), ("stm32", tx.destination, tx.format));
            assert_eq!(d.rx_config().validate(), Ok(()));
        }
    }

    #[test]
    fn parses_a_dante_style_description() {
        let text = "v=0\r\no=- 1 2 IN IP4 10.0.0.7\r\ns=Desk : 32\r\nc=IN IP4 239.69.1.2/32\r\nt=0 0\r\n\
            a=keywds:Dante\r\nm=audio 5004 RTP/AVP 97\r\ni=2 channels: L, R\r\na=recvonly\r\n\
            a=rtpmap:97 L24/48000/2\r\na=ptime:1\r\n\
            a=source-filter: incl IN IP4 239.69.1.2 10.0.0.7\r\n\
            a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-01-02-03:0\r\na=mediaclk:direct=142410716\r\n";
        let d = parse(text).unwrap();
        assert_eq!(d.name, "Desk : 32");
        assert_eq!(d.rtp_offset, 142_410_716);
        assert_eq!(d.format.payload_type, 97);
        assert_eq!(d.sender, Some(Ipv4Addr::new(10, 0, 0, 7)));
        assert_eq!(d.rx_config().source.group(), Some(Ipv4Addr::new(239, 69, 1, 2)));
    }

    #[test]
    fn ptime_is_converted_to_samples() {
        for (ptime, samples) in [("0.125", 6), ("0.33", 16), ("0.333", 16), ("4", 192)] {
            let text = sdp(&tx([239, 69, 0, 1])).replace("ptime:1", &std::format!("ptime:{ptime}"));
            assert_eq!(parse(&text).unwrap().format.samples_per_packet, samples, "{ptime}");
        }
    }

    #[test]
    fn rejects_incomplete_or_unsupported_descriptions() {
        let good = sdp(&tx([239, 69, 0, 1]));
        for (from, to) in [
            ("m=audio", "m=video"),
            ("L24/", "opus/"),
            ("c=IN IP4 239.69.0.1/16", "x=0"),
            ("a=rtpmap", "a=other"),
            ("5004", "99999"),
            ("ptime:1", "ptime:99999999999"),
        ] {
            assert_eq!(parse(&good.replace(from, to)), None, "{from}");
        }
        assert_eq!(parse(""), None);
    }

    #[test]
    fn session_key_ignores_only_the_version() {
        let key = |o: &str| session_key(&std::format!("v=0\r\no={o}\r\ns=x\r\n"));
        let base = key("- 12 1 IN IP4 mixer.local");
        assert!(base.is_some());
        assert_eq!(key("- 12 2 IN IP4 mixer.local"), base);
        assert_ne!(key("- 13 1 IN IP4 mixer.local"), base);
        assert_ne!(key("- 12 1 IN IP4 192.168.1.2"), base);
        assert_eq!(key("- 12 1 IN IP4"), None);
    }

    #[test]
    fn revision_grows_when_the_content_changes() {
        let (a, b) = (([1; 8], Ipv4Addr::LOCALHOST), ([2; 8], Ipv4Addr::LOCALHOST));
        let mut r = Revision::default();
        assert_eq!(r.update(a, 100), (100, true));
        assert_eq!(r.update(a, 200), (100, false));
        assert_eq!(r.update(b, 5), (101, true));
        assert_eq!(r.update(a, 300), (300, true));
    }

    #[test]
    fn answers_every_offered_media() {
        let offer = "v=0\r\ns=x\r\nc=IN IP4 10.0.0.1\r\na=recvonly\r\n\
            m=video 6000 RTP/AVP 31 34\r\na=ptime:bad\r\n\
            m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L24/48000/2\r\na=sendonly\r\n\
            m=audio 5006 RTP/AVP 98\r\na=rtpmap:98 L16/48000/2\r\n";
        let d = parse(offer).unwrap();
        assert_eq!((d.index, d.destination.port(), d.direction), (1, 5004, Direction::SendOnly));
        // 前のメディアの指定は引き継がない
        let d = parse_accepting(offer, |f| f.sample == SampleFormat::L16).unwrap();
        assert_eq!((d.index, d.destination.port(), d.direction), (2, 5006, Direction::RecvOnly));

        let mut out = std::string::String::new();
        write_answer(&mut out, offer, 1, "v=0\r\ns=m=\r\nm=audio 7000 RTP/AVP 98\r\na=recvonly\r\n").unwrap();
        assert_eq!(
            out,
            "v=0\r\ns=m=\r\nm=video 0 RTP/AVP 31 34\r\nm=audio 7000 RTP/AVP 98\r\na=recvonly\r\n\
             m=audio 0 RTP/AVP 98\r\n"
        );
    }
}
