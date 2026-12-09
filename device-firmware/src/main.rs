#![no_std]
#![no_main]

mod boot_presentation;
mod profile_store;
mod usb_dynamic;
mod usb_signaling;

use esp_backtrace as _;
use esp_hal::clock::CpuClock;
use esp_hal::gpio::{Level, Output, OutputConfig};
use esp_hal::peripherals::{GPIO48, RMT};
use esp_hal::rmt::{CHANNEL_RAM_SIZE, PulseCode, Rmt, TxChannelConfig, TxChannelCreator};
use esp_hal::time::Rate;
use esp_hal::uart::{Config as UartConfig, Uart};
use hidshift::fallback::build_fallback_mirror_image;
use hidshift::interchip::{
    DeviceLink, DeviceLinkEvent, LINK_BAUD, LINK_FRAME_CAPACITY, LINK_LOSS_TIMEOUT_MS,
    LinkFrameParser, ProfileCommitCache, ProfileResult, ProfileResultStatus, ProfileTransferError,
    ProfileTransferReceiver, UsbState,
};
use hidshift::mirror::{
    HSMI_MAX_SIZE, MirrorRejectReason, ProfileCommitOutcome, UsbDevicePlan, validate_mirror_image,
};
use hidshift::remote_wakeup::{RemoteWakeupAction, RemoteWakeupController};
use static_cell::StaticCell;
use usb_device::bus::UsbBus;
use usb_device::device::{UsbDevice, UsbDeviceBuilder, UsbDeviceState, UsbRev, UsbVidPid};
use usb_dynamic::DynamicUsb;

esp_bootloader_esp_idf::esp_app_desc!();

static USB_ENDPOINT_MEMORY: StaticCell<[u32; 1024]> = StaticCell::new();
static PROFILE_STAGING: StaticCell<[u8; HSMI_MAX_SIZE]> = StaticCell::new();
static PROFILE_ACTIVE_IMAGE: StaticCell<[u8; HSMI_MAX_SIZE]> = StaticCell::new();
static FALLBACK_IMAGE: StaticCell<[u8; 1024]> = StaticCell::new();
const USB_MANAGEMENT_DRAIN_BEFORE_RESTART_MS: u64 = 20;

#[esp_hal::main]
fn main() -> ! {
    esp_println::logger::init_logger_from_env();
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    if let Err(stage) = turn_off_onboard_led(peripherals.RMT, peripherals.GPIO48) {
        log::warn!("onboard LED: {stage} failed");
    }
    let session_id = nonzero_session(esp_hal::rng::Rng::new().random());
    let mut profile_store = match profile_store::open(peripherals.FLASH) {
        Ok(store) => Some(store),
        Err(error) => {
            log::error!("device-profile: storage unavailable {:?}", error);
            None
        }
    };
    let (presentation_profile_hash, dynamic_plan, fallback) =
        match load_boot_profile(&mut profile_store) {
            Some((profile_hash, plan)) => (profile_hash, plan, false),
            None => (0, load_fallback_profile(), true),
        };
    let profile_receiver = ProfileTransferReceiver::new(PROFILE_STAGING.init([0; HSMI_MAX_SIZE]));

    let usb = esp_hal::otg_fs::Usb::new(peripherals.USB0, peripherals.GPIO20, peripherals.GPIO19);
    #[cfg(feature = "hardware-e2e")]
    usb_signaling::run_hardware_self_test();
    let endpoint_memory = USB_ENDPOINT_MEMORY.init([0; 1024]);
    let usb_bus = esp_hal::otg_fs::UsbBus::new(usb, endpoint_memory);
    let uart = match Uart::new(
        peripherals.UART1,
        UartConfig::default().with_baudrate(LINK_BAUD),
    ) {
        Ok(uart) => uart.with_rx(peripherals.GPIO11).with_tx(peripherals.GPIO9),
        Err(error) => fatal("UART1", error),
    };

    let dynamic = match DynamicUsb::new(&usb_bus, dynamic_plan, fallback) {
        Ok(dynamic) => dynamic,
        Err(error) => fatal("dynamic endpoints", error),
    };
    let usb_device = build_dynamic_device(&usb_bus, &dynamic);
    run(
        uart,
        session_id,
        usb_device,
        dynamic,
        profile_store,
        profile_receiver,
        presentation_profile_hash,
        peripherals.USB_DEVICE,
    )
}

