//! RTPタイムスタンプで並べるジッタバッファと再生位置の管理。
//!
//! 「フレーム番号」はI2Sのフレーム同期を起動時から数えた値で、入出力とクロック制御に共通。
//! `メディアクロック値 = フレーム番号 + media_offset` の関係をPTP同期側が与える。

use crate::rtp::Packet;

/// この回数だけ連続して受け入れ不能なら、送信側が変わったとみなす。
const RESYNC_PACKETS: u32 = 20;

/// ストリーム基準で再生中、この回数だけ連続してPTP基準でも間に合えば、PTP基準に戻す（1 ms×1000 = 1秒）。
const REALIGN_PACKETS: u32 = 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub packets: u32,
    /// 再生時刻を過ぎてから届いたパケット
    pub late: u32,
    /// 先すぎてバッファに入らないパケット
    pub early: u32,
    /// 別のSSRCのため捨てたパケット
    pub foreign: u32,
    /// シーケンス番号の欠落数
    pub lost: u32,
    /// 無音で補ったフレーム数
    pub concealed_frames: u32,
    /// 再生位置を合わせ直した回数
    pub resyncs: u32,
}

/// `N` フレームのジッタバッファ。`N` は2のべき乗。
pub struct Receiver<const N: usize> {
    frames: [[i32; 2]; N],
    tags: [u32; N],
    valid: [bool; N],
    /// 送信側の先頭サンプル時刻から再生までの遅延 [フレーム]
    link_offset: u32,
    /// SDPの `mediaclk:direct=` の値
    rtp_offset: u32,
    media_offset: Option<u32>,
    /// `再生するRTPタイムスタンプ = フレーム番号 + play_offset`
    play_offset: Option<u32>,
    ptp_aligned: bool,
    next_frame: u32,
    stream: Option<(u32, u16)>,
    rejected: u32,
    /// ストリーム基準で再生中、PTP基準でも間に合ったパケットの連続数
    in_time: u32,
    pub stats: Stats,
}

impl<const N: usize> Receiver<N> {
    pub const fn new(link_offset: u32) -> Self {
        assert!(N.is_power_of_two());
        assert!((link_offset as usize) < N);
        Self {
            frames: [[0; 2]; N],
            tags: [0; N],
            valid: [false; N],
            link_offset,
            rtp_offset: 0,
            media_offset: None,
            play_offset: None,
            ptp_aligned: false,
            next_frame: 0,
            stream: None,
            rejected: 0,
            in_time: 0,
            stats: Stats {
                packets: 0,
                late: 0,
                early: 0,
                foreign: 0,
                lost: 0,
                concealed_frames: 0,
                resyncs: 0,
            },
        }
    }

    /// 受信するストリームを切り替える。
    pub fn restart(&mut self, rtp_offset: u32) {
        self.valid = [false; N];
        self.rtp_offset = rtp_offset;
        self.stream = None;
        self.rejected = 0;
        self.align_to_ptp();
    }

    /// PTP時刻に合わせて再生しているか。
    pub fn is_ptp_aligned(&self) -> bool {
        self.ptp_aligned
    }

    /// PTP同期側が求めたオフセットを反映する。`None` なら受信ストリーム自体を基準にする。
    pub fn set_media_offset(&mut self, offset: Option<u32>) {
        if self.media_offset != offset {
            self.media_offset = offset;
            self.align_to_ptp();
        }
    }

    fn align_to_ptp(&mut self) {
        self.play_offset = self.ptp_offset();
        self.in_time = 0;
        self.ptp_aligned = self.play_offset.is_some();
    }

    fn ptp_offset(&self) -> Option<u32> {
        Some(self.media_offset?.wrapping_add(self.rtp_offset).wrapping_sub(self.link_offset))
    }

    /// 一時的な遅延でストリーム基準に移った後、PTP基準で安定して間に合うようになれば戻す。
    fn try_realign(&mut self, timestamp: u32, count: u32) {
        let Some(offset) = self.ptp_offset().filter(|_| !self.ptp_aligned) else { return };
        if !self.fits(self.ahead(timestamp, offset), count) {
            self.in_time = 0;
            return;
        }
        self.in_time += 1;
        if self.in_time >= REALIGN_PACKETS {
            self.align_to_ptp();
            self.stats.resyncs = self.stats.resyncs.wrapping_add(1);
        }
    }

    /// 再生を始める前に、リンク遅延を変更する。
    pub fn set_link_offset(&mut self, frames: u32) {
        assert!((frames as usize) < N);
        self.link_offset = frames;
        self.restart(self.rtp_offset);
    }

