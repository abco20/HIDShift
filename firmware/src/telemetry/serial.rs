use crate::runtime_task::{Input, REALTIME};
use crate::telemetry::InputTrace;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Sender;
use embassy_time::Instant;
use embassy_time::{Duration, Timer};
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::message::RealtimeInput;

use hidshift::e2e::WIRED_LATENCY_REPORTS_MAX;
use hidshift::e2e::{E2eCommand, E2ePacket};
use hidshift::e2e_mirror::{
    MirrorE2ePacket, MirrorRawInjectionReceiver, OPCODE_CLEAR_CANDIDATES, OPCODE_HELLO,
    OPCODE_INJECT_ENDPOINT_IN, OPCODE_INJECT_LINK_CRC_FAILURE, OPCODE_MUTE_LINK,
    OPCODE_READ_MOCK_STATUS, OPCODE_REGISTER_BEGIN, OPCODE_REGISTER_CHUNK, OPCODE_REGISTER_COMMIT,
    OPCODE_RESET_MOCK_STATUS, OPCODE_SET_CONTROL_RESPONSE, requested_link_mute_ms,
};
use hidshift::interchip::{
    ControlStatus, MirrorControlResponse, ProfileBegin, ProfileChunk, ProfileResultStatus,
    ProfileTransferEncoder, ProfileTransferReceiver, RawEndpointReport,
};
use hidshift::mirror::HSMI_MAX_SIZE;
use hidshift::output_target::MirrorCandidateId;
use hidshift::runtime::{DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY};
use static_cell::ConstStaticCell;

// Taking the preinitialized storage avoids a 16 KiB temporary in the poll
// frame of the ProCpu executor task.
static MIRROR_E2E_STAGING: ConstStaticCell<[u8; HSMI_MAX_SIZE]> =
    ConstStaticCell::new([0; HSMI_MAX_SIZE]);

#[inline(never)]
fn start_wired_packet(packet: E2ePacket, ingress_us: u64) -> Option<(u16, u16)> {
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
        crate::telemetry::stamps::record_ingress(sequence, ingress_us);
    }
    super::wired::start_injection(sequence, reports, interval_us, frame?, ingress_us);
    Some((reports, interval_us))
}

async fn enqueue_mouse_stream(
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
        crate::telemetry::stamps::record_ingress(sequence, Instant::now().as_micros());
        while REALTIME.free_capacity() > 0 {
            let Some(queued) = pending.take_next() else {
                break;
            };
            let message = Input {
                report: RealtimeInput::Standard(queued),
                reader: None,
                trace: InputTrace::empty(),
            };
            if REALTIME.try_send(message).is_err() {
                pending.push(&queued)?;
                break;
            }
        }
        let message = Input {
            report: RealtimeInput::Standard(*frame),
            reader: None,
            trace: InputTrace::empty(),
        };
        if REALTIME.try_send(message).is_err() {
            pending.push(frame)?;
        }
        if index + 1 < reports {
            let elapsed_us = u64::from(index + 1) * u64::from(interval_us);
            Timer::at(started + Duration::from_micros(elapsed_us)).await;
        }
    }
    let source_duration_us = started.elapsed().as_micros();
    while let Some(queued) = pending.take_next() {
        REALTIME
            .send(Input {
                report: RealtimeInput::Standard(queued),
                reader: None,
                trace: InputTrace::empty(),
            })
            .await;
    }
    Ok(source_duration_us)
}

// Mirror fixtures include flash transfer and large RuntimeInputMessage sends.
// Poll them in a sibling task so their stack frames cannot accumulate with
// the high-rate normalized stream producer on ProCpu.
static MIRROR_REQUESTS: embassy_sync::channel::Channel<
    CriticalSectionRawMutex,
    MirrorE2ePacket,
    1,
> = embassy_sync::channel::Channel::new();

