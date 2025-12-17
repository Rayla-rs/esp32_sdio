use core::{ops::Not, ptr::null_mut};

use esp32::{HINF, SLC, SLCHOST};
use esp_hal::dma::{DmaDescriptor, DmaDescriptorFlags, Owner};

use crate::{
    driver::SDIOConfig,
    hal::ring_buffer::{RingBuf, RingBufGet},
    ll,
};
pub const HAL_DESC_SIZE: usize = size_of::<DmaDescriptor>();

pub mod ring_buffer {
    use super::DmaHalDescriptor;
    use super::Error;
    use super::HAL_DESC_SIZE;
    use core::ptr::null_mut;

    use esp_hal::dma::DmaDescriptor;

    pub enum RingBufGet {
        One,
        All,
    }

    pub enum RingBufPtr {
        Write,
        Read,
        Free,
    }

    // make macro to create ring buf :3

    #[macro_export]
    macro_rules! ring_buf {
        ($name:ident, $send_queue_size:expr) => {
            #[link_section = ".dram1.data"]
            mod inner {
                static mut $name: [u8; ring_buf_size!($send_queue_size)] =
                    [0u8; ring_buf_size!($send_queue_size)];
            }
            static mut $ident: RingBuf = RingBuf {
                send_queue_size: $send_queue_size,
                data: inner::$name.as_mut_ptr(),
                size: ring_buf_size!($send_queue_size),
                write_ptr: null_mut(),
                read_ptr: null_mut(),
                free_ptr: null_mut(),
            }
        };
    }

    macro_rules! ring_buf_size {
        ($send_queue_size:expr) => {
            HAL_DESC_SIZE * ($send_queue_size + 1)
        };
    }

    // TODO alloc in static memory
    pub struct RingBuf<const N: usize> {
        pub send_queue_size: usize,
        pub data: [DmaDescriptor; N],
        pub size: usize,
        pub write_idx: usize,
        pub read_idx: usize,
        pub free_idx: usize,
    }

    // have send queue size func return tuple of statics

    impl<const N: usize> RingBuf<N> {
        pub fn offset_ptr(&self, ptr: RingBufPtr, offset: usize) -> usize {
            let buf_ptr = match ptr {
                RingBufPtr::Write => self.write_idx,
                RingBufPtr::Read => self.read_idx,
                RingBufPtr::Free => self.free_idx,
            };
            (buf_ptr + offset) % self.size
        }

        pub fn send(
            &mut self,
            copy_callback: Option<(
                fn(&mut DmaDescriptor, &mut DmaDescriptor) -> Result<(), super::Error>,
                usize,
            )>,
        ) -> Result<(), super::Error> {
            let get_ptr = self.offset_ptr(RingBufPtr::Write, 1);
            if let Some((func, arg)) = copy_callback {
                let [get_ptr, arg] = self.data.get_disjoint_mut([get_ptr, arg]).unwrap();
                func(get_ptr, arg)?;
            }
            self.write_idx = get_ptr;
            Ok(())
        }

        pub fn recv(&mut self, get: RingBufGet) -> Result<(usize, usize), super::Error> {
            assert_eq!(self.free_idx, self.read_idx);
            if self.read_idx == self.write_idx {
                Err(Error::NotFound)
            } else {
                let get_start = self.offset_ptr(RingBufPtr::Read, 1);

                self.read_idx = match get {
                    RingBufGet::One => self.write_idx,
                    RingBufGet::All => get_start,
                };

                Ok((get_start, self.read_idx))
            }
        }

        pub fn r#return(&mut self) -> usize {
            let size = (self.read_idx + self.size - self.free_idx) % self.size;
            self.free_idx = self.read_idx;
            size
        }

        // TODO refactor with optinal if idomatic
        pub fn peek_front(&self) -> Option<DmaDescriptor> {
            if self.read_idx != self.write_idx {
                Some(self.data[self.offset_ptr(RingBufPtr::Read, 1)])
            } else {
                None
            }
        }

