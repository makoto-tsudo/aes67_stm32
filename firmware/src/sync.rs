//! 時刻同期: PTP → Ethernetの時計 → I2Sクロック。

use core::cell::Cell;
use core::sync::atomic::{AtomicBool, Ordering};

use aes67_core::media_clock::AudioServo;
use aes67_core::pll::FracnDither;
use aes67_core::ptp::{ClockAction, ClockIdentity, ClockServo, Event, Slave, clock_identity};
use aes67_core::udp_frame::PTP_EVENT_PORT;
use defmt::{info, warn};
use embassy_futures::select::{Either3, select3};
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{Ipv4Address, Stack};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Ticker};

use crate::eth::{PTP_RECEIVED, PTP_SENT, ptp_clock};
use crate::{audio, clock, config, sample_clock};

pub const PTP_GROUP: Ipv4Address = Ipv4Address::new(224, 0, 1, 129);

static PTP_LOCKED: AtomicBool = AtomicBool::new(false);
/// 前回の点検以降に、選択中のマスターからSyncを受けたか。
pub static PTP_ACTIVE: AtomicBool = AtomicBool::new(false);
static GRANDMASTER: Mutex<CriticalSectionRawMutex, Cell<Option<ClockIdentity>>> = Mutex::new(Cell::new(None));

/// 状態表示用の測定値
#[derive(Clone, Copy)]
pub struct Measured {
    pub offset_ns: Option<i64>,
    pub path_delay_ns: Option<i64>,
}
static MEASURED: Mutex<CriticalSectionRawMutex, Cell<Measured>> =
    Mutex::new(Cell::new(Measured { offset_ns: None, path_delay_ns: None }));
/// I2Sクロックの補正 [ppm]
static AUDIO_PPM: Mutex<CriticalSectionRawMutex, Cell<f32>> = Mutex::new(Cell::new(0.0));

pub fn is_locked() -> bool {
    PTP_LOCKED.load(Ordering::Relaxed)
}

/// 選択中のグランドマスター。まだ同期していないこともある。
pub fn selected_grandmaster() -> Option<ClockIdentity> {
    GRANDMASTER.lock(Cell::get)
}

pub fn measured() -> Measured {
    MEASURED.lock(Cell::get)
}

pub fn audio_ppm() -> f32 {
    AUDIO_PPM.lock(Cell::get)
}

/// 同期中のグランドマスター。
pub fn grandmaster() -> Option<ClockIdentity> {
    is_locked().then(selected_grandmaster).flatten()
}

#[embassy_executor::task]
pub async fn ptp(stack: Stack<'static>, mac: [u8; 6]) {
    stack.wait_config_up().await;
    if let Err(e) = stack.join_multicast_group(PTP_GROUP) {
        warn!("PTPグループに参加できません: {}", e);
    }
    let (mut rx_meta, mut rx_buf) = ([PacketMetadata::EMPTY; 1], [0; 64]);
    let (mut tx_meta, mut tx_buf) = ([PacketMetadata::EMPTY; 2], [0; 128]);
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
    defmt::unwrap!(socket.bind(PTP_EVENT_PORT));
    socket.set_hop_limit(Some(1));

    let mut slave = Slave::new(clock_identity(mac), config::get().ptp_domain);
    let mut servo = ClockServo::default();
    let mut last_offset = None;
    let mut ticker = Ticker::every(Duration::from_millis(50));
    loop {
        let input = select3(PTP_SENT.receive(), PTP_RECEIVED.receive(), ticker.next()).await;
        let now = Instant::now().as_millis();
        let event = match input {
            Either3::First((sequence, time)) => {
                slave.delay_request_sent(sequence, time);
                None
            }
            Either3::Second(message) => slave.receive(message.data(), message.time, now),
            Either3::Third(()) => {
                if let Some(request) = slave.poll_delay_request(now) {
                    let _ = socket.send_to(&request, (PTP_GROUP, PTP_EVENT_PORT)).await;
                }
                slave.check_timeout(now)
            }
        };
        match event {
            Some(Event::MasterSelected(id)) => {
                info!("PTPマスター: {:02x}", id);
                last_offset = None;
                apply(servo.restart());
            }
            // 周波数補正を保ったまま自走する。
            Some(Event::MasterLost) => {
                warn!("PTPマスターを見失いました");
                last_offset = None;
                apply(servo.restart());
            }
            Some(Event::Offset { offset, local }) => {
                PTP_ACTIVE.store(true, Ordering::Relaxed);
                last_offset = Some(offset);
                let action = servo.update(offset, local);
                apply(action);
                if matches!(action, ClockAction::Step { .. }) {
                    slave.clock_stepped();
                }
            }
            None => {}
        }
        GRANDMASTER.lock(|g| g.set(slave.grandmaster()));
        MEASURED.lock(|m| m.set(Measured { offset_ns: last_offset, path_delay_ns: slave.path_delay() }));
        if PTP_LOCKED.swap(servo.is_locked(), Ordering::Relaxed) != servo.is_locked() {
            info!("PTP同期: {}、経路遅延 {} ns", servo.is_locked(), slave.path_delay());
        }
    }
}

fn apply(action: ClockAction) {
    match action {
        ClockAction::None => {}
        ClockAction::Slew { ppb } => ptp_clock::set_ppb(ppb),
        ClockAction::Step { ns, ppb } => {
            ptp_clock::set_ppb(ppb);
            ptp_clock::step(ns);
            info!("PTP時刻を設定: {} ns、周波数補正 {} ppb", ns, ppb as i32);
        }
    }
}

/// I2Sのフレームをメディアクロックに合わせ続ける。
#[embassy_executor::task]
pub async fn media_clock() {
    let mut servo = AudioServo::new(48_000);
    let mut dither = FracnDither::default();
    let mut session = audio::session();
    let mut ppm = 0.0;
    let mut ticker = Ticker::every(Duration::from_millis(100));
    loop {
        ticker.next().await;
        if audio::session() != session {
            session = audio::session();
            servo.restart();
        }
        // PTPが外れている間は、直前の周波数と位置関係を保って自走する。
        if is_locked()
            && let Some((frame, time)) = sample_clock::capture()
        {
            let correction = servo.update(frame, time);
            ppm = correction.ppm;
            AUDIO_PPM.lock(|p| p.set(ppm as f32));
            // 測定の途中でSAIが再開していたら、次の周期でやり直す。
            if audio::session() == session && audio::media_offset() != correction.media_offset {
                audio::set_media_offset(correction.media_offset);
                info!("メディアクロック同期: {}、補正 {} ppm", correction.media_offset, ppm as f32);
            }
        }
        clock::set_audio_fracn(dither.next(&clock::AUDIO_PLL, clock::MCLK_HZ, ppm));
    }
}
