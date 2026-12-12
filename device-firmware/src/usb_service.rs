use crate::{boot_presentation, fatal, now_ms, usb_dynamic::DynamicUsb, usb_signaling};
use hidshift::interchip::{DeviceLink, UsbState, device::dispatch::UsbEvent};
use hidshift::remote_wakeup::{RemoteWakeupAction, RemoteWakeupController};
use usb_device::bus::UsbBus;
use usb_device::device::{UsbDevice, UsbDeviceBuilder, UsbDeviceState, UsbRev, UsbVidPid};

const USB_MANAGEMENT_DRAIN_BEFORE_RESTART_MS: u64 = 20;

pub fn build_dynamic_device<'a, B: UsbBus>(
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

    #[inline(always)]
    fn enqueue_link_event(&mut self, event: UsbEvent) {
        match event {
            UsbEvent::StandardInput(report) => self.enqueue_standard_report(report),
            UsbEvent::ReleaseAll => self.release_all_standard(),
            UsbEvent::DropInput => self.count_input_drop(),
            UsbEvent::RawEndpointIn(report) => {
                if self.enqueue_input(report).is_err() {
                    self.count_input_drop();
                }
            }
            UsbEvent::ControlResponse(response) => self.enqueue_control_response(response),
            UsbEvent::ManagementResponse(payload) => self.enqueue_management_response(payload),
            UsbEvent::ManagementEvent(payload) => self.enqueue_management_event(payload),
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

pub struct UsbService<'a, B: UsbBus> {
    device: UsbDevice<'a, B>,
    presentation: DynamicUsb<'a, B>,
    state: UsbState,
    raw_output_sequence: u16,
    remote_wakeup: RemoteWakeupController,
}

impl<'a, B: UsbBus> UsbService<'a, B> {
    pub fn new(device: UsbDevice<'a, B>, presentation: DynamicUsb<'a, B>, hash: u32) -> Self {
        let state = presentation.usb_state(false, hash);
        Self {
            device,
            presentation,
            state,
            raw_output_sequence: 1,
            remote_wakeup: RemoteWakeupController::new(),
        }
    }

    pub fn state(&self) -> UsbState {
        self.state
    }

    pub fn standard_input_capacity(&self) -> usize {
        self.presentation.standard_input_capacity()
    }

    #[inline(always)]
    pub fn enqueue(&mut self, event: UsbEvent, received_ms: u64) {
        if event.has_activity()
            && let Some(action) = self.remote_wakeup.on_activity(
                received_ms,
                self.device.state() == UsbDeviceState::Suspend,
                self.device.remote_wakeup_enabled(),
            )
        {
            apply_remote_wakeup_action(action);
        }
        self.presentation.enqueue_link_event(event);
    }

    pub fn restart(&mut self, mirror: Option<u32>) -> ! {
        if let Some(hash) = mirror {
            boot_presentation::request_mirror(hash);
        }
        let deadline = now_ms().saturating_add(USB_MANAGEMENT_DRAIN_BEFORE_RESTART_MS);
        while now_ms() < deadline {
            self.presentation.poll(&mut self.device);
            core::hint::spin_loop();
        }
        let _ = self.device.force_reset();
        restart_presentation()
    }

    #[inline(always)]
    pub fn service(&mut self, link: &mut DeviceLink) {
        let Self {
            device: usb_device,
            presentation,
            state: current_usb_state,
            raw_output_sequence,
            remote_wakeup,
        } = self;
        presentation.poll(usb_device);
        let now_ms = now_ms();
        #[cfg(feature = "hardware-e2e")]
        presentation.flush_completions(link, now_ms);
        if let Some(action) =
            remote_wakeup.poll(now_ms, usb_device.state() == UsbDeviceState::Suspend)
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
            } else {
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
}

pub fn restart_presentation() -> ! {
    // Digital-core reset preserves the RTC boot request and resets USB and UART together.
    usb_signaling::soft_disconnect();
    esp_hal::system::software_reset();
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
