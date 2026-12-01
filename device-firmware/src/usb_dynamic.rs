use heapless::{Deque, Vec};
#[cfg(feature = "hardware-e2e")]
use hidshift::interchip::usb_input::{InputSequences, UsbCompletionTiming};
use hidshift::interchip::usb_input::{RawInputQueue, StandardInputQueue};
use hidshift::interchip::{
    ControlStatus, MirrorControlRequest, MirrorControlResponse, RawEndpointReport,
    StandardInputReport, StandardOutputReport,
};
use hidshift::mirror::{MIRROR_ENDPOINTS_MAX, MirrorControlForwarder, UsbDevicePlan};
use hidshift::reports::{
    ConsumerReport, Keyboard6KroReport, MOUSE_REPORT_LEN, MouseReport, StandardHidReport,
};
use hidshift::{
    MANAGEMENT_HID_EVENT_PACKET_LEN, MANAGEMENT_HID_EVENT_REPORT_ID,
    MANAGEMENT_HID_REQUEST_PACKET_LEN, MANAGEMENT_HID_REQUEST_REPORT_ID,
    MANAGEMENT_HID_RESPONSE_PACKET_LEN, MANAGEMENT_HID_RESPONSE_REPORT_ID, ManagementEvent,
    ManagementRequest, ManagementResponse,
};
use usb_device::UsbDirection;
use usb_device::class_prelude::*;
use usb_device::control::{Recipient, Request, RequestType};
use usb_device::endpoint::{EndpointAddress, EndpointType};

const RAW_PACKET_MAX_LEN: usize = 64;
const USB_OUTPUT_QUEUE_CAPACITY: usize = 16;
const MANAGEMENT_INPUT_QUEUE_CAPACITY: usize = 16;
#[cfg(feature = "hardware-e2e")]
const USB_COMPLETION_QUEUE_CAPACITY: usize = 16;
const FALLBACK_INTERFACE_COUNT: usize = 4;
const MANAGEMENT_INTERFACE: usize = 3;
const MANAGEMENT_IN_ENDPOINT: u8 = 0x84;
const MANAGEMENT_OUT_ENDPOINT: u8 = 0x04;
const HID_GET_REPORT: u8 = 0x01;
const HID_GET_IDLE: u8 = 0x02;
const HID_GET_PROTOCOL: u8 = 0x03;
const HID_SET_REPORT: u8 = 0x09;
const HID_SET_IDLE: u8 = 0x0a;
const HID_SET_PROTOCOL: u8 = 0x0b;
const HID_REPORT_TYPE_INPUT: u8 = 1;
const HID_REPORT_TYPE_OUTPUT: u8 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawPacket {
    endpoint_address: u8,
    length: u8,
    data: [u8; RAW_PACKET_MAX_LEN],
}

impl RawPacket {
    pub fn new(endpoint_address: u8, data: &[u8]) -> Result<Self, DynamicUsbError> {
        if data.len() > RAW_PACKET_MAX_LEN {
            return Err(DynamicUsbError::PacketTooLarge);
        }
        let mut packet = Self {
            endpoint_address,
            length: data.len() as u8,
            data: [0; RAW_PACKET_MAX_LEN],
        };
        packet.data[..data.len()].copy_from_slice(data);
        Ok(packet)
    }

    pub const fn endpoint_address(&self) -> u8 {
        self.endpoint_address
    }

    pub const fn data(&self) -> &[u8] {
        self.data.split_at(self.length as usize).0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DynamicUsbError {
    EndpointAllocation,
    EndpointCapacity,
    UnknownEndpoint,
    PacketTooLarge,
    QueueFull,
}

struct InputEndpoint<'a, B: UsbBus> {
    address: u8,
    endpoint: EndpointIn<'a, B>,
}

struct OutputEndpoint<'a, B: UsbBus> {
    address: u8,
    endpoint: EndpointOut<'a, B>,
}