fn turn_off_onboard_led(rmt: RMT<'_>, pin: GPIO48<'_>) -> Result<(), &'static str> {
    // At 20 MHz, a zero bit is 350 ns high and 900 ns low. The 300 us low
    // intervals reset the WS2812 receiver before the frame and latch black after it.
    const ZERO_BIT: PulseCode = PulseCode::new(Level::High, 7, Level::Low, 18);
    const RESET: PulseCode = PulseCode::new(Level::Low, 3_000, Level::Low, 3_000);
    static OFF_FRAME: [PulseCode; 27] = {
        let mut frame = [ZERO_BIT; 27];
        frame[0] = RESET;
        frame[25] = RESET;
        frame[26] = PulseCode::end_marker();
        assert!(frame.len() <= CHANNEL_RAM_SIZE);
        frame
    };

    // The GPIO output latch stays low when the RMT channel disconnects.
    // This also keeps the active-high indicator off on boards that share GPIO48.
    let pin = Output::new(pin, Level::Low, OutputConfig::default());
    let rmt = Rmt::new(rmt, Rate::from_mhz(20)).map_err(|_| "RMT initialization")?;
    let config = TxChannelConfig::default()
        .with_clk_divider(1)
        .with_idle_output(true);
    let channel = rmt
        .channel0
        .configure_tx(&config)
        .map_err(|_| "RMT channel configuration")?
        .with_pin(pin);
    channel
        .transmit(&OFF_FRAME)
        .map_err(|_| "black frame start")?
        .wait()
        .map_err(|_| "black frame transmission")?;
    Ok(())
}

fn load_fallback_profile() -> UsbDevicePlan<'static> {
    let image = FALLBACK_IMAGE.init([0; 1024]);
    let length = match build_fallback_mirror_image(image) {
        Ok(length) => length,
        Err(error) => fatal("fallback image", error),
    };
    match validate_mirror_image(&image[..length]) {
        Ok(plan) => plan,
        Err(error) => fatal("fallback plan", error),
    }
}

fn load_boot_profile(
    store: &mut Option<profile_store::DeviceProfileStore>,
) -> Option<(u32, UsbDevicePlan<'static>)> {
    let Some(profile_hash) = boot_presentation::take_mirror_profile() else {
        log::info!("device-presentation: fallback boot");
        return None;
    };
    log::info!("device-presentation: requested mirror {:08x}", profile_hash);
    let Some(store) = store.as_mut() else {
        log::error!("device-presentation: mirror storage unavailable");
        return None;
    };
    let Some(profile) = store.find(profile_hash).ok().flatten() else {
        log::error!(
            "device-presentation: profile {:08x} not found",
            profile_hash
        );
        return None;
    };
    let image = PROFILE_ACTIVE_IMAGE.init([0; HSMI_MAX_SIZE]);
    if let Err(error) = store.read_profile(profile, image) {
        log::error!("device-presentation: profile read failed {:?}", error);
        return None;
    }
    let image: &'static [u8] = &image[..profile.length];
    let plan = match validate_mirror_image(image) {
        Ok(plan) => plan,
        Err(error) => {
            log::error!("device-presentation: stored profile invalid {:?}", error);
            return None;
        }
    };
    log::info!("device-presentation: mirror {:08x} ready", profile_hash);
    Some((profile_hash, plan))
}

fn build_dynamic_device<'a, B: UsbBus>(
    alloc: &'a usb_device::bus::UsbBusAllocator<B>,
    dynamic: &DynamicUsb<'a, B>,
) -> UsbDevice<'a, B> {
    let plan = dynamic.plan();
    let device = plan.device_descriptor;
    let configuration = plan.configuration_descriptor;
    let usb_revision = if u16::from_le_bytes([device[2], device[3]]) >= 0x0210 {
        UsbRev::Usb210
    } else {
        UsbRev::Usb200
    };
    let builder = UsbDeviceBuilder::new(
        alloc,
        UsbVidPid(
            u16::from_le_bytes([device[8], device[9]]),
            u16::from_le_bytes([device[10], device[11]]),
        ),
    )
    .configuration_value(configuration[5])
    .device_class(device[4])
    .device_sub_class(device[5])
    .device_protocol(device[6])
    .device_release(u16::from_le_bytes([device[12], device[13]]))
    .usb_rev(usb_revision)
    .self_powered(configuration[7] & 0x40 != 0)
    .supports_remote_wakeup(dynamic.plan().supports_remote_wakeup());
    let builder = match builder.max_packet_size_0(device[7]) {
        Ok(builder) => builder,
        Err(error) => fatal("dynamic EP0", error),
    };
    let builder = match builder.max_power(usize::from(configuration[8]) * 2) {
        Ok(builder) => builder,
        Err(error) => fatal("dynamic power", error),
    };
    builder.build()
}

