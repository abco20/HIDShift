use super::protocol::HostLink;
use super::{
    DEVICE_LINK_SESSION, MAX_RETRANSMIT_ATTEMPTS, MirrorUart, RETRANSMIT_TIMEOUT_MS, WiredInput,
    WiredInputReport, open_uart,
};
use crate::channels::{ControlSender, DeviceCommandReceiver, UPDATE_REQUEST, WiredInputReceiver};
use crate::telemetry;
use crate::telemetry::UartWriteTrace;
use embassy_futures::select::{Either, Either3, select, select3, select4};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::uart::UartTx;
use hidshift::bridge::NotifyReason;
use hidshift::interchip::message::{
    RECORD_RAW_ENDPOINT_IN, RECORD_STANDARD_INPUT_REPORT, RECORD_STANDARD_RELEASE_ALL,
};
use hidshift::interchip::{
    HEARTBEAT_INTERVAL_MS, LINK_FRAME_CAPACITY, LINK_PAYLOAD_CAPACITY, LINK_TX_WINDOW, LinkFrame,
    LinkFrameParser, Record, ReliableSender, RetransmitAction, StandardInputReport, encode_records,
};

#[embassy_executor::task]
pub async fn mirror_uart_task(
    inputs: WiredInputReceiver,
    commands: DeviceCommandReceiver,
    runtime: ControlSender,
    uart: MirrorUart,
) {
    let MirrorUart { resources, link } = uart;
    let (mut rx, mut tx) = open_uart(resources).split();
    let mut parser = LinkFrameParser::default();
    let mut read = [0; LINK_FRAME_CAPACITY];
    let mut announced_session = None;

    loop {
        let now = Instant::now();
        let now_ms = now.as_millis();
        link.expire_peer(now_ms);
        let session = link.hello_confirmed.then(|| link.sender.session_id());
        if session != announced_session {
            DEVICE_LINK_SESSION.sender().send(session);
            announced_session = session;
        }
        if session.is_none() {
            inputs.clear();
            commands.clear();
        }
        let runtime_pending = link.report_to_runtime(&runtime, now_ms);
        if let Some(until_ms) = telemetry::link_mute_until(now_ms) {
            if matches!(
                select(
                    Timer::at(Instant::from_millis(until_ms.min(now_ms + 10))),
                    rx.read_async(&mut read)
                )
                .await,
                Either::Second(_)
            ) {
                parser.discard_until_delimiter();
            }
            continue;
        }

        if let Some(frame) = link.next_frame(&inputs, &commands, now_ms) {
            if let Ok(mut bytes) = frame.encode() {
                telemetry::before_link_write(&frame, &mut bytes);
                let mut timing = UartWriteTrace::default();
                match write_frame(&mut tx, &bytes, &mut timing).await {
                    Ok(()) => link.traces.fifo_written(&frame, timing),
                    result => log::warn!("mirror-uart: UART write incomplete {:?}", result),
                }
            }
        }

        let can_input = link.hello_confirmed
            && link.update_inflight.is_none()
            && UPDATE_REQUEST.is_empty()
            && link.sender.pending_len() < LINK_TX_WINDOW;
        let can_command = can_input && link.sender.pending_len() == 0;
        let can_update = link.can_receive_update();
        let mut deadline = link.deadline();
        if runtime_pending {
            deadline = deadline.min(now + Duration::from_millis(1));
        }
        let ready = async {
            select4(
                async {
                    if can_input {
                        inputs.ready_to_receive().await
                    } else {
                        core::future::pending().await
                    }
                },
                async {
                    if can_command {
                        commands.ready_to_receive().await
                    } else {
                        core::future::pending().await
                    }
                },
                telemetry::wait_for_link_mute(),
                async {
                    if can_update {
                        UPDATE_REQUEST.ready_to_receive().await;
                    } else {
                        core::future::pending().await
                    }
                },
            )
            .await;
        };
        if let Either3::First(result) =
            select3(rx.read_async(&mut read), Timer::at(deadline), ready).await
        {
            match result {
                Ok(length) => {
                    let received = Instant::now();
                    for frame in read[..length]
                        .iter()
                        .filter_map(|&byte| parser.push(byte))
                        .flatten()
                    {
                        link.receive(&frame, received);
                        link.report_to_runtime(&runtime, received.as_millis());
                    }
                }
                Err(_) => parser.discard_until_delimiter(),
            }
        }
    }
}

async fn write_frame(
    tx: &mut UartTx<'_, esp_hal::Async>,
    mut bytes: &[u8],
    timing: &mut UartWriteTrace,
) -> Result<(), esp_hal::uart::TxError> {
    while !bytes.is_empty() {
        let written = if !telemetry::force_async_uart_write() && tx.write_ready() {
            tx.write(bytes)?
        } else {
            // One writer owns the FIFO. When full, resume on TX_FIFO_EMPTY.
            let started = timing.begin_async();
            let count = tx.write_async(bytes).await?;
            timing.end_async(started);
            count
        };
        bytes = &bytes[written..];
    }
    Ok(())
}

