//! USB Host mode driver for Synopsys DWC2 OTG controllers.

use core::cell::{Cell, RefCell, UnsafeCell};
use core::future::poll_fn;
use core::marker::PhantomData;
use core::task::Poll;

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::waitqueue::AtomicWaker;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use embassy_usb_driver::host::{
    DeviceEvent, HostError, PipeError, SplitInfo, SplitSpeed, UsbHostAllocator, UsbHostController,
    UsbPipe, pipe,
};
use embassy_usb_driver::{EndpointInfo, EndpointType, Speed};
use portable_atomic::{AtomicBool, AtomicU8, AtomicU16, Ordering};

use crate::PhyType;
use crate::otg_v1::{Otg, vals};

const EV_XFRC: u16 = 1 << 0;
const EV_STALL: u16 = 1 << 1;
const EV_NAK: u16 = 1 << 2;
const EV_NYET: u16 = 1 << 3;
const EV_TXERR: u16 = 1 << 4;
const EV_BBERR: u16 = 1 << 5;
const EV_FRMOR: u16 = 1 << 6;
const EV_DTERR: u16 = 1 << 7;
const EV_CHH: u16 = 1 << 8;
const EV_DISCONNECT: u16 = 1 << 9;
const EV_SUSPEND: u16 = 1 << 10;

enum ChannelEvent {
    None,
    Complete,
    Nak,
    Nyet,
    Halted,
    TransactionError,
    FrameOverrun,
    Error(PipeError),
    Suspended,
}

/// HCINT.NYET bit (not exposed by the PAC struct).
const HCINT_NYET_MASK: u32 = 1 << 6;
// Once a periodic channel is enabled, the target or hub must answer with data,
// NAK, or an error in the scheduled frame. A missing host-channel interrupt is
// therefore a controller/ISR synchronization failure, not an idle endpoint.
const PERIODIC_TRANSACTION_TIMEOUT: Duration = Duration::from_millis(20);
const CHANNEL_HALT_TIMEOUT: Duration = Duration::from_millis(20);
const CHANNEL_HALT_POLL_INTERVAL: Duration = Duration::from_micros(250);
const MAX_TRANSACTION_ERRORS: u8 = 3;
const MAX_IRQ_LOSSES: u8 = 3;
const CONTROLLER_TIMEOUT: Duration = Duration::from_millis(20);
const PORT_ENABLE_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_HOST_CHANNELS: usize = 16;
// A low-speed interrupt endpoint behind a hub can miss several consecutive
// polls. Let the hub report physical removal and give the reader time to
// recover from a burst of PRE errors. Control requests keep the shorter limit.
const MAX_PREAMBLE_INTERRUPT_ERRORS: u8 = 32;

// Port event bitflags (OR'd together, not mutually exclusive).
const PORT_EVENT_CONNECTED: u8 = 1 << 0;
const PORT_EVENT_DISCONNECTED: u8 = 1 << 1;
const PORT_EVENT_ENABLED: u8 = 1 << 2;
const PORT_EVENT_OVERCURRENT: u8 = 1 << 3;

#[derive(Clone, Copy)]
enum ChannelLease {
    Free,
    Owned,
    Retiring(Instant),
}

#[derive(Default)]
struct PreambleQueue {
    channels: [usize; MAX_HOST_CHANNELS],
    len: usize,
    previous: Option<usize>,
}

impl PreambleQueue {
    fn push(&mut self, index: usize) {
        self.channels[self.len] = index;
        self.len += 1;
    }

    fn front(&self) -> Option<usize> {
        (self.len != 0).then_some(self.channels[0])
    }

    fn remove(&mut self, index: usize) -> Option<usize> {
        let position = self.channels[..self.len]
            .iter()
            .position(|&channel| channel == index)?;
        self.channels.copy_within(position + 1..self.len, position);
        self.len -= 1;
        if position == 0 { self.front() } else { None }
    }
}

/// Per-channel state for interrupt communication.
struct ChannelState {
    waker: AtomicWaker,
    result: AtomicU16,
    halt_queued: AtomicBool,
    /// Buffer pointer for RX FIFO reads.
    rx_buffer: UnsafeCell<*mut u8>,
    /// Number of bytes received into the buffer.
    rx_count: UnsafeCell<usize>,
    /// Buffer capacity.
    rx_capacity: UnsafeCell<usize>,
    lease: Mutex<CriticalSectionRawMutex, Cell<ChannelLease>>,
}

// SAFETY: Buffer access is synchronized between ISR and poll_fn via result atomic.
unsafe impl Send for ChannelState {}
unsafe impl Sync for ChannelState {}

struct HostStateFields {
    port_waker: AtomicWaker,
    port_event: AtomicU8,
    port_speed: AtomicU8,
    suspended: AtomicBool,
    needs_recovery: AtomicBool,
    preamble_queue: Mutex<CriticalSectionRawMutex, RefCell<PreambleQueue>>,
}

/// Storage object for USB host driver state. Create one per OTG instance.
pub struct HostStateStorage<const CH_COUNT: usize> {
    channels: [ChannelState; CH_COUNT],
    fields: HostStateFields,
}

impl<const CH_COUNT: usize> HostStateStorage<CH_COUNT> {
    /// Create a new host state.
    pub const fn new() -> Self {
        Self {
            channels: [const {
                ChannelState {
                    waker: AtomicWaker::new(),
                    result: AtomicU16::new(0),
                    halt_queued: AtomicBool::new(false),
                    rx_buffer: UnsafeCell::new(core::ptr::null_mut()),
                    rx_count: UnsafeCell::new(0),
                    rx_capacity: UnsafeCell::new(0),
                    lease: Mutex::new(Cell::new(ChannelLease::Free)),
                }
            }; CH_COUNT],
            fields: HostStateFields {
                port_waker: AtomicWaker::new(),
                port_event: AtomicU8::new(0),
                port_speed: AtomicU8::new(0),
                suspended: AtomicBool::new(false),
                needs_recovery: AtomicBool::new(false),
                preamble_queue: Mutex::new(RefCell::new(PreambleQueue {
                    channels: [0; MAX_HOST_CHANNELS],
                    len: 0,
                    previous: None,
                })),
            },
        }
    }

    /// Borrow this [`HostStateStorage`] as a [`HostState`] for [`OtgHostInstance`].
    pub fn as_host_state(&self) -> HostState<'_> {
        HostState {
            channels: self.channels.as_slice(),
            fields: &self.fields,
        }
    }
}

/// Type-erased view of [`HostState`] for [`OtgHostInstance`], [`OtgHost`], [`on_host_interrupt`], and pipes.
///
/// Build from [`HostState::as_host_state`].
#[derive(Clone, Copy)]
pub struct HostState<'d> {
    channels: &'d [ChannelState],
    fields: &'d HostStateFields,
}

impl HostState<'_> {
    /// Returns the number of host channels supported by this state.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    #[inline(always)]
    fn needs_recovery(&self) -> bool {
        self.fields.needs_recovery.load(Ordering::Acquire)
    }

    fn request_recovery(&self) {
        if !self.fields.needs_recovery.swap(true, Ordering::AcqRel) {
            self.fields.port_waker.wake();
            self.wake_channels();
        }
    }

    fn wake_channels(&self) {
        for channel in self.channels {
            channel.waker.wake();
        }
    }

    fn preamble_queue<R>(&self, f: impl FnOnce(&mut PreambleQueue) -> R) -> R {
        self.fields
            .preamble_queue
            .lock(|queue| f(&mut queue.borrow_mut()))
    }
}

impl ChannelState {
    fn is_owned(&self) -> bool {
        self.lease
            .lock(|lease| matches!(lease.get(), ChannelLease::Owned))
    }

    // Called with the lease locked. Keep the channel reserved until hardware
    // acknowledges the halt, or until a controller reset completes.
    fn reap(&self, r: Otg, index: usize, lease: &Cell<ChannelLease>) {
        if matches!(lease.get(), ChannelLease::Retiring(_)) && !r.hcchar(index).read().chena() {
            lease.set(ChannelLease::Free);
        }
    }
}

/// Hardware-dependent host configuration.
#[derive(Copy, Clone)]
pub struct OtgHostInstance<'d> {
    /// The USB peripheral registers.
    pub regs: Otg,
    /// Shared host driver state from [`HostState::as_host_state`].
    pub state: HostState<'d>,
    /// FIFO depth in words.
    pub fifo_depth_words: u16,
    /// The PHY type.
    pub phy_type: PhyType,
}