        pub fn peak_rear(&mut self) -> &mut DmaDescriptor {
            self.data
                .get_mut(self.write_idx)
                .expect("Should be in range!")
        }

        pub fn is_empty(&self) -> bool {
            self.read_idx == self.write_idx
        }
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Error {
    NoCard,
    InvalidArg,
    InvalidState,
    NotFound,
}

#[derive(PartialEq)]
pub enum SendMode {
    One,
    All,
}

#[derive(PartialEq, Debug)]
pub enum SendState {
    Idle,
    WaitForStart,
    Sending,
    GettingResult,
    GettingUnsentDesc,
}

pub const START_DESC: DmaDescriptor = {
    let mut flags = 0;
    flags |= 1 << 31; // owner
    flags |= 1 << 23; // size
    flags |= 1 << 11; // length
    flags |= 1 << 30; // eof

    DmaDescriptor {
        flags: DmaDescriptorFlags(flags),
        buffer: 0x3ffbbbbb as *mut u8,
        next: null_mut(),
    }
};

// Note: 5 words (Should be dma compatable)
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DmaHalDescriptor {
    pub dma_desc: DmaDescriptor,
    pub pkt_len: usize,
    pub arg: *mut u8,
}

unsafe impl Send for DmaHalDescriptor {}

#[repr(C)]
pub struct RecvStailq {
    stqh_first: *mut DmaDescriptor,
    stqh_last: *mut *mut DmaDescriptor,
}

pub struct Context<'a, const N: usize> {
    slc_host: SLCHOST,
    slc: SLC,
    hinf: HINF,
    send_state: SendState,
    send_mode: SendMode,
    recv_buffer_size: usize,
    send_desc_queue: &'a mut RingBuf<N>,
    in_flight_head: Option< &'a mut DmaHalDescriptor>,
    in_flight_end: Option< &'a mut DmaHalDescriptor>,
    in_flight_next: Option< &'a mut DmaHalDescriptor>,
    returned_desc: Option< &'a mut DmaHalDescriptor>,
    recv_link_list: RecvStailq,
    recv_cur_ret: &'a mut DmaDescriptor,
    no_highspeed: bool,
    timing: ll::SDIOSlaveTiming,
    tail_pkt_len: usize,
}

unsafe impl<'a, const N: usize>  Send for Context<'a, N> {}

impl<'a, const N: usize> Context<'a, N> {
    pub fn new(config: SDIOConfig, send_desc_queue: RingBuf<N>) -> Self {
        Self {
            slc_host: unsafe { esp32::SLCHOST::steal() },
            slc: unsafe { esp32::SLC::steal() },
            hinf: unsafe { esp32::HINF::steal() },
            send_state: crate::hal::SendState::Idle,
            send_mode: config.send_mode,
            recv_buffer_size: config.recv_buffer_size,
            send_desc_queue,
            in_flight_head: None,
            in_flight_end: None,
            in_flight_next: None,
            returned_desc: None,
            recv_link_list: RecvStailq {
                stqh_first: null_mut(),
                stqh_last: null_mut(),
            },
            recv_cur_ret: null_mut(),
            no_highspeed: config.no_highspeed,
            timing: crate::ll::SDIOSlaveTiming::PSendPSample,
            tail_pkt_len: 0, // TODO
        };
        todo!()
    }

    pub fn init(&mut self) -> Result<(), Error> {
        self.send_state = SendState::Idle;
        self.recv_link_list = todo!(); // init head
        self.init_send_queue()?;
        Ok(())
    }

    pub fn hw_init(&self) {
        ll::init(&self.slc);
        ll::enable_hs(&self.hinf, !self.no_highspeed);
        ll::set_timing(&self.slc_host, self.timing);
        let mut intr_ena = 0xff;
        ll::slvint_set_ena(&self.slc, &mut intr_ena);
    }

