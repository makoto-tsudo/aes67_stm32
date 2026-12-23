//! 設定の読み込みと保存。変更はシリアルかWeb画面から行い、再起動で反映する。

use core::net::{Ipv4Addr, SocketAddrV4};

use aes67_core::ptp::MasterMode;
use aes67_core::settings::Settings;
use aes67_core::store::{self, SaveError};
use aes67_core::stream::{AudioFormat, DEFAULT_RTP_PORT, RxConfig, StreamSource};
use defmt::{info, unwrap, warn};
use embassy_net::{Ipv4Cidr, StaticConfigV4};
use embassy_stm32::Peri;
use embassy_stm32::flash::Flash;
use embassy_stm32::peripherals::FLASH;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::once_lock::OnceLock;

use crate::flash::ConfigFlash;

static SETTINGS: OnceLock<Settings> = OnceLock::new();
static STORAGE: Mutex<CriticalSectionRawMutex, Option<ConfigFlash>> = Mutex::new(None);

/// 何も保存されていないときの設定。
pub fn defaults() -> Settings {
    Settings {
        ip: None,
        gateway: None,
        rx: RxConfig {
            source: StreamSource::Unicast { port: DEFAULT_RTP_PORT },
            sender: None,
            format: AudioFormat::STEREO_48K_L24,
        },
        rx_session: Default::default(),
        tx_destination: Some(SocketAddrV4::new(Ipv4Addr::new(239, 69, 0, 1), DEFAULT_RTP_PORT)),
        tx_ttl: 16,
        tx_format: AudioFormat::STEREO_48K_L24,
        tx_session: unwrap!("STM32 AES67 bridge".try_into().ok()),
        sip_user: unwrap!("bridge".try_into().ok()),
        sip_call: Default::default(),
        latency: 144,
        ptp_domain: 0,
        ptp_master: MasterMode::Off,
        password: Default::default(),
    }
}

/// 起動時に一度だけ、`get` より先に呼ぶ。
pub fn init(flash: Peri<'static, FLASH>) {
    let mut storage = ConfigFlash(Flash::new_blocking(flash));
    let defaults = defaults();
    let settings = match store::load(&mut storage, &defaults) {
        Some(settings) => {
            info!("保存された設定を読み込みました");
            settings
        }
        None => {
            warn!("保存された設定がないため、初期値を使います");
            defaults
        }
    };
    let _ = SETTINGS.init(settings);
    *unwrap!(STORAGE.try_lock()) = Some(storage);
}

pub fn get() -> &'static Settings {
    unwrap!(SETTINGS.try_get())
}

/// 保存する。消去が終わるまで1〜数秒、割り込み以外の処理が止まる。
pub async fn save(settings: &Settings) -> Result<(), SaveError> {
    let mut storage = STORAGE.lock().await;
    let result = store::save(unwrap!(storage.as_mut()), settings);
    match result {
        Ok(()) => info!("設定を保存しました"),
        Err(_) => warn!("設定を保存できません"),
    }
    result
}

pub fn ip() -> embassy_net::Config {
    match get().ip {
        None => embassy_net::Config::dhcpv4(Default::default()),
        Some((address, prefix)) => embassy_net::Config::ipv4_static(StaticConfigV4 {
            address: Ipv4Cidr::new(address, prefix),
            gateway: get().gateway,
            dns_servers: Default::default(),
        }),
    }
}