impl<B: UsbBus> DynamicUsb<'_, B> {
    fn poll(&mut self, usb_device: &mut UsbDevice<'_, B>) {
        usb_device.poll(&mut [self]);
        self.service(usb_device.state() == UsbDeviceState::Configured);
        self.service_control(usb_device);
    }

    fn enqueue_link_event(&mut self, event: DeviceLinkEvent) {
        match event {
            DeviceLinkEvent::StandardInput(report) => self.enqueue_standard_report(report),
            DeviceLinkEvent::ReleaseAll if self.is_fallback() => self.release_all_standard(),
            DeviceLinkEvent::ReleaseAll => self.count_input_drop(),
            DeviceLinkEvent::RawEndpointIn(report) => {
                if self.enqueue_input(report).is_err() {
                    self.count_input_drop();
                }
            }
            DeviceLinkEvent::ControlResponse(response) => self.enqueue_control_response(response),
            DeviceLinkEvent::ManagementResponse(payload) => {
                self.enqueue_management_response(payload)
            }
            DeviceLinkEvent::ManagementEvent(payload) => self.enqueue_management_event(payload),
            _ => {}
        }
    }

    fn usb_state(&self, configured: bool, profile_hash: u32) -> UsbState {
        UsbState {
            attached: true,
            configured,
            fallback_active: self.is_fallback(),
            healthy: true,
            active_profile_hash: profile_hash,
            error_code: 0,
        }
    }
}

