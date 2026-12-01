use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Sender;
use embassy_time::Instant;
#[cfg(feature = "hardware-e2e")]
use embassy_time::{Duration, Timer};
use esp_hal::Async;
use esp_hal::peripherals::{GPIO44, UART0};
use esp_hal::uart::{Config, RxError, Uart};
use hidshift::management::ManagementDestination;
use hidshift::runtime::RUNTIME_INPUT_QUEUE_CAPACITY;
use hidshift::runtime::message::RuntimeInputMessage;
use hidshift::support::SerialLineBuffer;

#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use hidshift::e2e::WIRED_LATENCY_REPORTS_MAX;
#[cfg(feature = "hardware-e2e")]
use hidshift::e2e::{E2eCommand, E2ePacket};
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use hidshift::e2e_mirror::{
    MirrorE2ePacket, MirrorRawInjectionReceiver, OPCODE_CLEAR_CANDIDATES, OPCODE_HELLO,
    OPCODE_INJECT_ENDPOINT_IN, OPCODE_INJECT_LINK_CRC_FAILURE, OPCODE_MUTE_LINK,
    OPCODE_READ_MOCK_STATUS, OPCODE_REGISTER_BEGIN, OPCODE_REGISTER_CHUNK, OPCODE_REGISTER_COMMIT,
    OPCODE_RESET_MOCK_STATUS, OPCODE_SET_CONTROL_RESPONSE, requested_link_mute_ms,
};
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use hidshift::interchip::{
    ControlStatus, MirrorControlResponse, ProfileBegin, ProfileChunk, ProfileResultStatus,
    ProfileTransferEncoder, ProfileTransferReceiver, RawEndpointReport,
};
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use hidshift::mirror::HSMI_MAX_SIZE;
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use hidshift::output_target::MirrorCandidateId;
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use hidshift::runtime::{DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY};
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
use static_cell::ConstStaticCell;

#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
// Taking the preinitialized storage avoids a 16 KiB temporary in the poll
// frame of the ProCpu executor task.
static MIRROR_E2E_STAGING: ConstStaticCell<[u8; HSMI_MAX_SIZE]> =
    ConstStaticCell::new([0; HSMI_MAX_SIZE]);

#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
#[inline(never)]
fn start_wired_packet(
    packet: E2ePacket,
    ingress_us: u64,
    runtime_path: bool,
) -> Option<(u16, u16)> {
    let (reports, interval_us) = match packet.command {
        E2eCommand::Keyboard { .. } | E2eCommand::Mouse { .. } | E2eCommand::Consumer { .. } => {
            (1, 0)
        }
        E2eCommand::MouseStream {
            reports,
            interval_us,
            ..
        } if (1..=WIRED_LATENCY_REPORTS_MAX).contains(&reports) && interval_us > 0 => {
            (reports, interval_us)
        }
        _ => return None,
    };
    let [frame, _, _] = packet.input_frames().ok()?;
    let sequence = packet.sequence;
    if interval_us == 0 {
        crate::e2e_telemetry::record_ingress(sequence, ingress_us);
    }
    super::wired_e2e::start_injection(
        sequence,
        reports,
        interval_us,
        frame?,
        ingress_us,
        runtime_path,
    );
    Some((reports, interval_us))
}

