//! PTPv2（IEEE 1588-2008）のスレーブとマスター。UDP/IPv4、E2E遅延測定、AES67メディアプロファイル向け。
//!
//! 時刻はすべて、PTPエポックからのナノ秒を `i64` で表す（2262年まで表現可能）。

use heapless::Vec;

use crate::udp_frame::{PTP_EVENT_PORT, PTP_GENERAL_PORT};

const HEADER_LEN: usize = 34;
/// Sync、Delay_Req、Follow_Upの長さ。最も短いメッセージでもある。
const BASIC_LEN: usize = 44;
const DELAY_RESP_LEN: usize = 54;
const ANNOUNCE_LEN: usize = 64;

const SYNC: u8 = 0x0;
const DELAY_REQ: u8 = 0x1;
const FOLLOW_UP: u8 = 0x8;
const DELAY_RESP: u8 = 0x9;
const ANNOUNCE: u8 = 0xb;

const FLAG_ALTERNATE_MASTER: u8 = 0x01;
const FLAG_TWO_STEP: u8 = 0x02;

// AES67メディアプロファイルの既定の送信間隔。秒の2を底とする対数
const LOG_SYNC: i8 = -3;
const LOG_ANNOUNCE: i8 = 1;
const LOG_DELAY_REQ: i8 = 0;
/// マスターになる前に、他のマスターを待つ時間（Announce 3回分）
const LISTEN_MS: u64 = 6000;
/// 優先度の低いマスターから引き継ぐ前に、同期を保つ時間
const SETTLE_MS: u64 = 10_000;
/// 優先度の低いマスターに同期できないとき、あきらめて引き継ぐまでの時間
const GIVE_UP_MS: u64 = 60_000;

pub type ClockIdentity = [u8; 8];
type PortIdentity = [u8; 10];

/// MACアドレスからクロックIDを作る（EUI-64形式）。
pub const fn clock_identity(mac: [u8; 6]) -> ClockIdentity {
    [mac[0], mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]]
}

/// 本機がマスターになる条件。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MasterMode {
    /// 常に他のマスターに従う。
    Off,
    /// 他にマスターがいなければマスターになる。
    Auto,
    /// 一般的な機器より高い優先度でマスターになる。
    Prefer,
}

impl MasterMode {
    /// 他機器の既定値は128で、小さいほど優先される。
    const fn priority1(self) -> Option<u8> {
        match self {
            Self::Off => None,
            Self::Auto => Some(250),
            Self::Prefer => Some(100),
        }
    }
}

/// 送信するPTPメッセージ
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// 送信元と宛先に使うUDPポート
    pub port: u16,
    pub data: Vec<u8, ANNOUNCE_LEN>,
}

/// マスターの優劣。先に並ぶ要素ほど優先され、小さいほど良い。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Dataset {
    priority1: u8,
    class: u8,
    accuracy: u8,
    variance: u16,
    priority2: u8,
    grandmaster: ClockIdentity,
    steps_removed: u16,
    port: PortIdentity,
}

#[derive(Clone, Copy, Debug)]
struct Master {
    dataset: Dataset,
    expires_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct PendingSync {
    sequence: u16,
    t2: i64,
    correction: i64,
}

#[derive(Clone, Copy, Debug)]
struct PendingDelay {
    sequence: u16,
    t3: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// マスターが決まった、または切り替わった
    MasterSelected(ClockIdentity),
    /// マスターからのAnnounceが途絶えた
    MasterLost,
    /// 本機がマスターになった
    BecameMaster,
    /// `ローカル時刻 - マスター時刻`。`local` は測定時のローカル時刻
    Offset { offset: i64, local: i64 },
}

/// 1つのネットワークポートの状態機械。
///
/// マスター選択は、本機と受信したAnnounceのうち最良のものに従う簡易版。スレーブとしては
/// マスターとの時刻差を求め、マスターとしてはローカル時計の時刻を配る。
#[derive(Debug)]
pub struct Port {
    port: PortIdentity,
    domain: u8,
    /// マスターとしての本機。`None` ならマスターにならない。
    own: Option<Dataset>,
    is_master: bool,
    /// この時刻まで他のマスターを待つ。
    listen_until_ms: Option<u64>,
    /// 今のマスターに従い始めた時刻
    followed_since_ms: u64,
    /// 今のマスターに同期し続けている期間の始まり
    locked_since_ms: Option<u64>,
    sync_sequence: u16,
    next_sync_ms: u64,
    announce_sequence: u16,
    next_announce_ms: u64,
    /// 送信待ちのDelay_Resp
    response: Option<Message>,
    /// 従っている他のマスター
    master: Option<Master>,
    sync: Option<PendingSync>,
    delay: Option<PendingDelay>,
    /// 直近の `t2 - t1`（補正込み）
    master_to_slave: Option<i64>,
    path_delay: Option<i64>,
    delay_sequence: u16,
    next_delay_ms: u64,
    delay_interval_ms: u64,
}

impl Port {
    pub fn new(identity: ClockIdentity, domain: u8, mode: MasterMode) -> Self {
        let mut port = [0; 10];
        port[..8].copy_from_slice(&identity);
        port[9] = 1;
        let own = mode.priority1().map(|priority1| Dataset {
            priority1,
            class: 248,       // 外部の基準を持たない一般的な時計
            accuracy: 0xfe,   // 不明
            variance: 0xffff, // 不明
            priority2: 128,
            grandmaster: identity,
            steps_removed: 0,
            port,
        });
        Self {
            port,
            domain,
            own,
            is_master: false,
            listen_until_ms: None,
            followed_since_ms: 0,
            locked_since_ms: None,
            sync_sequence: 0,
            next_sync_ms: 0,
            announce_sequence: 0,
            next_announce_ms: 0,
            response: None,
            master: None,
            sync: None,
            delay: None,
            master_to_slave: None,
            path_delay: None,
            delay_sequence: 0,
            next_delay_ms: 0,
            delay_interval_ms: 1000,
        }
    }

