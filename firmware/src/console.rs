//! ST-LINKの仮想COMポート（USART3、115200 bps）での設定操作。

use aes67_core::console::{Action, Console};
use cortex_m::peripheral::SCB;
use embassy_stm32::usart::{self, BufferedUart, BufferedUartTx};
use embassy_stm32::{Peri, bind_interrupts, peripherals};
use embedded_io_async::{Read, Write};
use heapless::String;
use static_cell::ConstStaticCell;

use crate::{config, fault};

bind_interrupts!(struct Irqs {
    USART3 => usart::BufferedInterruptHandler<peripherals::USART3>;
});

pub fn open(
    uart: Peri<'static, peripherals::USART3>,
    rx: Peri<'static, peripherals::PD9>,
    tx: Peri<'static, peripherals::PD8>,
) -> BufferedUart<'static> {
    static TX: ConstStaticCell<[u8; 256]> = ConstStaticCell::new([0; 256]);
    static RX: ConstStaticCell<[u8; 256]> = ConstStaticCell::new([0; 256]);
    // 既定で115200 bps、8N1
    BufferedUart::new(uart, rx, tx, TX.take(), RX.take(), Irqs, usart::Config::default()).unwrap()
}

#[embassy_executor::task]
pub async fn run(uart: BufferedUart<'static>) {
    let (mut tx, mut rx) = uart.split();
    let mut console = Console::new(config::get().clone(), config::defaults(), fault::boot().clone());
    let mut out = String::<4096>::new();
    send(&mut tx, "\r\nAES67 bridge: help でコマンド一覧\r\n> ").await;
    let mut input = [0; 64];
    loop {
        // 雑音などの受信エラーは無視して続ける。
        let Ok(len) = rx.read(&mut input).await else { continue };
        for byte in &input[..len] {
            out.clear();
            let action = console.feed(*byte, &mut out);
            send(&mut tx, &out).await;
            match action {
                None => {}
                Some(Action::Reboot) => reboot(&mut tx).await,
                Some(Action::Save(settings)) => {
                    send(&mut tx, "保存しています...\r\n").await;
                    if config::save(&settings).await.is_ok() {
                        reboot(&mut tx).await;
                    }
                    out.clear();
                    console.save_failed(&mut out);
                    send(&mut tx, &out).await;
                }
            }
        }
    }
}

async fn reboot(tx: &mut BufferedUartTx<'static>) -> ! {
    send(tx, "再起動します\r\n").await;
    SCB::sys_reset()
}

async fn send(tx: &mut BufferedUartTx<'static>, text: &str) {
    let _ = tx.write_all(text.as_bytes()).await;
    let _ = tx.flush().await;
}