#[cfg(feature = "hardware-e2e")]
async fn enqueue_mouse_stream(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    sequence: u32,
    reports: u16,
    interval_us: u16,
    frame: &hidshift::input::InputFrame,
) -> Result<u64, hidshift::input::UsbMovementCoalescerError> {
    let hidshift::input::InputFrame::Standard(frame) = frame else {
        return Err(hidshift::input::UsbMovementCoalescerError::NotMovementOnly);
    };
    let mut pending = hidshift::input::UsbMovementCoalescer::<1>::new();
    let started = Instant::now();
    for index in 0..reports {
        crate::e2e_telemetry::record_ingress(sequence, Instant::now().as_micros());
        while sender.free_capacity() > 0 {
            let Some(queued) = pending.take_next() else {
                break;
            };
            let message = RuntimeInputMessage::BridgeEvent(hidshift::BridgeEvent::InputFrame(
                hidshift::input::InputFrame::Standard(queued.clone()),
            ));
            if sender.try_send(message).is_err() {
                pending.push(&queued)?;
                break;
            }
        }
        let message = RuntimeInputMessage::BridgeEvent(hidshift::BridgeEvent::InputFrame(
            hidshift::input::InputFrame::Standard(frame.clone()),
        ));
        if sender.try_send(message).is_err() {
            pending.push(frame)?;
        }
        if index + 1 < reports {
            let elapsed_us = u64::from(index + 1) * u64::from(interval_us);
            Timer::at(started + Duration::from_micros(elapsed_us)).await;
        }
    }
    let source_duration_us = started.elapsed().as_micros();
    while let Some(queued) = pending.take_next() {
        sender
            .send(RuntimeInputMessage::BridgeEvent(
                hidshift::BridgeEvent::InputFrame(hidshift::input::InputFrame::Standard(queued)),
            ))
            .await;
    }
    Ok(source_duration_us)
}

#[cfg(feature = "hardware-e2e")]
const SERIAL_LINE_CAPACITY: usize = 160;
#[cfg(not(feature = "hardware-e2e"))]
const SERIAL_LINE_CAPACITY: usize = 64;

struct SerialLineReader<const LINE_CAPACITY: usize, const READ_CAPACITY: usize> {
    lines: SerialLineBuffer<LINE_CAPACITY>,
    read: [u8; READ_CAPACITY],
    read_index: usize,
    read_len: usize,
}

impl<const LINE_CAPACITY: usize, const READ_CAPACITY: usize>
    SerialLineReader<LINE_CAPACITY, READ_CAPACITY>
{
    const fn new() -> Self {
        Self {
            lines: SerialLineBuffer::new(),
            read: [0; READ_CAPACITY],
            read_index: 0,
            read_len: 0,
        }
    }

    async fn read_line<'a>(
        &'a mut self,
        uart: &mut Uart<'static, Async>,
    ) -> Result<&'a [u8], RxError> {
        loop {
            while self.read_index < self.read_len {
                let byte = self.read[self.read_index];
                self.read_index += 1;
                if let Some(completed) = self.lines.push(byte) {
                    return Ok(self.lines.line(completed));
                }
            }

            self.read_len = uart.read_async(&mut self.read).await?;
            self.read_index = 0;
        }
    }
}