    /// 基準にしている時計。本機がマスターなら本機自身。
    pub fn grandmaster(&self) -> Option<ClockIdentity> {
        let own = self.own.filter(|_| self.is_master);
        own.or(self.master.map(|m| m.dataset)).map(|d| d.grandmaster)
    }

    pub fn is_master(&self) -> bool {
        self.is_master
    }

    /// 片道遅延 [ns]
    pub fn path_delay(&self) -> Option<i64> {
        self.path_delay
    }

    /// ローカル時計を飛ばした後に呼ぶ。古い時刻が混ざった測定を捨てる。
    pub fn clock_stepped(&mut self) {
        self.sync = None;
        self.delay = None;
        self.master_to_slave = None;
    }

    /// 受信したPTPメッセージを処理する。`rx_time` はハードウェアによる受信時刻。
    pub fn receive(&mut self, msg: &[u8], rx_time: Option<i64>, now_ms: u64) -> Option<Event> {
        let len = u16::from_be_bytes([*msg.get(2)?, *msg.get(3)?]) as usize;
        let msg = msg.get(..len)?;
        if msg.len() < BASIC_LEN || msg[1] & 0x0f != 2 || msg[4] != self.domain {
            return None;
        }
        let source: PortIdentity = array(msg, 20);
        if source[..8] == self.port[..8] {
            return None;
        }
        let kind = msg[0] & 0x0f;
        if kind == ANNOUNCE {
            return self.announce(msg, source, now_ms);
        }
        if kind == DELAY_REQ {
            if self.is_master
                && let Some(time) = rx_time
            {
                self.response = Some(self.delay_response(msg, time));
            }
            return None;
        }
        if self.master?.dataset.port != source {
            return None;
        }
        let sequence = u16::from_be_bytes(array(msg, 30));
        // 1/65536 ns単位の補正値
        let correction = i64::from_be_bytes(array(msg, 8)) >> 16;
        let time = timestamp(msg);
        match kind {
            SYNC => {
                let t2 = rx_time?;
                if msg[6] & FLAG_TWO_STEP != 0 {
                    self.sync = Some(PendingSync { sequence, t2, correction });
                    None
                } else {
                    self.sync = None;
                    self.measure(time?, t2, correction)
                }
            }
            FOLLOW_UP => {
                let sync = self.sync.filter(|s| s.sequence == sequence)?;
                self.sync = None;
                self.measure(time?, sync.t2, sync.correction.checked_add(correction)?)
            }
            DELAY_RESP => {
                if msg.len() < DELAY_RESP_LEN || array::<10>(msg, 44) != self.port {
                    return None;
                }
                let pending = self.delay.filter(|d| d.sequence == sequence)?;
                let t3 = pending.t3?;
                self.delay = None;
                self.delay_interval_ms = interval_ms(msg[33]).clamp(1000, 32_000);
                let slave_to_master = time?.checked_sub(correction)?.checked_sub(t3)?;
                let sample = self.master_to_slave?.checked_add(slave_to_master)? / 2;
                // 時計を合わせる途中では負になり得るので使わない
                if sample >= 0 {
                    self.path_delay = Some(match self.path_delay {
                        Some(delay) => delay + (sample - delay) / 8,
                        None => sample,
                    });
                }
                None
            }
            _ => None,
        }
    }

    fn announce(&mut self, msg: &[u8], port: PortIdentity, now_ms: u64) -> Option<Event> {
        if msg.len() < ANNOUNCE_LEN || msg[6] & FLAG_ALTERNATE_MASTER != 0 {
            return None;
        }
        let dataset = Dataset {
            priority1: msg[47],
            class: msg[48],
            accuracy: msg[49],
            variance: u16::from_be_bytes(array(msg, 50)),
            priority2: msg[52],
            grandmaster: array(msg, 53),
            steps_removed: u16::from_be_bytes(array(msg, 61)),
            port,
        };
        if dataset.steps_removed >= 255 {
            return None;
        }
        // 本機のほうが優先されるなら従わない。ただし、まだマスターでない間は一度同期し、
        // 時刻を飛ばさずに引き継ぐ（`check_timeout`）。
        if self.is_master && self.own.is_some_and(|own| own < dataset) {
            return None;
        }
        let expires_ms = now_ms + (interval_ms(msg[33]) * 3).clamp(3000, 48_000);
        let previous = self.master;
        if previous.is_some_and(|m| m.dataset.port != port && m.dataset <= dataset) {
            return None;
        }
        self.master = Some(Master { dataset, expires_ms });
        self.is_master = false;
        self.response = None;
        match previous {
            Some(m) if m.dataset.port == port && m.dataset.grandmaster == dataset.grandmaster => None,
            _ => {
                self.clock_stepped();
                self.path_delay = None;
                self.followed_since_ms = now_ms;
                self.locked_since_ms = None;
                Some(Event::MasterSelected(dataset.grandmaster))
            }
        }
    }

