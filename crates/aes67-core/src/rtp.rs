//! RTPパケットの生成と解析（RFC 3550、L16はRFC 3551、L24はRFC 3190）。

use crate::stream::AudioFormat;

/// CSRCと拡張を含まないRTPヘッダー長。
pub const HEADER_LEN: usize = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketizeError {
    /// サンプル数が `samples_per_packet * channels` と異なる
    SampleCount,
    /// 出力バッファが足りない
    BufferTooSmall,
}

/// PCMサンプルをRTPパケットに変換する送信側の状態。
#[derive(Clone, Debug)]
pub struct Packetizer {
    format: AudioFormat,
    ssrc: u32,
    sequence: u16,
}

impl Packetizer {
    pub const fn new(format: AudioFormat, ssrc: u32, initial_sequence: u16) -> Self {
        Self { format, ssrc, sequence: initial_sequence }
    }

    pub const fn packet_len(&self) -> usize {
        HEADER_LEN + self.format.payload_len()
    }

    /// 1パケットを `out` に書き、その長さを返す。失敗時はシーケンス番号を進めない。
    ///
    /// `samples` はチャンネル順に並んだ左詰め32ビットPCM。`timestamp` は先頭サンプルの
    /// メディアクロック値で、PTP時刻から求めた値を呼び出し側が渡す。
    pub fn write(
        &mut self,
        timestamp: u32,
        samples: &[i32],
        out: &mut [u8],
    ) -> Result<usize, PacketizeError> {
        let expected = self.format.samples_per_packet as usize * self.format.channels as usize;
        if samples.len() != expected {
            return Err(PacketizeError::SampleCount);
        }
        let len = self.packet_len();
        let out = out.get_mut(..len).ok_or(PacketizeError::BufferTooSmall)?;
        let (header, payload) = out.split_at_mut(HEADER_LEN);

        header[0] = 2 << 6; // version 2、パディング・拡張・CSRCなし
        header[1] = self.format.payload_type & 0x7f; // マーカーなし
        header[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        header[4..8].copy_from_slice(&timestamp.to_be_bytes());
        header[8..12].copy_from_slice(&self.ssrc.to_be_bytes());

        let width = self.format.sample.bytes();
        for (dst, sample) in payload.chunks_exact_mut(width).zip(samples) {
            dst.copy_from_slice(&sample.to_be_bytes()[..width]);
        }

        self.sequence = self.sequence.wrapping_add(1);
        Ok(len)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    Malformed,
    PayloadType,
    /// 音声データ長が設定した形式と異なる
    PayloadLength,
}

/// 受信したRTPパケット。
#[derive(Clone, Copy, Debug)]
pub struct Packet<'a> {
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    payload: &'a [u8],
    width: usize,
}

impl<'a> Packet<'a> {
    pub fn parse(data: &'a [u8], format: &AudioFormat) -> Result<Self, ParseError> {
        if data.len() < HEADER_LEN || data[0] >> 6 != 2 {
            return Err(ParseError::Malformed);
        }
        if data[1] & 0x7f != format.payload_type {
            return Err(ParseError::PayloadType);
        }
        let mut start = HEADER_LEN + (data[0] & 0x0f) as usize * 4;
        if data[0] & 0x10 != 0 {
            let ext = data.get(start..start + 4).ok_or(ParseError::Malformed)?;
            start += 4 + u16::from_be_bytes([ext[2], ext[3]]) as usize * 4;
        }
        let mut end = data.len();
        if data[0] & 0x20 != 0 {
            let padding = data[end - 1] as usize;
            if padding == 0 || padding > end {
                return Err(ParseError::Malformed);
            }
            end -= padding;
        }
        let payload = data.get(start..end).ok_or(ParseError::Malformed)?;
        if payload.len() != format.payload_len() {
            return Err(ParseError::PayloadLength);
        }
        Ok(Self {
            sequence: u16::from_be_bytes([data[2], data[3]]),
            timestamp: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
            ssrc: u32::from_be_bytes([data[8], data[9], data[10], data[11]]),
            payload,
            width: format.sample.bytes(),
        })
    }