fn run<'a, B: UsbBus>(
    mut uart: Uart<'static, esp_hal::Blocking>,
    session_id: u32,
    mut usb_device: UsbDevice<'a, B>,
    mut presentation: DynamicUsb<'_, B>,
    mut profile_store: Option<profile_store::DeviceProfileStore>,
    mut profile_receiver: ProfileTransferReceiver<'static>,
    presentation_profile_hash: u32,
    usb_jtag: esp_hal::peripherals::USB_DEVICE<'static>,
) -> ! {
    let mut current_usb_state = presentation.usb_state(false, presentation_profile_hash);
    let mut link = if profile_store.is_some() {
        DeviceLink::new_with_profile_storage(
            session_id,
            current_usb_state,
            presentation_profile_hash,
        )
    } else {
        DeviceLink::new(session_id, current_usb_state)
    };
    let mut last_peer_ms = now_ms();
    let mut tx = heapless::Vec::<u8, LINK_FRAME_CAPACITY>::new();
    let mut tx_offset = 0;
    let mut parser = LinkFrameParser::default();
    let mut rx = [0; LINK_FRAME_CAPACITY];
    let mut pending_profile_result = None;
    let mut profile_commit_cache = ProfileCommitCache::new();
    let mut raw_output_sequence = 1u16;
    let mut remote_wakeup = RemoteWakeupController::new();
    let mut update = None;

    loop {
        let length = match uart.read_buffered(&mut rx) {
            Ok(length) => length,
            Err(_) => {
                parser.discard_until_delimiter();
                0
            }
        };
        for frame in rx[..length]
            .iter()
            .filter_map(|&byte| parser.push(byte))
            .flatten()
        {
            let received_ms = now_ms();
            let mut events = heapless::Vec::<DeviceLinkEvent, 4>::new();
            let previous_session = link.host_session();
            link.handle_frame_with_capacity(
                &frame,
                received_ms,
                &mut events,
                presentation.standard_input_capacity(),
            );
            if link.host_session() != previous_session {
                profile_receiver.cancel();
                pending_profile_result = None;
            }
            for event in events {
                if update.is_some() {
                    break;
                }
                match event {
                    DeviceLinkEvent::EnterUpdateMode(mode) => {
                        // Leave time to send the reliable link ACK before detaching.
                        update = Some((mode, received_ms + 20));
                    }
                    DeviceLinkEvent::ProfileBegin(begin) => {
                        profile_commit_cache.clear();
                        if profile_store.is_none() {
                            pending_profile_result = Some(ProfileResult {
                                transfer_id: begin.transfer_id,
                                profile_hash: begin.profile_hash,
                                status: ProfileResultStatus::StorageError,
                                reject_reason: MirrorRejectReason::StorageFailure as u8,
                                detail: 0,
                            });
                        } else if let Err(error) = profile_receiver.begin(begin) {
                            pending_profile_result = Some(profile_transfer_error_result(
                                error,
                                begin.transfer_id,
                                begin.profile_hash,
                            ));
                        }
                    }
                    DeviceLinkEvent::ProfileChunk(chunk) => {
                        if let Err(error) = profile_receiver.chunk(chunk.as_borrowed()) {
                            pending_profile_result =
                                Some(profile_transfer_error_result(error, chunk.transfer_id(), 0));
                        }
                    }
                    DeviceLinkEvent::ProfileCommit { transfer_id } => {
                        if let Some(result) = profile_commit_cache.replay(transfer_id) {
                            pending_profile_result = Some(result);
                            log::info!(
                                "device-profile: replaying transfer={} status={} reason={}",
                                result.transfer_id,
                                result.status as u8,
                                result.reject_reason
                            );
                            continue;
                        }
                        let mut result = profile_receiver.commit(transfer_id);
                        if result.status == ProfileResultStatus::Accepted {
                            result = match (profile_store.as_mut(), profile_receiver.committed()) {
                                (Some(store), Some((metadata, image))) => {
                                    match store.commit(image, metadata.profile_hash) {
                                        Ok(ProfileCommitOutcome::Stored(_)) => result,
                                        Ok(ProfileCommitOutcome::AlreadyStored(_)) => {
                                            ProfileResult {
                                                status: ProfileResultStatus::AlreadyStored,
                                                ..result
                                            }
                                        }
                                        Err(error) => profile_store::storage_error_result(
                                            error,
                                            transfer_id,
                                            metadata.profile_hash,
                                        ),
                                    }
                                }
                                _ => ProfileResult {
                                    transfer_id,
                                    profile_hash: result.profile_hash,
                                    status: ProfileResultStatus::StorageError,
                                    reject_reason: MirrorRejectReason::StorageFailure as u8,
                                    detail: 0,
                                },
                            };
                            profile_receiver.clear_committed();
                        }
                        profile_commit_cache.record(result);
                        pending_profile_result = Some(result);
                        log::info!(
                            "device-profile: transfer={} status={} reason={}",
                            result.transfer_id,
                            result.status as u8,
                            result.reject_reason
                        );
                    }
                    DeviceLinkEvent::ActivateProfile(activate) => {
                        log::info!(
                            "device-presentation: activate op={} hash={:08x}",
                            activate.operation_id,
                            activate.profile_hash
                        );
                        if activate.profile_hash != presentation_profile_hash
                            && profile_store
                                .as_mut()
                                .and_then(|store| store.find(activate.profile_hash).ok().flatten())
                                .is_some()
                        {
                            boot_presentation::request_mirror(activate.profile_hash);
                            drain_usb_before_restart(&mut usb_device, &mut presentation);
                            let _ = usb_device.force_reset();
                            restart_presentation();
                        }
                    }
                    DeviceLinkEvent::ForceFallback { .. } if !presentation.is_fallback() => {
                        drain_usb_before_restart(&mut usb_device, &mut presentation);
                        let _ = usb_device.force_reset();
                        restart_presentation();
                    }
                    event => {
                        if link_event_is_usb_activity(&event)
                            && let Some(action) = remote_wakeup.on_activity(
                                received_ms,
                                usb_device.state() == UsbDeviceState::Suspend,
                                usb_device.remote_wakeup_enabled(),
                            )
                        {
                            apply_remote_wakeup_action(action);
                        }
                        presentation.enqueue_link_event(event);
                    }
                }
            }
            // Synchronous local flash work can outlast the peer timeout.
            if link.is_peer_frame(&frame) {
                last_peer_ms = now_ms();
            }
        }

        // Give received input the next IN slot and collect XFRC before
        // choosing a UART reply. An echo can carry this frame's ACK.
        service_usb(
            &mut usb_device,
            &mut presentation,
            &mut link,
            &mut current_usb_state,
            &mut raw_output_sequence,
            &mut remote_wakeup,
        );

        let now_ms = now_ms();
        if now_ms.saturating_sub(last_peer_ms) >= LINK_LOSS_TIMEOUT_MS {
            log::warn!("device-link: peer lost; restarting in fallback");
            restart_presentation();
        }
        if let Some(result) = pending_profile_result
            && link.queue_profile_result(result, now_ms)
        {
            pending_profile_result = None;
        }
        if tx_offset == tx.len()
            && let Some(frame) = link.next_frame(now_ms)
            && let Ok(bytes) = frame.encode()
        {
            tx = bytes;
            tx_offset = 0;
        }
        if tx_offset < tx.len()
            && uart.write_ready()
            && let Ok(written) = uart.write(&tx[tx_offset..])
        {
            tx_offset += written;
        }
        if let Some((mode, deadline)) = update
            && now_ms >= deadline
        {
            usb_signaling::enter_update_mode(mode, usb_jtag);
        }
    }
}