    fn measure(&mut self, t1: i64, t2: i64, correction: i64) -> Option<Event> {
        let master_to_slave = t2.checked_sub(t1.checked_add(correction)?)?;
        self.master_to_slave = Some(master_to_slave);
        let offset = master_to_slave.checked_sub(self.path_delay.unwrap_or(0))?;
        Some(Event::Offset { offset, local: t2 })
    }

    /// マスターの途絶と、本機がマスターになる時期を調べる。定期的に呼ぶ。
    ///
    /// `locked` は、ローカル時計がマスターに同期しているか。
    pub fn check_timeout(&mut self, now_ms: u64, locked: bool) -> Option<Event> {
        if let Some(master) = self.master {
            if now_ms >= master.expires_ms {
                return Some(self.lose_master(now_ms));
            }
            let since = locked.then(|| self.locked_since_ms.unwrap_or(now_ms));
            self.locked_since_ms = since;
            let settled = since.is_some_and(|since| now_ms >= since + SETTLE_MS);
            let ready = settled || now_ms >= self.followed_since_ms + GIVE_UP_MS;
            if !ready || self.own.is_none_or(|own| own > master.dataset) {
                return None;
            }
            self.lose_master(now_ms);
            return Some(self.become_master(now_ms));
        }
        if self.own.is_none() || self.is_master {
            return None;
        }
        if now_ms < *self.listen_until_ms.get_or_insert(now_ms + LISTEN_MS) {
            return None;
        }
        Some(self.become_master(now_ms))
    }

    fn become_master(&mut self, now_ms: u64) -> Event {
        self.is_master = true;
        (self.next_sync_ms, self.next_announce_ms) = (now_ms, now_ms);
        Event::BecameMaster
    }

    fn lose_master(&mut self, now_ms: u64) -> Event {
        self.master = None;
        self.listen_until_ms = Some(now_ms + LISTEN_MS);
        self.clock_stepped();
        self.path_delay = None;
        Event::MasterLost
    }

    /// 送信すべきメッセージがあれば返す。定期的に、またメッセージを受信するたびに、`None` になるまで呼ぶ。
    pub fn next_message(&mut self, now_ms: u64) -> Option<Message> {
        if !self.is_master {
            return self.delay_request(now_ms);
        }
        if let Some(response) = self.response.take() {
            return Some(response);
        }
        if now_ms >= self.next_announce_ms {
            self.next_announce_ms = next_time(self.next_announce_ms, LOG_ANNOUNCE, now_ms);
            self.announce_sequence = self.announce_sequence.wrapping_add(1);
            return self.own_announce();
        }
        if now_ms >= self.next_sync_ms {
            self.next_sync_ms = next_time(self.next_sync_ms, LOG_SYNC, now_ms);
            self.sync_sequence = self.sync_sequence.wrapping_add(1);
            let mut msg = self.message(SYNC, BASIC_LEN, self.sync_sequence, 0, LOG_SYNC);
            msg.data[6] = FLAG_TWO_STEP;
            return Some(msg);
        }
        None
    }

    /// イベントメッセージの、ハードウェアによる送信時刻を伝える。続けて送るメッセージがあれば返す。
    pub fn sent(&mut self, (kind, sequence): MessageId, time: i64) -> Option<Message> {
        match kind {
            SYNC if self.is_master && sequence == self.sync_sequence => {
                Some(self.message(FOLLOW_UP, BASIC_LEN, sequence, time, LOG_SYNC))
            }
            DELAY_REQ => {
                if let Some(delay) = self.delay.as_mut().filter(|d| d.sequence == sequence) {
                    delay.t3 = Some(time);
                }
                None
            }
            _ => None,
        }
    }

    fn message(&self, kind: u8, len: usize, sequence: u16, time: i64, log_interval: i8) -> Message {
        let mut data = Vec::new();
        let _ = data.resize(len, 0);
        data[0] = kind;
        data[1] = 2;
        data[3] = len as u8;
        data[4] = self.domain;
        data[20..30].copy_from_slice(&self.port);
        data[30..32].copy_from_slice(&sequence.to_be_bytes());
        let (control, port) = match kind {
            SYNC => (0, PTP_EVENT_PORT),
            DELAY_REQ => (1, PTP_EVENT_PORT),
            FOLLOW_UP => (2, PTP_GENERAL_PORT),
            DELAY_RESP => (3, PTP_GENERAL_PORT),
            _ => (5, PTP_GENERAL_PORT),
        };
        data[32] = control;
        data[33] = log_interval as u8;
        let seconds = time.div_euclid(1_000_000_000) as u64;
        let nanos = time.rem_euclid(1_000_000_000) as u32;
        data[34..40].copy_from_slice(&seconds.to_be_bytes()[2..]);
        data[40..44].copy_from_slice(&nanos.to_be_bytes());
        Message { port, data }
    }

