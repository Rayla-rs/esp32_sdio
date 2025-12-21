use esp32::{DPORT, HINF, SLC, SLCHOST};

#[derive(Clone, Copy)]
pub enum SDIOSlaveTiming {
    PSendPSample,
    PSendNSample,
    NSendPSample,
    NSendNSample,
}

pub fn reset_register() {
    unsafe {
        critical_section::with(|_| {
            let dport = DPORT::steal();
            dport.wifi_rst_en().write(|w| w.sdio_rst().set_bit());
            dport.wifi_rst_en().write(|w| w.bits(0));
        })
    };
}

pub fn enable_bus_clk(enable: bool) {
    unsafe {
        critical_section::with(|_| {
            let dport = DPORT::steal();
            dport.wifi_clk_en().modify(|r, w| {
                let mut reg_val = r.wifi_clk_en().bits();
                const SDIO_SUB_CLK_REG: u32 = 4;
                reg_val &= !(1 << SDIO_SUB_CLK_REG);
                reg_val |= (enable as u32) << SDIO_SUB_CLK_REG;
                w.wifi_clk_en().bits(reg_val)
            })
        })
    };
}

pub fn init(slc: &SLC) {
    slc._0int_ena().write(|w| unsafe { w.bits(0) });

    slc.conf0().write(|w| {
        w.slc0_rx_auto_wrback().set_bit();
        w.slc0_token_auto_clr().clear_bit();
        w.slc0_rx_loop_test().clear_bit();
        w.slc0_tx_loop_test().clear_bit()
    });

    slc.conf1().write(|w| {
        w.slc0_rx_stitch_en().clear_bit();
        w.slc0_tx_stitch_en().clear_bit();
        w.slc0_len_auto_clr().clear_bit()
    });

    slc.rx_dscr_conf()
        .write(|w| w.slc0_token_no_replace().set_bit());
}

pub fn set_timing(slc_host: &SLCHOST, timing: SDIOSlaveTiming) {
    unsafe {
        slc_host.host_slchost_conf().write(|w| match timing {
            SDIOSlaveTiming::PSendPSample => {
                w.host_frc_sdio20().bits(0x1f);
                w.host_frc_sdio11().bits(0);
                w.host_frc_pos_samp().bits(0x1f);
                w.host_frc_neg_samp().bits(0)
            }
            SDIOSlaveTiming::PSendNSample => {
                w.host_frc_sdio20().bits(0x1f);
                w.host_frc_sdio11().bits(0);
                w.host_frc_pos_samp().bits(0);
                w.host_frc_neg_samp().bits(0x1f)
            }
            SDIOSlaveTiming::NSendPSample => {
                w.host_frc_sdio20().bits(0);
                w.host_frc_sdio11().bits(0x1f);
                w.host_frc_pos_samp().bits(0x1f);
                w.host_frc_neg_samp().bits(0)
            }
            SDIOSlaveTiming::NSendNSample => {
                w.host_frc_sdio20().bits(0);
                w.host_frc_sdio11().bits(0x1f);
                w.host_frc_pos_samp().bits(0);
                w.host_frc_neg_samp().bits(0x1f)
            }
        })
    };
}

pub unsafe fn send_int(slc: &SLC, mask: &u8) {
    slc.intvec_tohost()
        .write(|w| w.slc0_tohost_intvec().bits(*mask));
}

pub fn slvint_set_ena(slc: &SLC, mask: &u32) {
    slc._0int_ena()
        .modify(|r, w| unsafe { w.bits((r.bits() & !0xff) | (*mask & 0xff)) });
}

// note only one byte of out is used so could refactor later
pub unsafe fn slvint_fetch_clear(slc: &SLC, out_slv_int: &mut u32) {
    let slv_int = slc._0int_st().read().bits() & 0xff;
    *out_slv_int = slv_int;
    slc._0int_clr().write(|w| w.bits(slv_int));
}

pub fn get_intr_status_reg(slc: &SLC) -> u32 {
    slc._0int_st().read().bits()
}

pub fn init_version(hinf: &HINF) {
    hinf.cfg_data1()
        .write(|w| unsafe { w.sdio_ver().bits(0x232) });
}

pub fn enable_hs(hinf: &HINF, hs: bool) {
    hinf.cfg_data1().write(|w| w.highspeed_enable().variant(hs));
}

pub fn set_ioready(hinf: &HINF, ready: bool) {
    hinf.cfg_data1().write(|w| w.sdio_ioready1().variant(ready));
}

pub mod send {
    use esp32::{SLC, SLCHOST};
    use esp_hal::dma::DmaDescriptor;

    pub fn reset(slc: &SLC) {
        slc.conf0().write(|w| w.slc0_rx_rst().clear_bit());
        slc.conf0().write(|w| w.slc0_rx_rst().set_bit());
    }

    // If dma error look here
    // here be dragons
    // changes desc: Descriptor to just the address
    pub fn start(slc: &SLC, addr: *mut DmaDescriptor) {
        slc._0rx_link().write(|w| {
            unsafe { w.slc0_rxlink_addr().bits(addr.addr() as u32) };
            w.slc0_rxlink_start().set_bit()
        });
    }

    pub fn write_len(slc: &SLC, len: usize) {
        slc._0_len_conf().write(|w| {
            unsafe {
                w.slc0_len_wdata().bits(len as u32);
            }
            w.slc0_len_wr().set_bit()
        });
    }

    pub fn read_len(slc_host: &SLCHOST) -> u32 {
        slc_host
            .host_slchost_pkt_len()
            .read()
            .host_hostslc0_len()
            .bits()
    }