/// Handle host-mode interrupts.
///
/// # Safety
/// Must be called from the USB OTG interrupt handler when the controller is in host mode.
pub unsafe fn on_host_interrupt(r: Otg, state: &HostState<'_>) {
    let gintsts = r.gintsts().read();
    let ch_count = state.channels.len();

    // Clear SOF interrupt immediately to avoid flooding.
    if gintsts.sof() {
        r.gintsts().write(|w| w.set_sof(true));
    }

    // Host port interrupt
    if gintsts.hprtint() {
        let hprt = r.hprt().read();

        if hprt.pcdet() {
            // Port connect detected
            state
                .fields
                .port_event
                .fetch_or(PORT_EVENT_CONNECTED, Ordering::Release);
            state.fields.port_waker.wake();
        }

        if hprt.penchng() {
            if hprt.pena() {
                // Port enabled - read speed
                let speed = match hprt.pspd() {
                    0b00 => 2, // High speed
                    0b01 => 0, // Full speed
                    0b10 => 1, // Low speed
                    _ => 0,    // Default to full speed
                };
                state.fields.port_speed.store(speed, Ordering::Release);
                state
                    .fields
                    .port_event
                    .fetch_or(PORT_EVENT_ENABLED, Ordering::Release);
            } else {
                // Port disabled
                leave_suspend_after_disconnect(r, state);
                state
                    .fields
                    .port_event
                    .fetch_or(PORT_EVENT_DISCONNECTED, Ordering::Release);
            }
            state.fields.port_waker.wake();
        }

        if hprt.pocchng() {
            if hprt.poca() {
                state
                    .fields
                    .port_event
                    .fetch_or(PORT_EVENT_OVERCURRENT, Ordering::Release);
                state.fields.port_waker.wake();
            }
        }

        // Clear W1C bits by writing back only the status bits, preserving non-W1C fields.
        // HPRT W1C safety: we must NOT write 1 to pena (would disable port).
        hprt_clear_interrupts(r);
    }

    // Disconnect interrupt
    if gintsts.discint() {
        r.gintsts().write(|w| w.set_discint(true)); // clear
        leave_suspend_after_disconnect(r, state);
        state
            .fields
            .port_event
            .fetch_or(PORT_EVENT_DISCONNECTED, Ordering::Release);
        state.fields.port_waker.wake();
    }

    // RX FIFO non-empty (IN data received)
    while r.gintsts().read().rxflvl() {
        let status = r.grxstsp().read();
        let ch_num = status.epnum() as usize; // In host mode, epnum field is channel number
        let len = status.bcnt() as usize;
        trace!(
            "otg-host: rxfifo ch={} pktsts={} bcnt={} dpid={}",
            ch_num,
            status.pktstsh().to_bits(),
            len,
            status.dpid().to_bits(),
        );

        if ch_num >= ch_count {
            // Discard unexpected data
            let words = (len + 3) / 4;
            for _ in 0..words {
                r.fifo(0).read();
            }
            continue;
        }

        match status.pktstsh() {
            vals::Pktstsh::IN_DATA_RX => {
                // Read data from FIFO into channel buffer
                let ch_state = &state.channels[ch_num];
                let buf_ptr = unsafe { *ch_state.rx_buffer.get() };
                let count = unsafe { *ch_state.rx_count.get() };
                let capacity = unsafe { *ch_state.rx_capacity.get() };

                let available = capacity.saturating_sub(count);
                let to_copy = len.min(available);

                if !buf_ptr.is_null() && to_copy > 0 {
                    let dst = unsafe { buf_ptr.add(count) };
                    let mut remaining = to_copy;
                    let mut offset = 0;
                    while remaining >= 4 {
                        let word = r.fifo(0).read().0;
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                word.to_ne_bytes().as_ptr(),
                                dst.add(offset),
                                4,
                            );
                        }
                        offset += 4;
                        remaining -= 4;
                    }
                    if remaining > 0 {
                        let word = r.fifo(0).read().0;
                        unsafe {
                            core::ptr::copy_nonoverlapping(
                                word.to_ne_bytes().as_ptr(),
                                dst.add(offset),
                                remaining,
                            );
                        }
                    }
                    unsafe {
                        *ch_state.rx_count.get() = count + to_copy;
                    }

                    // Discard any remaining bytes we couldn't store (buffer was smaller than packet)
                    if to_copy < len {
                        // We already read ceil(to_copy/4) words; drain the rest.
                        let words_read = (to_copy + 3) / 4;
                        let total_words = (len + 3) / 4;
                        for _ in words_read..total_words {
                            r.fifo(0).read();
                        }
                    }
                } else {
                    // Discard all data if buffer full or null
                    let words = (len + 3) / 4;
                    for _ in 0..words {
                        r.fifo(0).read();
                    }
                }
            }
            vals::Pktstsh::IN_DATA_DONE
            | vals::Pktstsh::DATA_TOGGLE_ERR
            | vals::Pktstsh::CHANNEL_HALTED => {
                // These don't have FIFO data to read
            }
            _ => {
                // Unknown status, discard any data
                let words = (len + 3) / 4;
                for _ in 0..words {
                    r.fifo(0).read();
                }
            }
        }

        // Slave-mode multi-packet IN quirk: after each received data packet
        // the DWC2 core dequeues this channel from its transaction scheduler
        // even though HCCHAR.CHENA stays at 1 and HCTSIZ.PKTCNT > 0. Writing
        // CHENA=1 again re-queues the channel for the next IN token. Without
        // this, multi-packet bulk/interrupt IN transfers stop after the
        // first packet. In DMA modes the core self-schedules; STM32 OTG
        // runs in slave mode so software must re-arm per packet.
        if matches!(status.pktstsh(), vals::Pktstsh::IN_DATA_RX) {
            let hcchar = r.hcchar(ch_num).read();
            let buffer_attached = !unsafe { *state.channels[ch_num].rx_buffer.get() }.is_null();
            if buffer_attached
                && hcchar.chena()
                && !hcchar.chdis()
                && r.hctsiz(ch_num).read().pktcnt() > 0
            {
                r.hcchar(ch_num).write_value(hcchar);
            }
        }
    }

    // Host channel interrupts
    if gintsts.hcint() {
        let haint = r.haint().read().haint();

        for ch in 0..ch_count {
            if haint & (1 << ch) != 0 {
                let hcint = r.hcint(ch).read();

                let mut events = 0;
                if hcint.xfrc() {
                    events |= EV_XFRC;
                }
                if hcint.stall() {
                    events |= EV_STALL;
                }
                if hcint.bberr() {
                    events |= EV_BBERR;
                }
                if hcint.txerr() {
                    events |= EV_TXERR;
                }
                if hcint.dterr() {
                    events |= EV_DTERR;
                }
                if hcint.frmor() {
                    events |= EV_FRMOR;
                }
                if hcint.0 & HCINT_NYET_MASK != 0 {
                    events |= EV_NYET;
                }
                if hcint.nak() {
                    events |= EV_NAK;
                }
                if hcint.chh() {
                    events |= EV_CHH;
                }

                trace!(
                    "otg-host: hcint ch={} raw={:#010x} -> events={:#06x}",
                    ch, hcint.0, events,
                );

                // Clear all channel interrupts
                r.hcint(ch).write_value(hcint);

                if events != 0 {
                    state.channels[ch]
                        .result
                        .fetch_or(events, Ordering::Release);
                    state.channels[ch].waker.wake();
                }
            }
        }
    }
}

/// Clear HPRT W1C interrupt bits without accidentally clearing pena.
fn hprt_clear_interrupts(r: Otg) {
    // Read current value, then write back with W1C status bits set and pena cleared
    // to avoid accidentally disabling the port.
    r.hprt().modify(|w| {
        // Clear the W1C status bits
        let pcdet = w.pcdet();
        let penchng = w.penchng();
        let pocchng = w.pocchng();

        // First, clear all W1C bits to 0 (don't accidentally clear them)
        w.set_pcdet(false);
        w.set_penchng(false);
        w.set_pocchng(false);
        w.set_pena(false); // NEVER write 1 to pena (it would disable the port)

        // Now set only the ones that were actually set (to clear them)
        w.set_pcdet(pcdet);
        w.set_penchng(penchng);
        w.set_pocchng(pocchng);
    });
}

/// Returns `(HCFG.FSLSPCS, HFIR.FRIVL)` for a device attached to the root port.
///
/// Both full and low speed use a 1 ms frame, but a full-speed-only PHY runs
/// low-speed devices from a 6 MHz clock (48 MHz / 8). Keeping the 48 MHz
/// setting breaks low-speed enumeration with disconnects; ESP-IDF programs the
/// same values in `usb_dwc_ll_hcfg_set_defaults`/`usb_dwc_ll_hfir_set_defaults`.
/// High speed keeps the controller defaults.
fn root_port_frame_timing(speed: Speed, high_speed_phy: bool) -> Option<(u8, u16)> {
    match (speed, high_speed_phy) {
        (Speed::High, _) => None,
        (_, true) => Some((0, 60_000)),
        (Speed::Low, false) => Some((2, 6_000)),
        (Speed::Full, false) => Some((1, 48_000)),
    }
}

/// Read HPRT for modification, masking W1C bits to prevent accidental clears.
fn hprt_read_safe(r: Otg) -> u32 {
    let val = r.hprt().read().0;
    // Mask out W1C bits: pcdet(1), penchng(3), pena(2), pocchng(5)
    val & !(0x2E)
}

fn leave_suspend_after_disconnect(r: Otg, state: &HostState<'_>) {
    if !state.fields.suspended.swap(false, Ordering::AcqRel) {
        return;
    }
    let safe_val = hprt_read_safe(r);
    r.hprt().write(|w| {
        w.0 = safe_val;
        w.set_psusp(false);
        w.set_pres(false);
    });
}

fn request_channel_halt(r: Otg, ch: usize, state: &ChannelState) {
    critical_section::with(|_| {
        let mut hcchar = r.hcchar(ch).read();
        if !hcchar.chena() || state.halt_queued.load(Ordering::Relaxed) {
            return;
        }
        let has_queue_space = match hcchar.eptyp() {
            vals::Eptyp::INTERRUPT | vals::Eptyp::ISOCHRONOUS => r.hptxsts().read().ptxqsav() != 0,
            _ => r.hnptxsts().read().nptqxsav() != 0,
        };
        // In slave mode, a halt consumes a request queue entry. CHDIS alone
        // flushes requests for this channel when the queue is full. The next
        // wait for this channel can submit the halt once there is room.
        hcchar.set_chdis(true);
        hcchar.set_chena(has_queue_space);
        r.hcchar(ch).write_value(hcchar);
        state.halt_queued.store(has_queue_space, Ordering::Relaxed);
    });
}

/// USB OTG Host Driver.
pub struct OtgHost<'d> {
    instance: OtgHostInstance<'d>,
    inited: bool,
    connected: bool,
}

impl<'d> OtgHost<'d> {
    /// Create a new OTG host driver.
    pub fn new(instance: OtgHostInstance<'d>) -> Self {
        Self {
            instance,
            inited: false,
            connected: false,
        }
    }

