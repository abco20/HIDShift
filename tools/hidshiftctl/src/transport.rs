use std::error::Error;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use btleplug::api::{Central, CharPropFlags, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures_util::StreamExt;
use hidapi::{BusType, HidApi, HidDevice};
use hidshift::management::{
    MANAGEMENT_REQUEST_UUID, MANAGEMENT_RESPONSE_LEN, MANAGEMENT_RESPONSE_UUID,
    MANAGEMENT_SERVICE_UUID, ManagementCommand, ManagementResponse, ManagementResult,
};
use hidshift_client::{
    HidManagementFrame, ManagementClient, PendingRequest, decode_hid_input_packet,
    encode_hid_request, is_management_hid_identity,
};
use uuid::Uuid;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Transport {
    Auto,
    Hid,
    Ble(Option<String>),
}

pub(super) struct ManagementTransport {
    configured: Transport,
    resolved: Option<Transport>,
    hid: Option<HidManagementSession>,
}

impl ManagementTransport {
    pub(super) const fn new(configured: Transport) -> Self {
        Self {
            configured,
            resolved: None,
            hid: None,
        }
    }

    fn resolve(&mut self) -> Result<Transport, Box<dyn Error>> {
        if self.resolved.is_none() {
            self.resolved = Some(if self.configured == Transport::Auto {
                resolve_auto_transport()?
            } else {
                self.configured.clone()
            });
        }
        self.resolved
            .clone()
            .ok_or_else(|| "management transport resolution produced no result".into())
    }
}

pub(super) async fn request(
    transport: &mut ManagementTransport,
    command: ManagementCommand,
) -> Result<ManagementResponse, Box<dyn Error>> {
    use hidshift::management::ManagementResponsePayload as Payload;
    let mut response = exchange(transport, command).await?;
    if let Payload::BondState(ref mut state) = response.payload
        && let Payload::Schema(schema) = exchange(transport, ManagementCommand::GetSchema)
            .await?
            .payload
        && schema.has_upper_bond_page()
    {
        let upper = exchange(transport, ManagementCommand::GetUpperBondState).await?;
        ensure_ok(upper)?;
        if let Payload::UpperBondState(page) = upper.payload {
            state.set_upper_page(page);
        }
    }
    Ok(response)
}

async fn exchange(
    transport: &mut ManagementTransport,
    command: ManagementCommand,
) -> Result<ManagementResponse, Box<dyn Error>> {
    let request_id = SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos() as u8;
    let mut client = ManagementClient::new(request_id);
    let request = client
        .begin(command)
        .map_err(|error| format!("could not start request: {error:?}"))?;

    let resolved = transport.resolve()?;
    let bytes = match resolved {
        Transport::Auto => return Err("automatic transport was not resolved".into()),
        Transport::Hid => {
            if transport.hid.is_none() {
                transport.hid = Some(HidManagementSession::open()?);
            }
            transport
                .hid
                .as_mut()
                .ok_or("HID session initialization produced no session")?
                .exchange(request, DEFAULT_TIMEOUT)?
        }
        Transport::Ble(address) => {
            ble_request(address.as_deref(), request, DEFAULT_TIMEOUT).await?
        }
    };
    let response = client
        .accept(&bytes)
        .map_err(|error| format!("invalid firmware response: {error:?}"))?;
    Ok(response)
}

fn resolve_auto_transport() -> Result<Transport, Box<dyn Error>> {
    let api = HidApi::new()?;
    choose_auto_transport(
        api.device_list()
            .filter(|device| is_management_hid(device))
            .count(),
    )
}

fn choose_auto_transport(hid_count: usize) -> Result<Transport, Box<dyn Error>> {
    match hid_count {
        0 => Ok(Transport::Ble(None)),
        1 => Ok(Transport::Hid),
        _ => Err("multiple HIDShift management HID interfaces found; specify --ble or disconnect all but one".into()),
    }
}

pub(super) fn ensure_ok(response: ManagementResponse) -> Result<(), Box<dyn Error>> {
    (response.result == ManagementResult::Ok)
        .then_some(())
        .ok_or_else(|| result_message(response.result).into())
}

struct HidManagementSession {
    _api: HidApi,
    device: HidDevice,
}

impl HidManagementSession {
    fn open() -> Result<Self, Box<dyn Error>> {
        let api = HidApi::new()?;
        let candidates = api
            .device_list()
            .filter(|device| is_management_hid(device))
            .collect::<Vec<_>>();
        let info = match candidates.as_slice() {
            [] => return Err("HIDShift management HID interface not found".into()),
            [info] => *info,
            _ => return Err("multiple HIDShift management HID interfaces found".into()),
        };
        let device = info.open_device(&api)?;
        Ok(Self { _api: api, device })
    }

    fn exchange(
        &mut self,
        request: PendingRequest,
        timeout: Duration,
    ) -> Result<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>> {
        self.device.write(&encode_hid_request(request))?;
        let deadline = Instant::now() + timeout;
        let mut packet = [0u8; 64];
        while Instant::now() < deadline {
            let length = self.device.read_timeout(&mut packet, 100)?;
            if let Some(HidManagementFrame::Response(response)) =
                decode_hid_input_packet(&packet[..length])
                && response[1] == request.request().request_id
            {
                return Ok(response);
            }
        }
        Err("timed out waiting for HIDShift on USB HID".into())
    }
}

fn is_management_hid(device: &hidapi::DeviceInfo) -> bool {
    matches!(device.bus_type(), BusType::Usb)
        && is_management_hid_identity(
            device.vendor_id(),
            device.product_id(),
            device.usage_page(),
            device.usage(),
        )
}

async fn ble_request(
    requested_address: Option<&str>,
    request: PendingRequest,
    timeout_duration: Duration,
) -> Result<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    let adapter = adapters
        .into_iter()
        .next()
        .ok_or("no Bluetooth adapter found")?;
    let service_uuid = Uuid::parse_str(MANAGEMENT_SERVICE_UUID)?;
    adapter
        .start_scan(ScanFilter {
            services: vec![service_uuid],
        })
        .await?;

    let peripheral = tokio::time::timeout(
        timeout_duration,
        find_peripheral(&adapter, requested_address),
    )
    .await
    .map_err(|_| "timed out scanning for HIDShift")??;
    adapter.stop_scan().await?;

    if !peripheral.is_connected().await? {
        peripheral.connect().await?;
    }
    peripheral.discover_services().await?;
    let request_uuid = Uuid::parse_str(MANAGEMENT_REQUEST_UUID)?;
    let response_uuid = Uuid::parse_str(MANAGEMENT_RESPONSE_UUID)?;
    let characteristics = peripheral.characteristics();
    let request_characteristic = characteristics
        .iter()
        .find(|characteristic| characteristic.uuid == request_uuid)
        .ok_or("management request characteristic not found")?;
    let response_characteristic = characteristics
        .iter()
        .find(|characteristic| characteristic.uuid == response_uuid)
        .ok_or("management response characteristic not found")?;
    if !response_characteristic
        .properties
        .contains(CharPropFlags::NOTIFY)
    {
        return Err("management response characteristic cannot notify".into());
    }

    let mut notifications = peripheral.notifications().await?;
    peripheral.subscribe(response_characteristic).await?;
    peripheral
        .write(
            request_characteristic,
            &request.encode(),
            WriteType::WithResponse,
        )
        .await?;

    let response = tokio::time::timeout(timeout_duration, async {
        while let Some(notification) = notifications.next().await {
            if notification.uuid != response_uuid
                || notification.value.len() != MANAGEMENT_RESPONSE_LEN
            {
                continue;
            }
            let mut response = [0u8; MANAGEMENT_RESPONSE_LEN];
            response.copy_from_slice(&notification.value);
            if response[1] == request.request().request_id {
                return Ok::<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>>(response);
            }
        }
        Err::<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>>(
            "Bluetooth notification stream ended".into(),
        )
    })
    .await
    .map_err(|_| "timed out waiting for the Bluetooth response")??;

    // bluez-async removes several D-Bus match rules asynchronously when its
    // notification stream is dropped. Let those removals finish while the
    // session connection is still alive; otherwise short-lived CLI commands
    // can race session teardown and panic in bluez-async's Drop task.
    let _ = peripheral.unsubscribe(response_characteristic).await;
    drop(notifications);
    tokio::time::sleep(Duration::from_millis(25)).await;
    Ok(response)
}