    pub fn part_done_intr_ena(slc: &SLC, ena: bool) {
        slc._0int_ena()
            .write(|w| w.slc0_rx_done_int_ena().variant(ena));
    }

    pub fn part_done_clear(slc: &SLC) {
        slc._0int_clr()
            .write(|w| w.slc0_rx_done_int_clr().set_bit());
    }

    pub fn invoker_ready(slc: &SLC) -> bool {
        slc._0int_raw().read().slc0_rx_done_int_raw().bit()
    }

    pub fn stop(slc: &SLC) {
        slc._0rx_link().write(|w| w.slc0_rxlink_stop().set_bit());
    }

    pub fn intr_ena(slc: &SLC, ena: bool) {
        slc._0int_ena()
            .write(|w| w.slc0_rx_eof_int_ena().variant(ena));
    }

    pub fn intr_clr(slc: &SLC) {
        slc._0int_clr().write(|w| w.slc0_rx_eof_int_clr().set_bit());
    }

    pub fn done(slc: &SLC) -> bool {
        slc._0int_st().read().slc0_rx_eof_int_st().bit()
    }

    pub fn hostint_clr(slc_host: &SLCHOST) {
        slc_host
            .host_slc0host_int_clr()
            .write(|w| w.host_slc0_rx_new_packet_int_clr().set_bit());
    }
}

pub mod recv {
    use esp32::SLC;
    use esp_hal::dma::DmaDescriptor;

    pub fn intr_ena(slc: &SLC, ena: bool) {
        slc._0int_ena()
            .write(|w| w.slc0_tx_done_int_ena().variant(ena));
    }

    // TODO make descriptor struct with addr
    pub fn start(slc: &SLC, desc: *mut DmaDescriptor) {
        slc._0tx_link().write(|w| {
            unsafe { w.slc0_txlink_addr().bits(desc.addr() as u32) };
            w.slc0_txlink_start().set_bit()
        });
    }

    pub fn size_inc(slc: &SLC) {
        slc._0token1().write(|w| {
            unsafe { w.slc0_token1_wdata().bits(1) };
            w.slc0_token1_inc_more().set_bit()
        });
    }

    pub fn size_reset(slc: &SLC) {
        slc._0token1().write(|w| {
            unsafe { w.slc0_token1_wdata().bits(0) };
            w.slc0_token1_wr().set_bit()
        });
    }

    // TODO Double check
    pub fn done(slc: &SLC) -> bool {
        slc._0int_raw().read().slc0_tx_done_int_raw().bit()
    }

    pub fn done_clear(slc: &SLC) {
        slc._0int_clr()
            .write(|w| w.slc0_tx_done_int_clr().set_bit());
    }

    pub fn restart(slc: &SLC) {
        slc._0tx_link().write(|w| w.slc0_txlink_restart().set_bit());
    }

    pub fn reset(slc: &SLC) {
        slc.conf0().write(|w| w.slc0_tx_rst().clear_bit());
        slc.conf0().write(|w| w.slc0_tx_rst().set_bit());
    }

    pub fn stop(slc: &SLC) {
        slc._0tx_link().write(|w| w.slc0_txlink_stop().set_bit());
    }
}

pub mod host {
    use esp32::{SLC, SLCHOST};

    mod test {
        use esp32::SDHOST;
        use esp_hal::dma::DmaDescriptor;

        pub fn dmac_init(host: SDHOST, desc: *mut DmaDescriptor) {
            // Set bus mode
            host.bmod().write(|w| w.swr().set_bit());
            // Set interupt mask
            host.idinten().write(|w| unsafe { w.bits(0) });
            // Descriptor Address
            host.dbaddr()
                .write(|w| unsafe { w.dbaddr().bits(desc.addr() as u32) });
        }
        fn dmac_trans_init(host: SDHOST) {

            // prep DES0-DES3
            // own DES0[31]
            // create data buffer
            //
        }
        fn dmac_recv_init() {}
    }

    pub unsafe fn get_w_reg(slc_host: &SLCHOST, pos: usize) -> *mut u8 {
        slc_host
            .host_slchost_conf_w0()
            .as_ptr()
            .add(pos + if pos > 23 { 4 } else { 0 } + if pos > 31 { 12 } else { 0 })
            .cast()
    }

    pub unsafe fn get_reg(slc_host: &SLCHOST, pos: usize) -> u8 {
        *get_w_reg(slc_host, pos)
    }

    pub unsafe fn set_reg(slc_host: &SLCHOST, pos: usize, reg: u8) {
        let addr = get_w_reg(slc_host, pos).map_addr(|a| a & !3).cast::<u32>();
        let shift = (pos % 4) * 8;
        *addr &= !(0xff << shift);
        *addr |= (reg << shift) as u32;
    }

    pub fn get_intena(slc_host: &SLCHOST) -> u32 {
        slc_host.host_slc0host_func1_int_ena().read().bits()
    }

    pub fn set_intena(slc_host: &SLCHOST, mask: &u32) {
        unsafe {
            slc_host
                .host_slc0host_func1_int_ena()
                .write(|w| w.bits(*mask))
        };
    }

    pub fn send_int(slc: &SLC, mask: &u8) {
        unsafe {
            slc.intvec_tohost()
                .write(|w| w.slc0_tohost_intvec().bits(*mask))
        };
    }

    pub fn intr_clear(slc_host: &SLCHOST, mask: &u32) {
        unsafe { slc_host.host_slc0host_int_clr().write(|w| w.bits(*mask)) };
    }
}