    pub fn init_send_queue(&mut self) -> Result<(), Error> {
        let buf = &mut self.send_desc_queue;

        // Init pointers
        buf.write_idx = 0;
        buf.read_idx = 0;
        buf.free_idx = 0;
        // No copy for first descriptor

        buf.send(None)?;
        for _ in 0..=buf.send_queue_size {
            match buf.recv(ring_buffer::RingBufGet::One) {
                Ok((start, last)) => {
                    // link desc to last
                    buf.send(Some((
                        |desc, arg| {
                            desc.next = arg as *mut DmaDescriptor;
                            Ok(())
                        },
                        last,
                    )))?;

                    buf.r#return(); // last
                }
                Err(err) => Err(err)?,
            }
        }

        // clear queue
        let (first, last) = buf
            .recv(ring_buffer::RingBufGet::All)
            .expect("Infalliable!");
        assert_eq!(first, last);
        buf.r#return(); // first
        Ok(())
    }

    pub fn se_ioready(&self, ready: bool) {
        ll::set_ioready(&self.hinf, ready);
    }

    // ---- Send

    pub fn send_isr_invoker_enable(&mut self) {
        ll::send::reset(&self.slc);
        ll::send::start(&self.slc, START_DESC.next);

        // wait for rx_done
        while !ll::send::invoker_ready(&self.slc) {}
        ll::send::stop(&self.slc);
        ll::send::hostint_clr(&self.slc_host);
    }

    pub fn send_isr_invoker_diable(&self) {
        ll::send::part_done_clear(&self.slc);
    }

    pub fn send_handle_isr_invoke(&self) {
        ll::send::part_done_intr_ena(&self.slc, false);
    }

    pub fn send_start(&mut self) -> Result<(), Error> {
        match self.send_state {
            SendState::Idle => Err(Error::InvalidState), // already started
            _ => {
                self.send_state = SendState::WaitForStart;
                self.send_isr_invoker_enable();
                ll::send::intr_clr(&self.slc);
                ll::send::intr_ena(&self.slc, true);
                Ok(())
            }
        }
    }

    pub fn send_stop(&mut self) {
        ll::send::stop(&self.slc);
        self.send_isr_invoker_diable();
        ll::send::intr_ena(&self.slc, false);
        self.send_state = SendState::Idle;
    }

    pub fn send_new_packet(&mut self) {
        let start_desc = self.in_flight_head.as_mut().expect("Should be some!");
        let end_desc = self.in_flight_end.as_mut().expect("Should be some!");

        ll::send::stop(&self.slc);
        ll::send::reset(&self.slc);
        ll::send::start(&self.slc, unsafe { *(start_desc as *mut &mut DmaHalDescriptor ) } as *mut DmaHalDescriptor as *mut DmaDescriptor); // Yes this looks cooked but im pretty sure its allighned right in mem so we good

        ll::send::write_len(&self.slc,  end_desc.pkt_len );

        self.send_state = SendState::Sending
    }

    pub fn send_check_new_packet(&mut self) -> Result<(), Error> {
        let (start, end) = match self.send_desc_queue.recv(match self.send_mode {
            SendMode::One => RingBufGet::One,
            SendMode::All => RingBufGet::All,
        }) {
            Ok(ret) => {ret}
            Err(err) => Err(err)?,
        }

        self.in_flight_head = start;
        self.in_flight_end = end;
        unsafe { *end }.dma_desc.set_suc_eof(true); // double check that the move is not harmful
        self.in_flight_next = send_desc_next(end);
        send_desc_next_set(end, null_mut());
        Ok(())
    }

    pub fn sdio_slave_hal_send_eof_happened(&self) -> bool {
        // Goto idle state (cur_start=NULL) if transmission done,
        // also update sequence and recycle descs.
        if ll::send::done(&self.slc) {
            //check current state
            assert_eq!(self.send_state, SendState::Sending);
            ll::send::intr_clr(&self.slc);
            true
        } else {
            false
        }
    }

