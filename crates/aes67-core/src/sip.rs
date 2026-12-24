//! ユニキャスト接続を管理するSIP（RFC 3261）のユーザーエージェント。
//!
//! AES67のサーバーレス構成向けの最小実装。UDPのみで、宛先はIPアドレスで直接指定する。
//! 登録（REGISTER）、認証、プロキシ経由の経路指定、SDPなしのINVITEには対応しない。
//!
//! 通信はせず、受信データと時刻を受け取って送信すべきメッセージを返す。

use core::fmt::Write;
use core::net::{Ipv4Addr, SocketAddrV4};

use heapless::String;

use crate::ptp::ClockIdentity;
use crate::sdp::{self, Direction, Session};
use crate::stream::{AudioFormat, RxConfig, SampleFormat, StreamSource, TxConfig};

pub const PORT: u16 = 5060;
/// 1メッセージの上限。IPフラグメントを避けられる長さ。
pub const MAX_LEN: usize = 1400;

/// 受信用と送信用で別々の相手とつながることがあるため、2つまで。
const MAX_DIALOGS: usize = 2;

const T1_MS: u64 = 500;
const T2_MS: u64 = 4_000;
const TIMEOUT_MS: u64 = 64 * T1_MS;
/// 暫定応答を受けた後、最終応答を待つ時間
const RINGING_MS: u64 = 180_000;
const RETRY_MS: u64 = 30_000;
const PING_MS: u64 = 10_000;
/// OPTIONSに応答していた相手が、この時間黙ったら切断する
const DEAD_MS: u64 = 45_000;
/// OPTIONSに一度も応答しない相手が、この時間黙ったら切断する
const SILENT_MS: u64 = 300_000;

const ALLOW: &str = "Allow: INVITE, ACK, BYE, CANCEL, OPTIONS\r\n";

type Text = String<MAX_LEN>;

/// 送信するメッセージ。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub to: SocketAddrV4,
    pub text: Text,
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    /// 本機のSIPアドレス
    pub local: SocketAddrV4,
    pub user: &'static str,
    pub session_name: &'static str,
    pub mac: [u8; 6],
    pub ptp_domain: u8,
    /// 受信に使うRTPポート
    pub rtp_port: u16,
    /// 送信ストリームのTTL
    pub ttl: u8,
    /// 起動時に接続し、その相手から受信するSIP URI
    pub call: Option<&'static str>,
}

/// SIPで成立している音声の流れ。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Media {
    /// 受信設定とRTPタイムスタンプのオフセット
    pub receive: Option<(RxConfig, u32)>,
    pub send: Option<TxConfig>,
}

// ---- メッセージの解析 ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Start<'a> {
    Request { method: &'a str },
    Response { code: u16 },
}

#[derive(Clone, Copy, Debug)]
struct Message<'a> {
    start: Start<'a>,
    head: &'a str,
    body: &'a str,
}

impl<'a> Message<'a> {
    fn parse(data: &'a [u8]) -> Option<Self> {
        let text = core::str::from_utf8(data).ok()?.trim_start_matches(['\r', '\n']);
        let (top, body) = text.split_once("\r\n\r\n")?;
        let (first, head) = top.split_once("\r\n")?;
        // 廃止された行の折り返しは扱わない。
        if head.split("\r\n").any(|line| line.starts_with([' ', '\t'])) {
            return None;
        }
        let start = if let Some(rest) = first.strip_prefix("SIP/2.0 ") {
            Start::Response { code: rest.get(..3)?.parse().ok()? }
        } else {
            let mut parts = first.split(' ');
            let method = parts.next()?;
            parts.next()?;
            if parts.next() != Some("SIP/2.0") {
                return None;
            }
            Start::Request { method }
        };
        let mut message = Self { start, head, body };
        if let Some(len) = message.header("Content-Length", "l") {
            message.body = body.get(..len.parse().ok()?)?;
        }
        Some(message)
    }

    fn headers(&self, name: &'static str, compact: &'static str) -> impl Iterator<Item = &'a str> {
        self.head.split("\r\n").filter_map(move |line| {
            let (key, value) = line.split_once(':')?;
            let key = key.trim_end();
            let matches =
                key.eq_ignore_ascii_case(name) || !compact.is_empty() && key.eq_ignore_ascii_case(compact);
            matches.then(|| value.trim())
        })
    }

    fn header(&self, name: &'static str, compact: &'static str) -> Option<&'a str> {
        self.headers(name, compact).next()
    }

    /// CSeqの番号とメソッド。
    fn cseq(&self) -> Option<(u32, &'a str)> {
        let (number, method) = self.header("CSeq", "")?.split_once(' ')?;
        Some((number.parse().ok()?, method.trim()))
    }
}

/// `"名前" <sip:...>;tag=x` からURIを取り出す。
fn uri_of(value: &str) -> &str {
    match value.rsplit_once('<') {
        Some((_, rest)) => rest.split('>').next().unwrap_or(rest),
        None => value.split(';').next().unwrap_or(value).trim(),
    }
}

fn tag_of(value: &str) -> Option<&str> {
    let params = value.rsplit_once('>').map_or(value, |(_, params)| params);
    params.split(';').skip(1).find_map(|p| p.trim().strip_prefix("tag=")).map(str::trim)
}

/// 発信先として使えるSIP URIか。
pub fn is_callable(uri: &str) -> bool {
    address_of(uri).is_some()
}

/// SIP URIのうち、IPv4アドレスで書かれた宛先。
fn address_of(uri: &str) -> Option<SocketAddrV4> {
    let rest = uri.strip_prefix("sip:")?;
    let host = rest.split([';', '?']).next()?;
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let (ip, port) = match host.split_once(':') {
        Some((ip, port)) => (ip, port.parse().ok()?),
        None => (host, PORT),
    };
    Some(SocketAddrV4::new(ip.parse().ok()?, port))
}

// ---- 状態機械 ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// INVITEを送り、応答を待っている
    Calling {
        ringing: bool,
    },
    /// 200を返し、ACKを待っている
    Answered,
    Established,
    /// 接続したが相手の応答が使えず、これから切断する
    Unusable,
    /// CANCELを送り、INVITEへの最終応答を待っている
    Cancelling,
    /// BYEを送り、応答を待っている
    Closing,
}

#[derive(Debug)]
struct Dialog {
    state: State,
    /// 本機から発信した接続か
    outgoing: bool,
    call_id: String<128>,
    /// 本機側のFrom/Toの値（タグ込み）
    local: String<192>,
    local_tag: String<16>,
    /// 相手側のFrom/Toの値（タグ込み）
    remote: String<512>,
    /// 相手のContact URI
    target: String<256>,
    peer: SocketAddrV4,
    local_cseq: u32,
    invite_cseq: u32,
    /// 最後に処理した相手のCSeq
    remote_cseq: Option<u32>,
    media: Media,
    /// ACKを受け取り、相手が実在すると確認できたか。送信はそれまで始めない
    confirmed: bool,
    /// 再送用に保存した最後のメッセージ
    saved: Outgoing,
    next_ms: u64,
    interval_ms: u64,
    deadline_ms: u64,
    alive_ms: u64,
    answers_ping: bool,
}

impl Dialog {
    /// 相手が最終応答を返すまでは `None`。
    fn remote_tag(&self) -> Option<&str> {
        tag_of(&self.remote)
    }

    /// `media` と同時には使えないか。受信も送信も、相手は1つずつに限る。
    fn conflicts_with(&self, media: &Media) -> bool {
        self.state != State::Closing
            && (self.media.receive.is_some() && media.receive.is_some()
                || self.media.send.is_some() && media.send.is_some())
    }