/// Runtime HID class backed entirely by a validated MirrorImage plan.
///
/// Standard descriptors are intercepted before `usb-device` generates its own
/// descriptors, preserving the source bytes and endpoint addresses exactly.
pub struct DynamicUsb<'a, B: UsbBus> {
    plan: UsbDevicePlan<'static>,
    inputs: Vec<InputEndpoint<'a, B>, MIRROR_ENDPOINTS_MAX>,
    outputs: Vec<OutputEndpoint<'a, B>, MIRROR_ENDPOINTS_MAX>,
    raw_input: RawInputQueue,
    standard_input: StandardInputQueue,
    input_in_flight: Option<u8>,
    #[cfg(feature = "hardware-e2e")]
    in_flight_measurement: Option<(InputSequences, u32)>,
    #[cfg(feature = "hardware-e2e")]
    completions: Deque<(InputSequences, UsbCompletionTiming), USB_COMPLETION_QUEUE_CAPACITY>,
    management_input: Deque<RawPacket, MANAGEMENT_INPUT_QUEUE_CAPACITY>,
    pending_out: Deque<RawPacket, USB_OUTPUT_QUEUE_CAPACITY>,
    fallback: bool,
    pending_standard_output: Option<StandardOutputReport>,
    pending_management_request: Option<ManagementRequest>,
    fallback_idle: [u8; FALLBACK_INTERFACE_COUNT],
    fallback_protocol: [u8; FALLBACK_INTERFACE_COUNT],
    fallback_last_input: [Option<RawPacket>; FALLBACK_INTERFACE_COUNT],
    control_forwarder: MirrorControlForwarder,
    pending_control_request: Option<MirrorControlRequest>,
    pending_control_response: Option<MirrorControlResponse>,
    pending_control_direction: Option<UsbDirection>,
    dropped_packets: u32,
}

impl<'a, B: UsbBus> DynamicUsb<'a, B> {
    pub fn new(
        alloc: &'a UsbBusAllocator<B>,
        plan: UsbDevicePlan<'static>,
        fallback: bool,
    ) -> Result<Self, DynamicUsbError> {
        let mut inputs = Vec::new();
        let mut outputs = Vec::new();
        for endpoint in &plan.endpoints {
            let address = EndpointAddress::from(endpoint.address);
            if endpoint.address & 0x80 != 0 {
                let allocated: EndpointIn<'a, B> = alloc
                    .alloc(
                        Some(address),
                        EndpointType::Interrupt,
                        endpoint.max_packet_size,
                        endpoint.interval,
                    )
                    .map_err(|_| DynamicUsbError::EndpointAllocation)?;
                inputs
                    .push(InputEndpoint {
                        address: endpoint.address,
                        endpoint: allocated,
                    })
                    .map_err(|_| DynamicUsbError::EndpointCapacity)?;
            } else {
                let allocated: EndpointOut<'a, B> = alloc
                    .alloc(
                        Some(address),
                        EndpointType::Interrupt,
                        endpoint.max_packet_size,
                        endpoint.interval,
                    )
                    .map_err(|_| DynamicUsbError::EndpointAllocation)?;
                outputs
                    .push(OutputEndpoint {
                        address: endpoint.address,
                        endpoint: allocated,
                    })
                    .map_err(|_| DynamicUsbError::EndpointCapacity)?;
            }
        }
        Ok(Self {
            plan,
            inputs,
            outputs,
            raw_input: RawInputQueue::new(),
            standard_input: StandardInputQueue::new(),
            input_in_flight: None,
            #[cfg(feature = "hardware-e2e")]
            in_flight_measurement: None,
            #[cfg(feature = "hardware-e2e")]
            completions: Deque::new(),
            management_input: Deque::new(),
            pending_out: Deque::new(),
            fallback,
            pending_standard_output: None,
            pending_management_request: None,
            fallback_idle: [0; FALLBACK_INTERFACE_COUNT],
            fallback_protocol: [1; FALLBACK_INTERFACE_COUNT],
            fallback_last_input: [None; FALLBACK_INTERFACE_COUNT],
            control_forwarder: MirrorControlForwarder::new(),
            pending_control_request: None,
            pending_control_response: None,
            pending_control_direction: None,
            dropped_packets: 0,
        })
    }

    pub fn enqueue_input(&mut self, packet: RawEndpointReport) -> Result<(), DynamicUsbError> {
        if self.fallback
            || !self
                .inputs
                .iter()
                .any(|endpoint| endpoint.address == packet.endpoint_address)
        {
            return Err(DynamicUsbError::UnknownEndpoint);
        }
        self.raw_input
            .push_back(packet)
            .map_err(|_| DynamicUsbError::QueueFull)
    }

    pub fn take_output(&mut self) -> Option<RawPacket> {
        self.pending_out.pop_front()
    }

    pub fn take_standard_output(&mut self) -> Option<StandardOutputReport> {
        self.pending_standard_output.take()
    }

    pub fn restore_standard_output(&mut self, report: StandardOutputReport) {
        if self.pending_standard_output.is_none() {
            self.pending_standard_output = Some(report);
        }
    }

