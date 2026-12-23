//! 設定をフラッシュの2つの領域へ交互に保存する。
//!
//! 書き込みの途中で電源が切れても、もう一方に残る直前の設定で起動できる。

use heapless::Vec;

use crate::settings::{MAX_ENCODED, Settings};

/// 1領域に書く最大バイト数。32バイト（STM32H7の書き込み単位）の倍数
pub const RECORD_LEN: usize = 1024;
const HEADER_LEN: usize = 16;
const WRITE_UNIT: usize = 32;
const MAGIC: u32 = u32::from_le_bytes(*b"A67S");
const _: () = assert!(HEADER_LEN + MAX_ENCODED <= RECORD_LEN);

/// 2つの保存領域（0と1）
pub trait Storage {
    type Error;

    /// 領域の先頭を読む。途中で電源が切れた領域は読めないことがある。
    fn read(&mut self, slot: usize, record: &mut [u8; RECORD_LEN]) -> Result<(), Self::Error>;

    /// 領域を消してから書く。`data` は32バイトの倍数。
    fn write(&mut self, slot: usize, data: &[u8]) -> Result<(), Self::Error>;
}

/// 保存できなかった。直前の設定は残っている。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaveError;

/// 最新の設定を `defaults` に重ねて返す。保存された設定がなければ `None`。
pub fn load(storage: &mut impl Storage, defaults: &Settings) -> Option<Settings> {
    let mut record = [0; RECORD_LEN];
    let (slot, _) = newest(storage, &mut record)?;
    let (_, text) = read(storage, slot, &mut record)?;
    let mut settings = defaults.clone();
    settings.decode(text);
    Some(settings)
}

pub fn save(storage: &mut impl Storage, settings: &Settings) -> Result<(), SaveError> {
    let mut record = [0; RECORD_LEN];
    let (slot, sequence) = match newest(storage, &mut record) {
        Some((slot, sequence)) => (1 - slot, sequence.wrapping_add(1)),
        None => (0, 0),
    };
    let text = settings.encode().map_err(|_| SaveError)?;
    let mut data = Vec::<u8, RECORD_LEN>::new();
    let length = text.len() as u32;
    for word in [MAGIC, sequence, length, checksum(sequence, text.as_bytes())] {
        let _ = data.extend_from_slice(&word.to_le_bytes());
    }
    let _ = data.extend_from_slice(text.as_bytes());
    let _ = data.resize(data.len().next_multiple_of(WRITE_UNIT), 0xff);

    // 成否は、書き込みの戻り値ではなく読み戻した内容で決める。
    let _ = storage.write(slot, &data);
    match storage.read(slot, &mut record) {
        Ok(()) if record[..data.len()] == data[..] => Ok(()),
        _ => Err(SaveError),
    }
}

fn newest(storage: &mut impl Storage, record: &mut [u8; RECORD_LEN]) -> Option<(usize, u32)> {
    let mut sequence = |slot| read(storage, slot, record).map(|(sequence, _)| (slot, sequence));
    match (sequence(0), sequence(1)) {
        (Some(a), Some(b)) => Some(if b.1.wrapping_sub(a.1) as i32 > 0 { b } else { a }),
        (a, b) => a.or(b),
    }
}

fn read<'a>(
    storage: &mut impl Storage,
    slot: usize,
    record: &'a mut [u8; RECORD_LEN],
) -> Option<(u32, &'a str)> {
    storage.read(slot, record).ok()?;
    let (header, body) = record.split_first_chunk::<HEADER_LEN>()?;
    let word = |i: usize| u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
    let (magic, sequence, length, sum) = (word(0), word(4), word(8), word(12));
    let text = body.get(..length as usize).filter(|_| magic == MAGIC)?;
    if checksum(sequence, text) != sum {
        return None;
    }
    Some((sequence, core::str::from_utf8(text).ok()?))
}

/// CRC-32
fn checksum(sequence: u32, text: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in sequence.to_le_bytes().iter().chain(text) {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb8_8320 } else { 0 };
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::tests::{defaults, longest};

    /// 書き込み単位ごとに内容を持つ。`None` は読むとエラーになる部分。
    struct Flash {
        slots: [[Option<[u8; WRITE_UNIT]>; RECORD_LEN / WRITE_UNIT]; 2],
        /// 残りこの回数の消去・書き込みで電源が切れる
        power: usize,
    }

    impl Flash {
        fn new() -> Self {
            Self { slots: [[Some([0xff; WRITE_UNIT]); RECORD_LEN / WRITE_UNIT]; 2], power: usize::MAX }
        }

        fn consume(&mut self) -> Result<(), ()> {
            if self.power == 0 {
                return Err(());
            }
            self.power -= 1;
            Ok(())
        }
    }

    impl Storage for Flash {
        type Error = ();

        fn read(&mut self, slot: usize, record: &mut [u8; RECORD_LEN]) -> Result<(), ()> {
            for (out, unit) in record.chunks_mut(WRITE_UNIT).zip(&self.slots[slot]) {
                out.copy_from_slice(&unit.ok_or(())?);
            }
            Ok(())
        }

        fn write(&mut self, slot: usize, data: &[u8]) -> Result<(), ()> {
            assert_eq!(data.len() % WRITE_UNIT, 0);
            // 中断した消去や書き込みの跡は読めない。
            self.slots[slot] = [None; RECORD_LEN / WRITE_UNIT];
            self.consume()?;
            self.slots[slot] = [Some([0xff; WRITE_UNIT]); RECORD_LEN / WRITE_UNIT];
            for (i, unit) in data.chunks(WRITE_UNIT).enumerate() {
                self.slots[slot][i] = None;
                self.consume()?;
                self.slots[slot][i] = Some(unit.try_into().unwrap());
            }
            Ok(())
        }
    }

    fn domain(n: u8) -> Settings {
        Settings { ptp_domain: n, ..longest() }
    }

    #[test]
    fn empty_flash_has_no_settings() {
        assert_eq!(load(&mut Flash::new(), &defaults()), None);
    }

    #[test]
    fn latest_save_wins() {
        let mut flash = Flash::new();
        for n in 0..5 {
            assert_eq!(save(&mut flash, &domain(n)), Ok(()));
            assert_eq!(load(&mut flash, &defaults()), Some(domain(n)));
        }
    }

    #[test]
    fn power_loss_at_any_point_keeps_the_previous_settings() {
        for saves_before in 1..3 {
            for power in 0..RECORD_LEN / WRITE_UNIT + 1 {
                let mut flash = Flash::new();
                for n in 0..saves_before {
                    save(&mut flash, &domain(n)).unwrap();
                }
                flash.power = power;
                let result = save(&mut flash, &domain(100));
                flash.power = usize::MAX;
                let expected = if result.is_ok() { 100 } else { saves_before - 1 };
                assert_eq!(load(&mut flash, &defaults()), Some(domain(expected)), "power={power}");
                // その後も保存できる
                assert_eq!(save(&mut flash, &domain(101)), Ok(()));
                assert_eq!(load(&mut flash, &defaults()), Some(domain(101)));
            }
        }
    }

    #[test]
    fn corrupted_record_is_rejected() {
        let mut flash = Flash::new();
        save(&mut flash, &domain(1)).unwrap();
        save(&mut flash, &domain(2)).unwrap();
        flash.slots[1][3].as_mut().unwrap()[5] ^= 1;
        assert_eq!(load(&mut flash, &defaults()), Some(domain(1)));
        flash.slots[0][0].as_mut().unwrap()[8] = 0xff; // 長さ
        assert_eq!(load(&mut flash, &defaults()), None);
    }
}
