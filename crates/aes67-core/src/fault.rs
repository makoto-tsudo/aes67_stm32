//! 異常停止の記録と、再起動した理由の判定。

use core::fmt::{self, Write};

use heapless::String;

const MAGIC: u32 = 0x4352_4153;
const MAX_TEXT: usize = 240;

/// 異常停止がこの回数続いたら、設定を直す時間を置いてから起動する。
const REPEATED: u32 = 3;

/// リセットしても消えないRAMに置く記録。
///
/// 電源投入直後の内容は不定なので、`check` で確かめてから使う。
#[derive(Clone, Copy, Debug)]
#[repr(C, align(8))]
pub struct CrashLog {
    magic: u32,
    /// 続けて起きた異常停止の回数。今回の分は含まない
    crashes: u32,
    uptime_s: u32,
    len: u32,
    text: [u8; MAX_TEXT],
    check: u32,
}

impl CrashLog {
    pub fn new(crashes: u32) -> Self {
        let mut log = Self { magic: MAGIC, crashes, uptime_s: 0, len: 0, text: [0; MAX_TEXT], check: 0 };
        log.check = log.checksum();
        log
    }

    /// 異常停止の内容を記録する。入り切らない分は捨てる。
    pub fn record(&mut self, uptime_s: u32, text: fmt::Arguments) {
        (self.uptime_s, self.len) = (uptime_s, 0);
        let _ = self.write_fmt(text);
        self.check = self.checksum();
    }

    pub fn is_valid(&self) -> bool {
        self.magic == MAGIC && self.len as usize <= MAX_TEXT && self.check == self.checksum()
    }

    fn text(&self) -> &str {
        core::str::from_utf8(&self.text[..self.len as usize]).unwrap_or("")
    }

    fn checksum(&self) -> u32 {
        let words = [self.magic, self.crashes, self.uptime_s, self.len];
        let bytes = words.into_iter().flat_map(u32::to_le_bytes).chain(self.text);
        bytes.fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
    }
}

impl Write for CrashLog {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            // 1行で表示できるようにする。
            let c = if c.is_control() { ' ' } else { c };
            let start = self.len as usize;
            let out = self.text.get_mut(start..start + c.len_utf8()).ok_or(fmt::Error)?;
            c.encode_utf8(out);
            self.len += c.len_utf8() as u32;
        }
        Ok(())
    }
}

/// パニックの発生箇所から、利用者の環境に依存する部分を除く。
pub fn short_path(path: &str) -> &str {
    let Some((_, rest)) = path.split_once("index.crates.io-") else { return path };
    rest.split_once(['/', '\\']).map_or(path, |(_, file)| file)
}

/// チップが覚えているリセットの要因。複数が同時に立つ。
#[derive(Clone, Copy, Debug, Default)]
pub struct ResetFlags {
    pub power: bool,
    pub watchdog: bool,
    pub software: bool,
    pub pin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
    PowerOn,
    /// 設定の保存など、意図した再起動
    Software,
    Button,
    Crash,
    Watchdog,
    Unknown,
}

/// 今回の起動の理由。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Boot {
    pub cause: Cause,
    /// 続けて起きた異常停止の回数
    pub crashes: u32,
    /// 異常停止までの動作時間
    uptime_s: u32,
    text: String<MAX_TEXT>,
}

impl Boot {
    pub fn new(flags: ResetFlags, log: &CrashLog) -> Self {
        // 電源が切れていた間に、記録は失われている。
        let log = Some(log).filter(|log| !flags.power && log.is_valid());
        let crash = log.filter(|log| log.len > 0);
        // 内部要因のリセットでもpinが立つため、最後に調べる。
        let cause = match flags {
            _ if crash.is_some() => Cause::Crash,
            ResetFlags { power: true, .. } => Cause::PowerOn,
            ResetFlags { watchdog: true, .. } => Cause::Watchdog,
            ResetFlags { software: true, .. } => Cause::Software,
            ResetFlags { pin: true, .. } => Cause::Button,
            _ => Cause::Unknown,
        };
        let mut boot = Self { cause, crashes: 0, uptime_s: 0, text: String::new() };
        if boot.is_fault() {
            boot.crashes = log.map_or(0, |log| log.crashes).saturating_add(1);
        }
        if let Some(log) = crash {
            boot.uptime_s = log.uptime_s;
            let _ = boot.text.push_str(log.text());
        }
        boot
    }