    pub fn take_management_request(&mut self) -> Option<ManagementRequest> {
        self.pending_management_request.take()
    }

    pub fn restore_management_request(&mut self, request: ManagementRequest) {
        if self.pending_management_request.is_none() {
            self.pending_management_request = Some(request);
        }
    }

    pub fn enqueue_management_response(&mut self, response: ManagementResponse) {
        let mut packet = [0; MANAGEMENT_HID_RESPONSE_PACKET_LEN];
        packet[0] = MANAGEMENT_HID_RESPONSE_REPORT_ID;
        packet[1..].copy_from_slice(&response.encode());
        self.enqueue_management_packet(&packet);
    }

    pub fn enqueue_management_event(&mut self, event: ManagementEvent) {
        let mut packet = [0; MANAGEMENT_HID_EVENT_PACKET_LEN];
        packet[0] = MANAGEMENT_HID_EVENT_REPORT_ID;
        packet[1..].copy_from_slice(&event.encode());
        self.enqueue_management_packet(&packet);
    }

    fn enqueue_management_packet(&mut self, bytes: &[u8]) {
        if !self.fallback
            || RawPacket::new(MANAGEMENT_IN_ENDPOINT, bytes)
                .and_then(|packet| {
                    self.management_input
                        .push_back(packet)
                        .map_err(|_| DynamicUsbError::QueueFull)
                })
                .is_err()
        {
            self.dropped_packets = self.dropped_packets.saturating_add(1);
        }
    }

    fn accept_management_request(&mut self, report_id: u8, bytes: &[u8]) -> bool {
        if report_id != MANAGEMENT_HID_REQUEST_REPORT_ID
            || self.pending_management_request.is_some()
        {
            return false;
        }
        let Ok(request) = ManagementRequest::decode(bytes) else {
            return false;
        };
        self.pending_management_request = Some(request);
        true
    }

    pub fn standard_input_capacity(&self) -> usize {
        if self.fallback {
            self.standard_input.free_capacity()
        } else {
            usize::MAX
        }
    }

    pub fn enqueue_standard_report(&mut self, report: StandardInputReport) {
        if !self.fallback {
            self.count_input_drop();
            return;
        }
        #[cfg(feature = "hardware-e2e")]
        let result = self
            .standard_input
            .push_at(report.report, report.sequence, now_us());
        #[cfg(not(feature = "hardware-e2e"))]
        let result = self.standard_input.push(report.report, report.sequence);
        if result.is_err() {
            self.count_input_drop();
        }
    }

    pub fn release_all_standard(&mut self) {
        for report in [
            StandardHidReport::Keyboard(Keyboard6KroReport::release()),
            StandardHidReport::Mouse(MouseReport::release_buttons()),
            StandardHidReport::Consumer(ConsumerReport::release()),
        ] {
            self.enqueue_standard_report(StandardInputReport {
                flags: 0,
                sequence: 0,
                report,
            });
        }
    }

    #[cfg(feature = "hardware-e2e")]
    pub fn flush_completions(&mut self, link: &mut hidshift::interchip::DeviceLink, now_ms: u64) {
        if let Some((sequences, timing)) = self.completions.front()
            && link.queue_usb_input_complete(sequences.as_slice(), *timing, now_ms)
        {
            self.completions.pop_front();
        }
    }

    fn service_standard_input(&mut self) {
        #[cfg(feature = "hardware-e2e")]
        if self.completions.is_full() {
            return;
        }
        let boot_mouse = self.fallback_protocol[1] == 0;
        let Some(input) = self.standard_input.prepare(boot_mouse) else {
            return;
        };
        let mouse_boot;
        let (interface, address, data): (usize, u8, &[u8]) = match &input {
            StandardHidReport::Keyboard(report) => (0, 0x81, report.as_bytes()),
            StandardHidReport::Mouse(report) => {
                let data: &[u8] = if boot_mouse {
                    mouse_boot = report.boot_bytes();
                    &mouse_boot
                } else {
                    report.as_bytes()
                };
                (1, 0x82, data)
            }
            StandardHidReport::Consumer(report) => (2, 0x83, report.as_bytes()),
        };
        match self.write_input(address, data) {
            Ok(()) => {
                #[cfg(feature = "hardware-e2e")]
                let wrote = now_us();
                self.input_in_flight = Some(address);
                self.fallback_last_input[interface] = RawPacket::new(address, data).ok();
                let sequences = self.standard_input.commit(boot_mouse);
                #[cfg(feature = "hardware-e2e")]
                {
                    self.in_flight_measurement =
                        (!sequences.as_slice().is_empty()).then_some((sequences, wrote));
                }
                #[cfg(not(feature = "hardware-e2e"))]
                let _ = sequences;
            }
            Err(UsbError::WouldBlock) => {}
            Err(_) => {
                self.standard_input.discard_front();
                self.count_input_drop();
            }
        }
    }