fn restart_presentation() -> ! {
    // The digital-core reset preserves the RTC boot request and resets USB
    // and UART together.
    soft_disconnect_usb();
    esp_hal::system::software_reset();
}

fn soft_disconnect_usb() {
    usb_signaling::soft_disconnect();
}

fn drain_usb_before_restart<B: UsbBus>(
    usb_device: &mut UsbDevice<'_, B>,
    presentation: &mut DynamicUsb<'_, B>,
) {
    let deadline = now_ms().saturating_add(USB_MANAGEMENT_DRAIN_BEFORE_RESTART_MS);
    while now_ms() < deadline {
        presentation.poll(usb_device);
        core::hint::spin_loop();
    }
}

fn profile_transfer_error_result(
    error: ProfileTransferError,
    transfer_id: u32,
    profile_hash: u32,
) -> ProfileResult {
    ProfileResult {
        transfer_id,
        profile_hash,
        status: if error == ProfileTransferError::Busy {
            ProfileResultStatus::Busy
        } else {
            ProfileResultStatus::InvalidImage
        },
        reject_reason: MirrorRejectReason::MalformedImage as u8,
        detail: 0,
    }
}

fn service_usb<B: UsbBus>(
    usb_device: &mut UsbDevice<'_, B>,
    presentation: &mut DynamicUsb<'_, B>,
    link: &mut DeviceLink,
    current_usb_state: &mut UsbState,
    raw_output_sequence: &mut u16,
    remote_wakeup: &mut RemoteWakeupController,
) {
    presentation.poll(usb_device);
    let now_ms = now_ms();
    #[cfg(feature = "hardware-e2e")]
    presentation.flush_completions(link, now_ms);
    if let Some(action) = remote_wakeup.poll(now_ms, usb_device.state() == UsbDeviceState::Suspend)
    {
        apply_remote_wakeup_action(action);
    }
    if let Some(output) = presentation.take_standard_output()
        && !link.queue_standard_output(output, now_ms)
    {
        presentation.restore_standard_output(output);
    }
    if let Some(packet) = presentation.take_output() {
        let sent = hidshift::interchip::RawEndpointReport::new(
            packet.endpoint_address(),
            *raw_output_sequence,
            packet.data(),
        )
        .is_ok_and(|report| link.queue_raw_endpoint_out(report, now_ms));
        if sent {
            *raw_output_sequence = next_nonzero(*raw_output_sequence);
        }
        if !sent {
            presentation.restore_output(packet);
        }
    }
    if let Some(request) = presentation.take_control_request()
        && !link.queue_control_request(request, now_ms)
    {
        presentation.restore_control_request(request);
    }
    if let Some(request) = presentation.take_management_request()
        && !link.queue_management_request(request, now_ms)
    {
        presentation.restore_management_request(request);
    }

    let next_usb_state = presentation.usb_state(
        usb_device.state() == UsbDeviceState::Configured,
        current_usb_state.active_profile_hash,
    );
    if next_usb_state != *current_usb_state {
        *current_usb_state = next_usb_state;
        link.update_usb_state(*current_usb_state, now_ms);
    }
}

fn link_event_is_usb_activity(event: &DeviceLinkEvent) -> bool {
    match event {
        DeviceLinkEvent::StandardInput(report) => report.report.has_activity(),
        // A completed mirrored interrupt IN transfer represents activity at
        // the source boundary. Its bytes are intentionally opaque here:
        // Report IDs and vendor reports must not be interpreted or rewritten.
        DeviceLinkEvent::RawEndpointIn(report) => !report.data().is_empty(),
        _ => false,
    }
}

fn apply_remote_wakeup_action(action: RemoteWakeupAction) {
    usb_signaling::apply(action);
    match action {
        RemoteWakeupAction::AssertSignal => {
            log::info!("device-usb: remote wakeup signal asserted");
        }
        RemoteWakeupAction::ClearSignal => {
            log::info!("device-usb: remote wakeup signal cleared");
        }
    }
}

const fn next_nonzero(value: u16) -> u16 {
    if value == u16::MAX || value == 0 {
        1
    } else {
        value + 1
    }
}

fn now_ms() -> u64 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_millis()
}

fn fatal<T: core::fmt::Debug>(context: &str, error: T) -> ! {
    log::error!("device: {} setup failed {:?}", context, error);
    esp_hal::system::software_reset()
}

const fn nonzero_session(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}
