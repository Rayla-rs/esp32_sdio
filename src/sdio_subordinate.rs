use esp32::{DPORT, IO_MUX, SDHOST};
use esp_hal::gpio::{
    interconnect::OutputSignal, Input, InputConfig, InputPin, Output, OutputConfig, OutputPin, Pin,
};
use sdio_host::{
    common_cmd::{Resp, ResponseLen},
    Cmd,
};

use crate::{
    hal::{self, Context},
    ll,
};

pub struct SDIOSupordinate<'a> {
    context: Context,
    clk: Output<'a>,
    cmd: Output<'a>,
    d0: Input<'a>,
}

impl<'a> SDIOSupordinate<'a> {
    // TODO
    pub fn new(
        context: Context,
        clk: impl OutputPin + 'a,
        cmd: impl InputPin + OutputPin + 'a,
        d0: impl InputPin + OutputPin + 'a,
    ) -> Self {
        let mut driver = Self {
            context,
            clk: Output::new(
                clk,
                esp_hal::gpio::Level::Low,
                OutputConfig::default()
                    .with_pull(esp_hal::gpio::Pull::None)
                    .with_drive_strength(esp_hal::gpio::DriveStrength::_40mA),
            ),
            cmd: Output::new(
                cmd,
                esp_hal::gpio::Level::Low,
                OutputConfig::default()
                    .with_pull(esp_hal::gpio::Pull::Up)
                    .with_drive_strength(esp_hal::gpio::DriveStrength::_40mA),
            ),
            d0: Input::new(
                d0,
                InputConfig::default().with_pull(esp_hal::gpio::Pull::Up), // .with_drive_strength(esp_hal::gpio::DriveStrength::_40mA),
            ),
        };

        driver.init_hw();
        driver
    }

    fn init_hw(&mut self) {
        // configure pins
        unsafe {
            let io = IO_MUX::steal();
            let drive_strength = 3;

            // CLK
            io.gpio14().write(|w| {
                w.fun_ie().set_bit();
                w.fun_drv().bits(drive_strength);
                w.mcu_sel().bits(4);
                w.fun_wpd().clear_bit();
                w.fun_wpu().clear_bit()
            });
            // CMD
            io.gpio15().write(|w| {
                w.fun_ie().set_bit();
                w.fun_drv().bits(drive_strength);
                w.mcu_sel().bits(4);
                w.fun_wpd().clear_bit();
                w.fun_wpu().set_bit()
            });
            // DAT0
            io.gpio2().write(|w| {
                w.fun_ie().set_bit();
                w.fun_drv().bits(drive_strength);
                w.mcu_sel().bits(4);
                w.fun_wpd().clear_bit();
                w.fun_wpu().set_bit()
            });
        }

        ll::reset_register();
        ll::enable_bus_clk(true);
        self.context.hw_init();
        self.initialize();
    }

    fn initialize(&mut self) {
        // context is already initialized

        unsafe {
            let gpio = esp32::GPIO::steal();
            gpio.sdio_select().write(|w| w.sdio_sel().bits(1));
        }

        // interrupts
        // interrupt source = 10
        // critical section needed

        self.context.se_ioready(true);
    }

    // init
    // send
    // recv
}

pub struct Host {
    host: SDHOST,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            host: unsafe { SDHOST::steal() },
        }
    }
}

impl Host {
    pub fn send_cmd<R: Resp>(&mut self, cmd: Cmd<R>) {
        self.host.rintsts().reset();

        esp_println::println!("{:b}", self.host.rintsts().read().bits());

        self.host
            .cmdarg()
            .write(|w| unsafe { w.cmdarg().bits(cmd.arg) });

        let (expect, length) = match cmd.response_len() {
            ResponseLen::Zero => (false, false),
            ResponseLen::R48 => (true, false), //short
            ResponseLen::R136 => (true, true),
        };

        // Send the command
        self.host.cmd().write(|w| {
            w.response_expect().bit(expect);
            w.response_length().bit(length);
            unsafe { w.index().bits(cmd.cmd) };
            w.wait_prvdata_complete().clear_bit();
            w.start_cmd().set_bit()
        });

        // ll::send::intr_clr(slc);
    }
}
