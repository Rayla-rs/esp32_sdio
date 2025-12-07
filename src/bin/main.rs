#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use embassy_executor::Spawner;
use embassy_time::{Duration, Timer};
use esp32_sdio::sdio_subordinate::Host;
use esp_hal::clock::CpuClock;
use esp_hal::timer::timg::TimerGroup;
use sdio_host::common_cmd::{self, Rz};

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    loop {}
}

esp_bootloader_esp_idf::esp_app_desc!();

const TAG: &'static str = "SDIO";

#[esp_hal_embassy::main]
async fn main(_spawner: Spawner) {
    esp_println::logger::init_logger_from_env();
    log::trace!("{} logger initialized", TAG);

    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    log::trace!("{} esp_hal initialized", TAG);

    let timer0 = TimerGroup::new(peripherals.TIMG1);
    esp_hal_embassy::init(timer0.timer0);
    log::trace!("{} embassy initialized", TAG);

    // let _card_num = peripherals.SDHOST.register_block().hcon().read().card_num();

    let context = esp32_sdio::hal::Context::default();
    let driver = esp32_sdio::sdio_subordinate::SDIOSupordinate::new(
        context,
        peripherals.GPIO14,
        peripherals.GPIO15,
        peripherals.GPIO2,
    );

    loop {
        Timer::after(Duration::from_secs(1)).await;
    }
}
