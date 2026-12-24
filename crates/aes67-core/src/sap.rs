//! SAP（RFC 2974）によるSDPの告知。

use core::net::Ipv4Addr;

use crate::sdp;
use crate::stream::{ConfigError, RxConfig};

pub const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 255);
pub const PORT: u16 = 9875;

const MIME: &[u8] = b"application/sdp\0";
/// SDPの前に付くヘッダーの長さ。
pub const HEADER_LEN: usize = 8 + MIME.len();

/// 告知用ヘッダー。`hash` は内容ごとに変わる0以外の値にする。
pub fn header(origin: Ipv4Addr, hash: u16) -> [u8; HEADER_LEN] {
    let mut out = [0; HEADER_LEN];
    out[0] = 1 << 5; // version 1、IPv4、告知、暗号化・圧縮なし
    out[2..4].copy_from_slice(&hash.to_be_bytes());
    out[4..8].copy_from_slice(&origin.octets());
    out[8..].copy_from_slice(MIME);
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Announcement<'a> {
    pub deletion: bool,
    pub hash: u16,
    pub origin: Ipv4Addr,
    pub sdp: &'a str,
}

pub fn parse(data: &[u8]) -> Option<Announcement<'_>> {
    let head = data.get(..8)?;
    // version 1、IPv4、暗号化・圧縮なしのみ
    if head[0] & 0b1111_0011 != 0b0010_0000 {
        return None;
    }
    let body = data.get(8 + head[1] as usize * 4..)?;
    // 種別は省略でき、その場合はSDPの先頭 "v=0" から始まる
    let sdp = if body.starts_with(b"v=0") { body } else { body.strip_prefix(MIME)? };
    Some(Announcement {
        deletion: head[0] & 0b100 != 0,
        hash: u16::from_be_bytes([head[2], head[3]]),
        origin: Ipv4Addr::new(head[4], head[5], head[6], head[7]),
        sdp: core::str::from_utf8(sdp).ok()?.trim_end_matches('\0'),
    })
}

/// 選んだセッションの告知がこの時間途絶えたら、同名の別セッションに譲る。
const SESSION_TIMEOUT_MS: u64 = 300_000;
/// 選んだセッションの音声が届くのを、この時間は待つ。
const AUDIO_WAIT_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug)]
struct Selected {
    /// SDPの `o=` による識別子
    id: u64,
    stream: (RxConfig, u32),
    chosen_ms: u64,
    seen_ms: u64,
}

/// 告知の中から、指定した名前のセッションを1つ選ぶ。
///
/// 同じ名前のセッションが複数あるときは、音声が届いている限り、先に見つけたものを使い続ける。
/// 再起動するとセッション番号が変わる機器もあるため、音声が途絶えていれば新しい告知に移る。
#[derive(Debug)]
pub struct Selector<'a> {
    name: &'a str,
    selected: Option<Selected>,
}

impl<'a> Selector<'a> {
    pub const fn new(name: &'a str) -> Self {
        Self { name, selected: None }
    }

