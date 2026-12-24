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

/// ARP応答なら、答えた相手のアドレスを返す。
pub fn reply_sender(frame: &[u8]) -> Option<Ipv4Addr> {
    let arp = frame.get(12..FRAME_LEN)?;
    let sender = Ipv4Addr::new(arp[16], arp[17], arp[18], arp[19]);
    (arp[..10] == [0x08, 0x06, 0, 1, 0x08, 0, 6, 4, 0, 2]).then_some(sender)
}

/// `destination` に送るときの、直接の相手。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextHop {
    /// マルチキャストとブロードキャスト。問い合わせは要らない。
    Everyone,
    /// 送る前に、MACアドレスを知る必要がある機器
    Neighbor(Ipv4Addr),
    /// 届ける経路がない
    Unreachable,
}

pub fn next_hop((ip, prefix): (Ipv4Addr, u8), gateway: Option<Ipv4Addr>, destination: Ipv4Addr) -> NextHop {
    let mask = u32::MAX.checked_shl(32 - prefix as u32).unwrap_or(0);
    let subnet_broadcast = prefix < 31 && destination.to_bits() == ip.to_bits() | !mask;
    if destination.is_multicast() || destination.is_broadcast() || subnet_broadcast {
        return NextHop::Everyone;
    }
    let local = (ip.to_bits() ^ destination.to_bits()) & mask == 0;
    let hop = if local { Some(destination) } else { gateway };
    hop.map_or(NextHop::Unreachable, NextHop::Neighbor)
}

/// 応答がこの時間なければ、停止しているとみなす。smoltcpの記憶（60秒）より短くする。
const REACHABLE_MS: u64 = 30_000;

/// 最近ARPに応答した機器。
#[derive(Debug, Default)]
pub struct Neighbors {
    /// アドレスと、最後に応答した時刻
    entries: [Option<(Ipv4Addr, u64)>; 8],
}

impl Neighbors {
    pub const fn new() -> Self {
        Self { entries: [None; 8] }
    }

    pub fn replied(&mut self, ip: Ipv4Addr, now_ms: u64) {
        let known = self.entries.iter().position(|e| e.is_some_and(|(known, _)| known == ip));
        // 新しい相手なら、空きか、最も古いものと入れ替える。
        let oldest = || (0..self.entries.len()).min_by_key(|i| self.entries[*i].map(|(_, seen)| seen));
        if let Some(i) = known.or_else(oldest) {
            self.entries[i] = Some((ip, now_ms));
        }
    }

    pub fn is_reachable(&self, ip: Ipv4Addr, now_ms: u64) -> bool {
        self.entries.iter().flatten().any(|(known, seen)| *known == ip && now_ms < seen + REACHABLE_MS)
    }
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
        let router = Ipv4Addr::new(192, 168, 1, 1);
        let far = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(next_hop((ME, 24), Some(router), PEER), NextHop::Neighbor(PEER));
        assert_eq!(next_hop((ME, 24), Some(router), far), NextHop::Neighbor(router));
        assert_eq!(next_hop((ME, 24), None, far), NextHop::Unreachable);
        assert_eq!(next_hop((ME, 0), None, far), NextHop::Neighbor(far));
        assert_eq!(next_hop((ME, 32), Some(router), PEER), NextHop::Neighbor(router));
    }

    #[test]
    fn group_and_broadcast_destinations_need_no_query() {
        for ip in [[239, 69, 0, 1], [255, 255, 255, 255], [192, 168, 1, 255]] {
            assert_eq!(next_hop((ME, 24), None, ip.into()), NextHop::Everyone);
        }
        assert_eq!(
            next_hop((ME, 16), None, [192, 168, 1, 255].into()),
            NextHop::Neighbor([192, 168, 1, 255].into())
        );
    }

    #[test]
    fn only_replies_count_as_answers() {
        let mut frame = request([2, 0, 0, 1, 2, 3], PEER, ME);
        assert_eq!(reply_sender(&frame), None);
        frame[21] = 2;
        assert_eq!(reply_sender(&frame), Some(PEER));
        assert_eq!(reply_sender(&frame[..41]), None);
    }

    #[test]
    fn silent_neighbors_become_unreachable() {
        let mut n = Neighbors::new();
        assert!(!n.is_reachable(PEER, 0));
        n.replied(PEER, 1_000);
        assert!(n.is_reachable(PEER, 1_000 + REACHABLE_MS - 1));
        assert!(!n.is_reachable(PEER, 1_000 + REACHABLE_MS));

        // 入り切らなければ、最も長く応答のないものを忘れる。
        for i in 0..7 {
            n.replied(Ipv4Addr::new(10, 0, 0, i), 2_000 + i as u64);
        }
        n.replied(PEER, 3_000);
        n.replied(ME, 3_001);
        assert!(n.is_reachable(PEER, 3_001) && n.is_reachable(ME, 3_001));
        assert!(!n.is_reachable(Ipv4Addr::new(10, 0, 0, 0), 3_001));
    }
}