    fn write_input(&mut self, address: u8, data: &[u8]) -> usb_device::Result<()> {
        self.inputs
            .iter_mut()
            .find(|endpoint| endpoint.address == address)
            .ok_or(UsbError::InvalidEndpoint)?
            .endpoint
            .write(data)
            .map(|_| ())
    }

    pub fn take_control_request(&mut self) -> Option<MirrorControlRequest> {
        self.pending_control_request.take()
    }

    pub fn restore_control_request(&mut self, request: MirrorControlRequest) {
        if self.pending_control_request.is_none() {
            self.pending_control_request = Some(request);
        }
    }

    pub fn enqueue_control_response(&mut self, response: MirrorControlResponse) {
        if self.pending_control_response.is_none() {
            self.pending_control_response = Some(response);
        } else {
            self.dropped_packets = self.dropped_packets.saturating_add(1);
        }
    }

    pub fn restore_output(&mut self, packet: RawPacket) {
        if self.pending_out.push_front(packet).is_err() {
            self.dropped_packets = self.dropped_packets.saturating_add(1);
        }
    }

    pub const fn plan(&self) -> &UsbDevicePlan<'static> {
        &self.plan
    }

    pub const fn is_fallback(&self) -> bool {
        self.fallback
    }

    pub fn count_input_drop(&mut self) {
        self.dropped_packets = self.dropped_packets.saturating_add(1);
    }

    pub fn service(&mut self, configured: bool) {
        if !configured {
            return;
        }
        if self.input_in_flight.is_none() {
            if self.fallback {
                self.service_standard_input();
            } else if let Some(packet) = self.raw_input.front().copied() {
                match self.write_input(packet.endpoint_address, packet.data()) {
                    Ok(()) => {
                        self.input_in_flight = Some(packet.endpoint_address);
                        self.raw_input.pop_front();
                    }
                    Err(UsbError::WouldBlock) => {}
                    Err(_) => {
                        self.raw_input.pop_front();
                        self.count_input_drop();
                    }
                }
            }
        }
        if let Some(packet) = self.management_input.front().copied() {
            match self.write_input(packet.endpoint_address(), packet.data()) {
                Ok(()) => {
                    self.management_input.pop_front();
                }
                Err(UsbError::WouldBlock) => {}
                Err(_) => {
                    self.management_input.pop_front();
                    self.count_input_drop();
                }
            }
        }

        for output in &mut self.outputs {
            if self.pending_out.is_full() {
                break;
            }
            let mut data = [0; RAW_PACKET_MAX_LEN];
            match output.endpoint.read(&mut data) {
                Ok(length) => {
                    if let Ok(packet) = RawPacket::new(output.address, &data[..length]) {
                        if self.fallback && output.address == MANAGEMENT_OUT_ENDPOINT {
                            let request = (packet.data().len()
                                >= MANAGEMENT_HID_REQUEST_PACKET_LEN
                                && packet.data()[0] == MANAGEMENT_HID_REQUEST_REPORT_ID
                                && self.pending_management_request.is_none())
                            .then(|| {
                                ManagementRequest::decode(
                                    &packet.data()[1..MANAGEMENT_HID_REQUEST_PACKET_LEN],
                                )
                                .ok()
                            })
                            .flatten();
                            if let Some(request) = request {
                                self.pending_management_request = Some(request);
                            } else {
                                self.dropped_packets = self.dropped_packets.saturating_add(1);
                            }
                        } else if self.fallback && output.address == 0x01 {
                            self.pending_standard_output =
                                StandardOutputReport::new(1, packet.data()).ok();
                        } else {
                            let _ = self.pending_out.push_back(packet);
                        }
                    }
                }
                Err(UsbError::WouldBlock) => {}
                Err(_) => {
                    self.dropped_packets = self.dropped_packets.saturating_add(1);
                }
            }
        }
    }

    pub fn service_control(&mut self, usb_device: &mut usb_device::device::UsbDevice<'_, B>) {
        let now_ms = now_ms();
        if let Some(response) = self.pending_control_response.take() {
            let completed = self.control_forwarder.complete(response, now_ms);
            if let Ok(response) = completed {
                let result = match response.status {
                    ControlStatus::Success => match self.pending_control_direction.take() {
                        Some(UsbDirection::In) => usb_device.complete_control_in(response.data()),
                        Some(UsbDirection::Out) => usb_device.complete_control_out(),
                        None => usb_device.reject_deferred_control(),
                    },
                    _ => {
                        self.pending_control_direction = None;
                        usb_device.reject_deferred_control()
                    }
                };
                if result.is_err() {
                    self.dropped_packets = self.dropped_packets.saturating_add(1);
                }
            }
        }
        if self.control_forwarder.expire(now_ms).is_some() {
            self.pending_control_direction = None;
            self.pending_control_request = None;
            let _ = usb_device.reject_deferred_control();
        }
    }

    fn defer_control(&mut self, request: Request, data: &[u8]) -> Result<(), DynamicUsbError> {
        let setup = setup_packet(request);
        let forwarded = self
            .control_forwarder
            .begin(setup, data, now_ms())
            .map_err(|_| DynamicUsbError::QueueFull)?;
        self.pending_control_request = Some(forwarded);
        self.pending_control_direction = Some(request.direction);
        Ok(())
    }
}

