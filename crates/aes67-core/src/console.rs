//! シリアル端末での設定操作。

use core::fmt::Write;

use heapless::Vec;

use crate::fault::Boot;
use crate::settings::{FIELDS, PASSWORD, Settings};

const PROMPT: &str = "> ";
const MAX_LINE: usize = 256;

/// 呼び出し側が行う操作。
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)] // ヒープがないため、設定をそのまま持つ
pub enum Action {
    /// 保存して再起動する。
    Save(Settings),
    Reboot,
}

pub struct Console {
    defaults: Settings,
    draft: Settings,
    boot: Boot,
    line: Vec<u8, MAX_LINE>,
    overflow: bool,
    after_cr: bool,
}

impl Console {
    pub fn new(current: Settings, defaults: Settings, boot: Boot) -> Self {
        Self { defaults, draft: current, boot, line: Vec::new(), overflow: false, after_cr: false }
    }

    /// 1バイトの入力を処理し、端末への表示を `out` に書く。
    pub fn feed(&mut self, byte: u8, out: &mut impl Write) -> Option<Action> {
        let after_cr = core::mem::replace(&mut self.after_cr, byte == b'\r');
        match byte {
            b'\n' if after_cr => None,
            b'\r' | b'\n' => {
                let _ = out.write_str("\r\n");
                let line = core::mem::take(&mut self.line);
                let action = if core::mem::take(&mut self.overflow) {
                    let _ = out.write_str("行が長すぎます\r\n");
                    None
                } else if let Ok(line) = core::str::from_utf8(&line) {
                    self.execute(line.trim(), out)
                } else {
                    let _ = out.write_str("文字コードはUTF-8にしてください\r\n");
                    None
                };
                if action.is_none() {
                    let _ = out.write_str(PROMPT);
                }
                action
            }
            0x08 | 0x7f => {
                self.erase(out);
                None
            }
            // 制御文字（矢印キーなど）は無視する。
            0..0x20 => None,
            _ => {
                self.overflow |= self.line.push(byte).is_err();
                // 複数バイトの文字は、揃ってから表示する。
                if let Some(c) = last_char(&self.line).filter(|_| !self.overflow) {
                    let _ = out.write_char(c);
                }
                None
            }
        }
    }

    fn erase(&mut self, out: &mut impl Write) {
        // UTF-8の2バイト目以降を含めて1文字消す。
        while let Some(byte) = self.line.pop() {
            if byte & 0xc0 != 0x80 {
                // 3バイト以上の文字は、端末でほぼ2桁を占める。
                let _ = out.write_str(if byte >= 0xe0 { "\x08\x08  \x08\x08" } else { "\x08 \x08" });
                break;
            }
        }
    }

    fn execute(&mut self, line: &str, out: &mut impl Write) -> Option<Action> {
        let (command, rest) = line.split_once(' ').unwrap_or((line, ""));
        match command {
            "" => {}
            "help" => help(out),
            "show" => self.show(out),
            "info" => {
                let _ = write!(out, "起動の理由: {}\r\n", self.boot);
            }
            "set" => {
                let (key, value) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
                let _ = match self.draft.set(key, value) {
                    Ok(()) => write!(out, "変更しました。save で保存して再起動します\r\n"),
                    Err(e) => write!(out, "変更できません: {e}\r\n"),
                };
            }
            "reset" => {
                self.draft = self.defaults.clone();
                let _ = out.write_str("初期値に戻しました。save で保存して再起動します\r\n");
            }
            "save" => match self.draft.check_combination() {
                Ok(()) => return Some(Action::Save(self.draft.clone())),
                Err((key, e)) => {
                    let _ = write!(out, "保存できません: {key}: {e}\r\n");
                }
            },
            "reboot" => return Some(Action::Reboot),
            _ => {
                let _ = out.write_str("不明なコマンドです。help で一覧を表示します\r\n");
            }
        }
        None
    }

    fn show(&self, out: &mut impl Write) {
        for field in &FIELDS {
            let _ = write!(out, "{} = ", field.key);
            let _ = match field.key {
                PASSWORD if !self.draft.password.is_empty() => out.write_str("（設定済み）"),
                key => self.draft.write_value(key, out),
            };
            let _ = out.write_str("\r\n");
        }
    }