    /// Returns a copyable handle for suspending and resuming the root port.
    pub fn port_control(&self) -> OtgHostPortControl<'d> {
        OtgHostPortControl {
            regs: self.instance.regs,
            state: self.instance.state,
        }
    }

    async fn configure_as_host(&self) -> Result<(), PipeError> {
        let r = self.instance.regs;
        let phy_type = self.instance.phy_type;

        // Wait for AHB bus to be idle before configuring registers.
        wait_for_hardware(|| r.grstctl().read().ahbidl()).await?;

        // Configure GCCFG for host mode based on core version.
        // The register layout varies across DWC2 revisions; use CID to select.
        let core_id = r.cid().read().0;
        match core_id {
            0x0000_1000 | 0x0000_1100 | 0x0000_1200 => {
                // v1 cores (STM32F2/F4): power up internal transceiver, disable VBUS sensing.
                r.gccfg_v1().modify(|w| {
                    w.set_pwrdwn(phy_type.internal());
                    w.set_novbussens(true);
                    w.set_vbusasen(false);
                    w.set_vbusbsen(false);
                });
            }
            0x0000_2000 | 0x0000_2100 | 0x0000_2300 | 0x0000_3000 | 0x0000_3100 => {
                // v2/v3 cores (STM32F446/H7): power up PHY, disable VBUS detection.
                r.gccfg_v2().modify(|w| {
                    w.set_pwrdwn(phy_type.internal() && !phy_type.high_speed());
                    w.set_phyhsen(phy_type.internal() && phy_type.high_speed());
                    w.set_vbden(false);
                });
            }
            0x0000_5000 | 0x0000_6100 => {
                // v5 cores (STM32U5/WBA): enable host pull-downs, clear VBUS override.
                r.gccfg_v3().modify(|w| {
                    w.set_forcehostpd(true);
                    w.set_vbvaloval(false);
                    w.set_vbvaloven(false);
                });
            }
            _ => {} // Unknown core; rely on HAL-layer configuration.
        }

        r.gusbcfg().modify(|w| {
            // Force host mode
            w.set_fhmod(true);
            w.set_fdmod(false);
            // Enable internal full-speed PHY
            w.set_physel(phy_type.internal() && !phy_type.high_speed());
        });

        with_timeout(Duration::from_millis(50), async {
            while !r.gintsts().read().cmod() {
                Timer::after_millis(1).await;
            }
        })
        .await
        .map_err(|_| PipeError::Timeout)
    }

    async fn init_host(&self) -> Result<(), PipeError> {
        let r = self.instance.regs;

        // Ensure PHY clock is running (clear any power/clock gating).
        r.pcgcctl().write_value(Default::default());

        // Configure HCFG: set PHY clock.
        // fslspcs=0: 30/60 MHz (HS PHY); fslspcs=1: 48 MHz (FS PHY).
        r.hcfg().modify(|w| {
            w.set_fslspcs(if self.instance.phy_type.high_speed() {
                0
            } else {
                1
            });
        });

        // Configure FIFO sizes for host mode:
        // RX FIFO: half of total
        // Non-periodic TX FIFO: quarter
        // Periodic TX FIFO: quarter
        let total = self.instance.fifo_depth_words;
        let rx_size = total / 2;
        let nptx_size = total / 4;
        let ptx_size = total - rx_size - nptx_size;

        critical_section::with(|_| {
            r.grxfsiz().modify(|w| w.set_rxfd(rx_size));

            // Non-periodic TX FIFO (used for control and bulk OUT)
            r.hnptxfsiz().write(|w| {
                w.set_sa(rx_size);
                w.set_fd(nptx_size);
            });

            // Periodic TX FIFO (used for interrupt and isochronous)
            r.hptxfsiz().write(|w| {
                w.set_sa(rx_size + nptx_size);
                w.set_fd(ptx_size);
            });
        });

        flush_fifos(r).await?;

        // Power the port
        let safe_val = hprt_read_safe(r);
        r.hprt().write(|w| {
            w.0 = safe_val;
            w.set_ppwr(true);
        });

        // Clear all pending interrupts
        r.gintsts()
            .write_value(crate::otg_v1::regs::Gintsts(0xFFFF_FFFF));

        // Enable host-mode interrupts
        r.gintmsk().write(|w| {
            w.set_prtim(true); // Port interrupt
            w.set_hcim(true); // Host channel interrupt
            w.set_discint(true); // Disconnect interrupt
            w.set_rxflvlm(true); // RX FIFO non-empty
            w.set_sofm(true); // SOF required for periodic (interrupt/isochronous) transfers
        });

        // Enable global interrupt.
        r.gahbcfg().write(|w| w.set_gint(true));
        Ok(())
    }

    async fn recover_controller(&self) -> Result<(), PipeError> {
        let OtgHostInstance { regs: r, state, .. } = self.instance;
        // Every old pipe still owns its channel index until its Drop completes.
        // Recovery invalidates transfers and wakes them before we wait here.
        self.wait_for_pipe_release().await;

        r.gahbcfg().write(|w| w.set_gint(false));
        r.pcgcctl().write_value(Default::default());
        wait_for_hardware(|| r.grstctl().read().ahbidl()).await?;
        r.grstctl().write(|w| w.set_csrst(true));
        wait_for_hardware(|| !r.grstctl().read().csrst()).await?;
        self.configure_as_host().await?;

        state.fields.port_event.store(0, Ordering::Release);
        state.fields.suspended.store(false, Ordering::Release);
        state.preamble_queue(|queue| *queue = PreambleQueue::default());
        self.init_host().await?;
        for channel in state.channels {
            channel.result.store(0, Ordering::Release);
            channel.halt_queued.store(false, Ordering::Relaxed);
            channel.lease.lock(|lease| lease.set(ChannelLease::Free));
        }
        state.fields.needs_recovery.store(false, Ordering::Release);
        // Soft reset can consume the original connect interrupt while the
        // device remains attached. Re-run root reset from the live port status.
        if r.hprt().read().pcsts() {
            state
                .fields
                .port_event
                .fetch_or(PORT_EVENT_CONNECTED, Ordering::Release);
        }
        Ok(())
    }

    async fn wait_for_pipe_release(&self) {
        let state = self.instance.state;
        poll_fn(|cx| {
            state.fields.port_waker.register(cx.waker());
            if state.channels.iter().any(ChannelState::is_owned) {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    fn service_retiring_channels(&self) -> bool {
        let OtgHostInstance { regs: r, state, .. } = self.instance;
        let mut pending = false;
        for (index, channel) in state.channels.iter().enumerate() {
            let timed_out = channel.lease.lock(|lease| {
                channel.reap(r, index, lease);
                if let ChannelLease::Retiring(deadline) = lease.get() {
                    if Instant::now() >= deadline {
                        return true;
                    }
                    request_channel_halt(r, index, channel);
                    pending = true;
                }
                false
            });
            if timed_out {
                warn!("otg-host: dropped channel {} failed to halt", index);
                state.request_recovery();
                break;
            }
        }
        pending
    }

    async fn wait_for_port_event(&self, wanted: u8) -> u8 {
        let state = self.instance.state;
        let take_event = || {
            for event in [PORT_EVENT_OVERCURRENT, PORT_EVENT_DISCONNECTED, wanted] {
                if state.fields.port_event.load(Ordering::Acquire) & event != 0 {
                    state.fields.port_event.fetch_and(!event, Ordering::AcqRel);
                    return Some(event);
                }
            }
            None
        };
        loop {
            // A dropped pipe needs a bounded halt even when no other device
            // tries to allocate a channel. No timer runs on an idle bus.
            let registering = poll_fn(|cx| {
                state.fields.port_waker.register(cx.waker());
                if state.needs_recovery() {
                    Poll::Ready(Some(0))
                } else if let Some(event) = take_event() {
                    Poll::Ready(Some(event))
                } else if self.service_retiring_channels() {
                    Poll::Ready(None)
                } else if state.needs_recovery() {
                    Poll::Ready(Some(0))
                } else {
                    Poll::Pending
                }
            });
            if let Some(event) = registering.await {
                return event;
            }
            Timer::after(CHANNEL_HALT_POLL_INTERVAL).await;
        }
    }
}

async fn wait_for_hardware(mut ready: impl FnMut() -> bool) -> Result<(), PipeError> {
    with_timeout(CONTROLLER_TIMEOUT, async {
        while !ready() {
            Timer::after(CHANNEL_HALT_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_| PipeError::Timeout)
}

async fn flush_fifos(r: Otg) -> Result<(), PipeError> {
    r.grstctl().write(|w| {
        w.set_rxfflsh(true);
        w.set_txfflsh(true);
        w.set_txfnum(0x10); // all TX FIFOs
    });
    wait_for_hardware(|| {
        let status = r.grstctl().read();
        !status.rxfflsh() && !status.txfflsh()
    })
    .await
}

/// Bus-wide root-port power-state control for an initialized OTG host.
///
/// The handle shares the controller state with every allocated channel so
/// transfers wait across suspend instead of treating the missing transaction
/// interrupt as a controller failure.
#[derive(Clone, Copy)]
pub struct OtgHostPortControl<'d> {
    regs: Otg,
    state: HostState<'d>,
}

impl OtgHostPortControl<'_> {
    /// End the root session and reinitialize the OTG controller.
    ///
    /// The controller emits a disconnect event and waits for old pipes to be
    /// dropped before resetting the hardware and detecting the attached device.
    pub fn request_recovery(&self) {
        self.state.request_recovery();
    }

    /// Suspends the root port and pauses every allocated host channel.
    pub async fn suspend(&self) {
        if self.state.needs_recovery() || self.state.fields.suspended.swap(true, Ordering::AcqRel) {
            return;
        }

        for (index, channel) in self.state.channels.iter().enumerate() {
            if channel.is_owned() {
                request_channel_halt(self.regs, index, channel);
            }
        }
        Timer::after_millis(1).await;
        if !self.state.fields.suspended.load(Ordering::Acquire) {
            return;
        }

        let safe_val = hprt_read_safe(self.regs);
        self.regs.hprt().write(|w| {
            w.0 = safe_val;
            w.set_psusp(true);
        });

        for channel in self.state.channels {
            if channel.is_owned() {
                channel.result.fetch_or(EV_SUSPEND, Ordering::Release);
                channel.waker.wake();
            }
        }
    }

    /// Resumes the root port and releases paused channel transfers.
    pub async fn resume(&self) {
        if self.state.needs_recovery() || !self.state.fields.suspended.load(Ordering::Acquire) {
            return;
        }

        // USB 2.0 resume signaling from a host must last at least 20 ms.
        let safe_val = hprt_read_safe(self.regs);
        self.regs.hprt().write(|w| {
            w.0 = safe_val;
            w.set_psusp(true);
            w.set_pres(true);
        });
        Timer::after_millis(20).await;
        let safe_val = hprt_read_safe(self.regs);
        self.regs.hprt().write(|w| {
            w.0 = safe_val;
            w.set_psusp(false);
            w.set_pres(false);
        });

        self.state.fields.suspended.store(false, Ordering::Release);
        for channel in self.state.channels {
            if channel.is_owned() {
                channel.waker.wake();
            }
        }
    }
}

/// Pipe allocator handle for [`OtgHost`].
///
/// Obtained from [`UsbHostController::allocator`]. Holds only `Copy` handles
/// to the controller's `'d`-borrowed state, so it can be freely copied and
/// retained by class drivers independently of the controller's `&mut` borrow.
pub struct OtgHostAllocator<'d> {
    regs: Otg,
    state: HostState<'d>,
}

impl<'d> Clone for OtgHostAllocator<'d> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'d> Copy for OtgHostAllocator<'d> {}

impl<'d> UsbHostAllocator<'d> for OtgHostAllocator<'d> {
    type Pipe<T: pipe::Type, D: pipe::Direction> = Channel<'d, T, D>;

    fn alloc_pipe<T: pipe::Type, D: pipe::Direction>(
        &self,
        addr: u8,
        endpoint: &EndpointInfo,
        split: Option<SplitInfo>,
    ) -> Result<Self::Pipe<T, D>, HostError> {
        let ep_number = endpoint.addr.index() as u8;
        let max_packet_size = endpoint.max_packet_size;
        let interval_ms = endpoint.interval_ms;

        // Read device speed from port_speed atomic (stored by ISR)
        let speed_code = self.state.fields.port_speed.load(Ordering::Acquire);
        let is_low_speed = match split {
            Some(split) => split.device_speed() == SplitSpeed::Low,
            None => speed_code == 1,
        };

        for (i, channel) in self
            .state
            .channels
            .iter()
            .enumerate()
            .take(MAX_HOST_CHANNELS)
        {
            let claimed = channel.lease.lock(|lease| {
                if self.state.needs_recovery() {
                    return false;
                }
                channel.reap(self.regs, i, lease);
                if !matches!(lease.get(), ChannelLease::Free) {
                    return false;
                }
                lease.set(ChannelLease::Owned);
                channel.result.store(0, Ordering::Release);
                true
            });
            if claimed {
                return Ok(Channel {
                    regs: self.regs,
                    state: self.state,
                    index: i,
                    device_address: addr,
                    ep_number,
                    max_packet_size,
                    interval_ms,
                    next_periodic_poll: Instant::from_ticks(0),
                    periodic_error_count: 0,
                    irq_recovery_count: Cell::new(0),
                    is_low_speed,
                    split,
                    data_toggle: false,
                    phantom: PhantomData,
                });
            }
        }

        if self.state.needs_recovery() {
            Err(PipeError::Disconnected.into())
        } else {
            Err(HostError::OutOfPipes)
        }
    }
}

impl<'d> UsbHostController<'d> for OtgHost<'d> {
    type Allocator = OtgHostAllocator<'d>;

    fn allocator(&self) -> Self::Allocator {
        OtgHostAllocator {
            regs: self.instance.regs,
            state: self.instance.state,
        }
    }

    async fn wait_for_device_event(&mut self) -> DeviceEvent {
        let OtgHostInstance {
            regs: r,
            state,
            phy_type,
            ..
        } = self.instance;
        loop {
            if state.needs_recovery() {
                if self.inited {
                    self.inited = false;
                    self.connected = false;
                    return DeviceEvent::Disconnected;
                }
                if self.recover_controller().await.is_err() {
                    warn!("otg-host: controller reset failed; retrying");
                    Timer::after_millis(100).await;
                    continue;
                }
                self.inited = true;
            } else if !self.inited {
                if self.configure_as_host().await.is_err() || self.init_host().await.is_err() {
                    state.request_recovery();
                    continue;
                }
                self.inited = true;
                if r.hprt().read().pcsts() {
                    state
                        .fields
                        .port_event
                        .fetch_or(PORT_EVENT_CONNECTED, Ordering::Release);
                }
            }

            let wanted = if self.connected {
                0
            } else {
                PORT_EVENT_CONNECTED
            };
            let event = self.wait_for_port_event(wanted).await;
            match event {
                0 => continue,
                PORT_EVENT_DISCONNECTED | PORT_EVENT_OVERCURRENT => return self.end_session(event),
                _ => {}
            }

            self.wait_for_pipe_release().await;
            if state.needs_recovery() || !r.hprt().read().pcsts() {
                continue;
            }
            state
                .fields
                .port_event
                .fetch_and(!PORT_EVENT_ENABLED, Ordering::AcqRel);
            if self.reset_port().await.is_err() {
                warn!("otg-host: root reset could not halt channels or flush FIFOs");
                state.request_recovery();
                continue;
            }

            let event = with_timeout(
                PORT_ENABLE_TIMEOUT,
                self.wait_for_port_event(PORT_EVENT_ENABLED),
            )
            .await;
            match event {
                Ok(PORT_EVENT_ENABLED) => {
                    let speed = match state.fields.port_speed.load(Ordering::Acquire) {
                        1 => Speed::Low,
                        2 => Speed::High,
                        _ => Speed::Full,
                    };
                    if let Some((fslspcs, frivl)) =
                        root_port_frame_timing(speed, phy_type.high_speed())
                    {
                        r.hcfg().modify(|w| w.set_fslspcs(fslspcs));
                        r.hfir().write(|w| w.set_frivl(frivl));
                    }
                    self.connected = true;
                    return DeviceEvent::Connected(speed);
                }
                Ok(0) => continue,
                Ok(event) => return self.end_session(event),
                Err(_) if r.hprt().read().pcsts() => {
                    warn!("otg-host: root port did not enable after reset");
                    state.request_recovery();
                }
                Err(_) => return self.end_session(PORT_EVENT_DISCONNECTED),
            }
        }
    }

    async fn bus_reset(&mut self) {
        if self.reset_port().await.is_err() {
            self.instance.state.request_recovery();
        }
    }
}

impl OtgHost<'_> {
    fn end_session(&mut self, event: u8) -> DeviceEvent {
        self.connected = false;
        let state = self.instance.state;
        leave_suspend_after_disconnect(self.instance.regs, &state);
        if !self.instance.regs.hprt().read().pcsts() {
            state
                .fields
                .port_event
                .fetch_and(!PORT_EVENT_CONNECTED, Ordering::AcqRel);
        }
        for channel in state.channels {
            if channel.is_owned() {
                channel.result.fetch_or(EV_DISCONNECT, Ordering::Release);
                channel.waker.wake();
            }
        }
        if event == PORT_EVENT_OVERCURRENT {
            DeviceEvent::Overcurrent
        } else {
            DeviceEvent::Disconnected
        }
    }

    async fn reset_port(&self) -> Result<(), PipeError> {
        let OtgHostInstance { regs: r, state, .. } = self.instance;
        wait_for_hardware(|| {
            let mut active = false;
            for (ch, channel) in state.channels.iter().enumerate() {
                if r.hcchar(ch).read().chena() {
                    request_channel_halt(r, ch, channel);
                    active = true;
                }
            }
            !active
        })
        .await?;

        r.haintmsk().write(|w| w.set_haintm(0));
        for ch in 0..state.channels.len() {
            r.hcint(ch)
                .write_value(crate::otg_v1::regs::Hcint(0xFFFF_FFFF));
        }
        flush_fifos(r).await?;
        state.preamble_queue(|queue| *queue = PreambleQueue::default());

        // Assert reset on the port.
        let safe_val = hprt_read_safe(r);
        r.hprt().write(|w| {
            w.0 = safe_val;
            w.set_prst(true);
            w.set_ppwr(true);
        });

        // USB spec requires reset to be held for at least 10ms; use 50ms to be safe.
        embassy_time::Timer::after_millis(50).await;

        // De-assert reset.
        let safe_val = hprt_read_safe(r);
        r.hprt().write(|w| {
            w.0 = safe_val;
            w.set_prst(false);
            w.set_ppwr(true);
        });

        // Wait for the device to recover after reset de-assertion.
        embassy_time::Timer::after_millis(20).await;
        Ok(())
    }
}