    pub fn send_reset_counter(&mut self) -> Result<(), Error> {
        match self.send_state {
            SendState::Idle => {
                ll::send::write_len(&self.slc, 0);

                self.tail_pkt_len = 0;
                let mut desc = self.in_flight_head;
                while !desc.is_null() {
                    self.tail_pkt_len = unsafe { *desc }.dma_desc.len();
                    unsafe { *desc }.pkt_len = self.tail_pkt_len;
                    desc = send_desc_next(desc);
                }

                desc = self.send_desc_queue.peek_front().cast();
                while !desc.is_null() {
                    self.tail_pkt_len += unsafe { *desc }.dma_desc.len();
                    unsafe { *desc }.pkt_len = self.tail_pkt_len;
                    desc = send_desc_next(desc);
                }

                Ok(())
            }
            _ => Err(Error::InvalidState),
        }
    }

    pub fn send_get_inflight_desc<T>(
        &mut self,
        out_arg: *mut *mut T,
        out_returned_cnt: *mut usize,
        init: bool,
    ) -> Result<(), Error> {
        if init {
            assert!(self.returned_desc.is_null());
            self.returned_desc = self.in_flight_head;
            self.send_state = SendState::GettingResult;
        }

        if !self.in_flight_head.is_null() {
            unsafe { *out_arg = (*self.returned_desc).arg.cast() };
            self.returned_desc = send_desc_next(self.returned_desc);
            Ok(())
        } else {
            if !self.in_flight_head.is_null() {
                assert!(!self.in_flight_end.is_null());
                send_desc_next_set(self.in_flight_end, self.in_flight_next.cast()); // more cooked casting :p

                unsafe {
                    *out_returned_cnt = self.send_desc_queue.r#return(self.in_flight_head.cast())
                };
            }

            self.in_flight_head = null_mut();
            self.in_flight_end = null_mut();

            Err(Error::NotFound)
        }
    }

    pub fn send_get_unsent_desc<T>(
        &mut self,
        out_arg: *mut *mut T,
        out_returned_cnt: *mut usize,
    ) -> Result<(), Error> {
        let mut head = null_mut();
        let mut tail = null_mut();
        match self
            .send_desc_queue
            .recv(&raw mut head, &raw mut tail, RingBufGet::One)
        {
            Ok(_) => {
                assert_eq!(head, tail);
                unsafe {
                    *out_arg = (*head).arg.cast();
                    *out_returned_cnt = self.send_desc_queue.r#return(head.cast());
                }
                Ok(())
            }
            Err(err) => {
                if err == Error::NotFound {
                    self.send_state = SendState::Idle;
                    self.tail_pkt_len = ll::send::read_len(&self.slc_host) as usize;
                }
                Err(err)
            }
        }
    }

    pub fn send_get_next_finished_arg(
        &mut self,
        out_arg: *mut *mut u8,
        out_returned_cnt: *mut usize,
    ) -> Result<(), Error> {
        let mut head = null_mut();
        let mut tail = null_mut();
        match self
            .send_desc_queue
            .recv(&raw mut head, &raw mut tail, RingBufGet::One)
        {
            Ok(_) => {
                assert_eq!(head, tail);
                unsafe {
                    *out_arg = (*head).arg;
                    *out_returned_cnt = self.send_desc_queue.r#return(head.cast());
                }
                Ok(())
            }
            Err(err) => Err(match err {
                Error::NotFound => {
                    self.send_state = SendState::Idle;
                    self.tail_pkt_len = ll::send::read_len(&self.slc_host) as usize;
                    err
                }
                _ => err,
            }),
        }
    }

    pub fn send_flush_next_buffer(
        &mut self,
        out_arg: *mut *mut u8,
        out_returned_cnt: *mut usize,
    ) -> Result<(), Error> {
        let mut ret = Ok(());
        unsafe { *out_returned_cnt = 0 };
        let init = match self.send_state {
            SendState::Idle => true,
            _ => false,
        };

        if !init {
            if self.send_state != SendState::GettingResult
                && self.send_state != SendState::GettingUnsentDesc
            {
                Err(Error::InvalidState)?;
            }
        }

        if init || self.send_state == SendState::GettingResult {
            ret = self.send_get_inflight_desc(out_arg, out_returned_cnt, init);
            if ret.is_err_and(|e| e == Error::NotFound) {
                self.send_state = SendState::GettingUnsentDesc;
            }
        }
        if self.send_state == SendState::GettingUnsentDesc {
            ret = self.send_get_unsent_desc(out_arg, out_returned_cnt);
            if ret.is_err_and(|e| e == Error::NotFound) {
                self.send_state = SendState::Idle;
            }
        }
        ret
    }