    /// `Action::Save` が失敗したときに、入力待ちへ戻る。
    pub fn save_failed(&mut self, out: &mut impl Write) {
        let _ = write!(out, "保存できませんでした。前の設定は残っています\r\n{PROMPT}");
    }
}

fn last_char(line: &[u8]) -> Option<char> {
    let start = line.iter().rposition(|b| b & 0xc0 != 0x80)?;
    core::str::from_utf8(&line[start..]).ok()?.chars().next()
}

fn help(out: &mut impl Write) {
    let _ = out.write_str(
        "show               設定を表示\r\n\
         info               今回起動した理由を表示\r\n\
         set <名前> <値>    変更（値を省くと空にする）\r\n\
         save               保存して再起動\r\n\
         reset              初期値に戻す（save するまで保存されない）\r\n\
         reboot             保存せずに再起動\r\n\r\n",
    );
    for field in &FIELDS {
        let _ = write!(out, "{:16} {}（{}）\r\n", field.key, field.label, field.hint);
    }
}

#[cfg(test)]
mod tests {
    use std::string::String;

    use super::*;
    use crate::fault::{CrashLog, ResetFlags};
    use crate::settings::tests::{defaults, longest};

    fn power_on() -> Boot {
        Boot::new(ResetFlags { power: true, ..Default::default() }, &CrashLog::new(0))
    }

    /// ファームウェアの出力バッファに収まることも確かめる。
    fn enter(console: &mut Console, text: &str) -> (String, Option<Action>) {
        let mut all = String::new();
        let mut action = None;
        for byte in text.bytes() {
            let mut out = heapless::String::<4096>::new();
            action = action.or(console.feed(byte, &mut out));
            assert!(out.len() < 4096);
            all.push_str(&out);
        }
        (all, action)
    }

    #[test]
    fn set_and_save() {
        let mut c = Console::new(defaults(), defaults(), power_on());
        let (out, action) = enter(&mut c, "set ip 192.168.1.10/24\r\nset tx_session 会議室 A\r\n");
        assert_eq!(out.matches("変更しました").count(), 2);
        assert_eq!(action, None);
        let Some(Action::Save(s)) = enter(&mut c, "save\r").1 else { panic!() };
        assert_eq!(s.tx_session, "会議室 A");
        assert!(s.ip.is_some());
        assert_eq!(enter(&mut c, "reboot\n").1, Some(Action::Reboot));
    }

    #[test]
    fn errors_leave_the_draft_unchanged() {
        let mut c = Console::new(defaults(), defaults(), power_on());
        assert!(enter(&mut c, "set latency 1\n").0.contains("変更できません"));
        assert!(enter(&mut c, "bogus\n").0.contains("不明"));
        assert!(enter(&mut c, &("x".repeat(300) + "\n")).0.contains("長すぎ"));
        let Some(Action::Save(s)) = enter(&mut c, "save\n").1 else { panic!() };
        assert_eq!(s, defaults());
    }

    #[test]
    fn moving_to_another_subnet_is_checked_on_save() {
        let mut c = Console::new(longest(), defaults(), power_on());
        let (out, action) = enter(&mut c, "set ip 10.0.0.2/8\nsave\n");
        assert!(out.contains("保存できません: gateway") && action.is_none());
        assert!(enter(&mut c, "set gateway 10.0.0.1\nsave\n").1.is_some());
    }

    #[test]
    fn reset_restores_defaults() {
        let mut c = Console::new(longest(), defaults(), power_on());
        let Some(Action::Save(s)) = enter(&mut c, "reset\nsave\n").1 else { panic!() };
        assert_eq!(s, defaults());
    }

    #[test]
    fn backspace_erases_whole_characters() {
        let mut c = Console::new(defaults(), defaults(), power_on());
        enter(&mut c, "set tx_session あい\x08\x7fう\n");
        assert_eq!(c.draft.tx_session, "う");
    }

    #[test]
    fn output_fits_and_hides_the_password() {
        let mut c = Console::new(longest(), defaults(), power_on());
        let show = enter(&mut c, "show\n").0;
        assert!(show.contains("password = （設定済み）") && !show.contains("pppp"));
        assert!(enter(&mut c, "help\n").0.contains("ptp_domain"));
    }

    #[test]
    fn info_shows_why_it_restarted() {
        let mut c = Console::new(defaults(), defaults(), crate::fault::tests::longest());
        assert!(enter(&mut c, "info\n").0.contains("異常停止"));
    }
}