    pub fn push(&mut self, packet: &Packet) {
        let count = packet.stereo_frames().len() as u32;

        match self.stream {
            Some((ssrc, _)) if ssrc != packet.ssrc => {
                self.stats.foreign += 1;
                self.rejected += 1;
                if self.rejected < RESYNC_PACKETS {
                    return;
                }
                self.valid = [false; N];
                self.align_to_ptp();
                self.stats.resyncs += 1;
            }
            Some((_, last)) => {
                let gap = packet.sequence.wrapping_sub(last);
                if (2..0x8000).contains(&gap) {
                    self.stats.lost = self.stats.lost.wrapping_add(gap as u32 - 1);
                }
            }
            None => {}
        }
        // 順序が入れ替わった古いパケットでは番号を戻さない。
        let newer = match self.stream {
            Some((ssrc, last)) if ssrc == packet.ssrc => packet.sequence.wrapping_sub(last) < 0x8000,
            _ => {
                self.rejected = 0;
                true
            }
        };
        if newer {
            self.stream = Some((packet.ssrc, packet.sequence));
        }
        self.stats.packets = self.stats.packets.wrapping_add(1);

        self.try_realign(packet.timestamp, count);
        let offset = match self.play_offset {
            Some(offset) => offset,
            None => self.anchor_to(packet.timestamp, count),
        };
        let mut ahead = self.ahead(packet.timestamp, offset);
        if !self.fits(ahead, count) {
            if ahead < 0 {
                self.stats.late = self.stats.late.wrapping_add(1);
            } else {
                self.stats.early = self.stats.early.wrapping_add(1);
            }
            self.rejected += 1;
            if self.rejected < RESYNC_PACKETS {
                // 後半だけでも間に合えば使う。
                if ahead < 0 && ahead.saturating_add(count as i32) > 0 {
                    self.store(packet, -ahead as usize);
                }
                return;
            }
            // 送信側がPTPに同期していないなど。ストリーム自体を基準に再生を続ける。
            self.stats.resyncs = self.stats.resyncs.wrapping_add(1);
            let offset = self.anchor_to(packet.timestamp, count);
            ahead = self.ahead(packet.timestamp, offset);
            debug_assert!(ahead >= 0);
        }
        self.rejected = 0;
        self.store(packet, 0);
    }

    /// 先頭の `skip` フレームを除いてバッファに入れる。
    fn store(&mut self, packet: &Packet, skip: usize) {
        for (i, frame) in packet.stereo_frames().enumerate().skip(skip) {
            let ts = packet.timestamp.wrapping_add(i as u32);
            let slot = ts as usize % N;
            self.frames[slot] = frame;
            self.tags[slot] = ts;
            self.valid[slot] = true;
        }
    }

    fn ahead(&self, timestamp: u32, offset: u32) -> i32 {
        timestamp.wrapping_sub(self.next_frame.wrapping_add(offset)) as i32
    }

    /// 再生に間に合い、バッファにも収まるか。
    fn fits(&self, ahead: i32, count: u32) -> bool {
        ahead >= 0 && ahead as usize + count as usize <= N
    }

    /// このパケットが、1パケット分の受信時間を除いたリンク遅延の後に再生されるようにする。
    fn anchor_to(&mut self, timestamp: u32, count: u32) -> u32 {
        let cushion = self.link_offset.saturating_sub(count);
        let offset = timestamp.wrapping_sub(self.next_frame.wrapping_add(cushion));
        self.play_offset = Some(offset);
        self.ptp_aligned = false;
        self.in_time = 0;
        offset
    }