    pub fn send_next_packet_if_exist(&mut self) -> Result<(), Error> {
        if self.send_state == SendState::WaitForStart {
            if self.in_flight_head.is_null() {
                let _ = self.send_check_new_packet(); // idk why esp-idf discards err
            }

            if !self.in_flight_head.is_null() {
                self.send_new_packet();
                Ok(())
            } else {
                Err(Error::NotFound)
            }
        } else {
            Err(Error::InvalidState)
        }
    }

    pub fn send_write_desc(desc: *mut u8, arg: *mut u8) -> Result<(), Error> {
        let next_desc = send_desc_next(desc.cast());
        unsafe { core::ptr::copy_nonoverlapping(desc, arg.cast(), HAL_DESC_SIZE) };
        send_desc_next_set(desc.cast(), next_desc.cast());
        Ok(())
    }

    pub fn send_isr_invoke(&self) {
        ll::send::part_done_intr_ena(&self.slc, true);
    }

    pub fn send_queue(&mut self, addr: *mut u8, len: usize, arg: *mut u8) -> Result<(), Error> {
        self.tail_pkt_len += len;
        let mut dma_desc = DmaDescriptor::EMPTY;
        dma_desc.set_size(len);
        dma_desc.set_length(len);
        dma_desc.buffer = addr;
        dma_desc.set_owner(esp_hal::dma::Owner::Dma);
        dma_desc.set_suc_eof(self.send_mode == SendMode::One); // aka send packet
        let mut new_desc = DmaHalDescriptor {
            dma_desc,
            pkt_len: self.tail_pkt_len,
            arg,
        };

        let ret = self
            .send_desc_queue
            .send(Some(Self::send_write_desc), (&raw mut new_desc).cast());
        self.send_isr_invoke();
        ret
    }

    // RECV

    pub fn recv_get_first_empty_buf(&mut self) -> *const DmaDescriptor {
        let queue = &raw const self.recv_link_list;
        let mut desc = stailq_first(&raw const self.recv_link_list);
        while !desc.is_null() && unsafe { *desc }.owner() == Owner::Cpu {
            desc = stailq_next(desc);
        }
        desc
    }

    pub fn recv_stop(&mut self) {
        ll::set_ioready(&self.hinf, false);
        ll::send::stop(&self.slc);
        ll::recv::stop(&self.slc);
        ll::recv::intr_ena(&self.slc, false);
    }

    pub fn recv_has_next_item(&mut self) -> bool {
        if self.recv_cur_ret.is_null() || unsafe { *self.recv_cur_ret }.owner() != Owner::Cpu {
            false
        } else {
            self.recv_cur_ret = stailq_next(self.recv_cur_ret).cast_mut();
            true
        }
    }

    pub fn recv_done(&self) -> bool {
        if ll::recv::done(&self.slc) {
            ll::recv::done_clear(&self.slc);
            true
        } else {
            false
        }
    }

    pub fn recv_init_desc(&mut self, desc: *mut DmaDescriptor, start: *mut u8) {
        ll::recv::reset(&self.slc);
        let desc = self.recv_get_first_empty_buf();
        if desc.is_null() {
            // log
        } else {
            ll::recv::start(&self.slc, desc.cast_mut()); // refactor pls
            ll::recv::intr_ena(&self.slc, true);
        }
    }

    pub fn recv_start(&mut self) {
        ll::recv::reset(&self.slc);
        let desc = self.recv_get_first_empty_buf();
        if desc.is_null() {
            // log
        } else {
            ll::recv::start(&self.slc, desc.cast_mut());
            ll::recv::intr_ena(&self.slc, true);
        }
    }