impl<B: UsbBus> UsbClass<B> for DynamicUsb<'_, B> {
    fn get_configuration_descriptors(
        &self,
        _writer: &mut DescriptorWriter,
    ) -> usb_device::Result<()> {
        // The original raw Configuration Descriptor is returned by control_in.
        Ok(())
    }

    fn control_in(&mut self, transfer: ControlIn<B>) {
        let request = *transfer.request();
        if request.request_type == RequestType::Standard
            && request.request == Request::GET_DESCRIPTOR
        {
            let descriptor_type = (request.value >> 8) as u8;
            let descriptor_index = request.value as u8;
            if request.recipient == Recipient::Device && descriptor_type == 0x01 {
                let _ = transfer.accept_with(&self.plan.device_descriptor);
                return;
            }
            let descriptor = match request.recipient {
                Recipient::Device => match (descriptor_type, descriptor_index) {
                    (0x02, 0) => Some(self.plan.configuration_descriptor),
                    (0x03, index) => self.plan.strings.get(index, request.index),
                    (0x0f, 0) if !self.plan.bos_descriptor.is_empty() => {
                        Some(self.plan.bos_descriptor)
                    }
                    _ => None,
                },
                Recipient::Interface if descriptor_index == 0 => {
                    self.plan.interfaces.iter().find_map(|interface| {
                        if interface.interface_number != request.index as u8 {
                            return None;
                        }
                        match descriptor_type {
                            0x21 => Some(interface.hid_descriptor),
                            0x22 => Some(interface.report_descriptor),
                            _ => None,
                        }
                    })
                }
                _ => None,
            };
            if let Some(descriptor) = descriptor {
                let _ = transfer.accept_with_static(descriptor);
            }
            return;
        }
        if self.fallback
            && request.request_type == RequestType::Class
            && request.recipient == Recipient::Interface
        {
            if request.index > u16::from(u8::MAX) {
                return;
            }
            let interface = usize::from(request.index as u8);
            if interface >= FALLBACK_INTERFACE_COUNT || interface == MANAGEMENT_INTERFACE {
                return;
            }
            match request.request {
                HID_GET_REPORT if (request.value >> 8) as u8 == HID_REPORT_TYPE_INPUT => {
                    if let Some(report) = self.fallback_last_input[interface] {
                        let _ = transfer.accept_with(report.data());
                    } else {
                        let zeroes = [0; 8];
                        let length = match interface {
                            0 => 8,
                            1 if self.fallback_protocol[1] == 0 => 3,
                            1 => MOUSE_REPORT_LEN,
                            _ => 2,
                        };
                        let _ = transfer.accept_with(&zeroes[..length]);
                    }
                    return;
                }
                HID_GET_IDLE => {
                    let _ = transfer.accept_with(&[self.fallback_idle[interface]]);
                    return;
                }
                HID_GET_PROTOCOL if interface < 2 => {
                    let _ = transfer.accept_with(&[self.fallback_protocol[interface]]);
                    return;
                }
                _ => {}
            }
        }
        if should_forward_control(request) && self.defer_control(request, &[]).is_ok() {
            let _ = transfer.defer();
        }
    }

    fn control_out(&mut self, transfer: ControlOut<B>) {
        let request = *transfer.request();
        if self.fallback
            && request.request_type == RequestType::Class
            && request.recipient == Recipient::Interface
        {
            if request.index > u16::from(u8::MAX) {
                let _ = transfer.reject();
                return;
            }
            let interface = usize::from(request.index as u8);
            if interface >= FALLBACK_INTERFACE_COUNT {
                return;
            }
            if interface == MANAGEMENT_INTERFACE {
                let report_type = (request.value >> 8) as u8;
                let report_id = request.value as u8;
                if request.request == HID_SET_REPORT
                    && report_type == HID_REPORT_TYPE_OUTPUT
                    && self.accept_management_request(report_id, transfer.data())
                {
                    let _ = transfer.accept();
                } else {
                    let _ = transfer.reject();
                }
                return;
            }
            match request.request {
                HID_SET_REPORT
                    if interface == 0 && (request.value >> 8) as u8 == HID_REPORT_TYPE_OUTPUT =>
                {
                    match StandardOutputReport::new(1, transfer.data()) {
                        Ok(report) => {
                            self.pending_standard_output = Some(report);
                            let _ = transfer.accept();
                        }
                        Err(_) => {
                            let _ = transfer.reject();
                        }
                    }
                    return;
                }
                HID_SET_IDLE => {
                    self.fallback_idle[interface] = (request.value >> 8) as u8;
                    let _ = transfer.accept();
                    return;
                }
                HID_SET_PROTOCOL if interface < 2 && request.value <= 1 => {
                    self.fallback_protocol[interface] = request.value as u8;
                    let _ = transfer.accept();
                    return;
                }
                _ => {
                    let _ = transfer.reject();
                    return;
                }
            }
        }
        if should_forward_control(request) {
            let data = transfer.data();
            if self.defer_control(request, data).is_ok() {
                let _ = transfer.defer();
            } else {
                let _ = transfer.reject();
            }
        }
    }

    fn get_alt_setting(&mut self, interface: InterfaceNumber) -> Option<u8> {
        let number = u8::from(interface);
        self.plan
            .interfaces
            .iter()
            .any(|candidate| candidate.interface_number == number)
            .then_some(0)
    }

    fn set_alt_setting(&mut self, interface: InterfaceNumber, alternative: u8) -> bool {
        alternative == 0 && self.get_alt_setting(interface).is_some()
    }

    fn endpoint_in_complete(&mut self, address: EndpointAddress) {
        if self.input_in_flight == Some(u8::from(address)) {
            self.input_in_flight = None;
            #[cfg(feature = "hardware-e2e")]
            if let Some((sequences, wrote)) = self.in_flight_measurement.take() {
                let done = now_us();
                let delta =
                    |from: u32, to: u32| to.wrapping_sub(from).min(u32::from(u16::MAX)) as u16;
                let timing = UsbCompletionTiming {
                    pending: self.standard_input.pending_sequences(),
                    queue_to_write_us: delta(sequences.oldest_ingress_us().unwrap_or(wrote), wrote),
                    write_to_xfrc_us: delta(wrote, done),
                };
                if self.completions.push_back((sequences, timing)).is_err() {
                    self.count_input_drop();
                }
            }
        }
    }

    fn reset(&mut self) {
        self.standard_input.clear();
        self.input_in_flight = None;
        self.raw_input.clear();
        self.management_input.clear();
        #[cfg(feature = "hardware-e2e")]
        {
            self.in_flight_measurement = None;
        }
        let _ = self.control_forwarder.cancel();
        self.pending_control_request = None;
        self.pending_control_response = None;
        self.pending_control_direction = None;
        self.pending_standard_output = None;
        self.pending_management_request = None;
        self.fallback_idle.fill(0);
        self.fallback_protocol.fill(1);
        self.fallback_last_input.fill(None);
    }
}

fn should_forward_control(request: Request) -> bool {
    request.request_type != RequestType::Standard
}

fn setup_packet(request: Request) -> [u8; 8] {
    let direction = match request.direction {
        UsbDirection::Out => 0,
        UsbDirection::In => 0x80,
    };
    let value = request.value.to_le_bytes();
    let index = request.index.to_le_bytes();
    let length = request.length.to_le_bytes();
    [
        direction | ((request.request_type as u8) << 5) | request.recipient as u8,
        request.request,
        value[0],
        value[1],
        index[0],
        index[1],
        length[0],
        length[1],
    ]
}

fn now_ms() -> u64 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_millis()
}

#[cfg(feature = "hardware-e2e")]
fn now_us() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros() as u32
}