    /// 本機のAnnounce。実時刻ではないので、ptpTimescaleなどのフラグは立てない。
    fn own_announce(&self) -> Option<Message> {
        let own = self.own?;
        let mut msg = self.message(ANNOUNCE, ANNOUNCE_LEN, self.announce_sequence, 0, LOG_ANNOUNCE);
        msg.data[45] = 37; // UTCとの差 [秒]。有効フラグは立てないので参考値
        msg.data[47] = own.priority1;
        msg.data[48] = own.class;
        msg.data[49] = own.accuracy;
        msg.data[50..52].copy_from_slice(&own.variance.to_be_bytes());
        msg.data[52] = own.priority2;
        msg.data[53..61].copy_from_slice(&own.grandmaster);
        msg.data[63] = 0xa0; // 内蔵発振器
        Some(msg)
    }

    fn delay_response(&self, request: &[u8], time: i64) -> Message {
        let sequence = u16::from_be_bytes(array(request, 30));
        let mut msg = self.message(DELAY_RESP, DELAY_RESP_LEN, sequence, time, LOG_DELAY_REQ);
        // 経路上で加わった補正と、要求元のIDを写す。
        msg.data[8..16].copy_from_slice(&request[8..16]);
        msg.data[44..54].copy_from_slice(&request[20..30]);
        msg
    }

    fn delay_request(&mut self, now_ms: u64) -> Option<Message> {
        self.master_to_slave?;
        if now_ms < self.next_delay_ms {
            return None;
        }
        self.next_delay_ms = now_ms + self.delay_interval_ms;
        self.delay_sequence = self.delay_sequence.wrapping_add(1);
        self.delay = Some(PendingDelay { sequence: self.delay_sequence, t3: None });
        Some(self.message(DELAY_REQ, BASIC_LEN, self.delay_sequence, 0, 0x7f))
    }
}

/// メッセージの種類とシーケンス番号
pub type MessageId = (u8, u16);

/// 送信時刻との対応付けに使う番号を読む。
pub fn message_id(msg: &[u8]) -> Option<MessageId> {
    (msg.len() >= HEADER_LEN).then(|| (msg[0] & 0x0f, u16::from_be_bytes(array(msg, 30))))
}

/// 次の送信時刻。大きく遅れたときは、まとめて送らずに間隔を取り直す。
fn next_time(previous: u64, log_interval: i8, now_ms: u64) -> u64 {
    let interval = interval_ms(log_interval as u8);
    let next = previous + interval;
    if next <= now_ms { now_ms + interval } else { next }
}

fn array<const N: usize>(msg: &[u8], at: usize) -> [u8; N] {
    let mut out = [0; N];
    out.copy_from_slice(&msg[at..at + N]);
    out
}

fn timestamp(msg: &[u8]) -> Option<i64> {
    let high = u16::from_be_bytes(array(msg, 34)) as i64;
    let low = u32::from_be_bytes(array(msg, 36)) as i64;
    let nanos = u32::from_be_bytes(array(msg, 40)) as i64;
    if nanos >= 1_000_000_000 {
        return None;
    }
    (high << 32 | low).checked_mul(1_000_000_000)?.checked_add(nanos)
}

fn interval_ms(log: u8) -> u64 {
    match log as i8 {
        log @ 0..=10 => 1000 << log,
        log @ -10..=-1 => 1000 >> -log,
        _ => 1000,
    }
}

/// ローカル時計への操作。
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClockAction {
    None,
    /// 時刻を `ns` だけ進め、周波数補正を `ppb` にする
    Step {
        ns: i64,
        ppb: f64,
    },
    /// 周波数補正を `ppb` にする
    Slew {
        ppb: f64,
    },
}

const MAX_PPB: f64 = 500_000.0;
/// これを超える時刻差は、続いた場合に時刻を合わせ直す [ns]
const STEP_THRESHOLD: i64 = 100_000;
/// 同期とみなす時刻差 [ns]。約1サンプル（48 kHz）に当たる。
///
/// PTP非対応スイッチでは個々の測定が数µs揺らぐが、制御後の時計の誤差はそれより十分小さい。
const LOCK_THRESHOLD: i64 = 20_000;
/// 同期・非同期の判定を変えるのに必要な連続回数
const LOCK_COUNT: u8 = 8;
const OUTLIER_LIMIT: u8 = 3;

/// 時刻差からローカル時計の周波数を決めるPI制御。
#[derive(Clone, Debug, Default)]
pub struct ClockServo {
    first: Option<(i64, i64)>,
    last_local: Option<i64>,
    integral: f64,
    locked: bool,
    /// 現在の判定と食い違う測定が続いた回数
    contrary: u8,
    outliers: u8,
}

impl ClockServo {
    /// ローカル時計がマスターに追従しているか。
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    /// 同期をやり直す。周波数補正の推定値は保つ。
    ///
    /// 次の周波数測定は推定値だけを適用した状態を前提とするので、返した操作を必ず時計に反映する。
    #[must_use]
    pub fn restart(&mut self) -> ClockAction {
        *self = Self { integral: self.integral, ..Self::default() };
        ClockAction::Slew { ppb: self.integral }
    }