    /// 左詰め32ビットのステレオフレーム列。
    pub fn stereo_frames(&self) -> impl ExactSizeIterator<Item = [i32; 2]> + 'a {
        let width = self.width;
        let sample = move |b: &[u8]| {
            let mut word = [0; 4];
            word[..width].copy_from_slice(b);
            i32::from_be_bytes(word)
        };
        self.payload.chunks_exact(width * 2).map(move |f| [sample(&f[..width]), sample(&f[width..])])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::SampleFormat;

    const L24: AudioFormat = AudioFormat::STEREO_48K_L24;

    fn samples() -> [i32; 96] {
        let mut s = [0; 96];
        s[0] = 0x1234_5678;
        s[1] = -256; // 24ビットで-1
        s
    }

    #[test]
    fn writes_l24_packet() {
        let mut p = Packetizer::new(L24, 0xdead_beef, 0x0102);
        let mut out = [0xaa; 301];
        assert_eq!(p.write(0x0304_0506, &samples(), &mut out), Ok(300));
        assert_eq!(out[..12], [0x80, 96, 1, 2, 3, 4, 5, 6, 0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(out[12..18], [0x12, 0x34, 0x56, 0xff, 0xff, 0xff]);
        assert_eq!(out[300], 0xaa);
    }

    #[test]
    fn writes_l16_packet() {
        let mut p = Packetizer::new(AudioFormat { sample: SampleFormat::L16, ..L24 }, 1, 0);
        let mut out = [0; 300];
        assert_eq!(p.write(0, &samples(), &mut out), Ok(204));
        assert_eq!(out[12..16], [0x12, 0x34, 0xff, 0xff]);
    }

    #[test]
    fn sequence_wraps_and_ignores_failures() {
        let mut p = Packetizer::new(L24, 1, u16::MAX);
        let mut out = [0; 300];
        assert_eq!(p.write(0, &samples()[..95], &mut out), Err(PacketizeError::SampleCount));
        assert_eq!(p.write(0, &samples(), &mut out[..299]), Err(PacketizeError::BufferTooSmall));
        p.write(0, &samples(), &mut out).unwrap();
        assert_eq!(out[2..4], [0xff, 0xff]);
        p.write(48, &samples(), &mut out).unwrap();
        assert_eq!(out[2..4], [0, 0]);
    }

    fn packet() -> [u8; 300] {
        let mut out = [0; 300];
        Packetizer::new(L24, 7, 9).write(1234, &samples(), &mut out).unwrap();
        out
    }

    #[test]
    fn parses_what_it_writes() {
        let data = packet();
        let p = Packet::parse(&data, &L24).unwrap();
        assert_eq!((p.sequence, p.timestamp, p.ssrc), (9, 1234, 7));
        assert_eq!(p.stereo_frames().len(), 48);
        assert_eq!(p.stereo_frames().next(), Some([0x1234_5600, -256]));
    }

    #[test]
    fn skips_csrc_extension_and_padding() {
        let base = packet();
        let mut data = std::vec::Vec::from(&base[..12]);
        data[0] |= 0x20 | 0x10 | 1;
        data.extend([0; 4]); // CSRC
        data.extend([0xbe, 0xde, 0, 1, 0, 0, 0, 0]); // 拡張1ワード
        data.extend(&base[12..]);
        data.extend([0, 0, 0, 4]);
        let p = Packet::parse(&data, &L24).unwrap();
        assert_eq!(p.stereo_frames().next(), Some([0x1234_5600, -256]));
    }

    #[test]
    fn rejects_bad_packets_without_panicking() {
        let data = packet();
        assert_eq!(Packet::parse(&data[..299], &L24).unwrap_err(), ParseError::PayloadLength);
        assert_eq!(Packet::parse(&data[..11], &L24).unwrap_err(), ParseError::Malformed);
        let other = AudioFormat { payload_type: 97, ..L24 };
        assert_eq!(Packet::parse(&data, &other).unwrap_err(), ParseError::PayloadType);
        // 先頭バイトの全組み合わせと短い長さで範囲外アクセスがないこと
        for first in 0..=255 {
            let mut d = data;
            d[0] = first;
            for len in 0..40 {
                let _ = Packet::parse(&d[..len], &L24);
            }
        }
    }
}