#[embassy_executor::task]
pub async fn serial_management_task(
    sender: Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    uart: UART0<'static>,
    rx: GPIO44<'static>,
    _boot_session_id: u32,
) {
    let Ok(uart) = Uart::new(uart, Config::default()) else {
        log::error!("firmware: management UART init failed; resetting");
        esp_hal::system::software_reset();
    };
    let mut uart = uart.with_rx(rx).into_async();
    let mut lines = SerialLineReader::<SERIAL_LINE_CAPACITY, 64>::new();

    log::info!("firmware: wired management ready on UART0 RX GPIO44");
    #[cfg(feature = "hardware-e2e")]
    log::info!("@HIDSHIFT-E2E:READY,1");
    #[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
    let mut runtime_path = false;
    loop {
        let line = match lines.read_line(&mut uart).await {
            Ok(line) => line,
            Err(error) => {
                log::warn!("firmware: management UART read failed: {:?}", error);
                continue;
            }
        };
        if let Some(request) = crate::wired_management::decode_request_line(line) {
            #[cfg(feature = "dual-s3-wired")]
            if let hidshift::management::ManagementCommand::EnterDeviceUpdateMode(mode) =
                request.command
            {
                let result = super::mirror_uart_task::request_device_update(mode).await;
                crate::wired_management::print_response(hidshift::management::ManagementResponse {
                    request_id: request.request_id,
                    result,
                    payload: hidshift::management::ManagementResponsePayload::None,
                });
                continue;
            }
            sender
                .send(RuntimeInputMessage::ManagementRequest {
                    destination: ManagementDestination::DebugSerial,
                    request,
                    now_ms: Instant::now().as_millis(),
                })
                .await;
        }
        #[cfg(feature = "hardware-e2e")]
        if let Ok(packet) = E2ePacket::decode_line(line) {
            let sequence = packet.sequence;
            let acknowledge = packet.requests_acknowledgement();
            let ingress_us = Instant::now().as_micros();
            #[cfg(feature = "dual-s3-wired")]
            if let Some((reports, interval_us)) =
                start_wired_packet(packet, ingress_us, runtime_path)
            {
                let timing = super::wired_e2e::wait_for_injection().await;
                if interval_us != 0 {
                    log::info!(
                        "@HIDSHIFT-E2E:STREAM,{sequence},{reports},{},{},{},{},{},{},{},{}",
                        timing.duration_us,
                        timing.deadline_late_total_us,
                        timing.deadline_late_max_us,
                        timing.submit_max_us,
                        timing.runtime_queue_full,
                        timing.runtime_submit_total_us,
                        timing.runtime_submit_count,
                        timing.fast_retries,
                    );
                }
                continue;
            }
            if matches!(packet.command, E2eCommand::Hello) {
                log::info!(
                    "@HIDSHIFT-BRIDGE:CLOCK,{},{},{},{}",
                    sequence,
                    _boot_session_id,
                    device_session_id(),
                    Instant::now().as_micros()
                );
            }
            #[cfg(feature = "dual-s3-wired")]
            if let E2eCommand::ReadWiredLatency {
                input_sequence,
                reports,
            } = packet.command
            {
                super::wired_e2e::print_results(sequence, input_sequence, reports).await;
                continue;
            }
            #[cfg(feature = "dual-s3-wired")]
            if let E2eCommand::SetWiredRuntimePath { enabled } = packet.command {
                runtime_path = enabled;
                super::wired_e2e::begin(0, 0);
                log::info!("@HIDSHIFT-E2E:WIRED_PATH,{sequence},{}", u8::from(enabled));
                continue;
            }
            #[cfg(feature = "dual-s3-wired")]
            if let E2eCommand::SetWiredAsyncUart { enabled } = packet.command {
                super::wired_e2e::FORCE_ASYNC_WRITE
                    .store(enabled, core::sync::atomic::Ordering::Relaxed);
                log::info!(
                    "@HIDSHIFT-E2E:WIRED_ASYNC_UART,{sequence},{}",
                    u8::from(enabled)
                );
                continue;
            }
            let mouse_stream = match packet.command {
                E2eCommand::MouseStream {
                    reports,
                    interval_us,
                    ..
                } if reports > 0 && interval_us > 0 => Some((reports, interval_us)),
                E2eCommand::MouseStream { .. } => {
                    log::warn!("@HIDSHIFT-E2E:ERROR,{},stream,invalid schedule", sequence);
                    continue;
                }
                _ => None,
            };
            if packet.carries_input() && mouse_stream.is_none() {
                crate::e2e_telemetry::record_ingress(sequence, ingress_us);
            }
            if let E2eCommand::ReadTimestamp { .. } = packet.command {
                let snapshot = crate::e2e_telemetry::snapshot();
                log::info!(
                    "@HIDSHIFT-E2E:STAMP,{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                    sequence,
                    snapshot.sequence,
                    snapshot.ingress_us,
                    snapshot.runtime_us,
                    snapshot.runtime_dispatch_us,
                    snapshot.ble_queued_us,
                    snapshot.ble_receive_us,
                    snapshot.notify_start_us,
                    snapshot.notify_done_us,
                    snapshot.input_count,
                    snapshot.ble_queued_count,
                    snapshot.notify_done_count,
                    u8::from(snapshot.ble_connected),
                    snapshot.ble_connection_interval_us,
                    snapshot.ble_peripheral_latency,
                    snapshot.ble_supervision_timeout_ms,
                    snapshot.ble_tx_phy,
                    snapshot.ble_rx_phy,
                    snapshot.ble_parameter_updates,
                    snapshot.ble_phy_updates,
                    snapshot.hci_submit_us,
                    snapshot.hci_dequeue_us,
                    snapshot.hci_credit_us
                );
            }
            match packet.input_frames() {
                Ok(frames) => {
                    if let Some((reports, interval_us)) = mouse_stream {
                        let Some(frame) = frames.iter().flatten().next() else {
                            log::warn!("@HIDSHIFT-E2E:ERROR,{},stream,missing frame", sequence);
                            continue;
                        };
                        match enqueue_mouse_stream(&sender, sequence, reports, interval_us, frame)
                            .await
                        {
                            Ok(source_duration_us) => log::info!(
                                "@HIDSHIFT-E2E:STREAM,{},{},{}",
                                sequence,
                                reports,
                                source_duration_us
                            ),
                            Err(error) => {
                                log::warn!("@HIDSHIFT-E2E:ERROR,{},stream,{:?}", sequence, error)
                            }
                        }
                    } else {
                        for frame in frames.iter().flatten().cloned() {
                            sender
                                .send(RuntimeInputMessage::BridgeEvent(
                                    hidshift::BridgeEvent::InputFrame(frame),
                                ))
                                .await;
                        }
                    }
                    if acknowledge {
                        log::info!(
                            "@HIDSHIFT-E2E:QUEUED,{},{}",
                            sequence,
                            Instant::now().as_micros()
                        );
                    }
                }
                Err(error) => {
                    log::warn!("@HIDSHIFT-E2E:ERROR,{},payload,{:?}", sequence, error)
                }
            }
        }
        #[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
        if let Ok(packet) = MirrorE2ePacket::decode_line(line) {
            MIRROR_REQUESTS.send(packet).await;
        }
    }
}