    pub fn recv_reset_counter(&mut self) {
        ll::recv::size_reset(&self.slc);
        let mut desc = self.recv_get_first_empty_buf();
        while !desc.is_null() {
            ll::recv::size_inc(&self.slc);
            desc = stailq_next(desc);
        }
    }

    pub fn recv_flush_one_buffer(&mut self) {
        let queue = &raw mut self.recv_link_list;
        let desc = stailq_first(queue);
        assert!(desc.is_null().not());
        assert!(unsafe { *desc }.owner() == Owner::Cpu);
        stailq_remove_head(queue);
        unsafe { *desc }.set_owner(Owner::Dma);
        stailq_insert_tail(queue, desc.cast_mut());
        ll::recv::size_inc(&self.slc);
    }

    pub fn load_buf(&mut self, desc: *mut DmaDescriptor) {
        let queue = &raw const self.recv_link_list;
        unsafe { *desc }.set_owner(Owner::Dma);

        let tail = stailq_last(queue);

        stailq_insert_tail(queue.cast_mut(), desc);
        if self.recv_cur_ret.is_null() {
            self.recv_cur_ret = desc;
        }

        if tail.is_null() {
            // no one in ll, start new ll oper
            ll::recv::start(&self.slc, desc);
            ll::recv::intr_ena(&self.slc, true);
            log::debug!("recv_load_buf: start new");
        } else {
            ll::recv::restart(&self.slc);
            log::debug!("recv_load_buf: restart")
        }
        ll::recv::size_inc(&self.slc);
    }

    pub fn show_queue_item(desc: *mut DmaDescriptor) {
        log::debug!("queue item: {:?}", desc)
    }

    // unused -> dump_queue

    // ---- Host

    pub fn hostint_get_ena(&self, out_int_mask: *mut u32) {
        unsafe { *out_int_mask = ll::host::get_intena(&self.slc_host) }
    }

    pub fn hostint_clear(&self, mask: u32) {
        ll::host::intr_clear(&self.slc_host, &mask);
    }

    pub fn hostint_set_ena(&self, mask: u32) {
        ll::host::set_intena(&self.slc_host, &mask);
    }

    pub fn hostint_send(&self, mask: u8) {
        ll::host::send_int(&self.slc, &mask);
    }

    pub fn get_reg(&self, pos: usize) -> u8 {
        unsafe { ll::host::get_reg(&self.slc_host, pos) }
    }

    pub fn set_reg(&mut self, pos: usize, reg: u8) {
        unsafe { ll::host::set_reg(&self.slc_host, pos, reg) };
    }

    pub fn slvint_fetch_clear(&self, out_slv_int: &mut u32) {
        unsafe { ll::slvint_fetch_clear(&self.slc, out_slv_int) };
    }

    pub fn get_intr_status_reg(&self) -> u32 {
        ll::get_intr_status_reg(&self.slc)
    }
}

pub fn stailq_first(queue: *const RecvStailq) -> *const DmaDescriptor {
    // big brain
    queue.cast()
}

pub fn stailq_next(desc: *const DmaDescriptor) -> *const DmaDescriptor {
    unsafe { *desc }.next
}

pub fn stailq_remove_head(queue: *mut RecvStailq) {
    unsafe { (*queue).stqh_first = (*(*queue).stqh_first).next }; // I assume this is how they did it
}

pub fn stailq_insert_tail(queue: *mut RecvStailq, mut desc: *mut DmaDescriptor) {
    unsafe {
        (**(*queue).stqh_last).next = desc;
        (*queue).stqh_last = &raw mut desc;
    } // again made of assumption :3
}

pub fn stailq_last(queue: *const RecvStailq) -> *const DmaDescriptor {
    unsafe { *(*queue).stqh_last }
}

pub fn send_desc_next(desc: *mut DmaHalDescriptor) -> *mut DmaHalDescriptor {
    // again same allignment in memory...
    // yes this is cooked
    unsafe { *desc }.dma_desc.next.cast()
}

pub fn send_desc_next_set(desc: *mut DmaHalDescriptor, arg: *mut DmaDescriptor) {
    unsafe { *desc.cast::<DmaDescriptor>() }.next = arg;
}