    pub fn is_fault(&self) -> bool {
        matches!(self.cause, Cause::Crash | Cause::Watchdog)
    }

    /// 異常停止を繰り返しているか
    pub fn is_repeated(&self) -> bool {
        self.crashes >= REPEATED
    }
}

impl fmt::Display for Boot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.cause {
            Cause::PowerOn => f.write_str("電源投入")?,
            Cause::Software => f.write_str("設定の保存または再起動の操作")?,
            Cause::Button => f.write_str("リセットボタン")?,
            Cause::Unknown => f.write_str("不明")?,
            Cause::Watchdog => f.write_str("応答しなくなったため自動で再起動")?,
            Cause::Crash => {
                write!(f, "異常停止したため自動で再起動（動作{}秒後、{}）", self.uptime_s, self.text)?
            }
        }
        if self.crashes > 1 {
            write!(f, "、{}回連続", self.crashes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::string::ToString;

    use super::*;

    const SOFTWARE: ResetFlags = ResetFlags { power: false, watchdog: false, software: true, pin: true };
    const WATCHDOG: ResetFlags = ResetFlags { watchdog: true, software: false, ..SOFTWARE };

    /// 表示が最も長くなる場合
    pub(crate) fn longest() -> Boot {
        let mut log = CrashLog::new(u32::MAX);
        log.record(u32::MAX, format_args!("{}", "\"".repeat(MAX_TEXT)));
        Boot::new(SOFTWARE, &log)
    }

    #[test]
    fn crash_is_reported_with_its_text() {
        let mut log = CrashLog::new(0);
        log.record(12, format_args!("main.rs:{}\n失敗", 5));
        let boot = Boot::new(SOFTWARE, &log);
        assert_eq!((boot.cause, boot.crashes), (Cause::Crash, 1));
        let text = boot.to_string();
        assert!(text.contains("main.rs:5 失敗") && text.contains("動作12秒後"), "{text}");
    }

    #[test]
    fn repeated_faults_are_counted_until_a_normal_restart() {
        let mut crashes = 0;
        for _ in 0..REPEATED {
            let boot = Boot::new(WATCHDOG, &CrashLog::new(crashes));
            assert_eq!(boot.cause, Cause::Watchdog);
            assert_eq!(boot.is_repeated(), boot.crashes == REPEATED);
            crashes = boot.crashes;
        }
        assert_eq!(crashes, REPEATED);
        let boot = Boot::new(SOFTWARE, &CrashLog::new(crashes));
        assert_eq!((boot.cause, boot.crashes), (Cause::Software, 0));
    }

    #[test]
    fn memory_is_not_trusted_after_power_on_or_damage() {
        let mut log = CrashLog::new(5);
        log.record(1, format_args!("x"));
        let power = ResetFlags { power: true, ..SOFTWARE };
        assert_eq!(Boot::new(power, &log).cause, Cause::PowerOn);
        log.text[0] ^= 1;
        assert_eq!(Boot::new(SOFTWARE, &log).cause, Cause::Software);
        assert_eq!(Boot::new(WATCHDOG, &log).crashes, 1);
        log.len = u32::MAX;
        assert_eq!(Boot::new(SOFTWARE, &log).cause, Cause::Software);
    }

    #[test]
    fn button_is_the_cause_only_when_alone() {
        let pin = ResetFlags { pin: true, ..Default::default() };
        assert_eq!(Boot::new(pin, &CrashLog::new(0)).cause, Cause::Button);
    }

    #[test]
    fn long_text_is_cut_between_characters() {
        let mut log = CrashLog::new(0);
        log.record(0, format_args!("a{}", "あ".repeat(200)));
        assert!(log.is_valid());
        assert_eq!(log.text().chars().count(), 1 + (MAX_TEXT - 1) / 3);
    }

    #[test]
    fn library_paths_are_shortened() {
        let path = r"C:\Users\someone\.cargo\registry\src\index.crates.io-1949cf8c\defmt-1.0.1\src\lib.rs";
        assert_eq!(short_path(path), r"defmt-1.0.1\src\lib.rs");
        assert_eq!(short_path("firmware/src/net.rs"), "firmware/src/net.rs");
    }
}