/// A USB host channel for performing transfers.
///
/// The channel is automatically released when dropped.
pub struct Channel<'d, T: pipe::Type, D: pipe::Direction> {
    regs: Otg,
    state: HostState<'d>,
    index: usize,
    device_address: u8,
    ep_number: u8,
    max_packet_size: u16,
    interval_ms: u8,
    next_periodic_poll: Instant,
    periodic_error_count: u8,
    irq_recovery_count: Cell<u32>,
    is_low_speed: bool,
    split: Option<SplitInfo>,
    data_toggle: bool,
    phantom: PhantomData<(T, D)>,
}

// SAFETY: Channel only accesses its own state in the shared HostState.
unsafe impl<T: pipe::Type, D: pipe::Direction> Send for Channel<'_, T, D> {}

struct PreambleTurn<'d> {
    state: HostState<'d>,
    index: usize,
}

impl<'d> PreambleTurn<'d> {
    fn new(state: HostState<'d>, index: usize) -> Self {
        state.preamble_queue(|queue| queue.push(index));
        Self { state, index }
    }
}

impl Drop for PreambleTurn<'_> {
    fn drop(&mut self) {
        if let Some(next) = self.state.preamble_queue(|queue| queue.remove(self.index)) {
            self.state.channels[next].waker.wake();
        }
    }
}

struct TransferCancellation<'a, 'd, T: pipe::Type, D: pipe::Direction> {
    channel: &'a Channel<'d, T, D>,
    armed: bool,
}