    /// 告知を処理する。受信すべきストリームが変わったときだけ、設定とRTPオフセットを返す。
    ///
    /// `receiving` は、今のストリームの音声が届いているか。
    pub fn receive(
        &mut self,
        data: &[u8],
        now_ms: u64,
        receiving: bool,
    ) -> Option<Result<(RxConfig, u32), ConfigError>> {
        let announcement = parse(data)?;
        let id = sdp::session_key(announcement.sdp)?;
        let current = self.selected.filter(|s| now_ms < s.seen_ms + SESSION_TIMEOUT_MS);
        if announcement.deletion {
            // 削除の告知は `o=` 行しか含まないことがある。
            self.selected = current.filter(|s| s.id != id);
            return None;
        }
        let in_use = |s: Selected| receiving || now_ms < s.chosen_ms + AUDIO_WAIT_MS;
        if current.is_some_and(|s| s.id != id && in_use(s)) {
            return None;
        }
        let description = sdp::parse(announcement.sdp).filter(|d| d.name == self.name)?;
        let stream = (description.rx_config(), description.rtp_offset);
        if let Err(e) = stream.0.validate() {
            return Some(Err(e));
        }
        let chosen_ms = current.filter(|s| s.id == id).map_or(now_ms, |s| s.chosen_ms);
        self.selected = Some(Selected { id, stream, chosen_ms, seen_ms: now_ms });
        (current.map(|s| s.stream) != Some(stream)).then_some(Ok(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const ORIGIN: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 5);

    fn packet() -> Vec<u8> {
        let mut p = Vec::from(header(ORIGIN, 0x1234));
        p.extend(b"v=0\r\n");
        p
    }

    #[test]
    fn round_trip() {
        let expected = Announcement { deletion: false, hash: 0x1234, origin: ORIGIN, sdp: "v=0\r\n" };
        assert_eq!(parse(&packet()), Some(expected));
    }

    #[test]
    fn handles_deletion_auth_data_and_missing_mime() {
        let mut p = packet();
        p[0] |= 0b100;
        assert!(parse(&p).unwrap().deletion);
        p[1] = 1;
        p.splice(8..8, [1, 2, 3, 4]);
        assert_eq!(parse(&p).unwrap().sdp, "v=0\r\n");
        let mut bare = Vec::from(&packet()[..8]);
        bare.extend(b"v=0\r\n");
        assert_eq!(parse(&bare).unwrap().sdp, "v=0\r\n");
    }

    #[test]
    fn rejects_unsupported_or_truncated_packets() {
        let p = packet();
        for len in 0..HEADER_LEN {
            assert_eq!(parse(&p[..len]), None);
        }
        for flags in [0x00, 0x21, 0x22, 0x30] {
            let mut bad = p.clone();
            bad[0] = flags;
            assert_eq!(parse(&bad), None);
        }
    }

    fn announce(id: u32, port: u16) -> Vec<u8> {
        let mut p = Vec::from(header(ORIGIN, 1));
        p.extend(
            std::format!(
                "v=0\r\no=- {id} 1 IN IP4 192.168.1.5\r\ns=Mix\r\nc=IN IP4 239.69.0.1/16\r\nt=0 0\r\n\
                 m=audio {port} RTP/AVP 96\r\na=rtpmap:96 L24/48000/2\r\na=ptime:1\r\n"
            )
            .bytes(),
        );
        p
    }

    fn port(result: Option<Result<(RxConfig, u32), ConfigError>>) -> Option<u16> {
        result.map(|r| r.unwrap().0.source.port())
    }

    #[test]
    fn selector_keeps_the_first_of_two_sessions_with_the_same_name() {
        let mut s = Selector::new("Mix");
        assert_eq!(port(s.receive(&announce(1, 5004), 0, true)), Some(5004));
        for now in (30_000..900_000).step_by(30_000) {
            assert_eq!(s.receive(&announce(2, 6004), now, true), None);
            assert_eq!(s.receive(&announce(1, 5004), now, true), None);
        }
        // 同じセッションの内容変更には従う
        assert_eq!(port(s.receive(&announce(1, 5006), 900_000, true)), Some(5006));
        assert!(Selector::new("Other").receive(&announce(1, 5004), 0, true).is_none());
    }

    #[test]
    fn selector_moves_on_after_deletion_or_silence() {
        let mut s = Selector::new("Mix");
        s.receive(&announce(1, 5004), 0, true);
        let mut deletion = Vec::from(header(ORIGIN, 1));
        deletion[0] |= 0b100;
        deletion.extend(b"o=- 1 1 IN IP4 192.168.1.5\r\n");
        assert_eq!(s.receive(&deletion, 1, true), None);
        assert_eq!(port(s.receive(&announce(2, 6004), 2, true)), Some(6004));
        assert_eq!(s.receive(&announce(1, 5004), 3, true), None);
        assert_eq!(port(s.receive(&announce(1, 5004), 2 + SESSION_TIMEOUT_MS, true)), Some(5004));
    }

    #[test]
    fn selector_reports_unsupported_formats() {
        let mut s = Selector::new("Mix");
        let mut packet = announce(1, 5004);
        let channels = packet.windows(7).position(|w| w == b"48000/2").unwrap() + 6;
        packet[channels] = b'8';
        assert_eq!(s.receive(&packet, 0, true), Some(Err(ConfigError::Channels)));
    }

    #[test]
    fn restarted_sender_with_a_new_id_is_followed_once_audio_stops() {
        let text = std::string::String::from_utf8_lossy(&announce(1, 5004)[HEADER_LEN..]).into_owned();
        let origin = text.lines().find(|l| l.starts_with("o=")).unwrap();
        let text = text.replace(origin, "o=- 999 1 IN IP4 192.168.1.5").replace("5004", "5006");
        let mut restarted = Vec::from(header(ORIGIN, 1));
        restarted.extend(text.bytes());

        let mut s = Selector::new("Mix");
        assert!(s.receive(&announce(1, 5004), 0, false).is_some());
        assert_eq!(s.receive(&restarted, AUDIO_WAIT_MS - 1, false), None);
        assert_eq!(s.receive(&restarted, AUDIO_WAIT_MS, true), None);
        let Some(Ok((rx, _))) = s.receive(&restarted, AUDIO_WAIT_MS, false) else { panic!() };
        assert_eq!(rx.source.port(), 5006);
    }
}
