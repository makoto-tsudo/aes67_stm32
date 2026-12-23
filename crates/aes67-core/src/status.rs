//! Web画面に出す動作状況。

use core::fmt::{self, Write};
use core::net::Ipv4Addr;

use crate::fault::Boot;
use crate::ptp::ClockIdentity;
use crate::receiver::Stats;
use crate::stream::{RxConfig, TxConfig};
use crate::web::Escape;

/// 受信対象を決めたもの
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Settings,
    Sap,
    Sip,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub uptime_s: u64,
    pub boot: Boot,
    pub mac: [u8; 6],
    pub address: Option<(Ipv4Addr, u8)>,
    pub gateway: Option<Ipv4Addr>,

    pub ptp_locked: bool,
    /// 本機がPTPマスターか
    pub ptp_master: bool,
    pub grandmaster: Option<ClockIdentity>,
    /// 直近に測ったマスターとの時刻差
    pub ptp_offset_ns: Option<i64>,
    pub path_delay_ns: Option<i64>,
    /// I2Sとメディアクロックの対応が決まっているか
    pub audio_aligned: bool,
    pub audio_ppm: f32,

    /// 受信対象。`None` なら待機中
    pub source: Option<(RxConfig, Origin)>,
    /// 直近にRTPパケットが届いているか
    pub receiving: bool,
    /// PTP時刻を基準に再生しているか
    pub ptp_playout: bool,
    pub stats: Stats,

    /// 常時送信とSIPの送信先
    pub destinations: [Option<TxConfig>; 2],
}

impl Status {
    /// 表をHTMLで書く。
    pub fn write(&self, out: &mut impl Write) -> fmt::Result {
        out.write_str("<h2>同期</h2><table>")?;
        let (ok, text) = match (self.ptp_locked, self.grandmaster) {
            _ if self.ptp_master => (true, "本機がマスター"),
            (true, _) => (true, "同期中"),
            (false, Some(_)) => (false, "マスターに合わせています"),
            (false, None) => (false, "マスターが見つかりません"),
        };
        judged(out, "PTP", ok, text)?;
        row(out, "グランドマスター", self.grandmaster.map(Hex))?;
        row(out, "時刻差 [ns]", self.ptp_offset_ns)?;
        row(out, "経路遅延 [ns]", self.path_delay_ns)?;
        let (ok, text) = match (self.audio_aligned, self.ptp_locked) {
            (true, true) => (true, "同期中"),
            (true, false) => (false, "PTPが外れたため自走中"),
            (false, _) => (false, "未同期"),
        };
        judged(out, "I2Sクロック", ok, text)?;
        row(out, "I2Sクロックの補正 [ppm]", Some(format_args!("{:.2}", self.audio_ppm)))?;

        out.write_str("</table><h2>受信</h2><table>")?;
        let (ok, text) = match (self.source, self.receiving) {
            (None, _) => (false, "受信対象を待っています"),
            (Some(_), false) => (false, "パケットが届いていません"),
            (Some(_), true) => (true, "受信中"),
        };
        judged(out, "状態", ok, text)?;
        if let Some((rx, origin)) = self.source {
            let port = rx.source.port();
            match rx.source.group() {
                Some(group) => row(out, "受信元", Some(format_args!("{group}:{port}")))?,
                None => row(out, "受信元", Some(format_args!("本機宛て:{port}")))?,
            }
            let origin = match origin {
                Origin::Settings => "固定設定",
                Origin::Sap => "SAP",
                Origin::Sip => "SIP",
            };
            row(out, "接続方法", Some(origin))?;
            let playout = if self.ptp_playout { "PTP" } else { "受信ストリーム" };
            row(out, "再生の基準", Some(playout))?;
        }
        let stats = &self.stats;
        for (name, count) in [
            ("受信パケット", stats.packets),
            ("欠落", stats.lost),
            ("遅着", stats.late),
            ("早すぎ", stats.early),
            ("別ストリーム", stats.foreign),
            ("無音で補ったサンプル", stats.concealed_frames),
            ("再生位置の合わせ直し", stats.resyncs),
        ] {
            row(out, name, Some(count))?;
        }

        out.write_str("</table><p><small>回数は起動からの累計。</small></p><h2>送信</h2><table>")?;
        for (name, tx) in ["常時送信", "SIP"].into_iter().zip(self.destinations) {
            row(out, name, tx.map(|tx| tx.destination))?;
        }

        out.write_str("</table><h2>本機</h2><table>")?;
        match self.address {
            Some((ip, prefix)) => row(out, "IPアドレス", Some(format_args!("{ip}/{prefix}")))?,
            None => row(out, "IPアドレス", None::<&str>)?,
        }
        row(out, "ゲートウェイ", self.gateway)?;
        row(out, "MACアドレス", Some(Hex(self.mac)))?;
        let (minutes, seconds) = (self.uptime_s / 60, self.uptime_s % 60);
        let (hours, minutes) = (minutes / 60, minutes % 60);
        row(out, "動作時間", Some(format_args!("{hours}:{minutes:02}:{seconds:02}")))?;
        // 記録にはプログラムの出した文が入るので、そのまま埋め込まない。
        out.write_str("<tr><th>起動の理由<td>")?;
        if self.boot.is_fault() {
            out.write_str("<span class=\"e\">✗ ")?;
        }
        write!(Escape(out), "{}", self.boot)?;
        out.write_str(if self.boot.is_fault() { "</span></table>" } else { "</table>" })
    }
}

