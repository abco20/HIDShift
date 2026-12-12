use embassy_time::Instant;
use esp_hal::Async;
use esp_hal::peripherals::{GPIO44, UART0};
use esp_hal::uart::{Config, RxError, Uart};
use hidshift::management::ManagementDestination;
use hidshift::runtime::message::ControlMessage;
use hidshift::support::SerialLineBuffer;

use crate::telemetry;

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
    sender: crate::runtime_task::ControlSender,
    uart: UART0<'static>,
    rx: GPIO44<'static>,
    boot_session_id: u32,
) {
    let Ok(uart) = Uart::new(uart, Config::default()) else {
        log::error!("firmware: management UART init failed; resetting");
        esp_hal::system::software_reset();
    };
    let mut uart = uart.with_rx(rx).into_async();
    let mut lines = SerialLineReader::<{ telemetry::SERIAL_LINE_CAPACITY }, 64>::new();

    log::info!("firmware: wired management ready on UART0 RX GPIO44");
    telemetry::serial_ready();
    loop {
        let line = match lines.read_line(&mut uart).await {
            Ok(line) => line,
            Err(error) => {
                log::warn!("firmware: management UART read failed: {:?}", error);
                continue;
            }
        };
        if let Some(request) = crate::wired_management::decode_request_line(line) {
            if let hidshift::management::ManagementCommand::EnterDeviceUpdateMode(mode) =
                request.command
            {
                let result = super::mirror_uart::request_device_update(mode).await;
                crate::wired_management::print_response(hidshift::management::ManagementResponse {
                    request_id: request.request_id,
                    result,
                    payload: hidshift::management::ManagementResponsePayload::None,
                });
                continue;
            }
            sender
                .send(ControlMessage::ManagementRequest {
                    destination: ManagementDestination::DebugSerial,
                    request,
                    now_ms: Instant::now().as_millis(),
                })
                .await;
        }
        telemetry::serial_line(line, boot_session_id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wired_management::{REQUEST_LINE_LEN, REQUEST_PREFIX, decode_request_line};
    use hidshift::ids::HostId;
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
            command: ManagementCommand::SelectOutputTarget(
                hidshift::management::ManagementOutputTarget::Ble(HostId(3)),
            ),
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
            ManagementCommand::SelectOutputTarget(
                hidshift::management::ManagementOutputTarget::Ble(HostId(1)),
            ),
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