async fn find_peripheral(
    adapter: &Adapter,
    requested_address: Option<&str>,
) -> Result<Peripheral, Box<dyn Error>> {
    loop {
        for peripheral in adapter.peripherals().await? {
            let properties = peripheral.properties().await?;
            let address_matches = requested_address.is_some_and(|address| {
                peripheral
                    .address()
                    .to_string()
                    .eq_ignore_ascii_case(address)
            });
            let name_matches = requested_address.is_none()
                && properties
                    .as_ref()
                    .and_then(|properties| properties.local_name.as_deref())
                    == Some("HIDShift");
            if address_matches || name_matches {
                return Ok(peripheral);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

const fn result_message(result: ManagementResult) -> &'static str {
    match result {
        ManagementResult::Ok => "ok",
        ManagementResult::InvalidHost => "invalid host slot",
        ManagementResult::HostNotFound => "host slot is not registered",
        ManagementResult::HostAlreadyBonded => "host slot is already bonded; forget it first",
        ManagementResult::InternalError => "firmware internal error",
        ManagementResult::InvalidName => "invalid host name",
        ManagementResult::InvalidSetting => "invalid setting, target, or value",
        ManagementResult::NotFound => "requested item was not found",
        ManagementResult::Unavailable => "the requested operation is unavailable",
        ManagementResult::BondChanged => "the BLE bond changed since it was read",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_transport_never_guesses_between_multiple_usb_devices() {
        assert_eq!(choose_auto_transport(1).unwrap(), Transport::Hid);
        assert_eq!(choose_auto_transport(0).unwrap(), Transport::Ble(None));
        assert!(choose_auto_transport(2).is_err());
    }
}