    /// `caller`（Fromの値）の機器からの着信で成立した接続か。
    fn is_from(&self, caller: &str, peer: SocketAddrV4) -> bool {
        !self.outgoing && self.peer.ip() == peer.ip() && uri_of(&self.remote) == uri_of(caller)
    }

    fn start_timer(&mut self, now: u64) {
        self.next_ms = now + T1_MS;
        self.interval_ms = T1_MS;
        self.deadline_ms = now + TIMEOUT_MS;
    }

    fn establish(&mut self, now: u64) {
        self.state = State::Established;
        self.confirmed = true;
        self.next_ms = now + PING_MS;
        self.alive_ms = now;
    }

    /// 時間が来ていれば、保存したメッセージを再送する。
    fn resend(&mut self, now: u64, max_interval: u64) -> Option<Outgoing> {
        if now < self.next_ms {
            return None;
        }
        self.interval_ms = (self.interval_ms * 2).min(max_interval);
        self.next_ms = now + self.interval_ms;
        Some(self.saved.clone())
    }
}

struct Status(u16, &'static str);

const OK: Status = Status(200, "OK");
const BAD_REQUEST: Status = Status(400, "Bad Request");
const NOT_ALLOWED: Status = Status(405, "Method Not Allowed");
const BAD_EXTENSION: Status = Status(420, "Bad Extension");
const NO_DIALOG: Status = Status(481, "Call/Transaction Does Not Exist");
const BUSY: Status = Status(486, "Busy Here");
const NOT_ACCEPTABLE: Status = Status(488, "Not Acceptable Here");
const SERVER_ERROR: Status = Status(500, "Server Internal Error");

pub struct Agent {
    settings: Settings,
    dialogs: [Option<Dialog>; MAX_DIALOGS],
    random: u64,
    next_call_ms: u64,
    /// 直近の発信が失敗したときの応答コード。応答なしは408、扱えない応答は488か513
    call_failure: Option<u16>,
    /// 再起動に備えて、すべての接続を切断している
    closing: bool,
}

impl Agent {
    /// `seed` は起動ごとに異なる乱数にする。通話IDやタグの重複を防ぐために使う。
    pub fn new(settings: Settings, seed: u64) -> Self {
        Self {
            settings,
            dialogs: [const { None }; MAX_DIALOGS],
            random: seed | 1,
            next_call_ms: 0,
            call_failure: None,
            closing: false,
        }
    }

    /// 現在成立している音声の流れ。
    pub fn media(&self) -> Media {
        let mut media = Media::default();
        for dialog in self.dialogs.iter().flatten() {
            if matches!(dialog.state, State::Answered | State::Established) {
                media.receive = media.receive.or(dialog.media.receive);
                if dialog.confirmed {
                    media.send = media.send.or(dialog.media.send);
                }
            }
        }
        media
    }

    /// すべての接続を切断し、新しい接続を断る。以後の `poll` が切断のメッセージを返す。
    pub fn close(&mut self) {
        self.closing = true;
    }

    /// 接続も、切断の応答待ちもないか。
    pub fn is_idle(&self) -> bool {
        self.dialogs.iter().all(Option::is_none)
    }

    pub fn take_call_failure(&mut self) -> Option<u16> {
        self.call_failure.take()
    }

    /// xorshift64*
    fn next_random(&mut self) -> u64 {
        self.random ^= self.random >> 12;
        self.random ^= self.random << 25;
        self.random ^= self.random >> 27;
        self.random.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn find(&self, call_id: &str, local_tag: &str, remote_tag: Option<&str>) -> Option<usize> {
        self.dialogs.iter().position(|d| {
            d.as_ref().is_some_and(|d| {
                d.call_id == call_id
                    && d.local_tag == local_tag
                    && (d.remote_tag().is_none() || d.remote_tag() == remote_tag)
            })
        })
    }

    /// SIPで接続した相手から音声が届いていることを伝える。その間は接続を保つ。
    pub fn media_received(&mut self, now: u64) {
        for dialog in self.dialogs.iter_mut().flatten().filter(|d| d.media.receive.is_some()) {
            dialog.alive_ms = now;
        }
    }

    /// 受信したデータを処理し、返すべきメッセージがあれば返す。
    pub fn receive(
        &mut self,
        data: &[u8],
        from: SocketAddrV4,
        now: u64,
        grandmaster: Option<ClockIdentity>,
    ) -> Option<Outgoing> {
        let message = Message::parse(data)?;
        match message.start {
            Start::Request { method } => self.request(&message, method, from, now, grandmaster),
            Start::Response { code } => self.response(&message, code, now),
        }
    }

    /// 時間経過による処理。`None` が返るまで繰り返し呼ぶ。
    pub fn poll(&mut self, now: u64, grandmaster: Option<ClockIdentity>) -> Option<Outgoing> {
        for i in 0..MAX_DIALOGS {
            let Some(dialog) = &mut self.dialogs[i] else { continue };
            match dialog.state {
                State::Calling { ringing } => {
                    if now >= dialog.deadline_ms || self.closing {
                        self.call_failed(408, now);
                        // 一度も応答のない相手には、取り消しを送れない（RFC 3261 9.1）。
                        if ringing {
                            return self.cancel(i, now);
                        }
                        self.dialogs[i] = None;
                    } else if !ringing && let Some(out) = dialog.resend(now, TIMEOUT_MS) {
                        return Some(out);
                    }
                }
                State::Answered => {
                    if now >= dialog.deadline_ms || self.closing {
                        return self.hang_up(i, now);
                    }
                    if let Some(out) = dialog.resend(now, T2_MS) {
                        return Some(out);
                    }
                }
                State::Established => {
                    let limit = if dialog.answers_ping { DEAD_MS } else { SILENT_MS };
                    if now >= dialog.alive_ms + limit || self.closing {
                        return self.hang_up(i, now);
                    }
                    if now >= dialog.next_ms {
                        dialog.next_ms = now + PING_MS;
                        dialog.local_cseq += 1;
                        let cseq = dialog.local_cseq;
                        return self.dialog_request(i, "OPTIONS", cseq);
                    }
                }
                State::Unusable => return self.hang_up(i, now),
                State::Cancelling | State::Closing => {
                    if now >= dialog.deadline_ms {
                        self.dialogs[i] = None;
                    } else if let Some(out) = dialog.resend(now, T2_MS) {
                        return Some(out);
                    }
                }
            }
        }
        self.call(now, grandmaster)
    }

    // ---- 着信側 ----

    fn request(
        &mut self,
        msg: &Message,
        method: &str,
        from: SocketAddrV4,
        now: u64,
        grandmaster: Option<ClockIdentity>,
    ) -> Option<Outgoing> {
        let to = msg.header("To", "t")?;
        let caller = msg.header("From", "f")?;
        let call_id = msg.header("Call-ID", "i")?;
        let (cseq, cseq_method) = msg.cseq()?;
        let to_tag = tag_of(to);
        let dialog = to_tag.and_then(|tag| self.find(call_id, tag, tag_of(caller)));

        if method == "ACK" {
            if let Some(dialog) = dialog.and_then(|i| self.dialogs[i].as_mut())
                && dialog.state == State::Answered
                && dialog.remote_cseq == Some(cseq)
            {
                dialog.establish(now);
            }
            return None;
        }
        if cseq_method != method {
            return self.respond(msg, from, BAD_REQUEST, None, "", "");
        }
        if method != "CANCEL"
            && let Some(extension) = msg.header("Require", "")
        {
            let mut unsupported = String::<128>::new();
            write!(unsupported, "Unsupported: {extension}\r\n").ok()?;
            return self.respond(msg, from, BAD_EXTENSION, None, &unsupported, "");
        }
        if let Some(dialog) = dialog.and_then(|i| self.dialogs[i].as_mut()) {
            dialog.alive_ms = now;
        }
        match method {
            "INVITE" => self.invite(msg, from, dialog, now, grandmaster),
            "OPTIONS" if to_tag.is_some() && dialog.is_none() => {
                self.respond(msg, from, NO_DIALOG, None, "", "")
            }
            "OPTIONS" => self.respond(msg, from, OK, None, "Accept: application/sdp\r\n", ""),
            "BYE" => {
                let Some(i) = dialog else { return self.respond(msg, from, NO_DIALOG, None, "", "") };
                self.dialogs[i] = None;
                // こちらから発信した相手が切った場合も、間を空けてかけ直す。
                self.next_call_ms = self.next_call_ms.max(now + RETRY_MS);
                self.respond(msg, from, OK, None, "", "")
            }
            // INVITEには即座に最終応答を返すので、取り消せるものは残っていない。
            "CANCEL" => {
                let known = self.dialogs.iter().flatten().any(|d| d.call_id == call_id);
                self.respond(msg, from, if known { OK } else { NO_DIALOG }, None, "", "")
            }
            _ => self.respond(msg, from, NOT_ALLOWED, None, "", ""),
        }
    }

    fn invite(
        &mut self,
        msg: &Message,
        from: SocketAddrV4,
        existing: Option<usize>,
        now: u64,
        grandmaster: Option<ClockIdentity>,
    ) -> Option<Outgoing> {
        let (cseq, _) = msg.cseq()?;
        let caller = msg.header("From", "f")?;
        let to = msg.header("To", "t")?;
        let call_id = msg.header("Call-ID", "i")?;
        let Some(caller_tag) = tag_of(caller) else {
            return self.respond(msg, from, BAD_REQUEST, None, "", "");
        };

        if let Some(i) = existing {
            let dialog = self.dialogs[i].as_ref()?;
            if matches!(dialog.state, State::Cancelling | State::Closing) {
                return self.respond(msg, from, NO_DIALOG, None, "", "");
            }
            match dialog.remote_cseq {
                Some(last) if cseq == last => return Some(dialog.saved.clone()),
                Some(last) if cseq < last => return self.respond(msg, from, SERVER_ERROR, None, "", ""),
                _ => {}
            }
        } else if tag_of(to).is_some() {
            return self.respond(msg, from, NO_DIALOG, None, "", "");
        } else if let Some(dialog) = self.dialogs.iter().flatten().find(|d| {
            d.call_id == call_id && d.remote_tag() == Some(caller_tag) && d.remote_cseq == Some(cseq)
        }) {
            // 200が届く前に再送されたINVITE
            return (dialog.state == State::Answered).then(|| dialog.saved.clone());
        }

        if self.closing {
            return self.respond(msg, from, BUSY, None, "", "");
        }
        let (media, direction, offer) = match self.negotiate(msg.body) {
            Ok(result) => result,
            Err(status) => return self.respond(msg, from, status, None, "", ""),
        };
        let own = self.describe(&[offer.format], direction, grandmaster, cseq)?;
        let mut body = String::<640>::new();
        if sdp::write_answer(&mut body, msg.body, offer.index, &own).is_err() {
            return self.respond(msg, from, NOT_ACCEPTABLE, None, "", "");
        }
        let contact = msg.header("Contact", "m").map(uri_of);
        let peer = contact.and_then(address_of).unwrap_or(from);
        // 再起動した相手は、前の接続を忘れてかけ直してくる。古い接続を捨てて受け入れる。
        // 相手がまだ覚えていれば、次の要求に481が返って終わる。
        let mut conflicts = [false; MAX_DIALOGS];
        for (i, conflict) in conflicts.iter_mut().enumerate() {
            let Some(dialog) = self.dialogs[i].as_ref().filter(|d| d.conflicts_with(&media)) else {
                continue;
            };
            *conflict = existing != Some(i);
            if *conflict && !(existing.is_none() && dialog.is_from(caller, peer)) {
                return self.respond(msg, from, BUSY, None, "", "");
            }
        }
        for (dialog, conflict) in self.dialogs.iter_mut().zip(conflicts) {
            if conflict {
                *dialog = None;
            }
        }
        let slot = existing.or_else(|| self.dialogs.iter().position(Option::is_none));
        let Some(slot) = slot else { return self.respond(msg, from, BUSY, None, "", "") };

        let local_tag = match &self.dialogs[slot] {
            Some(dialog) => dialog.local_tag.clone(),
            None => self.new_tag(),
        };
        let mut own_contact = String::<128>::new();
        self.write_contact(&mut own_contact)?;
        let response = self.respond(msg, from, OK, Some(&local_tag), &own_contact, &body)?;

        if let Some(dialog) = &mut self.dialogs[slot] {
            if let Some(uri) = contact {
                dialog.target = String::try_from(uri).ok()?;
                dialog.peer = peer;
            }
            dialog.remote_cseq = Some(cseq);
            dialog.media = media;
            dialog.state = State::Answered;
            dialog.saved = response.clone();
            dialog.start_timer(now);
            return Some(response);
        }

        let Some(uri) = contact else { return self.respond(msg, from, BAD_REQUEST, None, "", "") };
        let mut local = String::new();
        let dialog = write!(local, "{to};tag={local_tag}").ok().and_then(|()| {
            Some(Dialog {
                state: State::Answered,
                outgoing: false,
                call_id: String::try_from(call_id).ok()?,
                local,
                local_tag,
                remote: String::try_from(caller).ok()?,
                target: String::try_from(uri).ok()?,
                peer,
                local_cseq: 0,
                invite_cseq: 0,
                remote_cseq: Some(cseq),
                media,
                confirmed: false,
                saved: response.clone(),
                next_ms: 0,
                interval_ms: 0,
                deadline_ms: 0,
                alive_ms: now,
                answers_ping: false,
            })
        });
        // ヘッダーが長すぎて保持できない相手とは接続しない。
        let Some(mut dialog) = dialog else {
            return self.respond(msg, from, SERVER_ERROR, None, "", "");
        };
        dialog.start_timer(now);
        self.dialogs[slot] = Some(dialog);
        Some(response)
    }

    /// 相手の提案から、成立する音声の流れと応答の向き・形式を決める。
    fn negotiate<'a>(&self, body: &'a str) -> Result<(Media, Direction, sdp::Description<'a>), Status> {
        let offer = sdp::parse_accepting(body, |f| f.validate().is_ok()).ok_or(NOT_ACCEPTABLE)?;
        let mut media = Media::default();
        if offer.direction.sends() {
            media.receive = Some(self.receive_config(&offer).ok_or(NOT_ACCEPTABLE)?);
        }
        if offer.direction.receives() {
            let tx =
                TxConfig { destination: offer.destination, ttl: self.settings.ttl, format: offer.format };
            // 1対1の接続なので、マルチキャストへの送信要求は受けない。
            if tx.validate().is_err() || tx.destination.ip().is_multicast() {
                return Err(NOT_ACCEPTABLE);
            }
            media.send = Some(tx);
        }
        let direction = Direction::new(media.send.is_some(), media.receive.is_some());
        Ok((media, direction, offer))
    }

    /// 相手のSDPから受信設定を作る。相手がマルチキャストを示した場合はそれに参加する。
    /// 音声を断られていれば `None`。
    fn receive_config(&self, remote: &sdp::Description) -> Option<(RxConfig, u32)> {
        // 断られたメディアはポート0になる（RFC 3264）。
        if remote.destination.port() == 0 {
            return None;
        }
        let mut rx = remote.rx_config();
        if rx.source.group().is_none() {
            rx.source = StreamSource::Unicast { port: self.settings.rtp_port };
            rx.sender = Some(*remote.destination.ip());
        }
        rx.validate().ok()?;
        Some((rx, remote.rtp_offset))
    }

    /// 要求への応答を組み立てる。
    fn respond(
        &mut self,
        msg: &Message,
        from: SocketAddrV4,
        status: Status,
        to_tag: Option<&str>,
        extra: &str,
        body: &str,
    ) -> Option<Outgoing> {
        let new_tag;
        let to = msg.header("To", "t")?;
        let tag = match to_tag {
            _ if tag_of(to).is_some() => None,
            Some(tag) => Some(tag),
            None => {
                new_tag = self.new_tag();
                Some(new_tag.as_str())
            }
        };

        let mut text = Text::new();
        write!(text, "SIP/2.0 {} {}\r\n", status.0, status.1).ok()?;
        let mut reply_to = from;
        for (i, via) in msg.headers("Via", "v").enumerate() {
            if i > 0 {
                write!(text, "Via: {via}\r\n").ok()?;
                continue;
            }
            // 先頭のViaが直前の送信者。受け取った実際のアドレスを書き加える。
            let (top, rest) = match via.split_once(',') {
                Some((top, rest)) => (top.trim_end(), Some(rest)),
                None => (via, None),
            };
            text.push_str("Via: ").ok()?;
            let mut rport = false;
            for (n, param) in top.split(';').enumerate() {
                let separator = if n == 0 { "" } else { ";" };
                if param.trim() == "rport" {
                    rport = true;
                    write!(text, "{separator}rport={}", from.port()).ok()?;
                } else {
                    write!(text, "{separator}{param}").ok()?;
                }
            }
            write!(text, ";received={}", from.ip()).ok()?;
            if let Some(rest) = rest {
                write!(text, ",{rest}").ok()?;
            }
            text.push_str("\r\n").ok()?;
            if !rport {
                let sent_by = top.split(';').next()?.split_ascii_whitespace().nth(1)?;
                let port = sent_by.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(PORT);
                reply_to = SocketAddrV4::new(*from.ip(), port);
            }
        }
        for route in msg.headers("Record-Route", "") {
            write!(text, "Record-Route: {route}\r\n").ok()?;
        }
        write!(text, "From: {}\r\nTo: {to}", msg.header("From", "f")?).ok()?;
        if let Some(tag) = tag {
            write!(text, ";tag={tag}").ok()?;
        }
        write!(text, "\r\nCall-ID: {}\r\n", msg.header("Call-ID", "i")?).ok()?;
        write!(text, "CSeq: {}\r\n{ALLOW}{extra}", msg.header("CSeq", "")?).ok()?;
        finish(&mut text, body)?;
        Some(Outgoing { to: reply_to, text })
    }

    // ---- 発信側 ----

    /// 設定された相手から受信していなければ、INVITEを送る。
    fn call(&mut self, now: u64, grandmaster: Option<ClockIdentity>) -> Option<Outgoing> {
        let uri = self.settings.call?;
        // 発信した接続は、相手が保留にして音声が止まっていても続いている。
        let busy = |d: &Dialog| d.outgoing || d.media.receive.is_some() || d.state == State::Closing;
        if self.closing || now < self.next_call_ms || self.dialogs.iter().flatten().any(busy) {
            return None;
        }
        let slot = self.dialogs.iter().position(Option::is_none)?;
        self.next_call_ms = now + RETRY_MS;
        let peer = address_of(uri)?;

        let local_tag = self.new_tag();
        let (id, branch) = (self.next_random(), self.next_random());
        let mut call_id = String::new();
        write!(call_id, "{id:016x}@{}", self.settings.local.ip()).ok()?;
        let mut local = String::new();
        write!(local, "<sip:{}@{}>;tag={local_tag}", self.settings.user, self.settings.local).ok()?;
        let mut remote = String::new();
        write!(remote, "<{uri}>").ok()?;

        let l24 = AudioFormat::STEREO_48K_L24;
        let l16 = AudioFormat { payload_type: 97, sample: SampleFormat::L16, ..l24 };
        let body = self.describe(&[l24, l16], Direction::RecvOnly, grandmaster, 1)?;
        let mut dialog = Dialog {
            state: State::Calling { ringing: false },
            outgoing: true,
            call_id,
            local,
            local_tag,
            remote,
            target: String::try_from(uri).ok()?,
            peer,
            local_cseq: 1,
            invite_cseq: 1,
            remote_cseq: None,
            media: Media::default(),
            confirmed: false,
            saved: Outgoing { to: peer, text: Text::new() },
            next_ms: 0,
            interval_ms: 0,
            deadline_ms: 0,
            alive_ms: now,
            answers_ping: false,
        };
        dialog.start_timer(now);
        dialog.saved.text = self.build_request(&dialog, "INVITE", 1, branch, &body)?;
        let out = dialog.saved.clone();
        self.dialogs[slot] = Some(dialog);
        Some(out)
    }

    fn call_failed(&mut self, code: u16, now: u64) {
        self.call_failure = Some(code);
        self.next_call_ms = now + RETRY_MS;
    }

    fn response(&mut self, msg: &Message, code: u16, now: u64) -> Option<Outgoing> {
        let local_tag = tag_of(msg.header("From", "f")?)?;
        let to = msg.header("To", "t")?;
        let i = self.find(msg.header("Call-ID", "i")?, local_tag, tag_of(to))?;
        let (cseq, method) = msg.cseq()?;
        let dialog = self.dialogs[i].as_mut()?;
        match method {
            "INVITE" if cseq == dialog.invite_cseq => self.invite_response(msg, i, code, now),
            // 取り消しは届いた。あとはINVITEへの最終応答を待つ。
            "CANCEL" if dialog.state == State::Cancelling && code >= 200 => {
                dialog.next_ms = u64::MAX;
                None
            }
            "BYE" if dialog.state == State::Closing && code >= 200 => {
                self.dialogs[i] = None;
                None
            }
            "OPTIONS" if dialog.state == State::Established && code >= 200 => {
                if code == 481 {
                    // 相手が再起動するなどして、この接続を失っている
                    self.dialogs[i] = None;
                } else {
                    dialog.answers_ping = true;
                    dialog.alive_ms = now;
                }
                None
            }
            _ => None,
        }
    }

    fn invite_response(&mut self, msg: &Message, i: usize, code: u16, now: u64) -> Option<Outgoing> {
        let to = msg.header("To", "t")?;
        let dialog = self.dialogs[i].as_mut()?;
        let cancelled = dialog.state == State::Cancelling;
        let calling = cancelled || matches!(dialog.state, State::Calling { .. });
        match code {
            100..=199 => {
                if dialog.state == (State::Calling { ringing: false }) {
                    dialog.state = State::Calling { ringing: true };
                    dialog.deadline_ms = now + RINGING_MS;
                }
                None
            }
            200..=299 if calling => {
                let contact = msg.header("Contact", "m").map(uri_of);
                let target = contact.map_or(Ok(dialog.target.clone()), String::try_from);
                let (Some(_), Ok(remote), Ok(target)) = (tag_of(to), String::try_from(to), target) else {
                    // タグがない、または長すぎて保持できない。待ち続けず、失敗として扱う。
                    self.dialogs[i] = None;
                    self.call_failed(513, now);
                    return None;
                };
                dialog.remote = remote;
                dialog.target = target;
                dialog.peer = contact.and_then(address_of).unwrap_or(dialog.peer);
                dialog.establish(now);
                let answer = sdp::parse_accepting(msg.body, |f| f.validate().is_ok());
                // ストリームの説明を流用して recvonly と答える機器があるため、向きは厳密に見ない。
                let receive = answer
                    .filter(|a| a.direction != Direction::Inactive)
                    .and_then(|a| self.receive_config(&a));
                let ack = self.dialog_request(i, "ACK", 1)?;
                let dialog = self.dialogs[i].as_mut()?;
                if cancelled {
                    // 取り消しと行き違いに応答した。ACKの後で切断する。
                    dialog.state = State::Unusable;
                    return Some(ack);
                }
                match receive {
                    Some(receive) => dialog.media.receive = Some(receive),
                    // ACKの後、次のpollでBYEを送る。
                    None => {
                        dialog.state = State::Unusable;
                        self.call_failed(488, now);
                    }
                }
                Some(ack)
            }
            // ACKが失われ、200が再送された
            200..=299 if dialog.state == State::Established => self.dialog_request(i, "ACK", 1),
            300..=699 if calling => {
                // 失敗応答へのACKは、INVITEと同じ取引（branch）に属する。
                let peer = dialog.peer;
                let via = dialog.saved.text.split("\r\n").find(|l| l.starts_with("Via: "))?;
                let mut text = Text::new();
                write!(text, "ACK {} SIP/2.0\r\n{via}\r\nMax-Forwards: 70\r\n", dialog.target).ok()?;
                write!(text, "From: {}\r\nTo: {to}\r\nCall-ID: {}\r\n", dialog.local, dialog.call_id).ok()?;
                write!(text, "CSeq: {} ACK\r\n", dialog.invite_cseq).ok()?;
                finish(&mut text, "")?;
                self.dialogs[i] = None;
                if !cancelled {
                    self.call_failed(code, now);
                }
                Some(Outgoing { to: peer, text })
            }
            _ => None,
        }
    }

    // ---- 共通 ----

    /// 呼び出し中のINVITEを取り消す。
    fn cancel(&mut self, i: usize, now: u64) -> Option<Outgoing> {
        let dialog = self.dialogs[i].as_mut()?;
        dialog.state = State::Cancelling;
        dialog.start_timer(now);
        // INVITEと同じ取引（branch）を示す。
        let via = dialog.saved.text.split("\r\n").find(|l| l.starts_with("Via: "))?;
        let mut text = Text::new();
        write!(text, "CANCEL {} SIP/2.0\r\n{via}\r\nMax-Forwards: 70\r\n", dialog.target).ok()?;
        write!(text, "From: {}\r\nTo: {}\r\n", dialog.local, dialog.remote).ok()?;
        write!(text, "Call-ID: {}\r\nCSeq: {} CANCEL\r\n", dialog.call_id, dialog.invite_cseq).ok()?;
        finish(&mut text, "")?;
        dialog.saved.text = text;
        Some(dialog.saved.clone())
    }

    /// BYEを送って切断する。音声はただちに止まる。
    fn hang_up(&mut self, i: usize, now: u64) -> Option<Outgoing> {
        let dialog = self.dialogs[i].as_mut()?;
        dialog.state = State::Closing;
        dialog.local_cseq += 1;
        dialog.start_timer(now);
        let cseq = dialog.local_cseq;
        let bye = self.dialog_request(i, "BYE", cseq)?;
        self.dialogs[i].as_mut()?.saved = bye.clone();
        Some(bye)
    }

    fn dialog_request(&mut self, i: usize, method: &str, cseq: u32) -> Option<Outgoing> {
        let branch = self.next_random();
        let dialog = self.dialogs[i].as_ref()?;
        let text = self.build_request(dialog, method, cseq, branch, "")?;
        Some(Outgoing { to: dialog.peer, text })
    }

    fn build_request(
        &self,
        dialog: &Dialog,
        method: &str,
        cseq: u32,
        branch: u64,
        body: &str,
    ) -> Option<Text> {
        let mut text = Text::new();
        write!(text, "{method} {} SIP/2.0\r\n", dialog.target).ok()?;
        write!(text, "Via: SIP/2.0/UDP {};rport;branch=z9hG4bK{branch:016x}\r\n", self.settings.local)
            .ok()?;
        write!(text, "Max-Forwards: 70\r\nFrom: {}\r\nTo: {}\r\n", dialog.local, dialog.remote).ok()?;
        write!(text, "Call-ID: {}\r\nCSeq: {cseq} {method}\r\n", dialog.call_id).ok()?;
        self.write_contact(&mut text)?;
        text.push_str(ALLOW).ok()?;
        finish(&mut text, body)?;
        Some(text)
    }

    fn write_contact(&self, out: &mut impl Write) -> Option<()> {
        write!(out, "Contact: <sip:{}@{}>\r\n", self.settings.user, self.settings.local).ok()
    }

    fn describe(
        &self,
        formats: &[AudioFormat],
        direction: Direction,
        grandmaster: Option<ClockIdentity>,
        version: u32,
    ) -> Option<String<640>> {
        let s = &self.settings;
        let origin: Ipv4Addr = *s.local.ip();
        let session = Session {
            name: s.session_name,
            id: u32::from_be_bytes([s.mac[2], s.mac[3], s.mac[4], s.mac[5]]),
            version,
            origin,
            mac: s.mac,
            grandmaster,
            ptp_domain: s.ptp_domain,
        };
        let mut body = String::new();
        session.write(&mut body, SocketAddrV4::new(origin, s.rtp_port), None, formats, direction).ok()?;
        Some(body)
    }

    fn new_tag(&mut self) -> String<16> {
        let mut tag = String::new();
        let _ = write!(tag, "{:08x}", (self.next_random() >> 32) as u32);
        tag
    }
}

/// 長さと本文を付けてメッセージを閉じる。
fn finish(text: &mut Text, body: &str) -> Option<()> {
    if !body.is_empty() {
        text.push_str("Content-Type: application/sdp\r\n").ok()?;
    }
    write!(text, "Content-Length: {}\r\n\r\n{body}", body.len()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::{String as StdString, ToString};
    use std::vec::Vec;

    const A: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), PORT);
    const B: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), PORT);
    const C: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 3), 5070);

    fn agent(local: SocketAddrV4, call: Option<&'static str>) -> Agent {
        let settings = Settings {
            local,
            user: "bridge",
            session_name: "test",
            mac: [2, 0, 0, 0, 0, local.ip().octets()[3]],
            ptp_domain: 0,
            rtp_port: 5004,
            ttl: 16,
            call,
        };
        Agent::new(settings, u32::from(*local.ip()) as u64)
    }

    /// 2台を対向させる。`drop` が真を返したメッセージは失われる。
    struct Net<F: FnMut(&str) -> bool> {
        a: Agent,
        b: Agent,
        now: u64,
        drop: F,
        log: Vec<StdString>,
    }

    impl<F: FnMut(&str) -> bool> Net<F> {
        fn new(drop: F) -> Self {
            let a = agent(A, Some("sip:bridge@10.0.0.2"));
            Self { a, b: agent(B, None), now: 0, drop, log: Vec::new() }
        }

        fn run(&mut self, ms: u64) {
            let end = self.now + ms;
            while self.now < end {
                while let Some(out) = self.a.poll(self.now, None) {
                    self.deliver(A, out);
                }
                while let Some(out) = self.b.poll(self.now, None) {
                    self.deliver(B, out);
                }
                self.now += 50;
            }
        }

        fn deliver(&mut self, mut from: SocketAddrV4, mut out: Outgoing) {
            loop {
                self.log.push(out.text.lines().next().unwrap().to_string());
                if (self.drop)(&out.text) {
                    return;
                }
                let to = out.to;
                let target = if to == A { &mut self.a } else { &mut self.b };
                match target.receive(out.text.as_bytes(), from, self.now, None) {
                    Some(reply) => (from, out) = (to, reply),
                    None => return,
                }
            }
        }

        fn count(&self, prefix: &str) -> usize {
            self.log.iter().filter(|l| l.starts_with(prefix)).count()
        }

        fn assert_connected(&self) {
            let (rx, offset) = self.a.media().receive.expect("Aが受信していない");
            assert_eq!(rx.source, StreamSource::Unicast { port: 5004 });
            assert_eq!((rx.sender, offset), (Some(*B.ip()), 0));
            let tx = self.b.media().send.expect("Bが送信していない");
            assert_eq!(tx.destination, SocketAddrV4::new(*A.ip(), 5004));
            assert_eq!(tx.format, rx.format);
            assert_eq!((self.a.media().send, self.b.media().receive), (None, None));
        }
    }

    #[test]
    fn call_connects_and_stays_up() {
        let mut net = Net::new(|_| false);
        net.run(100);
        net.assert_connected();
        assert_eq!(
            net.log[..3],
            ["INVITE sip:bridge@10.0.0.2 SIP/2.0", "SIP/2.0 200 OK", "ACK sip:bridge@10.0.0.2:5060 SIP/2.0"]
        );
        net.run(600_000);
        net.assert_connected();
        assert_eq!((net.count("INVITE"), net.count("BYE")), (1, 0));
        assert!(net.count("OPTIONS") > 100);
    }

    #[test]
    fn every_single_lost_message_is_recovered() {
        for lost in 0..6 {
            let mut n = 0;
            let mut net = Net::new(move |_| {
                n += 1;
                n - 1 == lost
            });
            net.run(5_000);
            net.assert_connected();
            assert_eq!(net.count("BYE"), 0, "lost={lost}");
        }
    }

    #[test]
    fn heavy_random_loss_still_connects() {
        for seed in 1..=50 {
            let mut random = agent(SocketAddrV4::new(Ipv4Addr::from(seed * 7919), PORT), None);
            let mut net = Net::new(move |_| random.next_random() >> 63 == 0); // 50%
            while net.a.media().receive.is_none() || net.b.media().send.is_none() {
                net.run(100);
                assert!(net.now < 300_000, "seed={seed}");
            }
            net.assert_connected();
        }
    }

    #[test]
    fn sending_waits_for_the_ack_and_gives_up_without_it() {
        let mut net = Net::new(|text| text.starts_with("ACK"));
        net.run(1_000);
        assert_eq!(net.b.media().send, None);
        net.run(35_000);
        assert!(net.count("BYE") >= 1);
        assert_eq!(net.a.media(), Media::default());
        assert_eq!(net.b.media(), Media::default());
    }

    #[test]
    fn dead_peer_is_detected_and_called_again() {
        let mut net = Net::new(|_| false);
        net.run(30_000);
        net.b = agent(B, None); // 相手が再起動し、接続を忘れた
        net.run(15_000);
        net.assert_connected();
        assert_eq!(net.count("INVITE"), 2);
    }

    #[test]
    fn unreachable_peer_is_dropped_by_both_sides() {
        let down = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = down.clone();
        let mut net = Net::new(move |_| flag.get());
        net.run(30_000);
        net.assert_connected();
        down.set(true);
        net.run(60_000);
        assert_eq!((net.a.media(), net.b.media()), (Media::default(), Media::default()));
        down.set(false);
        net.run(70_000);
        net.assert_connected();
    }

    #[test]
    fn no_answer_is_reported_and_retried() {
        let mut net = Net::new(|_| true);
        net.run(33_000);
        assert_eq!(net.a.take_call_failure(), Some(408));
        // 32秒間に 0, 0.5, 1.5, 3.5, 7.5, 15.5, 31.5 秒で送る
        assert_eq!(net.count("INVITE"), 7);
        net.run(31_000);
        assert!(net.count("INVITE") > 7);
    }

    // ---- 他社機器を想定した、手書きのメッセージ ----

    fn offer(direction: &str) -> StdString {
        std::format!(
            "v=0\r\no=- 1 1 IN IP4 10.0.0.3\r\ns=x\r\nc=IN IP4 10.0.0.3\r\nt=0 0\r\n\
             m=audio 6000 RTP/AVP 101 102\r\na=rtpmap:101 L24/96000/2\r\na=rtpmap:102 L16/48000/2\r\n\
             a=ptime:1\r\na={direction}\r\na=mediaclk:direct=77\r\n"
        )
    }

    fn request(method: &str, call: &str, cseq: u32, to_tag: &str, body: &str) -> StdString {
        std::format!(
            "{method} sip:bridge@10.0.0.2 SIP/2.0\r\n\
             v: SIP/2.0/UDP 10.0.0.3:5070;branch=z9hG4bK{call}{cseq}\r\n\
             Via: SIP/2.0/UDP 10.9.9.9;branch=z9hG4bKouter\r\n\
             f: \"Desk; one\" <sip:desk@10.0.0.3>;tag=desk\r\nt: <sip:bridge@10.0.0.2>{to_tag}\r\n\
             i: {call}\r\nCSEQ: {cseq} {method}\r\nm: <sip:desk@10.0.0.3:5070>\r\n\
             c: application/sdp\r\nl: {}\r\n\r\n{body}",
            body.len()
        )
    }

    fn send(agent: &mut Agent, text: &str) -> Option<Outgoing> {
        agent.receive(text.as_bytes(), C, 0, Some([1; 8]))
    }

    fn code(out: Option<Outgoing>) -> u16 {
        let out = out.expect("応答がない");
        assert_eq!(out.to, C);
        out.text[8..11].parse().unwrap()
    }

    fn tag(out: &Outgoing) -> StdString {
        let msg = Message::parse(out.text.as_bytes()).unwrap();
        std::format!(";tag={}", tag_of(msg.header("To", "t").unwrap()).unwrap())
    }

    #[test]
    fn bidirectional_offer_with_compact_headers() {
        let mut b = agent(B, None);
        let ok = send(&mut b, &request("INVITE", "x", 1, "", &offer("sendrecv"))).unwrap();
        let text = ok.text.as_str();
        assert_eq!(ok.to, C);
        assert!(text.contains("Via: SIP/2.0/UDP 10.0.0.3:5070;branch=z9hG4bKx1;received=10.0.0.3\r\n"));
        assert!(text.contains("Via: SIP/2.0/UDP 10.9.9.9;branch=z9hG4bKouter\r\n"));
        // 96 kHzを飛ばして対応形式を選び、相手のペイロードタイプで答える
        assert!(text.contains("m=audio 5004 RTP/AVP 102\r\na=rtpmap:102 L16/48000/2\r\n"));
        assert!(text.contains("a=sendrecv\r\n"));
        assert!(text.contains("ptp=IEEE1588-2008:01-01-01-01-01-01-01-01:0"));

        assert_eq!(send(&mut b, &request("ACK", "x", 1, &tag(&ok), "")), None);
        let media = b.media();
        assert_eq!(media.send.unwrap().destination, SocketAddrV4::new(*C.ip(), 6000));
        assert_eq!(media.receive.unwrap().1, 77);

        assert_eq!(code(send(&mut b, &request("BYE", "x", 2, &tag(&ok), ""))), 200);
        assert_eq!(b.media(), Media::default());
        assert_eq!(code(send(&mut b, &request("BYE", "x", 3, &tag(&ok), ""))), 481);
    }

    #[test]
    fn retransmitted_invite_gets_the_same_answer() {
        let mut b = agent(B, None);
        let invite = request("INVITE", "x", 1, "", &offer("recvonly"));
        let first = send(&mut b, &invite);
        assert_eq!(first, send(&mut b, &invite));
        assert_eq!(b.dialogs.iter().flatten().count(), 1);
    }

    #[test]
    fn separate_peers_can_use_each_direction_but_not_the_same_one() {
        let mut b = agent(B, None);
        assert_eq!(code(send(&mut b, &request("INVITE", "x", 1, "", &offer("recvonly")))), 200);
        let other = request("INVITE", "y", 1, "", &offer("recvonly")).replace("sip:desk@", "sip:other@");
        assert_eq!(code(send(&mut b, &other)), 486);
        assert_eq!(code(send(&mut b, &request("INVITE", "z", 1, "", &offer("sendonly")))), 200);
        assert!(b.media().receive.is_some());
    }

    #[test]
    fn restarted_caller_replaces_its_old_call() {
        let mut b = agent(B, None);
        let first = send(&mut b, &request("INVITE", "x", 1, "", &offer("recvonly"))).unwrap();
        send(&mut b, &request("ACK", "x", 1, &tag(&first), ""));
        let moved = offer("recvonly").replace("audio 6000", "audio 6002");
        // 受け入れられない提案では、今の接続を捨てない。
        assert_eq!(code(send(&mut b, &request("INVITE", "w", 1, "", "v=0\r\n"))), 488);
        assert_eq!(b.media().send.unwrap().destination.port(), 6000);

        let second = send(&mut b, &request("INVITE", "y", 1, "", &moved)).unwrap();
        assert_eq!(code(Some(second.clone())), 200);
        send(&mut b, &request("ACK", "y", 1, &tag(&second), ""));
        assert_eq!(b.media().send.unwrap().destination.port(), 6002);
        assert_eq!(b.dialogs.iter().flatten().count(), 1);
        assert_eq!(code(send(&mut b, &request("BYE", "x", 2, &tag(&first), ""))), 481);
        assert!(b.media().send.is_some());
    }

    #[test]
    fn restarted_bridge_is_accepted_at_once() {
        let mut net = Net::new(|_| false);
        net.run(30_000);
        net.a = Agent::new(net.a.settings, 12_345);
        net.run(100);
        net.assert_connected();
    }

    #[test]
    fn call_survives_a_short_pause() {
        // DHCPのアドレスが消えている間は、`poll` を呼ばない。
        let mut net = Net::new(|_| false);
        net.run(30_000);
        net.now += 20_000;
        net.run(1_000);
        net.assert_connected();
        assert_eq!((net.count("INVITE"), net.count("BYE")), (1, 0));
        // 長ければ切断して、すぐにかけ直す。
        net.now += 600_000;
        net.run(1_000);
        net.assert_connected();
    }

    #[test]
    fn reinvite_changes_the_media_without_a_gap() {
        let mut b = agent(B, None);
        let ok = send(&mut b, &request("INVITE", "x", 1, "", &offer("recvonly"))).unwrap();
        let tag = tag(&ok);
        send(&mut b, &request("ACK", "x", 1, &tag, ""));
        let moved = offer("recvonly").replace("audio 6000", "audio 6002");
        assert_eq!(code(send(&mut b, &request("INVITE", "x", 2, &tag, &moved))), 200);
        assert_eq!(b.media().send.unwrap().destination.port(), 6002);
        // 受け入れられない変更は、今の接続に影響しない
        assert_eq!(code(send(&mut b, &request("INVITE", "x", 3, &tag, "v=0\r\n"))), 488);
        assert_eq!(b.media().send.unwrap().destination.port(), 6002);
        send(&mut b, &request("ACK", "x", 2, &tag, ""));
        assert_eq!(code(send(&mut b, &request("INVITE", "x", 4, &tag, &offer("inactive")))), 200);
        assert_eq!(b.media(), Media::default());
    }

    #[test]
    fn unacceptable_requests() {
        let mut b = agent(B, None);
        let multicast = offer("recvonly").replace("c=IN IP4 10.0.0.3", "c=IN IP4 239.1.1.1");
        for body in ["", "v=0\r\n", &multicast, &offer("recvonly").replace("6000", "0")] {
            assert_eq!(code(send(&mut b, &request("INVITE", "x", 1, "", body))), 488);
        }
        assert_eq!(code(send(&mut b, &request("INVITE", "x", 1, ";tag=zz", &offer("recvonly")))), 481);
        assert_eq!(code(send(&mut b, &request("REGISTER", "x", 1, "", ""))), 405);
        assert_eq!(code(send(&mut b, &request("CANCEL", "x", 1, "", ""))), 481);
        assert_eq!(code(send(&mut b, &request("OPTIONS", "x", 1, "", ""))), 200);
        let require =
            request("INVITE", "x", 1, "", &offer("recvonly")).replace("c: app", "Require: 100rel\r\nc: app");
        assert_eq!(code(send(&mut b, &require)), 420);
        assert!(b.dialogs.iter().all(Option::is_none));
    }

    #[test]
    fn rejected_call_is_acknowledged_in_the_same_transaction() {
        let mut a = agent(A, Some("sip:x@10.0.0.2"));
        let mut b = agent(B, None);
        send(&mut b, &request("INVITE", "other", 1, "", &offer("recvonly")));
        let invite = a.poll(0, None).unwrap();
        let busy = b.receive(invite.text.as_bytes(), A, 0, None).unwrap();
        let ack = a.receive(busy.text.as_bytes(), B, 0, None).unwrap();
        let via = |t: &str| t.lines().find(|l| l.starts_with("Via")).unwrap().to_string();
        assert!(ack.text.starts_with("ACK sip:x@10.0.0.2 SIP/2.0\r\n"));
        assert_eq!(via(&ack.text), via(&invite.text));
        assert_eq!(a.take_call_failure(), Some(486));
        assert_eq!(a.poll(1_000, None), None);
        assert!(a.poll(30_000, None).unwrap().text.starts_with("INVITE"));
    }

    #[test]
    fn answer_without_usable_media_is_hung_up() {
        let mut a = agent(A, Some("sip:x@10.0.0.2"));
        let invite = a.poll(0, None).unwrap();
        let ok = invite
            .text
            .replace("INVITE sip:x@10.0.0.2 SIP/2.0", "SIP/2.0 200 OK")
            .replace("To: <sip:x@10.0.0.2>", "To: <sip:x@10.0.0.2>;tag=q")
            .replace("L24/48000", "L24/96000")
            .replace("L16/48000", "L16/96000");
        let ack = a.receive(ok.as_bytes(), B, 0, None).unwrap();
        assert!(ack.text.starts_with("ACK "));
        assert!(a.poll(0, None).unwrap().text.starts_with("BYE "));
        assert_eq!(a.media(), Media::default());
    }

    #[test]
    fn malformed_messages_do_not_panic() {
        let mut b = agent(B, Some("sip:x@10.0.0.3:5070"));
        let invite = request("INVITE", "x", 1, "", &offer("sendrecv"));
        for len in 0..invite.len() {
            b.receive(&invite.as_bytes()[..len], C, 0, None);
            let mut bad = invite.clone().into_bytes();
            bad[len] = b';';
            b.receive(&bad, C, 0, None);
            bad[len] = 0xff;
            b.receive(&bad, C, 0, None);
        }
        let long = "x".repeat(2000);
        assert_eq!(b.receive(request("OPTIONS", &long, 1, "", "").as_bytes(), C, 0, None), None);
    }

    #[test]
    fn uri_parsing() {
        assert_eq!(address_of("sip:a@10.0.0.3:5070;transport=udp"), Some(C));
        assert_eq!(address_of("sip:10.0.0.1"), Some(A));
        assert_eq!(address_of("sip:a@example.com"), None);
        assert_eq!(uri_of("\"x <y>\" <sip:a@b;p>;tag=1"), "sip:a@b;p");
        assert_eq!(tag_of("sip:a@b;tag=1"), Some("1"));
        assert_eq!(tag_of("<sip:a@b;tag=no>"), None);
    }

    #[test]
    fn hold_by_the_peer_does_not_trigger_another_call() {
        let mut net = Net::new(|_| false);
        net.run(100);
        let dialog = net.a.dialogs.iter().flatten().next().unwrap();
        let (local, remote, call_id) = (&dialog.local, &dialog.remote, &dialog.call_id);
        let body = offer("inactive");
        let hold = std::format!(
            "INVITE sip:bridge@10.0.0.1 SIP/2.0\r\nVia: SIP/2.0/UDP 10.0.0.2:5060;branch=z9hG4bKh\r\n\
             From: {remote}\r\nTo: {local}\r\nCall-ID: {call_id}\r\nCSeq: 1000 INVITE\r\n\
             Contact: <sip:bridge@10.0.0.2>\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let ok = net.a.receive(hold.as_bytes(), B, net.now, None).unwrap();
        assert!(ok.text.starts_with("SIP/2.0 200"));
        let ack = hold
            .replace("INVITE", "ACK")
            .replace(&body, "")
            .replace(&std::format!("Length: {}", body.len()), "Length: 0");
        net.a.receive(ack.as_bytes(), B, net.now, None);
        assert_eq!(net.a.media().receive, None);
        net.run(60_000);
        assert_eq!(net.count("INVITE"), 1);
    }

    #[test]
    fn long_tags_work_and_unusable_ones_fail_promptly() {
        for (len, connects) in [(200, true), (600, false)] {
            let mut a = agent(A, Some("sip:x@10.0.0.2"));
            let invite = a.poll(0, None).unwrap();
            let ok = invite.text.replace("INVITE sip:x@10.0.0.2 SIP/2.0", "SIP/2.0 200 OK").replace(
                "To: <sip:x@10.0.0.2>",
                &std::format!("To: <sip:x@10.0.0.2>;tag={}", "t".repeat(len)),
            );
            let ack = a.receive(ok.as_bytes(), B, 0, None);
            assert_eq!(ack.is_some_and(|o| o.text.starts_with("ACK ")), connects);
            assert_eq!(a.take_call_failure(), if connects { None } else { Some(513) });
            assert_eq!(a.media().receive.is_some(), connects);
        }
    }

    #[test]
    fn silent_peer_is_dropped_and_called_again_unless_audio_arrives() {
        let mut net = Net::new(|_| false);
        net.run(100);
        // 相手はOPTIONSに一度も応答しないが、音声は届いている
        let mut poll = |from: u64, to: u64, audio: bool| {
            let mut sent = std::vec::Vec::new();
            for now in (from..to).step_by(50) {
                if audio {
                    net.a.media_received(now);
                }
                while let Some(out) = net.a.poll(now, None) {
                    sent.push(out.text.split(' ').next().unwrap().to_string());
                }
            }
            (sent, net.a.media().receive.is_some())
        };
        let (sent, connected) = poll(200, 1_000_000, true);
        assert!(connected && sent.iter().all(|m| m == "OPTIONS"));
        let (sent, connected) = poll(1_000_000, 1_400_000, false);
        assert!(!connected);
        assert!(sent.contains(&"BYE".to_string()) && sent.contains(&"INVITE".to_string()));
    }

    fn with_body(message: &str, edit: impl Fn(&str) -> std::string::String) -> std::string::String {
        let (head, body) = message.split_once("\r\n\r\n").unwrap();
        let body = edit(body);
        let old = head.lines().find(|l| l.starts_with("Content-Length")).unwrap();
        std::format!("{}\r\n\r\n{body}", head.replace(old, &std::format!("Content-Length: {}", body.len())))
    }

    /// 発信し、相手の200までを得る。
    fn call_and_answer(
        net: &mut Net<impl FnMut(&str) -> bool>,
    ) -> (std::string::String, std::string::String) {
        let invite = net.a.poll(0, None).unwrap();
        let ok = net.b.receive(invite.text.as_bytes(), net.a.settings.local, 0, None).unwrap();
        (invite.text.to_string(), ok.text.to_string())
    }

    #[test]
    fn answer_that_rejects_the_audio_ends_the_call() {
        let mut net = Net::new(|_| false);
        let (_, ok) = call_and_answer(&mut net);
        let refused = with_body(&ok, |b| b.replace("m=audio 5004", "m=audio 0"));
        let peer = net.b.settings.local;
        assert!(net.a.receive(refused.as_bytes(), peer, 0, None).unwrap().text.starts_with("ACK "));
        assert_eq!(net.a.media(), Media::default());
        assert!(net.a.poll(1, None).unwrap().text.starts_with("BYE "));
        assert_eq!(net.a.take_call_failure(), Some(488));
    }

    #[test]
    fn offer_with_video_is_answered_for_both() {
        let mut net = Net::new(|_| false);
        let invite = net.a.poll(0, None).unwrap();
        let offer = with_body(&invite.text, |b| b.replace("m=audio", "m=video 6000 RTP/AVP 31\r\nm=audio"));
        let ok = net.b.receive(offer.as_bytes(), net.a.settings.local, 0, None).unwrap().text;
        assert!(ok.starts_with("SIP/2.0 200"));
        assert!(ok.contains("m=video 0 RTP/AVP 31\r\nm=audio 5004 "), "{ok}");
    }

    /// 呼び出し中のまま時間切れになり、CANCELを送ったところまで進める。
    fn cancelled(net: &mut Net<impl FnMut(&str) -> bool>) -> std::string::String {
        let (invite, ok) = call_and_answer(net);
        let peer = net.b.settings.local;
        let ringing = ok.replace("200 OK", "180 Ringing");
        assert!(net.a.receive(ringing.as_bytes(), peer, 0, None).is_none());
        assert!(net.a.poll(RINGING_MS - 1, None).is_none());
        let cancel = net.a.poll(RINGING_MS, None).unwrap().text;
        assert!(cancel.starts_with("CANCEL ") && cancel.contains("CSeq: 1 CANCEL"));
        let via = |t: &str| t.lines().find(|l| l.starts_with("Via:")).unwrap().to_string();
        assert_eq!(via(&cancel), via(&invite));
        assert_eq!(net.a.take_call_failure(), Some(408));
        // 取り消しへの応答を受けたら、再送しない
        let accepted = ok.replace("CSeq: 1 INVITE", "CSeq: 1 CANCEL");
        assert!(net.a.receive(accepted.as_bytes(), peer, RINGING_MS, None).is_none());
        assert!(net.a.poll(RINGING_MS + 5_000, None).is_none());
        ok
    }

    #[test]
    fn unanswered_call_is_cancelled() {
        let mut net = Net::new(|_| false);
        let ok = cancelled(&mut net);
        let terminated = ok.replace("200 OK", "487 Request Terminated");
        let ack = net.a.receive(terminated.as_bytes(), net.b.settings.local, RINGING_MS, None).unwrap();
        assert!(ack.text.starts_with("ACK "));
        assert!(net.a.is_idle());
        assert_eq!(net.a.take_call_failure(), None);
        assert!(net.a.poll(RINGING_MS + RETRY_MS, None).unwrap().text.starts_with("INVITE "));
    }

    #[test]
    fn answer_that_crosses_the_cancel_is_hung_up() {
        let mut net = Net::new(|_| false);
        let ok = cancelled(&mut net);
        let ack = net.a.receive(ok.as_bytes(), net.b.settings.local, RINGING_MS, None).unwrap();
        assert!(ack.text.starts_with("ACK "));
        assert_eq!(net.a.media(), Media::default());
        assert!(net.a.poll(RINGING_MS, None).unwrap().text.starts_with("BYE "));
    }

    #[test]
    fn closing_hangs_up_and_refuses_new_calls() {
        let mut net = Net::new(|_| false);
        net.run(100);
        assert!(net.a.media().receive.is_some() && !net.a.is_idle());
        net.a.close();
        let bye = net.a.poll(200, None).unwrap();
        assert!(bye.text.starts_with("BYE "));
        assert_eq!(net.a.media(), Media::default());
        let ok = net.b.receive(bye.text.as_bytes(), net.a.settings.local, 200, None).unwrap();
        net.a.receive(ok.text.as_bytes(), net.b.settings.local, 200, None);
        assert!(net.a.is_idle());
        assert!(net.a.poll(1_000_000, None).is_none());
    }
}