impl<'a, 'd, T: pipe::Type, D: pipe::Direction> TransferCancellation<'a, 'd, T, D> {
    fn new(channel: &'a Channel<'d, T, D>) -> Self {
        Self {
            channel,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<T: pipe::Type, D: pipe::Direction> Drop for TransferCancellation<'_, '_, T, D> {
    fn drop(&mut self) {
        if self.armed {
            self.channel.cancel_transfer();
        }
    }
}

impl<T: pipe::Type, D: pipe::Direction> Drop for Channel<'_, T, D> {
    fn drop(&mut self) {
        self.cancel_transfer();
        let channel = &self.state.channels[self.index];
        channel.lease.lock(|lease| {
            let retiring =
                self.state.needs_recovery() || self.regs.hcchar(self.index).read().chena();
            lease.set(if retiring {
                ChannelLease::Retiring(Instant::now() + CHANNEL_HALT_TIMEOUT)
            } else {
                ChannelLease::Free
            });
        });
        self.state.fields.port_waker.wake();
    }
}

impl<'d, T: pipe::Type, D: pipe::Direction> Channel<'d, T, D> {
    fn configure_channel(
        &self,
        dir_in: bool,
        ep_type: EndpointType,
        pktcnt: u16,
        xfrsiz: u32,
        dpid: u8,
    ) {
        let r = self.regs;
        let ch = self.index;
        trace!(
            "otg-host: configure ch={} dir_in={} ep_type={} dad={} ep={} mps={} pktcnt={} xfrsiz={} dpid={} lsdev={} split={:?}",
            ch,
            dir_in,
            ep_type as u8,
            self.device_address,
            self.ep_number,
            self.max_packet_size,
            pktcnt,
            xfrsiz,
            dpid,
            self.is_low_speed,
            self.split,
        );

        self.state.channels[ch]
            .halt_queued
            .store(false, Ordering::Relaxed);

        // Configure split routing before enabling the host channel. The ESP32-S3
        // FS controller reaches low-speed devices behind a full-speed hub with
        // HCCHAR.LSDEV/PRE, not a high-speed TT split transaction, so keep
        // HCSPLT clear in that topology.
        if let Some(split) = self.split {
            if self.state.fields.port_speed.load(Ordering::Acquire) == 2 {
                let hcsplt = (1u32 << 31)
                    | (((split.hub_addr() as u32) & 0x7f) << 7)
                    | ((split.port() as u32) & 0x7f);
                r.hcsplt(ch).write_value(hcsplt);
            } else {
                r.hcsplt(ch).write_value(0);
            }
        } else {
            r.hcsplt(ch).write_value(0);
        }

        // Configure channel characteristics
        let is_periodic = matches!(ep_type, EndpointType::Interrupt | EndpointType::Isochronous);
        r.hcchar(ch).write(|w| {
            w.set_mpsiz(self.max_packet_size);
            w.set_epnum(self.ep_number);
            w.set_epdir(dir_in);
            w.set_lsdev(self.is_low_speed);
            w.set_eptyp(match ep_type {
                EndpointType::Control => vals::Eptyp::CONTROL,
                EndpointType::Isochronous => vals::Eptyp::ISOCHRONOUS,
                EndpointType::Bulk => vals::Eptyp::BULK,
                EndpointType::Interrupt => vals::Eptyp::INTERRUPT,
            });
            w.set_dad(self.device_address);
            // Multi-Count must be ≥ 1 per the DWC2 programming guide; MC = 0 is
            // reserved even for non-periodic channels where the field has no
            // scheduling meaning.
            w.set_mcnt(1);
            if is_periodic {
                // Schedule on the opposite frame parity so the transfer starts on the next SOF.
                let current_frame = r.hfnum().read().frnum();
                w.set_oddfrm(current_frame & 1 == 0);
            }
        });

        // Configure transfer size
        r.hctsiz(ch).write(|w| {
            w.set_xfrsiz(xfrsiz);
            w.set_pktcnt(pktcnt);
            w.set_dpid(dpid);
        });

        // Enable channel interrupt mask
        r.hcintmsk(ch).write(|w| {
            w.set_xfrcm(true);
            w.set_chhm(true);
            w.set_stallm(true);
            w.set_nakm(true);
            // HCINTMSK bit 6: NYET response (HS bulk OUT PING protocol).
            // Named `nyet` (no `m` suffix) in the PAC.
            w.set_nyet(true);
            w.set_txerrm(true);
            w.set_bberrm(true);
            w.set_frmorm(true);
            w.set_dterrm(true);
        });

        // Clear any pending channel interrupts
        r.hcint(ch)
            .write_value(crate::otg_v1::regs::Hcint(0xFFFF_FFFF));

        // Clear result
        self.state.channels[ch].result.store(0, Ordering::Release);

        // Unmask only after stale hardware and software events are gone.
        critical_section::with(|_| {
            r.haintmsk().modify(|w| {
                w.set_haintm(w.haintm() | (1 << ch));
            });
        });
    }

    fn enable_channel(&self) {
        let r = self.regs;
        let ch = self.index;
        r.hcchar(ch).modify(|w| {
            w.set_chena(true);
            w.set_chdis(false);
        });
    }

    fn request_halt(&self) {
        request_channel_halt(self.regs, self.index, &self.state.channels[self.index]);
    }

    #[inline(always)]
    fn uses_preamble(&self) -> bool {
        self.is_low_speed
            && self.split.is_some()
            && self.state.fields.port_speed.load(Ordering::Acquire) == 0
    }

    async fn reserve_preamble(&self) -> Result<PreambleTurn<'d>, PipeError> {
        // Register exactly once. Only the head may wait for the hardware gap.
        // Cancellation removes this entry, even if the transfer never starts.
        let turn = PreambleTurn::new(self.state, self.index);
        let previous = poll_fn(|cx| {
            self.state.channels[self.index].waker.register(cx.waker());
            if self.is_disconnected() || !self.regs.hprt().read().pena() {
                return Poll::Ready(Err(PipeError::Disconnected));
            }
            self.state.preamble_queue(|queue| {
                if queue.front() == Some(self.index) {
                    Poll::Ready(Ok(queue.previous))
                } else {
                    Poll::Pending
                }
            })
        })
        .await?;
        self.wait_until_running().await?;
        if let Some(channel) = previous {
            self.wait_for_preamble_gap(channel).await?;
        }
        self.state
            .preamble_queue(|queue| queue.previous = Some(self.index));
        Ok(turn)
    }

    async fn wait_for_preamble_gap(&self, previous: usize) -> Result<(), PipeError> {
        let mut halted_at = None;
        let mut deadline = Instant::now() + CHANNEL_HALT_TIMEOUT;
        loop {
            if self.state.fields.suspended.load(Ordering::Acquire) {
                self.wait_until_running().await?;
                halted_at = None;
                deadline = Instant::now() + CHANNEL_HALT_TIMEOUT;
            }
            if self.is_disconnected() || !self.regs.hprt().read().pena() {
                return Err(PipeError::Disconnected);
            }
            let ch = self.regs.hcchar(previous).read();
            if ch.lsdev() && ch.chena() {
                request_channel_halt(self.regs, previous, &self.state.channels[previous]);
            } else {
                // Leave a full millisecond for an SOF to go out on the bus.
                let frame = self.regs.hfnum().read().frnum();
                let now = Instant::now();
                let (previous_frame, until) =
                    *halted_at.get_or_insert((frame, now + Duration::from_millis(1)));
                if now >= until && frame != previous_frame {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                self.state.request_recovery();
                return Err(PipeError::Timeout);
            }
            Timer::after(CHANNEL_HALT_POLL_INTERVAL).await;
        }
    }

    fn retry_preamble_error(&self, event: &ChannelEvent, failures: &mut u8, limit: u8) -> bool {
        if !matches!(
            event,
            ChannelEvent::TransactionError
                | ChannelEvent::FrameOverrun
                | ChannelEvent::Error(PipeError::DataToggleError)
        ) {
            *failures = 0;
            return false;
        }
        *failures += 1;
        self.request_halt();
        *failures < limit
    }

    async fn wait_for_idle_channel(&self) -> Result<(), PipeError> {
        let active = || self.regs.hcchar(self.index).read().chena();
        loop {
            self.wait_until_running().await?;
            if !active() {
                return Ok(());
            }
            // CHENA may remain set across a frame. Yield the interrupt
            // executor while it clears, and never reprogram an active pipe.
            if with_timeout(CHANNEL_HALT_TIMEOUT, async {
                while active() && !self.state.fields.suspended.load(Ordering::Acquire) {
                    self.request_halt();
                    if active() {
                        Timer::after(CHANNEL_HALT_POLL_INTERVAL).await;
                    }
                }
            })
            .await
            .is_err()
                && active()
            {
                self.state.request_recovery();
                warn!(
                    "otg-host: channel halt timed out ch={} addr={} ep={}",
                    self.index, self.device_address, self.ep_number
                );
                return Err(PipeError::Timeout);
            }
        }
    }

    fn cancel_transfer(&self) {
        let r = self.regs;
        let ch = self.index;

        critical_section::with(|_| {
            self.clear_rx_buffer();
            r.haintmsk().modify(|w| {
                w.set_haintm(w.haintm() & !(1 << ch));
            });
            r.hcint(ch)
                .write_value(crate::otg_v1::regs::Hcint(0xFFFF_FFFF));
            self.state.channels[ch].result.store(0, Ordering::Release);
        });
        // Future cancellation and pipe drop must return synchronously. The
        // next transfer waits for CHENA before it can reuse this channel.
        self.request_halt();
    }

    fn write_fifo(&self, data: &[u8]) {
        let r = self.regs;
        let ch = self.index;

        let mut chunks = data.chunks_exact(4);
        for chunk in &mut chunks {
            let word = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            r.fifo(ch).write_value(crate::otg_v1::regs::Fifo(word));
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            let mut word_bytes = [0u8; 4];
            word_bytes[..rem.len()].copy_from_slice(rem);
            let word = u32::from_ne_bytes(word_bytes);
            r.fifo(ch).write_value(crate::otg_v1::regs::Fifo(word));
        }
    }

    fn setup_rx_buffer(&self, buf: &mut [u8]) {
        let ch_state = &self.state.channels[self.index];
        unsafe {
            *ch_state.rx_buffer.get() = buf.as_mut_ptr();
            *ch_state.rx_count.get() = 0;
            *ch_state.rx_capacity.get() = buf.len();
        }
    }

    fn clear_rx_buffer(&self) {
        let ch_state = &self.state.channels[self.index];
        unsafe {
            *ch_state.rx_buffer.get() = core::ptr::null_mut();
            *ch_state.rx_count.get() = 0;
            *ch_state.rx_capacity.get() = 0;
        }
    }

    fn rx_count(&self) -> usize {
        unsafe { *self.state.channels[self.index].rx_count.get() }
    }

    async fn wait_for_periodic_slot(&mut self) {
        let now = Instant::now();
        if self.next_periodic_poll > now {
            Timer::at(self.next_periodic_poll).await;
        }
        self.next_periodic_poll =
            Instant::now() + Duration::from_millis(self.interval_ms.max(1) as u64);
    }

    async fn wait_for_result(&self) -> u16 {
        poll_fn(|cx| {
            let ch_state = &self.state.channels[self.index];
            ch_state.waker.register(cx.waker());

            if self.state.needs_recovery() {
                return Poll::Ready(EV_DISCONNECT);
            }
            let events = ch_state.result.fetch_and(EV_DISCONNECT, Ordering::AcqRel);
            if events != 0 {
                Poll::Ready(events)
            } else {
                Poll::Pending
            }
        })
        .await
    }

    async fn wait_for_transaction(
        &self,
        bounded: bool,
        irq_losses: &mut u8,
    ) -> Result<Option<u16>, PipeError> {
        if !bounded {
            return Ok(Some(self.wait_for_result().await));
        }
        match with_timeout(PERIODIC_TRANSACTION_TIMEOUT, self.wait_for_result()).await {
            Ok(events) => {
                *irq_losses = 0;
                Ok(Some(events))
            }
            Err(_) => {
                *irq_losses += 1;
                let total = self.irq_recovery_count.get().saturating_add(1);
                self.irq_recovery_count.set(total);
                if total.is_power_of_two() {
                    warn!(
                        "otg-host: transaction interrupt lost ch={} addr={} ep={} recoveries={}",
                        self.index, self.device_address, self.ep_number, total
                    );
                }
                if *irq_losses >= MAX_IRQ_LOSSES {
                    warn!("otg-host: repeated transaction IRQ loss; resetting controller");
                    self.state.request_recovery();
                    Err(PipeError::Timeout)
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn classify_events(events: u16) -> ChannelEvent {
        if events & EV_DISCONNECT != 0 {
            ChannelEvent::Error(PipeError::Disconnected)
        } else if events & EV_SUSPEND != 0 {
            ChannelEvent::Suspended
        } else if events & EV_STALL != 0 {
            ChannelEvent::Error(PipeError::Stall)
        } else if events & EV_DTERR != 0 {
            ChannelEvent::Error(PipeError::DataToggleError)
        } else if events & EV_BBERR != 0 {
            ChannelEvent::Error(PipeError::Babble)
        } else if events & EV_TXERR != 0 {
            ChannelEvent::TransactionError
        } else if events & EV_FRMOR != 0 {
            ChannelEvent::FrameOverrun
        } else if events & EV_XFRC != 0 {
            ChannelEvent::Complete
        } else if events & EV_NYET != 0 {
            ChannelEvent::Nyet
        } else if events & EV_NAK != 0 {
            ChannelEvent::Nak
        } else if events & EV_CHH != 0 {
            ChannelEvent::Halted
        } else {
            ChannelEvent::None
        }
    }

    #[inline(always)]
    fn is_disconnected(&self) -> bool {
        self.state.needs_recovery()
            || self.state.channels[self.index]
                .result
                .load(Ordering::Acquire)
                & EV_DISCONNECT
                != 0
    }

    async fn wait_until_running(&self) -> Result<(), PipeError> {
        poll_fn(|cx| {
            let channel = &self.state.channels[self.index];
            channel.waker.register(cx.waker());
            if self.is_disconnected() {
                Poll::Ready(Err(PipeError::Disconnected))
            } else if self.state.fields.suspended.load(Ordering::Acquire) {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        })
        .await
    }

    /// Execute an OUT transfer on this channel, retrying indefinitely on NAK/NYET.
    ///
    /// Per USB spec, NAK is a legitimate "try again" response with no
    /// time bound; the caller is responsible for cancelling on its own
    /// deadline if one is needed. Disconnect is still surfaced via
    /// [`PipeError::Disconnected`].
    async fn do_out_transfer(
        &mut self,
        ep_type: EndpointType,
        data: &[u8],
        dpid: u8,
    ) -> Result<(), PipeError> {
        let pktcnt = if data.is_empty() {
            1
        } else {
            ((data.len() as u32 + self.max_packet_size as u32 - 1) / self.max_packet_size as u32)
                as u16
        };

        // `do_ping` survives across retries: on NYET from a HS device we
        // must issue a PING token before the next OUT, but configure_channel
        // rewrites HCTSIZ each iteration so we re-assert it here.
        let mut do_ping = false;
        let uses_preamble = self.uses_preamble();
        let mut preamble_failures = 0;
        let mut irq_losses = 0;
        loop {
            self.wait_for_idle_channel().await?;
            let preamble = if uses_preamble {
                Some(self.reserve_preamble().await?)
            } else {
                None
            };
            self.configure_channel(false, ep_type, pktcnt, data.len() as u32, dpid);
            if do_ping {
                self.regs.hctsiz(self.index).modify(|w| w.set_doping(true));
                do_ping = false;
            }
            let mut cancellation = TransferCancellation::new(self);
            self.enable_channel();
            self.write_fifo(data);

            let Some(events) = self
                .wait_for_transaction(uses_preamble, &mut irq_losses)
                .await?
            else {
                // Abort the transfer before its PRE turn passes to the next pipe.
                continue;
            };
            cancellation.disarm();
            drop(cancellation);
            drop(preamble);
            let event = Self::classify_events(events);
            if uses_preamble
                && self.retry_preamble_error(&event, &mut preamble_failures, MAX_TRANSACTION_ERRORS)
            {
                continue;
            }
            match event {
                ChannelEvent::Complete => return Ok(()),
                ChannelEvent::Nyet => {
                    do_ping = true;
                    yield_now().await;
                    continue;
                }
                ChannelEvent::Nak | ChannelEvent::Halted | ChannelEvent::None => {
                    yield_now().await;
                    continue;
                }
                ChannelEvent::Suspended => {
                    self.request_halt();
                    continue;
                }
                ChannelEvent::TransactionError | ChannelEvent::FrameOverrun => {
                    return Err(PipeError::BadResponse);
                }
                ChannelEvent::Error(error) => return Err(error),
            }
        }
    }

    /// Execute an IN transfer on this channel, retrying indefinitely on NAK.
    ///
    /// Per USB spec, NAK is a legitimate "try again" response with no
    /// time bound; the caller is responsible for cancelling on its own
    /// deadline if one is needed. Disconnect is still surfaced via
    /// [`PipeError::Disconnected`].
    async fn do_in_transfer(
        &mut self,
        ep_type: EndpointType,
        buf: &mut [u8],
        dpid: u8,
    ) -> Result<usize, PipeError> {
        // For interrupt/isochronous endpoints, only request one packet per transfer.
        // The device sends at most one packet per (micro)frame.
        let is_periodic = matches!(ep_type, EndpointType::Interrupt | EndpointType::Isochronous);
        let xfer_size = if is_periodic {
            (buf.len() as u32).min(self.max_packet_size as u32)
        } else {
            buf.len() as u32
        };
        let pktcnt: u16 = if is_periodic {
            1
        } else if buf.is_empty() {
            1
        } else {
            ((buf.len() as u32 + self.max_packet_size as u32 - 1) / self.max_packet_size as u32)
                as u16
        };
        let uses_preamble = self.uses_preamble();
        let preamble_error_limit = if is_periodic {
            MAX_PREAMBLE_INTERRUPT_ERRORS
        } else {
            MAX_TRANSACTION_ERRORS
        };
        let mut preamble_failures = 0;
        let mut irq_losses = 0;

        loop {
            if is_periodic {
                self.wait_for_periodic_slot().await;
            }
            self.wait_for_idle_channel().await?;
            let preamble = if uses_preamble {
                Some(self.reserve_preamble().await?)
            } else {
                None
            };
            self.configure_channel(true, ep_type, pktcnt, xfer_size, dpid);
            self.setup_rx_buffer(&mut buf[..xfer_size as usize]);
            let mut cancellation = TransferCancellation::new(self);
            self.enable_channel();
            let Some(events) = self
                .wait_for_transaction(is_periodic || uses_preamble, &mut irq_losses)
                .await?
            else {
                continue;
            };
            cancellation.disarm();
            drop(cancellation);
            let count = self.rx_count();
            self.clear_rx_buffer();
            drop(preamble);

            let event = Self::classify_events(events);
            if uses_preamble
                && self.retry_preamble_error(&event, &mut preamble_failures, preamble_error_limit)
            {
                continue;
            }
            match event {
                ChannelEvent::Complete => {
                    self.periodic_error_count = 0;
                    return Ok(count);
                }
                ChannelEvent::Nak
                | ChannelEvent::Nyet
                | ChannelEvent::Halted
                | ChannelEvent::None => {
                    self.periodic_error_count = 0;
                    if is_periodic {
                        self.request_halt();
                    }
                    yield_now().await;
                    continue;
                }
                ChannelEvent::Suspended => {
                    self.request_halt();
                    continue;
                }
                ChannelEvent::TransactionError | ChannelEvent::FrameOverrun
                    if is_periodic && !uses_preamble =>
                {
                    self.periodic_error_count = self.periodic_error_count.saturating_add(1);
                    self.request_halt();
                    if self.periodic_error_count >= MAX_TRANSACTION_ERRORS {
                        self.periodic_error_count = 0;
                        return Err(PipeError::BadResponse);
                    }
                    continue;
                }
                ChannelEvent::TransactionError | ChannelEvent::FrameOverrun => {
                    return Err(PipeError::BadResponse);
                }
                ChannelEvent::Error(error) => return Err(error),
            }
        }
    }

    /// Perform a control IN transfer (SETUP -> DATA IN -> STATUS OUT).
    async fn do_control_in(&mut self, setup: &[u8], buf: &mut [u8]) -> Result<usize, PipeError> {
        // SETUP phase
        self.do_out_transfer(EndpointType::Control, setup, vals::Dpid::SETUP.to_bits())
            .await?;

        // DATA IN phase
        let mut transferred = 0;
        if !buf.is_empty() {
            let mut offset = 0;
            let mut toggle = true; // DATA1
            while offset < buf.len() {
                let dpid = if toggle {
                    vals::Dpid::DATA1
                } else {
                    vals::Dpid::DATA0
                };
                let remaining = &mut buf[offset..];
                let chunk_size = remaining.len().min(self.max_packet_size as usize);
                let n = self
                    .do_in_transfer(
                        EndpointType::Control,
                        &mut remaining[..chunk_size],
                        dpid.to_bits(),
                    )
                    .await?;
                offset += n;
                toggle = !toggle;
                if n < self.max_packet_size as usize {
                    break;
                }
            }
            transferred = offset;
        }

        // STATUS phase: OUT ZLP with DATA1
        self.do_out_transfer(EndpointType::Control, &[], vals::Dpid::DATA1.to_bits())
            .await?;

        Ok(transferred)
    }

    /// Perform a control OUT transfer (SETUP -> DATA OUT -> STATUS IN).
    async fn do_control_out(&mut self, setup: &[u8], data: &[u8]) -> Result<(), PipeError> {
        // SETUP phase
        self.do_out_transfer(EndpointType::Control, setup, vals::Dpid::SETUP.to_bits())
            .await?;

        if !data.is_empty() {
            // DATA OUT phase
            let mut offset = 0;
            let mut toggle = true; // DATA1
            while offset < data.len() {
                let dpid = if toggle {
                    vals::Dpid::DATA1
                } else {
                    vals::Dpid::DATA0
                };
                let remaining = &data[offset..];
                let chunk_size = remaining.len().min(self.max_packet_size as usize);
                self.do_out_transfer(
                    EndpointType::Control,
                    &remaining[..chunk_size],
                    dpid.to_bits(),
                )
                .await?;
                offset += chunk_size;
                toggle = !toggle;
            }

            // STATUS phase: IN ZLP with DATA1
            let mut status_buf = [0u8; 0];
            self.do_in_transfer(
                EndpointType::Control,
                &mut status_buf,
                vals::Dpid::DATA1.to_bits(),
            )
            .await?;
        } else {
            // No data phase — STATUS direction is opposite of request direction
            let req_type = setup[0];
            let is_device_to_host = (req_type & 0x80) != 0;

            if is_device_to_host {
                self.do_out_transfer(EndpointType::Control, &[], vals::Dpid::DATA1.to_bits())
                    .await?;
            } else {
                let mut status_buf = [0u8; 0];
                self.do_in_transfer(
                    EndpointType::Control,
                    &mut status_buf,
                    vals::Dpid::DATA1.to_bits(),
                )
                .await?;
            }
        }

        Ok(())
    }
}

impl<T: pipe::Type, D: pipe::Direction> UsbPipe<T, D> for Channel<'_, T, D> {
    async fn control_in(&mut self, setup: &[u8; 8], buf: &mut [u8]) -> Result<usize, PipeError>
    where
        T: pipe::IsControl,
        D: pipe::IsIn,
    {
        self.do_control_in(setup, buf).await
    }

    async fn control_out(&mut self, setup: &[u8; 8], buf: &[u8]) -> Result<(), PipeError>
    where
        T: pipe::IsControl,
        D: pipe::IsOut,
    {
        self.do_control_out(setup, buf).await
    }

    async fn request_in(&mut self, buf: &mut [u8]) -> Result<usize, PipeError>
    where
        D: pipe::IsIn,
    {
        let dpid = if self.data_toggle {
            vals::Dpid::DATA1
        } else {
            vals::Dpid::DATA0
        };

        let n = self
            .do_in_transfer(T::ep_type(), buf, dpid.to_bits())
            .await?;
        // DWC2 toggles DPID internally for every packet in a multi-packet
        // transfer; reflect that in our stored toggle. Zero-byte reads still
        // consume one packet (ZLP).
        let mps = self.max_packet_size as usize;
        let packets = if n == 0 { 1 } else { n.div_ceil(mps) };
        if packets & 1 != 0 {
            self.data_toggle = !self.data_toggle;
        }
        Ok(n)
    }

    async fn request_out(
        &mut self,
        buf: &[u8],
        _ensure_transaction_end: bool,
    ) -> Result<(), PipeError>
    where
        D: pipe::IsOut,
    {
        let dpid = if self.data_toggle {
            vals::Dpid::DATA1
        } else {
            vals::Dpid::DATA0
        };

        self.do_out_transfer(T::ep_type(), buf, dpid.to_bits())
            .await?;
        let mps = self.max_packet_size as usize;
        let packets = if buf.is_empty() {
            1
        } else {
            buf.len().div_ceil(mps)
        };
        if packets & 1 != 0 {
            self.data_toggle = !self.data_toggle;
        }
        Ok(())
    }

    fn set_timeout(&mut self, _timeout: embassy_usb_driver::host::TimeoutConfig) {
        // Hardware timeouts; no-op
    }

    fn reset_data_toggle(&mut self) {
        self.data_toggle = false;
    }
}

/// Dpid extension for SETUP token.
impl vals::Dpid {
    /// SETUP PID (value 3 = MDATA, used for SETUP token in host mode).
    const SETUP: Self = Self::MDATA;
}

/// Yield to the executor, allowing other tasks to run.
async fn yield_now() {
    let mut yielded = false;
    poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::future::Future;
    use core::task::{Context, Waker};
    use std::sync::Mutex as TestMutex;

    static MOCK_CLOCK: TestMutex<()> = TestMutex::new(());

    fn periodic_input_pipe<'a>(
        regs: Otg,
        storage: &'a HostStateStorage<1>,
    ) -> Channel<'a, pipe::Interrupt, pipe::In> {
        let allocator = OtgHostAllocator {
            regs,
            state: storage.as_host_state(),
        };
        let endpoint = EndpointInfo {
            addr: embassy_usb_driver::EndpointAddress::from_parts(
                1,
                embassy_usb_driver::Direction::In,
            ),
            ep_type: EndpointType::Interrupt,
            max_packet_size: 8,
            interval_ms: 1,
        };
        allocator.alloc_pipe(1, &endpoint, None).unwrap()
    }

    #[test]
    fn dropping_a_periodic_pipe_defers_the_halt_when_the_request_queue_is_full() {
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::new();
        let channel = periodic_input_pipe(regs, &storage);
        regs.hcchar(0).write(|w| {
            w.set_eptyp(vals::Eptyp::INTERRUPT);
            w.set_chena(true);
        });

        drop(channel);

        // CHDIS alone flushes pending requests. CHENA submits a new halt request.
        let command = regs.hcchar(0).read();
        assert!(command.chdis());
        assert!(!command.chena());
    }

    #[test]
    fn channel_halt_yields_until_acknowledged_and_times_out_if_it_stays_active() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::new();
        let channel = periodic_input_pipe(regs, &storage);
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        let mut cx = Context::from_waker(Waker::noop());
        regs.hptxsts().write(|w| w.set_ptxqsav(1));

        channel.configure_channel(true, EndpointType::Interrupt, 1, 8, 0);
        channel.enable_channel();
        {
            let mut stopping = core::pin::pin!(channel.wait_for_idle_channel());
            assert!(stopping.as_mut().poll(&mut cx).is_pending());
            assert!(regs.hcchar(0).read().chdis());
            regs.hcchar(0).modify(|w| w.set_chena(false));
            clock.advance(CHANNEL_HALT_POLL_INTERVAL);
            assert_eq!(stopping.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
        }

        channel.configure_channel(true, EndpointType::Interrupt, 1, 8, 0);
        channel.enable_channel();
        let mut stopping = core::pin::pin!(channel.wait_for_idle_channel());
        assert!(stopping.as_mut().poll(&mut cx).is_pending());
        clock.advance(CHANNEL_HALT_TIMEOUT);
        assert_eq!(
            stopping.as_mut().poll(&mut cx),
            Poll::Ready(Err(PipeError::Timeout))
        );
        assert!(regs.hcchar(0).read().chena());
        assert!(storage.as_host_state().needs_recovery());
    }

    fn mock_host<'a>(regs: Otg, storage: &'a HostStateStorage<1>) -> OtgHost<'a> {
        OtgHost::new(OtgHostInstance {
            regs,
            state: storage.as_host_state(),
            fifo_depth_words: 256,
            phy_type: PhyType::InternalFullSpeed,
        })
    }

    #[test]
    fn dropped_channel_is_quarantined_and_requests_root_session_teardown() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::new();
        let mut host = mock_host(regs, &storage);
        host.inited = true;
        host.connected = true;
        let allocator = host.allocator();
        let endpoint = EndpointInfo {
            addr: 0x81.into(),
            ep_type: EndpointType::Interrupt,
            max_packet_size: 8,
            interval_ms: 1,
        };
        let allocate = || allocator.alloc_pipe::<pipe::Interrupt, pipe::In>(1, &endpoint, None);
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        let mut cx = Context::from_waker(Waker::noop());
        regs.hptxsts().write(|w| w.set_ptxqsav(1));

        let channel = allocate().unwrap();
        channel.configure_channel(true, EndpointType::Interrupt, 1, 8, 0);
        channel.enable_channel();
        drop(channel);
        assert!(matches!(allocate(), Err(HostError::OutOfPipes)));
        regs.hcchar(0).modify(|w| w.set_chena(false));

        let channel = allocate().unwrap();
        channel.configure_channel(true, EndpointType::Interrupt, 1, 8, 0);
        channel.enable_channel();
        drop(channel);
        let mut event = core::pin::pin!(host.wait_for_device_event());
        assert!(event.as_mut().poll(&mut cx).is_pending());
        clock.advance(CHANNEL_HALT_TIMEOUT);
        assert!(matches!(
            event.as_mut().poll(&mut cx),
            Poll::Ready(DeviceEvent::Disconnected)
        ));
        assert!(regs.hcchar(0).read().chena());
        // A late halt cannot un-quarantine a pipe once recovery was requested.
        regs.hcchar(0).modify(|w| w.set_chena(false));
        assert!(matches!(
            allocate(),
            Err(HostError::PipeError(PipeError::Disconnected))
        ));
    }

    #[test]
    fn recovery_waits_for_old_pipes_and_rediscovers_the_attached_root() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::new();
        let mut host = mock_host(regs, &storage);
        host.inited = true;
        host.connected = true;
        let old_pipe = periodic_input_pipe(regs, &storage);
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        let mut cx = Context::from_waker(Waker::noop());
        regs.grstctl().write(|w| w.set_ahbidl(true));
        regs.gintsts().write(|w| w.set_cmod(true));
        regs.hprt().write(|w| w.set_pcsts(true));

        host.port_control().request_recovery();
        {
            let mut event = core::pin::pin!(host.wait_for_device_event());
            assert!(matches!(
                event.as_mut().poll(&mut cx),
                Poll::Ready(DeviceEvent::Disconnected)
            ));
        }
        let mut event = core::pin::pin!(host.wait_for_device_event());
        assert!(event.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.grstctl().read().csrst());
        drop(old_pipe);
        assert!(event.as_mut().poll(&mut cx).is_pending());
        assert!(regs.grstctl().read().csrst());

        regs.grstctl().write(|w| w.set_ahbidl(true));
        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(event.as_mut().poll(&mut cx).is_pending());
        assert!(regs.grstctl().read().rxfflsh());
        regs.grstctl().write(|w| w.set_ahbidl(true));
        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(event.as_mut().poll(&mut cx).is_pending());
        // Root-port reset has its own FIFO flush after controller initialization.
        assert!(regs.grstctl().read().rxfflsh());
        regs.grstctl().write(|w| w.set_ahbidl(true));
        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(event.as_mut().poll(&mut cx).is_pending());
        assert!(regs.hprt().read().prst());
        clock.advance(Duration::from_millis(50));
        assert!(event.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.hprt().read().prst());
        storage
            .fields
            .port_event
            .fetch_or(PORT_EVENT_ENABLED, Ordering::Release);
        clock.advance(Duration::from_millis(20));
        assert!(matches!(
            event.as_mut().poll(&mut cx),
            Poll::Ready(DeviceEvent::Connected(Speed::Full))
        ));
        let _new_pipe = periodic_input_pipe(regs, &storage);
    }