fn row(out: &mut impl Write, name: &str, value: Option<impl fmt::Display>) -> fmt::Result {
    match value {
        Some(value) => write!(out, "<tr><th>{name}<td>{value}"),
        None => write!(out, "<tr><th>{name}<td>なし"),
    }
}

/// 正常かどうかを、色だけでなく記号でも示す。
fn judged(out: &mut impl Write, name: &str, ok: bool, text: &str) -> fmt::Result {
    let (class, mark) = if ok { ("o", "✓") } else { ("e", "✗") };
    write!(out, "<tr><th>{name}<td class=\"{class}\">{mark} {text}")
}

struct Hex<const N: usize>([u8; N]);

impl<const N: usize> fmt::Display for Hex<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            let separator = if i == 0 { "" } else { "-" };
            write!(f, "{separator}{byte:02X}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::string::String;

    use super::*;
    use crate::fault::{CrashLog, ResetFlags};
    use crate::stream::{AudioFormat, StreamSource};

    pub(crate) fn running() -> Status {
        let format = AudioFormat::STEREO_48K_L24;
        let tx = TxConfig { destination: "239.255.255.254:65535".parse().unwrap(), ttl: 16, format };
        let source = StreamSource::Multicast { group: Ipv4Addr::new(239, 69, 0, 1), port: 5004 };
        Status {
            uptime_s: 3_725,
            boot: Boot::new(ResetFlags { power: true, ..Default::default() }, &CrashLog::new(0)),
            mac: [2, 0, 0xab, 0xcd, 0xef, 1],
            address: Some((Ipv4Addr::new(192, 168, 1, 10), 24)),
            gateway: Some(Ipv4Addr::new(192, 168, 1, 1)),
            ptp_locked: true,
            ptp_master: false,
            grandmaster: Some([0xff; 8]),
            ptp_offset_ns: Some(i64::MIN),
            path_delay_ns: Some(i64::MIN),
            audio_aligned: true,
            audio_ppm: -12.345,
            source: Some((RxConfig { source, sender: None, format }, Origin::Sap)),
            receiving: true,
            ptp_playout: true,
            stats: Stats {
                packets: u32::MAX,
                late: u32::MAX,
                early: u32::MAX,
                foreign: u32::MAX,
                lost: u32::MAX,
                concealed_frames: u32::MAX,
                resyncs: u32::MAX,
            },
            destinations: [Some(tx); 2],
        }
    }

    fn html(status: &Status) -> String {
        let mut out = String::new();
        status.write(&mut out).unwrap();
        out
    }

    #[test]
    fn shows_a_running_bridge() {
        let page = html(&running());
        for text in ["239.69.0.1:5004", "192.168.1.10/24", "02-00-AB-CD-EF-01", "1:02:05", "-12.35", "SAP"] {
            assert!(page.contains(text), "{text}");
        }
        assert!(!page.contains('✗'));
    }

    #[test]
    fn shows_what_is_wrong() {
        let lost = Status { ptp_locked: false, grandmaster: None, receiving: false, ..running() };
        let page = html(&lost);
        for text in ["マスターが見つかりません", "自走中", "パケットが届いていません"]
        {
            assert!(page.contains(text), "{text}");
        }
        let master = Status { ptp_master: true, ..running() };
        assert!(html(&master).contains("本機がマスター"));
        let idle = Status { source: None, ..running() };
        assert!(html(&idle).contains("受信対象を待っています"));

        let mut log = CrashLog::new(0);
        log.record(9, format_args!("<b>"));
        let crashed = Status { boot: Boot::new(ResetFlags::default(), &log), ..running() };
        let page = html(&crashed);
        assert!(page.contains("✗ 異常停止") && page.contains("&lt;b&gt;"));
    }
}
