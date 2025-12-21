use core::{cell::RefCell, ptr::null_mut};

use embassy_sync::{
    blocking_mutex::{raw::CriticalSectionRawMutex, Mutex},
    channel::Channel,
    semaphore::{FairSemaphore, Semaphore},
    signal::Signal,
};
use embassy_time::{Duration, WithTimeout};
use esp_hal::{
    dma::{DmaChannelFor, DmaRxBuf, DmaRxBuffer},
    interrupt::Priority,
};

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
    pub dma_rx_buf: DmaRxBuf,
}

struct SDIOSubordinate<const RECV_N: usize> {
    context: Mutex<CriticalSectionRawMutex, RefCell<Context>>,
    channel: Channel<CriticalSectionRawMutex, *mut u8, 10>,
    events: [Signal<CriticalSectionRawMutex, ()>; 8],
    recv_event: FairSemaphore<CriticalSectionRawMutex, RECV_N>,
}

unsafe impl<const RECV_N: usize> Send for SDIOSubordinate<RECV_N> {}
unsafe impl<const RECV_N: usize> Sync for SDIOSubordinate<RECV_N> {}

impl<const RECV_N: usize> SDIOSubordinate<RECV_N> {
    fn init_context(config: SDIOConfig, send_desc_queue: RingBuf) -> Result<Context, Error> {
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

    async fn initialize(config: SDIOConfig, send_desc_queue: RingBuf) -> Result<Self, Error> {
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
            recv_event: FairSemaphore::default(),
        };
        driver.hw_init()?;
        driver.reset().await?;
        Ok(driver)
    }

    fn sdio_slave_start(&mut self) -> Result<(), Error> {
        let intr = u32::MAX;
        self.context.lock(|cell| {
            let mut context = cell.context.borrow_mut();
            context.hostint_clear(intr);
            context.send_start()?;
            context.recv_start();
            context.se_ioready(true);
            Ok(())
        })
    }

    async fn reset(&mut self) -> Result<(), Error> {
        self.send_flush_data().await?;

        self.context
            .lock(|context| context.borrow_mut().send_reset_counter())?;

        self.recv_flush_data()?;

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

    // HOST
    async fn wait_int(&self, idx: usize, wait: u64) -> Result<(), embassy_time::TimeoutError> {
        self.events
            .get(idx)
            .expect("Invalid Arg")
            .wait()
            .with_timeout(Duration::from_millis(wait))
            .await
    }

    fn read_reg(&self, pos: usize) -> u8 {
        self.context.lock(|cell| cell.borrow().get_reg(pos))
    }

    fn write_reg(self, pos: usize, reg: u8) -> Result<(), Error> {
        match pos {
            28..=31 | 64.. => Err(Error::InvalidArg),
            _ => {
                self.context
                    .lock(|cell| cell.borrow_mut().set_reg(pos, reg));
                Ok(())
            }
        }
    }

    fn get_host_intena(&self) -> u32 {
        let mut mask = 0;
        self.context
            .lock(|cell| cell.borrow().hostint_get_ena(&raw mut mask));
        mask
    }

    fn set_host_intena(&self, mask: u32) {
        self.context
            .lock(|cell| cell.borrow_mut().hostint_set_ena(mask));
    }

    fn clear_host_int(&self, mask: u32) {
        self.context
            .lock(|cell| cell.borrow_mut().hostint_clear(mask));
    }

    fn send_host_int(&mut self, pos: u8) -> Result<(), Error> {
        match pos {
            8.. => Err(Error::InvalidArg),
            _ => {
                self.context
                    .lock(|cell| cell.borrow().hostint_send(1 << pos));
                Ok(())
            }
        }
    }

    // SEND
    fn send_queue(
        &mut self,
        addr: *mut u8,
        len: usize,
        arg: *mut u8,
        wait: usize,
    ) -> Result<(), Error> {
        if len == 0 {
            Err(Error::InvalidArg)
        } else if !(ptr_dma_capable(addr) && addr.addr() % 4 == 0) {
            Err(Error::InvalidArg)
        } else {
            self.context
                .lock(|w| w.borrow_mut().send_queue(addr, len, arg))
        }
    }

    // todo -> refactor usage of dmahaldescriptor to dmadescriptor because of safe bindings in esp_hal crate
    fn send_get_finished(&self, out_arg: *mut *mut u8, wait: usize) -> Result<(), Error> {
        let err = self.context.lock(|w| todo!());
        todo!()
    }

    fn transmit(&mut self, addr: *mut u8, len: usize) -> Result<(), Error> {
        self.send_queue(addr, len, null_mut(), usize::MAX)?;

        self.send_get_finished(null_mut(), usize::MAX)
    }

    fn recv_flush_data(&self) -> Result<(), Error> {
        loop {
            //TODO finish

            // while events still has some flush one buf
            // sephamore recv_event 0 take
            self.context
                .lock(|w| w.borrow_mut().recv_flush_one_buffer())
        }
    }

    fn recv_load_buf(&mut self) -> Result<(), Error> {
        todo!()
    }

    async fn recv_data(&self, wait: Duration, buf: &mut [u8]) -> Result<usize, Error> {
        self.recv_event
            .acquire(1)
            .with_timeout(wait)
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|_| Error::WaitQueueFull)?;

        Ok(self
            .context
            .lock(|cell| cell.borrow().recv_link_list.read_received_data(buf)))
    }
}

struct Helper;
impl DmaChannelFor<esp32::SLC> for Helper {}

#[inline]
fn ptr_dma_capable<T: Sized>(ptr: *const T) -> bool {
    const SOC_DMA_LOW: usize = 0x3ffae000;
    const SOC_DMA_HIGH: usize = 0x40000000;
    ptr.addr() >= SOC_DMA_LOW && ptr.addr() < SOC_DMA_HIGH
}

mod intr {
    use core::future::IntoFuture;

    use esp_hal::interrupt::CpuInterrupt;

    // have one thread own all rights to context
    // have signals and channels global to be accessed by inter and main

    use super::*;
    static DRIVER: SDIOSubordinate<64> = todo!();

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

    fn sdio_iter_send<const RECV_N: usize>(driver: &SDIOSubordinate<RECV_N>) {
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

    fn sdio_intr_recv<const RECV_N: usize>(driver: &SDIOSubordinate<RECV_N>) {
        driver.context.lock(|cell| {
            let mut context = cell.borrow_mut();
            while context.recv_done() {
                while context.recv_has_next_item() {
                    log::info!("intr_recv: Give");

                    // Release one permit
                    driver.recv_event.release(1);
                }
            }
        })
    }

    fn sdio_iter_host<const RECV_N: usize>(driver: &SDIOSubordinate<RECV_N>) {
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