    #[test]
    fn repeated_periodic_irq_loss_requests_recovery_even_when_each_halt_succeeds() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::new();
        let mut channel = periodic_input_pipe(regs, &storage);
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        let mut cx = Context::from_waker(Waker::noop());
        let mut data = [0; 8];
        let mut read = core::pin::pin!(channel.request_in(&mut data));
        assert!(read.as_mut().poll(&mut cx).is_pending());

        for miss in 1..=MAX_IRQ_LOSSES {
            assert!(regs.hcchar(0).read().chena());
            regs.hcchar(0).modify(|w| w.set_chena(false));
            clock.advance(PERIODIC_TRANSACTION_TIMEOUT);
            if miss == MAX_IRQ_LOSSES {
                assert_eq!(
                    read.as_mut().poll(&mut cx),
                    Poll::Ready(Err(PipeError::Timeout))
                );
            } else {
                assert!(read.as_mut().poll(&mut cx).is_pending());
            }
        }
        assert!(storage.as_host_state().needs_recovery());
    }

    #[test]
    fn root_reset_confirms_halt_before_a_bounded_fifo_flush() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::new();
        let host = mock_host(regs, &storage);
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        let mut cx = Context::from_waker(Waker::noop());
        regs.hptxsts().write(|w| w.set_ptxqsav(1));
        regs.hcchar(0).write(|w| {
            w.set_eptyp(vals::Eptyp::INTERRUPT);
            w.set_chena(true);
        });

        let mut reset = core::pin::pin!(host.reset_port());
        assert!(reset.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.grstctl().read().rxfflsh());
        regs.hcchar(0).modify(|w| w.set_chena(false));
        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(reset.as_mut().poll(&mut cx).is_pending());
        assert!(regs.grstctl().read().rxfflsh());
        clock.advance(CONTROLLER_TIMEOUT);
        assert_eq!(
            reset.as_mut().poll(&mut cx),
            Poll::Ready(Err(PipeError::Timeout))
        );
        assert!(!regs.hprt().read().prst());
    }

    #[test]
    fn preamble_waiter_cannot_be_overtaken_by_the_previous_low_speed_device() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::<2>::new();
        let state = storage.as_host_state();
        let allocator = OtgHostAllocator { regs, state };
        let endpoint = EndpointInfo {
            addr: 0x81.into(),
            ep_type: EndpointType::Interrupt,
            max_packet_size: 8,
            interval_ms: 1,
        };
        let first = allocator
            .alloc_pipe::<pipe::Interrupt, pipe::In>(
                2,
                &endpoint,
                Some(SplitInfo::new(1, 1, SplitSpeed::Low)),
            )
            .unwrap();
        let second = allocator
            .alloc_pipe::<pipe::Interrupt, pipe::In>(
                3,
                &endpoint,
                Some(SplitInfo::new(1, 2, SplitSpeed::Low)),
            )
            .unwrap();
        use crate::otg_v1::{RW, Reg};
        let frame = unsafe { Reg::<_, RW>::from_ptr(regs.hfnum().as_ptr()) };
        let clock = embassy_time::MockDriver::get();
        clock.reset();
        regs.hprt().write(|w| w.set_pena(true));
        let mut cx = Context::from_waker(Waker::noop());

        let mut opening = core::pin::pin!(first.reserve_preamble());
        let Poll::Ready(Ok(opening)) = opening.as_mut().poll(&mut cx) else {
            panic!("first pipe did not get the opening turn");
        };
        let mut waiting = core::pin::pin!(second.reserve_preamble());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        drop(opening);

        let mut retry = core::pin::pin!(first.reserve_preamble());
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        frame.write(|w| w.set_frnum(1));
        clock.advance(Duration::from_millis(1));
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        let Poll::Ready(Ok(second_turn)) = waiting.as_mut().poll(&mut cx) else {
            panic!("second pipe was bypassed");
        };
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        drop(second_turn);
        assert!(retry.as_mut().poll(&mut cx).is_pending());
        frame.write(|w| w.set_frnum(2));
        clock.advance(Duration::from_millis(1));
        assert!(matches!(retry.as_mut().poll(&mut cx), Poll::Ready(Ok(_))));
    }

    #[test]
    fn full_speed_phy_uses_48_mhz_timing_for_full_speed_devices() {
        assert_eq!(
            root_port_frame_timing(Speed::Full, false),
            Some((1, 48_000))
        );
    }

    #[test]
    fn preamble_transfers_wait_for_the_previous_channel_and_a_new_frame() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::<2>::new();
        let state = storage.as_host_state();
        let allocator = OtgHostAllocator { regs, state };
        let endpoint = EndpointInfo {
            addr: 0.into(),
            ep_type: EndpointType::Control,
            max_packet_size: 8,
            interval_ms: 0,
        };
        let split = Some(SplitInfo::new(1, 3, SplitSpeed::Low));
        let mut first = allocator
            .alloc_pipe::<pipe::Control, pipe::InOut>(0, &endpoint, split)
            .unwrap();
        let mut second = allocator
            .alloc_pipe::<pipe::Control, pipe::InOut>(2, &endpoint, split)
            .unwrap();
        regs.hprt().write(|w| w.set_pena(true));
        // Drive the hardware-owned status registers in the memory-backed mock.
        use crate::otg_v1::{RW, Reg};
        let queue = unsafe { Reg::<_, RW>::from_ptr(regs.hnptxsts().as_ptr()) };
        let frame = unsafe { Reg::<_, RW>::from_ptr(regs.hfnum().as_ptr()) };
        queue.write(|w| w.set_nptqxsav(1));
        frame.write(|w| w.set_frnum(10));

        let clock = embassy_time::MockDriver::get();
        let mut cx = Context::from_waker(Waker::noop());
        let mut active = Box::pin(first.do_out_transfer(EndpointType::Control, &[], 3));
        assert!(active.as_mut().poll(&mut cx).is_pending());
        assert!(regs.hcchar(0).read().chena());
        assert!(regs.hcchar(0).read().lsdev());
        assert_eq!(regs.hcsplt(0).read(), 0);

        let mut waiting = core::pin::pin!(second.do_out_transfer(EndpointType::Control, &[], 3));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.hcchar(1).read().chena());
        frame.write(|w| w.set_frnum(11));
        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.hcchar(1).read().chena());
        drop(active);
        assert!(regs.hcchar(0).read().chdis());

        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.hcchar(1).read().chena());
        regs.hcchar(0).modify(|w| w.set_chena(false));
        clock.advance(CHANNEL_HALT_POLL_INTERVAL);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.hcchar(1).read().chena());
        frame.write(|w| w.set_frnum(12));
        clock.advance(Duration::from_millis(1));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(regs.hcchar(1).read().chena());

        regs.hcchar(1).modify(|w| w.set_chena(false));
        state.channels[1].result.store(EV_TXERR, Ordering::Release);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!regs.hcchar(1).read().chena());
        frame.write(|w| w.set_frnum(13));
        clock.advance(Duration::from_millis(1));
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(regs.hcchar(1).read().chena());
        regs.hcchar(1).modify(|w| w.set_chena(false));
        state.channels[1].result.store(EV_XFRC, Ordering::Release);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    }

    #[test]
    fn preamble_interrupt_in_recovers_after_several_failed_polls() {
        let _clock_guard = MOCK_CLOCK.lock().unwrap();
        let mut registers = [0u32; 0x600 / 4];
        let regs = unsafe { Otg::from_ptr(registers.as_mut_ptr().cast()) };
        let storage = HostStateStorage::<1>::new();
        let state = storage.as_host_state();
        let allocator = OtgHostAllocator { regs, state };
        let endpoint = EndpointInfo {
            addr: 0x81.into(),
            ep_type: EndpointType::Interrupt,
            max_packet_size: 8,
            interval_ms: 10,
        };
        let mut mouse = allocator
            .alloc_pipe::<pipe::Interrupt, pipe::In>(
                2,
                &endpoint,
                Some(SplitInfo::new(1, 3, SplitSpeed::Low)),
            )
            .unwrap();
        regs.hprt().write(|w| w.set_pena(true));
        use crate::otg_v1::{RW, Reg};
        let frame = unsafe { Reg::<_, RW>::from_ptr(regs.hfnum().as_ptr()) };
        let clock = embassy_time::MockDriver::get();
        let mut cx = Context::from_waker(Waker::noop());
        let mut report = [0; 8];
        let mut read = core::pin::pin!(mouse.request_in(&mut report));

        assert!(read.as_mut().poll(&mut cx).is_pending());
        for attempt in 1..=4 {
            assert!(regs.hcchar(0).read().chena());
            regs.hcchar(0).modify(|w| w.set_chena(false));
            state.channels[0].result.store(EV_TXERR, Ordering::Release);
            assert!(read.as_mut().poll(&mut cx).is_pending());
            frame.write(|w| w.set_frnum(attempt * 11 - 1));
            clock.advance(Duration::from_millis(10));
            assert!(read.as_mut().poll(&mut cx).is_pending());
            frame.write(|w| w.set_frnum(attempt * 11));
            clock.advance(Duration::from_millis(1));
            assert!(read.as_mut().poll(&mut cx).is_pending());
        }
        assert!(regs.hcchar(0).read().chena());
        regs.hcchar(0).modify(|w| w.set_chena(false));
        state.channels[0].result.store(EV_XFRC, Ordering::Release);
        assert_eq!(read.as_mut().poll(&mut cx), Poll::Ready(Ok(0)));
    }

    #[test]
    fn full_speed_phy_uses_6_mhz_timing_for_low_speed_devices() {
        // Same values as ESP-IDF usb_dwc_ll_hcfg_set_defaults/hfir_set_defaults.
        assert_eq!(root_port_frame_timing(Speed::Low, false), Some((2, 6_000)));
    }

    #[test]
    fn high_speed_phy_keeps_60_mhz_timing_and_high_speed_keeps_defaults() {
        assert_eq!(root_port_frame_timing(Speed::Full, true), Some((0, 60_000)));
        assert_eq!(root_port_frame_timing(Speed::Low, true), Some((0, 60_000)));
        assert_eq!(root_port_frame_timing(Speed::High, true), None);
    }
}