// Mirror fixtures include flash transfer and large RuntimeInputMessage sends.
// Poll them in a sibling task so their stack frames cannot accumulate with
// the high-rate normalized stream producer on ProCpu.
#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
static MIRROR_REQUESTS: embassy_sync::channel::Channel<
    CriticalSectionRawMutex,
    MirrorE2ePacket,
    1,
> = embassy_sync::channel::Channel::new();

#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
#[embassy_executor::task]
pub async fn mirror_e2e_task(
    sender: Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    #[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))] device_sender: Sender<
        'static,
        CriticalSectionRawMutex,
        DeviceTaskCommand,
        RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
    >,
) {
    #[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
    let mut mirror_receiver = ProfileTransferReceiver::new(MIRROR_E2E_STAGING.take());
    #[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
    let mut raw_injection_receiver = MirrorRawInjectionReceiver::new();
    loop {
        let packet = MIRROR_REQUESTS.receive().await;
        match packet.opcode {
            OPCODE_HELLO => {
                log::info!("@HIDSHIFT-MIRROR:READY,{},1", packet.sequence);
            }
            OPCODE_REGISTER_BEGIN if packet.payload().len() == 8 => {
                mirror_receiver.cancel();
                mirror_receiver.clear_committed();
                let begin = ProfileBegin {
                    transfer_id: packet.transfer_id,
                    total_length: packet.offset,
                    crc32: read_u32(&packet.payload()[..4]),
                    profile_hash: read_u32(&packet.payload()[4..8]),
                };
                match mirror_receiver.begin(begin) {
                    Ok(()) => log::info!(
                        "@HIDSHIFT-MIRROR:BEGIN,{},{}",
                        packet.sequence,
                        packet.transfer_id
                    ),
                    Err(error) => log::warn!(
                        "@HIDSHIFT-MIRROR:ERROR,{},begin,{:?}",
                        packet.sequence,
                        error
                    ),
                }
            }
            OPCODE_REGISTER_CHUNK => {
                match mirror_receiver.chunk(ProfileChunk {
                    transfer_id: packet.transfer_id,
                    offset: packet.offset,
                    data: packet.payload(),
                }) {
                    Ok(_) => log::info!(
                        "@HIDSHIFT-MIRROR:CHUNK,{},{}",
                        packet.sequence,
                        packet.offset
                    ),
                    Err(error) => log::warn!(
                        "@HIDSHIFT-MIRROR:ERROR,{},chunk,{:?}",
                        packet.sequence,
                        error
                    ),
                }
            }
            OPCODE_REGISTER_COMMIT => {
                let result = mirror_receiver.commit(packet.transfer_id);
                if result.status == ProfileResultStatus::Accepted
                    && let Some((metadata, image)) = mirror_receiver.committed()
                {
                    if let Ok(transfer) = ProfileTransferEncoder::new(
                        metadata.transfer_id,
                        metadata.profile_hash,
                        image,
                    ) {
                        for command in transfer {
                            device_sender.send(command.into()).await;
                        }
                        sender
                            .send(RuntimeInputMessage::MirrorCandidateRegistered {
                                candidate: MirrorCandidateId(0),
                                stable_id: hidshift::MirrorStableId::synthetic(
                                    metadata.profile_hash,
                                ),
                                profile_hash: Some(metadata.profile_hash),
                                synthetic: true,
                                source_device: None,
                            })
                            .await;
                        log::info!(
                            "@HIDSHIFT-MIRROR:REGISTERED,{},{},{}",
                            packet.sequence,
                            metadata.profile_hash,
                            metadata.length
                        );
                    }
                } else {
                    log::warn!(
                        "@HIDSHIFT-MIRROR:ERROR,{},commit,{},{}",
                        packet.sequence,
                        result.status as u8,
                        result.reject_reason
                    );
                }
            }
            OPCODE_CLEAR_CANDIDATES => {
                mirror_receiver.cancel();
                mirror_receiver.clear_committed();
                sender
                    .send(RuntimeInputMessage::MirrorCandidateRegistered {
                        candidate: MirrorCandidateId(0),
                        stable_id: hidshift::MirrorStableId::synthetic(0),
                        profile_hash: None,
                        synthetic: true,
                        source_device: None,
                    })
                    .await;
                log::info!("@HIDSHIFT-MIRROR:CLEARED,{}", packet.sequence);
            }
            OPCODE_INJECT_ENDPOINT_IN => match raw_injection_receiver.push(&packet) {
                Ok(Some(injection)) => {
                    let report = RawEndpointReport::new(
                        injection.endpoint_address,
                        packet.sequence as u16,
                        injection.data(),
                    );
                    let Ok(report) = report else {
                        log::warn!("@HIDSHIFT-MIRROR:ERROR,{},inject,report", packet.sequence);
                        continue;
                    };
                    sender
                        .send(RuntimeInputMessage::DeviceCommandRequested(
                            DeviceTaskCommand::RawEndpointIn(report),
                        ))
                        .await;
                    log::info!(
                        "@HIDSHIFT-MIRROR:INJECTED,{},{:02x},{}",
                        packet.sequence,
                        injection.endpoint_address,
                        injection.data().len()
                    );
                }
                Ok(None) => {}
                Err(error) => log::warn!(
                    "@HIDSHIFT-MIRROR:ERROR,{},inject,{:?}",
                    packet.sequence,
                    error
                ),
            },
            OPCODE_SET_CONTROL_RESPONSE if !packet.payload().is_empty() => {
                let status = match packet.payload()[0] {
                    0 => Some(ControlStatus::Success),
                    1 => Some(ControlStatus::Stall),
                    2 => Some(ControlStatus::Timeout),
                    3 => Some(ControlStatus::Disconnected),
                    4 => Some(ControlStatus::Unsupported),
                    _ => None,
                };
                match status.and_then(|status| {
                    MirrorControlResponse::new(0, status, &packet.payload()[1..]).ok()
                }) {
                    Some(response) => {
                        sender
                            .send(RuntimeInputMessage::SyntheticMirrorControlResponse(
                                response,
                            ))
                            .await;
                        log::info!(
                            "@HIDSHIFT-MIRROR:CONTROL_RESPONSE_SET,{},{}",
                            packet.sequence,
                            packet.payload().len() - 1
                        );
                    }
                    None => log::warn!(
                        "@HIDSHIFT-MIRROR:ERROR,{},control-response",
                        packet.sequence
                    ),
                }
            }
            OPCODE_INJECT_LINK_CRC_FAILURE if packet.payload().is_empty() => {
                let count = packet.transfer_id.clamp(1, u32::from(u8::MAX));
                super::mirror_e2e_fault::request_tx_crc_failures(count);
                log::info!(
                    "@HIDSHIFT-MIRROR:LINK_CRC_ARMED,{},{}",
                    packet.sequence,
                    count
                );
            }
            OPCODE_MUTE_LINK => match requested_link_mute_ms(&packet) {
                Some(duration_ms) => {
                    super::mirror_e2e_fault::request_link_mute(
                        Instant::now().as_millis(),
                        duration_ms,
                    );
                    log::info!(
                        "@HIDSHIFT-MIRROR:LINK_MUTE_ARMED,{},{}",
                        packet.sequence,
                        duration_ms
                    );
                }
                None => {
                    log::warn!("@HIDSHIFT-MIRROR:ERROR,{},link-mute", packet.sequence)
                }
            },
            OPCODE_READ_MOCK_STATUS => {
                let status = super::mirror_e2e_fault::snapshot();
                log::info!(
                    "@HIDSHIFT-MIRROR:MOCK_STATUS,{},{},{},{}",
                    packet.sequence,
                    status.crc_failures_remaining,
                    status.crc_failures_injected,
                    status.crc_retransmissions_observed
                );
            }
            OPCODE_RESET_MOCK_STATUS => {
                super::mirror_e2e_fault::reset();
                log::info!("@HIDSHIFT-MIRROR:MOCK_STATUS_RESET,{}", packet.sequence);
            }
            _ => log::warn!(
                "@HIDSHIFT-MIRROR:ERROR,{},opcode,{}",
                packet.sequence,
                packet.opcode
            ),
        }
    }
}