impl HostLink {
    pub(super) fn next_frame(
        &mut self,
        inputs: &WiredInputReceiver,
        commands: &DeviceCommandReceiver,
        now_ms: u64,
    ) -> Option<LinkFrame> {
        if self
            .update_inflight
            .is_some_and(|(_, deadline)| Instant::now() >= deadline)
        {
            self.reset_outbound();
        }
        let update = if self.can_receive_update() && !UPDATE_REQUEST.is_empty() {
            self.queue_device_update(now_ms)
        } else {
            None
        };
        let frame = match self.sender.poll_retransmit(
            now_ms,
            RETRANSMIT_TIMEOUT_MS,
            MAX_RETRANSMIT_ATTEMPTS,
        ) {
            RetransmitAction::Send(frame) => {
                telemetry::link_retransmitted(frame.header.tx_sequence);
                Some(frame)
            }
            RetransmitAction::LinkResetRequired => {
                self.reset_outbound();
                self.queue_hello(now_ms)
            }
            RetransmitAction::Idle if !self.hello_confirmed && self.sender.pending_len() == 0 => {
                self.queue_hello(now_ms)
            }
            RetransmitAction::Idle
                if self.hello_confirmed
                    && self.update_inflight.is_none()
                    && UPDATE_REQUEST.is_empty()
                    && self.sender.pending_len() < LINK_TX_WINDOW =>
            {
                self.queue_next_command(inputs, commands, now_ms)
            }
            RetransmitAction::Idle => None,
        };
        let mut frame = update.or(frame).or_else(|| {
            (self.ack_pending || now_ms.saturating_sub(self.last_sent_ms) >= HEARTBEAT_INTERVAL_MS)
                .then(|| LinkFrame::empty(self.sender.session_id()))
        })?;
        frame.set_ack(self.receiver.session_id(), self.receiver.cumulative_ack());
        self.last_sent_ms = now_ms;
        self.ack_pending = false;
        Some(frame)
    }

    fn next_input(&self, inputs: &WiredInputReceiver) -> Option<WiredInput> {
        while let Ok(input) = inputs.try_receive() {
            if input.session == self.sender.session_id() {
                return Some(input);
            }
        }
        None
    }

    fn queue_next_command(
        &mut self,
        inputs: &WiredInputReceiver,
        commands: &DeviceCommandReceiver,
        now_ms: u64,
    ) -> Option<LinkFrame> {
        let queued = if let Some(frame) = self.delivery.next_retry() {
            self.sender.queue_replay(&frame, now_ms).map_err(|_| ())
        } else if let Some(input) = self.next_input(inputs) {
            let sequence = if matches!(input.report, WiredInputReport::Standard { .. }) {
                self.traces.dequeue(input.trace)
            } else {
                0
            };
            queue_input(&mut self.sender, input.report, sequence, now_ms)
        } else if self.sender.pending_len() == 0
            && (self.expanding_control_response.is_some() || !commands.is_empty())
        {
            // Queue one bulk fragment at a time so input can use the next slot.
            self.queue_bulk_command(commands, now_ms)?
        } else {
            return None;
        };

        match queued {
            Ok(frame) => {
                let _ = self.delivery.record_queued(frame);
                Some(frame)
            }
            Err(()) => {
                log::warn!("mirror-uart: failed to encode command");
                None
            }
        }
    }
}

fn queue_input(
    sender: &mut ReliableSender,
    input: WiredInputReport,
    sequence: u16,
    now_ms: u64,
) -> Result<LinkFrame, ()> {
    match input {
        WiredInputReport::Standard { report, reason } => {
            let report = StandardInputReport {
                flags: notify_reason_flags(reason),
                sequence,
                report,
            };
            let (bytes, length) = report.encode();
            queue_record(
                sender,
                RECORD_STANDARD_INPUT_REPORT,
                &bytes[..usize::from(length)],
                now_ms,
            )
        }
        WiredInputReport::ReleaseAll => {
            queue_record(sender, RECORD_STANDARD_RELEASE_ALL, &[], now_ms)
        }
        WiredInputReport::Raw(report) => {
            let mut bytes = [0; hidshift::interchip::message::RAW_ENDPOINT_MAX_WIRE_LEN];
            let length = report.encode(&mut bytes).map_err(|_| ())?;
            queue_record(sender, RECORD_RAW_ENDPOINT_IN, &bytes[..length], now_ms)
        }
    }
}

const fn notify_reason_flags(reason: NotifyReason) -> u8 {
    match reason {
        NotifyReason::Input => 0,
        NotifyReason::InputEdge => 1 << 0,
        NotifyReason::InputRelease => 1 << 1,
        NotifyReason::TargetSwitchRelease => 1 << 2,
        NotifyReason::UsbDeviceRemovedRelease => 1 << 3,
        NotifyReason::SafetyRelease => 1 << 4,
    }
}

pub(super) fn queue_record(
    sender: &mut ReliableSender,
    record_type: u8,
    data: &[u8],
    now_ms: u64,
) -> Result<LinkFrame, ()> {
    let mut payload = [0u8; LINK_PAYLOAD_CAPACITY];
    let (length, count) = encode_records(
        &[Record {
            record_type,
            flags: 0,
            data,
        }],
        &mut payload,
    )
    .map_err(|_| ())?;
    sender
        .queue(&payload[..length as usize], count, now_ms)
        .map_err(|_| ())
}