    /// フレーム番号 `frame` から再生する音声を取り出す。欠けたフレームは無音にする。
    pub fn pull(&mut self, frame: u32, out: &mut [[i32; 2]]) {
        self.next_frame = frame.wrapping_add(out.len() as u32);
        let Some(offset) = self.play_offset else {
            out.fill([0; 2]);
            return;
        };
        let first = frame.wrapping_add(offset);
        for (i, dst) in out.iter_mut().enumerate() {
            let ts = first.wrapping_add(i as u32);
            let slot = ts as usize % N;
            if self.valid[slot] && self.tags[slot] == ts {
                *dst = self.frames[slot];
                self.valid[slot] = false;
            } else {
                *dst = [0; 2];
                if self.stream.is_some() {
                    self.stats.concealed_frames = self.stats.concealed_frames.wrapping_add(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp::Packetizer;
    use crate::stream::AudioFormat;

    const FORMAT: AudioFormat = AudioFormat::STEREO_48K_L24;
    type Rx = Receiver<1024>;

    /// 各サンプルに自分のタイムスタンプを埋め込んだパケットを渡す。
    fn send_as(rx: &mut Rx, ssrc: u32, seq: u16, ts: u32) {
        let mut samples = [0; 96];
        for (i, s) in samples.iter_mut().enumerate() {
            *s = value(ts.wrapping_add(i as u32 / 2));
        }
        let mut out = [0; 300];
        Packetizer::new(FORMAT, ssrc, seq).write(ts, &samples, &mut out).unwrap();
        rx.push(&Packet::parse(&out, &FORMAT).unwrap());
    }

    fn send(rx: &mut Rx, seq: u16, ts: u32) {
        send_as(rx, 1, seq, ts);
    }

    fn value(ts: u32) -> i32 {
        ((ts & 0xffff) as i32 + 1) << 8
    }

    fn pull(rx: &mut Rx, frame: u32) -> [[i32; 2]; 48] {
        let mut out = [[0; 2]; 48];
        rx.pull(frame, &mut out);
        out
    }

    #[test]
    fn ptp_aligned_playout_has_exact_link_offset() {
        // RTPタイムスタンプの桁あふれをまたぐ
        let media_offset = u32::MAX - 100;
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(media_offset));
        for i in 0..20u32 {
            let frame = i * 48;
            pull(&mut rx, frame);
            send(&mut rx, i as u16, frame.wrapping_add(media_offset));
        }
        assert!(rx.is_ptp_aligned());
        let out = pull(&mut rx, 20 * 48);
        let ts = (20 * 48u32).wrapping_add(media_offset).wrapping_sub(144);
        assert_eq!(out[0], [value(ts); 2]);
        assert_eq!(out[47], [value(ts.wrapping_add(47)); 2]);
        assert_eq!(rx.stats.late + rx.stats.early + rx.stats.lost, 0);
    }

    #[test]
    fn rtp_offset_from_sdp_is_applied() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        rx.restart(5000);
        send(&mut rx, 0, 5000);
        assert_eq!(pull(&mut rx, 144)[0], [value(5000); 2]);
    }

    #[test]
    fn without_ptp_the_stream_is_the_reference() {
        let mut rx = Rx::new(144);
        pull(&mut rx, 0);
        send(&mut rx, 0, 777_000);
        assert!(!rx.is_ptp_aligned());
        assert_eq!(pull(&mut rx, 48)[0], [0; 2]);
        assert_eq!(pull(&mut rx, 96)[0], [0; 2]);
        assert_eq!(pull(&mut rx, 144)[0], [value(777_000); 2]);
    }

    #[test]
    fn loss_reordering_and_duplicates() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        for seq in [0u16, 2, 1, 1, 4] {
            send(&mut rx, seq, seq as u32 * 48);
        }
        for i in 0..5u32 {
            let expected = if i == 3 { 0 } else { value(i * 48) };
            assert_eq!(pull(&mut rx, 144 + i * 48)[0], [expected; 2], "packet {i}");
        }
        assert_eq!(rx.stats.concealed_frames, 48);
    }

    #[test]
    fn late_packets_are_dropped_and_not_replayed() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        pull(&mut rx, 1000);
        send(&mut rx, 0, 100);
        assert_eq!(rx.stats.late, 1);
        for i in 1..30 {
            assert_eq!(pull(&mut rx, 1000 + i * 48), [[0; 2]; 48]);
        }
    }

    #[test]
    fn unsynchronised_sender_falls_back_to_stream_reference() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        let mut last = [[0; 2]; 48];
        for i in 0..40u32 {
            last = pull(&mut rx, i * 48);
            send(&mut rx, i as u16, 9_000_000 + i * 48);
        }
        assert!(!rx.is_ptp_aligned());
        assert_eq!(rx.stats.resyncs, 1);
        assert_ne!(last[0], [0; 2]);
    }

    #[test]
    fn foreign_stream_is_ignored_until_the_current_one_stops() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        for i in 0..30u32 {
            pull(&mut rx, i * 48);
            send_as(&mut rx, 1, i as u16, i * 48);
            send_as(&mut rx, 2, i as u16, i * 48);
        }
        assert_eq!((rx.stats.foreign, rx.stats.resyncs), (30, 0));
        for i in 30..60u32 {
            pull(&mut rx, i * 48);
            send_as(&mut rx, 2, i as u16, i * 48);
        }
        assert_eq!(rx.stats.resyncs, 1);
        assert_eq!(pull(&mut rx, 60 * 48)[0], [value(57 * 48); 2]);
    }

    #[test]
    fn returns_to_ptp_alignment_after_a_network_stall() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        let run = |rx: &mut Rx, range: core::ops::Range<u32>| {
            for i in range {
                pull(rx, i * 48);
                send(rx, i as u16, i * 48);
            }
        };
        run(&mut rx, 0..100);
        // 30 ms途絶した後、溜まったパケットがまとめて届く
        for i in 100..130 {
            pull(&mut rx, i * 48);
        }
        for i in 100..130 {
            send(&mut rx, i as u16, i * 48);
        }
        assert!(!rx.is_ptp_aligned());
        run(&mut rx, 130..1200);
        assert!(rx.is_ptp_aligned());
        let concealed = rx.stats.concealed_frames;
        run(&mut rx, 1200..1300);
        assert_eq!(pull(&mut rx, 1300 * 48)[0], [value(1300 * 48 - 144); 2]);
        assert_eq!((rx.stats.concealed_frames, rx.stats.resyncs), (concealed, 2));
    }

    #[test]
    fn usable_half_of_a_late_packet_is_played() {
        let mut rx = Rx::new(144);
        rx.set_media_offset(Some(0));
        let mut out = [[0; 2]; 24];
        rx.pull(144, &mut out); // 前半の再生時刻は過ぎた
        send(&mut rx, 0, 0);
        rx.pull(168, &mut out);
        assert_eq!(out[0], [value(24); 2]);
        assert_eq!(rx.stats.late, 1);
    }
}