    pub fn update(&mut self, offset: i64, local: i64) -> ClockAction {
        let Some(last) = self.last_local else {
            let Some((offset0, local0)) = self.first else {
                self.first = Some((offset, local));
                return ClockAction::None;
            };
            // 周波数差を十分な精度で測れるまで待つ
            let elapsed = local - local0;
            if elapsed < 900_000_000 {
                if elapsed <= 0 {
                    self.first = Some((offset, local));
                }
                return ClockAction::None;
            }
            let drift = (offset - offset0) as f64 / elapsed as f64 * 1e9;
            self.integral = (self.integral - drift).clamp(-MAX_PPB, MAX_PPB);
            self.last_local = Some(local - offset);
            return ClockAction::Step { ns: -offset, ppb: self.integral };
        };

        if offset.abs() > STEP_THRESHOLD {
            self.outliers += 1;
            if self.outliers >= OUTLIER_LIMIT {
                let action = self.restart();
                self.first = Some((offset, local));
                return action;
            }
            return ClockAction::None;
        }
        self.outliers = 0;
        if (offset.abs() < LOCK_THRESHOLD) == self.locked {
            self.contrary = 0;
        } else {
            self.contrary += 1;
            if self.contrary >= LOCK_COUNT {
                self.locked = !self.locked;
                self.contrary = 0;
            }
        }

        let dt = ((local - last) as f64 * 1e-9).clamp(0.0, 2.0);
        self.last_local = Some(local);
        self.integral = (self.integral - 0.3 * offset as f64 * dt).clamp(-MAX_PPB, MAX_PPB);
        let kp = if dt > 1.0 { 0.7 / dt } else { 0.7 };
        ClockAction::Slew { ppb: (self.integral - kp * offset as f64).clamp(-MAX_PPB, MAX_PPB) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const GM: ClockIdentity = [1; 8];
    const ME: ClockIdentity = [9; 8];
    const EPOCH: i64 = 1_790_000_000_000_000_000;

    fn message(kind: u8, len: usize, id: ClockIdentity, seq: u16, time: i64) -> Vec<u8> {
        let mut m = std::vec![0; len];
        m[0] = kind;
        m[1] = 2;
        m[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        m[20..28].copy_from_slice(&id);
        m[29] = 1;
        m[30..32].copy_from_slice(&seq.to_be_bytes());
        let secs = (time / 1_000_000_000) as u64;
        m[34..40].copy_from_slice(&secs.to_be_bytes()[2..]);
        m[40..44].copy_from_slice(&((time % 1_000_000_000) as u32).to_be_bytes());
        m
    }

    fn announce(id: ClockIdentity, priority1: u8) -> Vec<u8> {
        let mut m = message(ANNOUNCE, 64, id, 0, 0);
        m[47] = priority1;
        m[53..61].copy_from_slice(&id);
        m
    }

    fn with_master() -> Port {
        let mut port = Port::new(ME, 0, MasterMode::Off);
        assert_eq!(port.receive(&announce(GM, 128), None, 0), Some(Event::MasterSelected(GM)));
        port
    }

    #[test]
    fn two_step_offset_and_delay() {
        let mut port = with_master();
        let (offset, delay) = (5_000, 700);

        let mut sync = message(SYNC, 44, GM, 1, 0);
        sync[6] = FLAG_TWO_STEP;
        sync[8..16].copy_from_slice(&(100i64 << 16).to_be_bytes()); // 経路上の補正100 ns
        assert_eq!(port.receive(&sync, Some(EPOCH + offset + delay + 100), 0), None);
        let follow = message(FOLLOW_UP, 44, GM, 1, EPOCH);
        let local = EPOCH + offset + delay + 100;
        assert_eq!(port.receive(&follow, None, 0), Some(Event::Offset { offset: 5_700, local }));

        let request = port.next_message(0).unwrap().data;
        assert_eq!(port.next_message(500), None);
        let seq = message_id(&request).unwrap();
        assert_eq!(port.sent(seq, EPOCH + offset), None);
        let mut response = message(DELAY_RESP, 54, GM, seq.1, EPOCH + delay);
        response[44..54].copy_from_slice(&request[20..30]);
        port.receive(&response, None, 0);
        assert_eq!(port.path_delay(), Some(700));

        let sync = message(SYNC, 44, GM, 2, EPOCH);
        let local = EPOCH + offset + delay;
        assert_eq!(port.receive(&sync, Some(local), 0), Some(Event::Offset { offset, local }));
    }

    #[test]
    fn best_master_wins_and_times_out() {
        let mut port = with_master();
        let better = [2; 8];
        assert_eq!(port.receive(&announce([3; 8], 200), None, 0), None);
        assert_eq!(port.receive(&announce(better, 10), None, 0), Some(Event::MasterSelected(better)));
        assert_eq!(port.receive(&announce(GM, 128), None, 0), None);
        assert_eq!(port.check_timeout(2999, false), None);
        assert_eq!(port.check_timeout(3000, false), Some(Event::MasterLost));
        assert_eq!(port.grandmaster(), None);
        assert_eq!(port.receive(&announce(GM, 128), None, 3001), Some(Event::MasterSelected(GM)));
    }

    #[test]
    fn ignores_other_domains_masters_and_mismatched_sequences() {
        let mut port = with_master();
        let mut other_domain = message(SYNC, 44, GM, 1, EPOCH);
        other_domain[4] = 5;
        assert_eq!(port.receive(&other_domain, Some(EPOCH), 0), None);
        assert_eq!(port.receive(&message(SYNC, 44, [7; 8], 1, EPOCH), Some(EPOCH), 0), None);
        assert_eq!(port.receive(&message(SYNC, 44, GM, 1, EPOCH), None, 0), None);
        assert_eq!(port.receive(&message(FOLLOW_UP, 44, GM, 9, EPOCH), None, 0), None);
    }

    #[test]
    fn malformed_messages_do_not_panic() {
        let mut master = Port::new(ME, 0, MasterMode::Auto);
        master.check_timeout(0, false);
        assert_eq!(master.check_timeout(LISTEN_MS, false), Some(Event::BecameMaster));
        for mut port in [with_master(), master] {
            for kind in 0..16 {
                let full = message(kind, 64, GM, 1, i64::MAX);
                for len in 0..64 {
                    port.receive(&full[..len], Some(EPOCH), 0);
                    let mut short = full.clone();
                    short[2..4].copy_from_slice(&(len as u16).to_be_bytes());
                    port.receive(&short, Some(i64::MIN), 0);
                }
                let mut extreme = full.clone();
                extreme[8..16].copy_from_slice(&i64::MIN.to_be_bytes());
                extreme[34..40].fill(0xff);
                port.receive(&extreme, Some(i64::MIN), 0);
                port.next_message(0);
            }
        }
    }

    /// 周波数のずれた時計を模擬し、閉ループで収束を確かめる。
    fn simulate(drift_ppb: f64, interval_ns: i64) {
        let mut servo = ClockServo::default();
        let mut local_error = 123_456_789.0;
        let mut ppb = 0.0;
        let mut steps = 0;
        for i in 1..(120_000_000_000 / interval_ns) {
            let master = EPOCH + i * interval_ns;
            local_error += (drift_ppb + ppb) * interval_ns as f64 * 1e-9;
            let noise = if i % 2 == 0 { 40 } else { -40 };
            let offset = local_error as i64 + noise;
            match servo.update(offset, master + offset) {
                ClockAction::None => {}
                ClockAction::Slew { ppb: p } => ppb = p,
                ClockAction::Step { ns, ppb: p } => {
                    local_error += ns as f64;
                    ppb = p;
                    steps += 1;
                }
            }
            if i * interval_ns > 60_000_000_000 {
                assert!(servo.is_locked(), "drift={drift_ppb} interval={interval_ns}");
                assert!(local_error.abs() < 150.0, "error={local_error}");
            }
        }
        assert_eq!(steps, 1);
    }

    #[test]
    fn servo_converges() {
        for drift in [-100_000.0, 0.0, 25_000.0, 100_000.0] {
            for interval in [125_000_000, 1_000_000_000, 2_000_000_000] {
                simulate(drift, interval);
            }
        }
    }

    #[test]
    fn single_outlier_is_ignored_but_a_real_jump_restarts() {
        let mut servo = ClockServo::default();
        servo.update(0, 0);
        assert!(matches!(servo.update(0, 1_000_000_000), ClockAction::Step { .. }));
        for i in 2..12 {
            servo.update(0, i * 1_000_000_000);
        }
        assert!(servo.is_locked());
        assert_eq!(servo.update(5_000_000, 12_000_000_000), ClockAction::None);
        assert!(servo.is_locked());
        for i in 13..16 {
            servo.update(5_000_000, i * 1_000_000_000);
        }
        assert!(!servo.is_locked());
    }

    #[test]
    fn stays_locked_with_the_jitter_of_ordinary_switches() {
        for jitter in [1_000, 5_000, 10_000] {
            let mut servo = ClockServo::default();
            let (mut error, mut ppb, mut random) = (1e6, 0.0, 88_172_645_463_325_252u64);
            for i in 1..4800i64 {
                error += (20_000.0 + ppb) * 0.125;
                random ^= random << 13;
                random ^= random >> 7;
                random ^= random << 17;
                let offset = error as i64 + (random % (2 * jitter)) as i64 - jitter as i64;
                match servo.update(offset, EPOCH + i * 125_000_000 + offset) {
                    ClockAction::None => {}
                    ClockAction::Slew { ppb: p } => ppb = p,
                    ClockAction::Step { ns, ppb: p } => {
                        error += ns as f64;
                        ppb = p;
                    }
                }
                if i > 400 {
                    assert!(servo.is_locked(), "jitter={jitter} i={i}");
                    assert!(error.abs() < 6_000.0, "jitter={jitter} error={error}");
                }
            }
        }
    }

    #[test]
    fn persistent_error_unlocks() {
        let mut servo = ClockServo::default();
        for i in 0..20 {
            servo.update(0, i * 1_000_000_000);
        }
        assert!(servo.is_locked());
        for i in 20..28 {
            servo.update(50_000, i * 1_000_000_000);
        }
        assert!(!servo.is_locked());
    }

    #[test]
    fn restart_applies_the_estimate_it_keeps() {
        let mut servo = ClockServo::default();
        servo.update(0, 0);
        servo.update(0, 1_000_000_000);
        // 比例項を含む補正が適用されている状態からやり直す
        assert_eq!(servo.update(50_000, 2_000_000_000), ClockAction::Slew { ppb: -50_000.0 });
        let ClockAction::Slew { ppb } = servo.restart() else { panic!() };
        // 返された補正の下で時刻差が動かなければ、推定値も変わらない
        servo.update(0, 3_000_000_000);
        assert_eq!(servo.update(0, 4_000_000_000), ClockAction::Step { ns: 0, ppb });
    }

    /// 模擬ネットワーク上の1台。時計は `ppm` だけずれた速さで進む。
    struct Node {
        port: Port,
        servo: ClockServo,
        time: f64,
        drift_ppb: f64,
        ppb: f64,
        online: bool,
        steps: usize,
    }

    impl Node {
        fn new(id: u8, mode: MasterMode, start: f64, drift_ppb: f64) -> Self {
            let (port, servo) = (Port::new([id; 8], 0, mode), ClockServo::default());
            Self { port, servo, time: start, drift_ppb, ppb: 0.0, online: true, steps: 0 }
        }

        fn handle(&mut self, event: Option<Event>) {
            let action = match event {
                None => return,
                Some(Event::Offset { offset, local }) => self.servo.update(offset, local),
                Some(_) => self.servo.restart(),
            };
            match action {
                ClockAction::None => {}
                ClockAction::Slew { ppb } => self.ppb = ppb,
                ClockAction::Step { ns, ppb } => {
                    (self.time, self.ppb) = (self.time + ns as f64, ppb);
                    self.port.clock_stepped();
                    self.steps += 1;
                }
            }
        }
    }

    struct Network {
        nodes: Vec<Node>,
        now_ms: u64,
    }

    impl Network {
        const DELAY: i64 = 5_000;

        fn new(nodes: Vec<Node>) -> Self {
            Self { nodes, now_ms: 0 }
        }

        fn run(&mut self, seconds: u64) {
            let end = self.now_ms + seconds * 1000;
            while self.now_ms < end {
                self.now_ms += 5;
                for node in &mut self.nodes {
                    node.time += 5e6 * (1.0 + (node.drift_ppb + node.ppb) * 1e-9);
                }
                for i in 0..self.nodes.len() {
                    let event = {
                        let locked = self.nodes[i].servo.is_locked();
                        self.nodes[i].port.check_timeout(self.now_ms, locked)
                    };
                    self.nodes[i].handle(event);
                    self.flush(i);
                }
            }
        }

        fn flush(&mut self, i: usize) {
            while let Some(message) = self.nodes[i].port.next_message(self.now_ms) {
                let mut follow_up = None;
                if message.port == PTP_EVENT_PORT {
                    let id = message_id(&message.data).unwrap();
                    let time = self.nodes[i].time as i64;
                    follow_up = self.nodes[i].port.sent(id, time);
                }
                self.deliver(i, &message);
                if let Some(follow_up) = follow_up {
                    self.deliver(i, &follow_up);
                }
            }
        }

        fn deliver(&mut self, from: usize, message: &Message) {
            for to in 0..self.nodes.len() {
                if to == from || !self.nodes[from].online || !self.nodes[to].online {
                    continue;
                }
                let node = &mut self.nodes[to];
                let time = (message.port == PTP_EVENT_PORT).then_some(node.time as i64 + Self::DELAY);
                let event = node.port.receive(&message.data, time, self.now_ms);
                node.handle(event);
                self.flush(to);
            }
        }

        fn masters(&self) -> Vec<usize> {
            (0..self.nodes.len()).filter(|i| self.nodes[*i].port.is_master()).collect()
        }

        fn assert_follows(&self, follower: usize, master: usize) {
            let (f, m) = (&self.nodes[follower], &self.nodes[master]);
            assert!(f.servo.is_locked());
            assert_eq!(f.port.grandmaster(), m.port.grandmaster());
            assert!((f.time - m.time).abs() < 1000.0, "error={}", f.time - m.time);
            let delay = f.port.path_delay().unwrap();
            assert!((delay - Self::DELAY).abs() < 500, "delay={delay}");
        }
    }

    #[test]
    fn followers_lock_to_our_clock() {
        let mut net = Network::new(std::vec![
            Node::new(5, MasterMode::Auto, 0.0, 30_000.0),
            Node::new(1, MasterMode::Off, 9e15, -20_000.0),
            Node::new(2, MasterMode::Off, 7e12, 0.0),
        ]);
        net.run(5);
        assert!(net.masters().is_empty());
        net.run(60);
        assert_eq!(net.masters(), [0]);
        net.assert_follows(1, 0);
        net.assert_follows(2, 0);
        assert_eq!(net.nodes[0].steps, 0);
    }

    #[test]
    fn simultaneous_start_settles_on_one_master() {
        let mut net = Network::new(std::vec![
            Node::new(7, MasterMode::Auto, 0.0, 10_000.0),
            Node::new(3, MasterMode::Auto, 1e9, -10_000.0),
            Node::new(5, MasterMode::Auto, 2e9, 0.0),
        ]);
        net.run(60);
        assert_eq!(net.masters(), [1]);
        net.assert_follows(0, 1);
        net.assert_follows(2, 1);
    }

    #[test]
    fn yields_to_a_better_master_and_takes_over_when_it_leaves() {
        let mut net = Network::new(std::vec![
            Node::new(1, MasterMode::Auto, 0.0, 10_000.0),
            Node::new(9, MasterMode::Prefer, 1e15, -10_000.0),
            Node::new(2, MasterMode::Off, 0.0, 0.0),
        ]);
        net.nodes[1].online = false;
        net.run(20);
        assert_eq!(net.masters(), [0, 1]); // 1は切り離されているので、それぞれがマスター
        net.nodes[1].online = true;
        net.run(60);
        assert_eq!(net.masters(), [1]);
        net.assert_follows(0, 1);
        net.assert_follows(2, 1);

        // 引き継いだマスターは時刻を保つので、従う側の時計は飛ばない。
        let steps = net.nodes[2].steps;
        net.nodes[1].online = false;
        net.run(60);
        assert_eq!(net.masters(), [0, 1]);
        net.assert_follows(2, 0);
        assert!((net.nodes[2].time - net.nodes[1].time).abs() < 100_000.0);
        assert!(net.nodes[2].steps <= steps + 1);
    }

    #[test]
    fn off_never_becomes_master() {
        let mut net = Network::new(std::vec![Node::new(1, MasterMode::Off, 0.0, 0.0)]);
        net.run(60);
        assert!(net.masters().is_empty());
    }

    #[test]
    fn announce_describes_a_free_running_clock() {
        let mut port = Port::new(ME, 3, MasterMode::Auto);
        port.check_timeout(0, false);
        port.check_timeout(LISTEN_MS, false);
        let m = port.next_message(LISTEN_MS).unwrap();
        assert_eq!((m.port, m.data.len()), (PTP_GENERAL_PORT, 64));
        assert_eq!(m.data[..8], [ANNOUNCE, 2, 0, 64, 3, 0, 0, 0]);
        assert_eq!(m.data[44..53], [0, 37, 0, 250, 248, 0xfe, 0xff, 0xff, 128]);
        assert_eq!(m.data[53..61], ME);
        assert_eq!(m.data[61..], [0, 0, 0xa0]);
        let sync = port.next_message(LISTEN_MS).unwrap();
        assert_eq!((sync.port, sync.data[0], sync.data[6]), (PTP_EVENT_PORT, SYNC, FLAG_TWO_STEP));
        assert_eq!(port.next_message(LISTEN_MS), None);
        assert!(port.next_message(LISTEN_MS + 125).is_some());
    }

    #[test]
    fn preferred_master_takes_over_without_moving_the_time() {
        let mut net = Network::new(std::vec![
            Node::new(5, MasterMode::Auto, 1e15, 0.0),
            Node::new(1, MasterMode::Off, 0.0, 5_000.0),
        ]);
        net.run(60);
        net.nodes.push(Node::new(7, MasterMode::Prefer, 0.0, -20_000.0));
        let before = net.nodes[1].time;
        net.run(60);
        assert_eq!(net.masters(), [2]);
        net.assert_follows(0, 2);
        net.assert_follows(1, 2);
        let elapsed = net.nodes[1].time - before;
        assert!((elapsed - 60e9).abs() < 5e6, "elapsed={elapsed}");
    }

    #[test]
    fn takes_over_from_a_lesser_master_that_cannot_be_followed() {
        let mut port = Port::new(ME, 0, MasterMode::Prefer);
        for now in (0..GIVE_UP_MS).step_by(1000) {
            port.receive(&announce(GM, 128), None, now);
            assert_eq!(port.check_timeout(now, false), None);
        }
        assert_eq!(port.check_timeout(GIVE_UP_MS, false), Some(Event::BecameMaster));
        assert_eq!(port.receive(&announce(GM, 128), None, GIVE_UP_MS), None);
    }

    #[test]
    fn ignores_alternate_and_too_distant_masters() {
        let mut port = Port::new(ME, 0, MasterMode::Off);
        let mut alternate = announce(GM, 128);
        alternate[6] = FLAG_ALTERNATE_MASTER;
        assert_eq!(port.receive(&alternate, None, 0), None);
        let mut distant = announce(GM, 128);
        distant[62] = 255;
        assert_eq!(port.receive(&distant, None, 0), None);
    }
}