#[cfg(all(feature = "hardware-e2e", feature = "dual-s3-wired"))]
fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[cfg(feature = "hardware-e2e")]
const fn device_session_id() -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wired_management::{REQUEST_LINE_LEN, REQUEST_PREFIX, decode_request_line};
    use hidshift::HostId;
    use hidshift::management::{ManagementCommand, ManagementRequest};

    fn request_line(request: ManagementRequest) -> [u8; REQUEST_LINE_LEN] {
        let mut line = [0; REQUEST_LINE_LEN];
        line[..REQUEST_PREFIX.len()].copy_from_slice(REQUEST_PREFIX);
        for (index, byte) in request.encode().iter().copied().enumerate() {
            line[REQUEST_PREFIX.len() + index * 2] = hex_digit(byte >> 4);
            line[REQUEST_PREFIX.len() + index * 2 + 1] = hex_digit(byte & 0x0f);
        }
        line
    }

    const fn hex_digit(value: u8) -> u8 {
        if value < 10 {
            b'0' + value
        } else {
            b'A' + value - 10
        }
    }

    #[test]
    fn uart_line_decodes_the_same_management_request_as_ble() {
        assert!(REQUEST_LINE_LEN <= 64);
        let request = ManagementRequest {
            request_id: 0x2a,
            command: ManagementCommand::SelectHost(HostId(3)),
        };
        assert_eq!(decode_request_line(&request_line(request)), Some(request));
    }

    #[test]
    fn uart_line_ignores_logs_and_malformed_hex() {
        assert_eq!(decode_request_line(b"firmware: boot"), None);
        let mut malformed = request_line(ManagementRequest {
            request_id: 1,
            command: ManagementCommand::GetStatus,
        });
        malformed[REQUEST_PREFIX.len()] = b'z';
        assert_eq!(decode_request_line(&malformed), None);
        assert_eq!(decode_request_line(&malformed[..malformed.len() - 1]), None);
    }

    #[test]
    fn uart_line_accepts_uppercase_hex_and_all_commands() {
        for command in [
            ManagementCommand::GetStatus,
            ManagementCommand::SelectHost(HostId(1)),
            ManagementCommand::StartPairing(HostId(2)),
            ManagementCommand::ForgetHost(HostId(4)),
            ManagementCommand::GetHostInfo(HostId(3)),
        ] {
            let line = request_line(ManagementRequest {
                request_id: 0xaf,
                command,
            });
            assert_eq!(
                decode_request_line(&line).map(|request| request.request_id),
                Some(0xaf)
            );
        }
    }
}
