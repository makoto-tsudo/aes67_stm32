//! 設定を保存する内蔵フラッシュ領域。
//!
//! プログラムと別のバンクにあるので、消去中も音声の割り込み処理は止まらない。

use core::arch::asm;

use aes67_core::store::{RECORD_LEN, Storage};
use cortex_m::peripheral::SCB;
use defmt::warn;
use embassy_stm32::flash::{Blocking, Error, FLASH_BASE, FLASH_SIZE, Flash};
use embassy_stm32::pac;

const SECTOR: u32 = 128 * 1024;
/// バンク2の最後の2セクター。`memory.x` でプログラムの領域から除いている。
const SLOTS: [u32; 2] = [FLASH_SIZE as u32 - 2 * SECTOR, FLASH_SIZE as u32 - SECTOR];

pub struct ConfigFlash(pub Flash<'static, Blocking>);

/// 失敗したことだけを伝える。書き込みエラーの詳細はログに出す。
pub struct StorageError;

impl Storage for ConfigFlash {
    type Error = StorageError;

    fn read(&mut self, slot: usize, record: &mut [u8; RECORD_LEN]) -> Result<(), StorageError> {
        read_checked(FLASH_BASE as u32 + SLOTS[slot], record)
    }

    fn write(&mut self, slot: usize, data: &[u8]) -> Result<(), StorageError> {
        let from = SLOTS[slot];
        clear_errors();
        self.0.blocking_erase(from, from + SECTOR).map_err(failed)?;
        self.0.blocking_write(from, data).map_err(failed)
    }
}

/// 前回のエラーを消す。残っていると、次の消去や書き込みがエラー扱いになる。
fn clear_errors() {
    pac::FLASH.bank(1).ccr().write(|w| {
        w.set_clr_wrperr(true);
        w.set_clr_pgserr(true);
        w.set_clr_strberr(true);
        w.set_clr_incerr(true);
        w.set_clr_operr(true);
        w.set_clr_rdperr(true);
        w.set_clr_rdserr(true);
        w.set_clr_sneccerr(true);
        w.set_clr_dbeccerr(true);
        w.set_clr_crcrderr(true);
    });
}

fn failed(error: Error) -> StorageError {
    warn!("フラッシュに書き込めません: {}", error);
    StorageError
}

/// 訂正できないECCエラーはバスフォルトになるので、フォルトを保留した状態で読んで結果を調べる。
fn read_checked(address: u32, record: &mut [u8; RECORD_LEN]) -> Result<(), StorageError> {
    const BFHFNMIGN: u32 = 1 << 8;
    const BUS_FAULTS: u32 = 0xff << 8;
    let scb = unsafe { &*SCB::PTR };
    unsafe {
        // FAULTMASKを立てている間は、BFHFNMIGNによりデータアクセスのバスフォルトが無視される。
        asm!("cpsid f");
        scb.ccr.modify(|v| v | BFHFNMIGN);
        scb.cfsr.write(BUS_FAULTS);
    }
    cortex_m::asm::dsb();
    cortex_m::asm::isb();
    for (i, out) in record.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *out = unsafe { (address as *const u32).add(i).read_volatile() }.to_le_bytes();
    }
    cortex_m::asm::dsb();
    let failed = scb.cfsr.read() & BUS_FAULTS != 0;
    unsafe {
        scb.cfsr.write(BUS_FAULTS);
        scb.ccr.modify(|v| v & !BFHFNMIGN);
        asm!("cpsie f");
    }
    cortex_m::asm::isb();

    clear_errors();
    if failed { Err(StorageError) } else { Ok(()) }
}
