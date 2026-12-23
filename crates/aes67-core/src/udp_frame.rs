//! Ethernetドライバが使う、UDP/IPv4フレームの最小限の解析と加工。

use core::net::Ipv4Addr;

/// PTPイベント用ポート（Sync、Delay_Req）
pub const PTP_EVENT_PORT: u16 = 319;
/// PTP一般メッセージ用ポート（Announce、Follow_Up、Delay_Resp）
pub const PTP_GENERAL_PORT: u16 = 320;

/// PTPイベント用のDSCP（EF、AES67の推奨値）
pub const DSCP_EF: u8 = 46;
/// 音声ストリーム用のDSCP（AF41、AES67の推奨値）
pub const DSCP_AF41: u8 = 34;

const ETHERNET_LEN: usize = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdpFrame<'a> {
    pub destination: Ipv4Addr,
    pub source_port: u16,
    pub port: u16,
    pub payload: &'a [u8],
}

/// タグなしEthernetフレームからUDP/IPv4を取り出す。フラグメントは対象外。
pub fn parse(frame: &[u8]) -> Option<UdpFrame<'_>> {
    let ip = frame.get(ETHERNET_LEN..)?;
    if frame[12..14] != [0x08, 0x00] || ip.len() < 20 || ip[0] >> 4 != 4 || ip[9] != 17 {
        return None;
    }
    if u16::from_be_bytes([ip[6], ip[7]]) & 0x3fff != 0 {
        return None;
    }
    let header = (ip[0] & 0x0f) as usize * 4;
    if header < 20 {
        return None;
    }
    let udp = ip.get(header..)?;
    if udp.len() < 8 {
        return None;
    }
    let len = u16::from_be_bytes([udp[4], udp[5]]) as usize;
    Some(UdpFrame {
        destination: Ipv4Addr::new(ip[16], ip[17], ip[18], ip[19]),
        source_port: u16::from_be_bytes([udp[0], udp[1]]),
        port: u16::from_be_bytes([udp[2], udp[3]]),
        payload: udp.get(8..len)?,
    })
}

/// IPv4ヘッダーのDSCPを書き換え、ヘッダーチェックサムを更新する。
///
/// `parse` で確認済みのフレームに使う。
pub fn set_dscp(frame: &mut [u8], dscp: u8) {
    let ip = &mut frame[ETHERNET_LEN..];
    let header = (ip[0] & 0x0f) as usize * 4;
    ip[1] = dscp << 2 | ip[1] & 0x03;
    ip[10..12].fill(0);
    let checksum = !ones_complement_sum(&ip[..header]);
    ip[10..12].copy_from_slice(&checksum.to_be_bytes());
}

fn ones_complement_sum(data: &[u8]) -> u16 {
    let mut sum: u32 = data.as_chunks().0.iter().map(|w| u16::from_be_bytes(*w) as u32).sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> [u8; 46] {
        let mut f = [0; 46];
        f[12] = 0x08;
        f[14..34]
            .copy_from_slice(&[0x45, 0, 0, 32, 0, 1, 0x40, 0, 1, 17, 0, 0, 192, 168, 1, 2, 224, 0, 1, 129]);
        f[34..42].copy_from_slice(&[1, 63, 1, 63, 0, 11, 0, 0]);
        f[42..45].copy_from_slice(&[1, 2, 3]);
        f
    }

    #[test]
    fn extracts_payload_without_ethernet_padding() {
        let f = frame();
        let udp = parse(&f).unwrap();
        assert_eq!(udp.destination, Ipv4Addr::new(224, 0, 1, 129));
        assert_eq!(udp.source_port, PTP_EVENT_PORT);
        assert_eq!((udp.port, udp.payload), (PTP_EVENT_PORT, &[1, 2, 3][..]));
    }

    #[test]
    fn dscp_update_keeps_the_checksum_valid() {
        let mut f = frame();
        set_dscp(&mut f, DSCP_EF);
        assert_eq!(f[15], 0xb8);
        assert_eq!(ones_complement_sum(&f[14..34]), 0xffff);
    }

    #[test]
    fn rejects_other_or_truncated_frames() {
        let f = frame();
        for len in 0..45 {
            assert_eq!(parse(&f[..len]), None, "len={len}");
        }
        for (index, value) in [(12, 0x86), (14, 0x44), (14, 0x65), (20, 0x20), (23, 6), (39, 7)] {
            let mut bad = f;
            bad[index] = value;
            assert_eq!(parse(&bad), None, "index={index}");
        }
    }
}
