use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use hidshift::ids::HostId;
use hidshift::management::{
    ManagementCommand, ManagementOutputTarget, ManagementResponse, ManagementResponsePayload,
    ManagementResult,
};

use crate::serial::Harness;

pub(super) trait ManagementHarness {
    fn send_management(&mut self, command: ManagementCommand) -> Result<u8>;

    fn wait_management_response(
        &self,
        request_id: u8,
        timeout: Duration,
    ) -> Result<ManagementResponse>;
}

impl ManagementHarness for Harness {
    fn send_management(&mut self, command: ManagementCommand) -> Result<u8> {
        Harness::send_management(self, command)
    }

    fn wait_management_response(
        &self,
        request_id: u8,
        timeout: Duration,
    ) -> Result<ManagementResponse> {
        Harness::wait_management_response(self, request_id, timeout)
    }
}

pub(super) fn select_ble_host(harness: &mut Harness, host_id: HostId) -> Result<()> {
    let target = ManagementOutputTarget::Ble(host_id);
    let request_id = harness.send_management(ManagementCommand::SelectOutputTarget(target))?;
    let response = harness.wait_management_response(request_id, Duration::from_secs(3))?;
    ensure!(
        response.result == ManagementResult::Ok,
        "DUT rejected selection of BLE host {}: {:?}",
        host_id.0,
        response.result
    );
    ensure!(
        matches!(response.payload, ManagementResponsePayload::OutputTargetStatus(status) if status.selected == target),
        "DUT did not select BLE host {}: {:?}",
        host_id.0,
        response.payload
    );
    Ok(())
}

pub(super) fn start_pairing<H: ManagementHarness>(harness: &mut H, host_id: HostId) -> Result<()> {
    // Opening the CH340 can reset the DUT. USB re-enumeration and storage
    // restore may outlive the serial Hello response, but normal profile
    // persistence does not begin until five seconds after the last update.
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last_storage_health = None;
    let mut last_error = None;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let request_id = harness.send_management(ManagementCommand::StartPairing(host_id))?;
        match harness.wait_management_response(request_id, remaining.min(Duration::from_secs(1))) {
            Ok(ManagementResponse {
                result: ManagementResult::Ok,
                payload: ManagementResponsePayload::Status(status),
                ..
            }) => {
                ensure!(
                    status.pairing_host == Some(host_id),
                    "DUT did not enter pairing mode for host {host_id:?}"
                );
                return Ok(());
            }
            Ok(ManagementResponse {
                result: ManagementResult::Unavailable,
                payload,
                ..
            }) => {
                if let ManagementResponsePayload::Status(status) = payload {
                    last_storage_health = Some(status.storage_health);
                }
            }
            Ok(response) => bail!(
                "DUT rejected pairing request for host {host_id:?}: {:?}",
                response.result
            ),
            Err(error) => last_error = Some(error.to_string()),
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!(
        "DUT did not enter pairing for host {host_id:?}: health={last_storage_health:?}, last_error={}",
        last_error.as_deref().unwrap_or("none")
    )
}

pub(super) fn read_management_status(
    harness: &mut Harness,
) -> Result<hidshift::management::ManagementStatus> {
    let request_id = harness.send_management(ManagementCommand::GetStatus)?;
    let response = harness.wait_management_response(request_id, Duration::from_secs(3))?;
    ensure!(
        response.result == ManagementResult::Ok,
        "DUT rejected status request: {:?}",
        response.result
    );
    match response.payload {
        ManagementResponsePayload::Status(status) => Ok(status),
        payload => bail!("DUT returned unexpected status payload: {payload:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    struct PairingRetryHarness {
        responses: Mutex<std::collections::VecDeque<ManagementResponse>>,
        response_failures: Mutex<usize>,
        requests: usize,
    }

    impl ManagementHarness for PairingRetryHarness {
        fn send_management(&mut self, command: ManagementCommand) -> Result<u8> {
            assert_eq!(command, ManagementCommand::StartPairing(HostId(1)));
            self.requests += 1;
            Ok(self.requests as u8)
        }

        fn wait_management_response(
            &self,
            request_id: u8,
            _timeout: Duration,
        ) -> Result<ManagementResponse> {
            let mut failures = self.response_failures.lock().unwrap();
            if *failures > 0 {
                *failures -= 1;
                bail!("serial response not ready");
            }
            let mut response = self.responses.lock().unwrap().pop_front().unwrap();
            response.request_id = request_id;
            Ok(response)
        }
    }

    #[test]
    fn pairing_retries_transient_storage_initialization() {
        let mut ready = hidshift::management::ManagementStatus::empty(4);
        ready.pairing_host = Some(HostId(1));
        let mut dut = PairingRetryHarness {
            responses: Mutex::new(
                [
                    ManagementResponse {
                        request_id: 0,
                        result: ManagementResult::Unavailable,
                        payload: ManagementResponsePayload::None,
                    },
                    ManagementResponse {
                        request_id: 0,
                        result: ManagementResult::Ok,
                        payload: ManagementResponsePayload::Status(ready),
                    },
                ]
                .into_iter()
                .collect(),
            ),
            response_failures: Mutex::new(1),
            requests: 0,
        };

        start_pairing(&mut dut, HostId(1)).unwrap();

        assert_eq!(dut.requests, 3);
    }
}
