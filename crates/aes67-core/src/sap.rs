//! SAP（RFC 2974）によるSDPの告知。

use core::net::Ipv4Addr;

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
}
