//! 送信先のMACアドレスを確認するARP要求。

use core::net::Ipv4Addr;

pub const FRAME_LEN: usize = 42;

/// `target` のMACアドレスを問い合わせるEthernetフレーム。
pub fn request(mac: [u8; 6], ip: Ipv4Addr, target: Ipv4Addr) -> [u8; FRAME_LEN] {
    let mut frame = [0; FRAME_LEN];
    frame[..6].fill(0xff);
    frame[6..12].copy_from_slice(&mac);
    // EtherType: ARP、Ethernet、IPv4、アドレス長6と4、要求
    frame[12..22].copy_from_slice(&[0x08, 0x06, 0, 1, 0x08, 0, 6, 4, 0, 1]);
    frame[22..28].copy_from_slice(&mac);
    frame[28..32].copy_from_slice(&ip.octets());
    frame[38..].copy_from_slice(&target.octets());
    frame
}

/// `destination` に送るとき、直接の相手になる機器。
pub fn next_hop(
    (ip, prefix): (Ipv4Addr, u8),
    gateway: Option<Ipv4Addr>,
    destination: Ipv4Addr,
) -> Option<Ipv4Addr> {
    let mask = u32::MAX.checked_shl(32 - prefix as u32).unwrap_or(0);
    let local = (ip.to_bits() ^ destination.to_bits()) & mask == 0;
    if local { Some(destination) } else { gateway }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 10);
    const PEER: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 20);

    #[test]
    fn request_layout() {
        let f = request([2, 0, 0, 1, 2, 3], ME, PEER);
        assert_eq!(f[..14], [255, 255, 255, 255, 255, 255, 2, 0, 0, 1, 2, 3, 8, 6]);
        assert_eq!(f[14..22], [0, 1, 8, 0, 6, 4, 0, 1]);
        assert_eq!(f[22..32], [2, 0, 0, 1, 2, 3, 192, 168, 1, 10]);
        assert_eq!(f[32..], [0, 0, 0, 0, 0, 0, 192, 168, 1, 20]);
    }

    #[test]
    fn distant_destinations_go_through_the_gateway() {
        let gateway = Some(Ipv4Addr::new(192, 168, 1, 1));
        let far = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(next_hop((ME, 24), gateway, PEER), Some(PEER));
        assert_eq!(next_hop((ME, 24), gateway, far), gateway);
        assert_eq!(next_hop((ME, 24), None, far), None);
        assert_eq!(next_hop((ME, 0), None, far), Some(far));
    }
}
