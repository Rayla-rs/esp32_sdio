use core::{cell::RefCell, ptr::null_mut};

use embassy_sync::{
    blocking_mutex::{raw::CriticalSectionRawMutex, Mutex},
    channel::Channel,
    signal::Signal,
};
use esp_hal::interrupt::Priority;

use crate::{
    hal::{ring_buffer::RingBuf, Context, Error, SendMode},
    ll::{self, SDIOSlaveTiming},
};

// slot trait with fn configure pins
// impl for esp32
// make static driver

pub struct SDIOConfig {
    pub send_mode: SendMode,
    pub timing: SDIOSlaveTiming,
    pub no_highspeed: bool,
    pub send_queue_size: usize,
    pub recv_buffer_size: usize,
}

impl Default for SDIOConfig {
    fn default() -> Self {
        todo!()
    }
}

struct SDIOSubordinate<const N: usize> {
    context: Mutex<CriticalSectionRawMutex, RefCell<Context<N>>>,
    channel: Channel<CriticalSectionRawMutex, *mut u8, 10>,
    events: [Signal<CriticalSectionRawMutex, ()>; 8],
    recv_event: Signal<CriticalSectionRawMutex, ()>,
}

impl<const N: usize> SDIOSubordinate<N> {
    fn init_context(
        config: SDIOConfig,
        send_desc_queue: RingBuf<N>,
    ) -> Result<Context<'static, N>, Error> {
        let mut context = Context::new(config, send_desc_queue);
        context.init()?;
        Ok(context)
    }

    fn configure_pins() {
        unsafe {
            let io = esp32::IO_MUX::steal();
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
    }

    fn hw_init(&mut self) -> Result<(), Error> {
        Self::configure_pins();
        ll::reset_register();
        ll::enable_bus_clk(true);
        self.context.lock(|context| context.borrow().hw_init());
        Ok(())
    }

    async fn initialize(config: SDIOConfig, send_desc_queue: RingBuf<N>) -> Result<Self, Error> {
        let context = Mutex::new(RefCell::new(Self::init_context(config, send_desc_queue)?));

        // intr alloc
        let mut driver = Self {
            context,
            channel: Channel::new(),
            events: [
                Signal::new(),
                Signal::new(),
                Signal::new(),
                Signal::new(),
                Signal::new(),
                Signal::new(),
                Signal::new(),
                Signal::new(),
            ],
            recv_event: Signal::new(),
        };
        driver.hw_init()?;
        driver.reset().await?;
        Ok(driver)
    }

    fn sdio_slave_start(&mut self) -> Result<(), Error> {
        let intr = u32::MAX;
        critical_section::with(|cs| {
            let mut inner = self.context.borrow(cs).borrow_mut();
            inner.hostint_clear(intr);
            inner.send_start()?;
            inner.recv_start();
            inner.se_ioready(true);
            Ok(())
        })
    }

    async fn reset(&mut self) -> Result<(), Error> {
        self.send_flush_data().await?;

        self.context
            .lock(|context| context.borrow_mut().send_reset_counter())?;

        // todo recv_flush_data

        critical_section::with(|cs| {
            self.context.borrow(cs).borrow_mut().recv_reset_counter();
        });
        Ok(())
    }

    // checkout heapless::spdc::queue

    async fn send_flush_data(&mut self) -> Result<(), Error> {
        loop {
            let mut finished_arg = null_mut();
            let mut return_cnt = 0;
            match self.context.lock(|context| {
                context
                    .borrow_mut()
                    .send_flush_next_buffer(&raw mut finished_arg, &raw mut return_cnt)
            }) {
                Ok(_) => {
                    self.channel.send(finished_arg).await;
                }
                Err(err) => {
                    break match err {
                        Error::NotFound => Ok(()),
                        Error::InvalidState => {
                            log::warn!("flush data when transmission state invalid");
                            Err(err)
                        }
                        _ => Err(err),
                    }
                }
            }
        }
    }
}

mod intr {
    use core::future::IntoFuture;

    use esp_hal::interrupt::CpuInterrupt;

    // have one thread own all rights to context
    // have signals and channels global to be accessed by inter and main

    use super::*;
    static DRIVER: SDIOSubordinate<6> = todo!();

    pub fn enable_slc0(priority: Priority) {
        unsafe {
            xtensa_lx::interrupt::enable_mask(
                xtensa_lx::interrupt::get_mask()
                    | (1 << match priority {
                        Priority::Priority1 => CpuInterrupt::Interrupt1LevelPriority1,
                        Priority::Priority2 => CpuInterrupt::Interrupt19LevelPriority2,
                        Priority::Priority3 => CpuInterrupt::Interrupt23LevelPriority3,
                        _ => {
                            unimplemented!()
                        }
                    } as u32),
            )
        };
    }

    pub fn disable_slc0(priority: Priority) {
        xtensa_lx::interrupt::disable_mask(
            xtensa_lx::interrupt::get_mask()
                | (1 << match priority {
                    Priority::Priority1 => CpuInterrupt::Interrupt1LevelPriority1,
                    Priority::Priority2 => CpuInterrupt::Interrupt19LevelPriority2,
                    Priority::Priority3 => CpuInterrupt::Interrupt23LevelPriority3,
                    _ => {
                        unimplemented!()
                    }
                } as u32),
        );
    }

    pub fn register_slc0(handler: extern "C" fn()) {
        unsafe {
            (&esp32::__INTERRUPTS[10]._handler as *const _ as *mut unsafe extern "C" fn())
                .write_volatile(handler)
        };
    }

    #[unsafe(no_mangle)]
    extern "C" fn sdio_intr() {
        sdio_iter_send(&DRIVER);
        sdio_intr_recv(&DRIVER);
        sdio_iter_host(&DRIVER);
    }

    fn sdio_iter_send(driver: &'static SDIOSubordinate) {
        log::info!("iter_send");

        driver
            .context
            .lock(|dr| dr.borrow().send_handle_isr_invoke());

        let mut returned_cnt = 0;
        if driver
            .context
            .lock(|dr| dr.borrow().sdio_slave_hal_send_eof_happened())
        {
            loop {
                let mut finished_arg = null_mut();
                if driver.context.lock(|dr| {
                    dr.borrow_mut()
                        .send_get_next_finished_arg(&raw mut finished_arg, &raw mut returned_cnt)
                        .is_err()
                }) {
                    break;
                }

                assert_eq!(returned_cnt, 0);
                log::info!("end: {:p}", finished_arg);
                &driver.channel.send(finished_arg).into_future();
            }
        }
    }

    fn sdio_intr_recv(driver: &SDIOSubordinate) {
        while driver.context.lock(|inner| inner.borrow().recv_done()) {
            while driver
                .context
                .lock(|inner| inner.borrow_mut().recv_has_next_item())
            {
                log::info!("intr_recv: Give");
                driver.recv_event.signal(());
                // may need to add continue statement
            }
        }
    }

    fn sdio_iter_host(driver: &SDIOSubordinate) {
        let mut int_val = 0;
        driver
            .context
            .lock(|dr| dr.borrow().slvint_fetch_clear(&mut int_val));
        for i in 0..8 {
            if (int_val as usize >> i) & i == 1 {
                match i {
                    0 => {
                        // todo!()
                        // context.config.event_cb
                    }
                    _ => {}
                }
                driver.events[i].signal(());
            }
        }
    }
}