#[embassy_executor::task]
pub async fn mirror_e2e_task(
    sender: crate::runtime_task::ControlSender,
    device_sender: Sender<
        'static,
        CriticalSectionRawMutex,
        DeviceTaskCommand,
        RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
    >,
) {
    let mut mirror_receiver = ProfileTransferReceiver::new(MIRROR_E2E_STAGING.take());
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
                            .send(ControlMessage::MirrorCandidateRegistered {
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
                    .send(ControlMessage::MirrorCandidateRegistered {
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
                        .send(ControlMessage::DeviceCommandRequested(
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
                            .send(ControlMessage::SyntheticMirrorControlResponse(response))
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
                super::mirror_fault::request_tx_crc_failures(count);
                log::info!(
                    "@HIDSHIFT-MIRROR:LINK_CRC_ARMED,{},{}",
                    packet.sequence,
                    count
                );
            }
            OPCODE_MUTE_LINK => match requested_link_mute_ms(&packet) {
                Some(duration_ms) => {
                    super::mirror_fault::request_link_mute(Instant::now().as_millis(), duration_ms);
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
                let status = super::mirror_fault::snapshot();
                log::info!(
                    "@HIDSHIFT-MIRROR:MOCK_STATUS,{},{},{},{}",
                    packet.sequence,
                    status.crc_failures_remaining,
                    status.crc_failures_injected,
                    status.crc_retransmissions_observed
                );
            }
            OPCODE_RESET_MOCK_STATUS => {
                super::mirror_fault::reset();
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

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

const fn device_session_id() -> u32 {
    0
}

pub(super) async fn serial_line(line: &[u8], boot_session_id: u32) {
    if let Ok(packet) = E2ePacket::decode_line(line) {
        let sequence = packet.sequence;
        let acknowledge = packet.requests_acknowledgement();
        let ingress_us = Instant::now().as_micros();
        if super::WIRED_TEST_MODE
            && let Some((reports, interval_us)) = start_wired_packet(packet, ingress_us)
        {
            let timing = super::wired::wait_for_injection().await;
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
                    0,
                );
            }
            return;
        }
        if matches!(packet.command, E2eCommand::Hello) {
            log::info!(
                "@HIDSHIFT-BRIDGE:CLOCK,{},{},{},{}",
                sequence,
                boot_session_id,
                device_session_id(),
                Instant::now().as_micros()
            );
        }
        if let E2eCommand::ReadWiredLatency {
            input_sequence,
            reports,
        } = packet.command
        {
            super::wired::print_results(sequence, input_sequence, reports).await;
            return;
        }
        // Older runners still send this selector and expect an acknowledgement.
        // All injections now use the same realtime queue.
        if let E2eCommand::SetWiredRuntimePath { enabled } = packet.command {
            super::wired::begin(0, 0);
            log::info!("@HIDSHIFT-E2E:WIRED_PATH,{sequence},{}", u8::from(enabled));
            return;
        }
        if let E2eCommand::SetWiredAsyncUart { enabled } = packet.command {
            super::wired::FORCE_ASYNC_WRITE.store(enabled, core::sync::atomic::Ordering::Relaxed);
            log::info!(
                "@HIDSHIFT-E2E:WIRED_ASYNC_UART,{sequence},{}",
                u8::from(enabled)
            );
            return;
        }
        let mouse_stream = match packet.command {
            E2eCommand::MouseStream {
                reports,
                interval_us,
                ..
            } if reports > 0 && interval_us > 0 => Some((reports, interval_us)),
            E2eCommand::MouseStream { .. } => {
                log::warn!("@HIDSHIFT-E2E:ERROR,{},stream,invalid schedule", sequence);
                return;
            }
            _ => None,
        };
        if packet.carries_input() && mouse_stream.is_none() {
            crate::telemetry::stamps::record_ingress(sequence, ingress_us);
        }
        if let E2eCommand::ReadTimestamp { .. } = packet.command {
            let snapshot = crate::telemetry::stamps::snapshot();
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
                        return;
                    };
                    match enqueue_mouse_stream(sequence, reports, interval_us, frame).await {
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
                    for frame in frames.into_iter().flatten() {
                        if let hidshift::input::InputFrame::Standard(frame) = frame {
                            REALTIME
                                .send(Input {
                                    report: RealtimeInput::Standard(frame),
                                    reader: None,
                                    trace: InputTrace::empty(),
                                })
                                .await;
                        }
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
    if let Ok(packet) = MirrorE2ePacket::decode_line(line) {
        MIRROR_REQUESTS.send(packet).await;
    }
}

pub(super) fn spawn(
    spawner: &embassy_executor::Spawner,
    device: crate::platform::mirror_uart::DeviceCommandSender,
) {
    crate::spawn_or_reset(
        spawner,
        mirror_e2e_task(crate::runtime_task::CONTROL.sender(), device),
        "mirror-e2e",
    );
}
