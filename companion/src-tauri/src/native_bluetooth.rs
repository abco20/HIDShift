use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use btleplug::api::{
    Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Manager, Peripheral};
use futures_util::Stream;
use hidshift::{
    HostId, MANAGEMENT_EVENT_UUID, MANAGEMENT_REQUEST_UUID, MANAGEMENT_RESPONSE_UUID,
    MANAGEMENT_SERVICE_UUID, ManagementCommand, ManagementResponsePayload,
};
use hidshift_client::ManagementClient;
use uuid::Uuid;

pub type NotificationStream = Pin<Box<dyn Stream<Item = btleplug::api::ValueNotification> + Send>>;

/// The process-wide btleplug [`Manager`], created on first use.
///
/// On Linux every `Manager::new()` opens a system D-Bus connection whose
/// driver task outlives the manager, so creating one per reconnect or probe
/// leaks connections until the per-user D-Bus limit rejects every Bluetooth
/// client, including `bluetoothctl`. Clones share the same manager.
#[derive(Clone, Default)]
pub struct BluetoothManager(Arc<tokio::sync::OnceCell<Manager>>);

impl BluetoothManager {
    pub async fn get(&self) -> Result<Manager, String> {
        get_or_create(&self.0, || async {
            Manager::new().await.map_err(|error| error.to_string())
        })
        .await
    }
}

/// Returns the shared value, creating it on first success; failures are retried.
async fn get_or_create<T, F, Fut>(cell: &tokio::sync::OnceCell<T>, create: F) -> Result<T, String>
where
    T: Clone,
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    cell.get_or_try_init(create).await.cloned()
}

pub struct NativeBluetooth {
    pub peripheral: Peripheral,
    pub request: Characteristic,
    pub response: Characteristic,
    pub notifications: Option<NotificationStream>,
}

impl NativeBluetooth {
    pub async fn connect(manager: &BluetoothManager) -> Result<Self, String> {
        let mut connection = Self::connect_transport(manager).await?;
        let event = characteristic(&connection.peripheral, MANAGEMENT_EVENT_UUID)?;
        let notifications = connection
            .peripheral
            .notifications()
            .await
            .map_err(|error| error.to_string())?;
        connection
            .peripheral
            .subscribe(&connection.response)
            .await
            .map_err(|error| error.to_string())?;
        connection
            .peripheral
            .subscribe(&event)
            .await
            .map_err(|error| error.to_string())?;
        connection.notifications = Some(Box::pin(notifications));
        Ok(connection)
    }

    async fn connect_transport(manager: &BluetoothManager) -> Result<Self, String> {
        let adapter = manager
            .get()
            .await?
            .adapters()
            .await
            .map_err(|error| error.to_string())?
            .into_iter()
            .next()
            .ok_or("no Bluetooth adapter")?;
        let service_uuid = parse_uuid(MANAGEMENT_SERVICE_UUID)?;
        adapter
            .start_scan(ScanFilter {
                services: vec![service_uuid],
            })
            .await
            .map_err(|error| error.to_string())?;
        tokio::time::sleep(core::time::Duration::from_secs(2)).await;
        let mut selected = None;
        for peripheral in adapter
            .peripherals()
            .await
            .map_err(|error| error.to_string())?
        {
            let properties = peripheral
                .properties()
                .await
                .map_err(|error| error.to_string())?;
            if properties.as_ref().is_some_and(|properties| {
                properties.local_name.as_deref() == Some("HIDShift")
                    || properties.services.contains(&service_uuid)
            }) {
                selected = Some(peripheral);
                break;
            }
        }
        adapter
            .stop_scan()
            .await
            .map_err(|error| error.to_string())?;
        let peripheral = selected.ok_or("HIDShift not found")?;
        if !peripheral
            .is_connected()
            .await
            .map_err(|error| error.to_string())?
        {
            peripheral
                .connect()
                .await
                .map_err(|error| error.to_string())?;
        }
        peripheral
            .discover_services()
            .await
            .map_err(|error| error.to_string())?;
        let request = characteristic(&peripheral, MANAGEMENT_REQUEST_UUID)?;
        let response = characteristic(&peripheral, MANAGEMENT_RESPONSE_UUID)?;
        Ok(Self {
            peripheral,
            request,
            response,
            notifications: None,
        })
    }

    pub async fn probe_local_host(manager: BluetoothManager) -> Result<Option<HostId>, String> {
        // The Linux btleplug backend's notification stream currently panics
        // while asynchronously removing D-Bus match rules when a short-lived
        // stream is dropped. The identity probe only needs one response, so
        // subscribe for CCCD state and read the response value instead of
        // creating a notification stream.
        let connection = Self::connect_transport(&manager).await?;
        connection
            .peripheral
            .subscribe(&connection.response)
            .await
            .map_err(|error| error.to_string())?;
        let result = probe_local_host_by_readback(
            &connection.peripheral,
            &connection.request,
            &connection.response,
        )
        .await;
        let unsubscribe = connection
            .peripheral
            .unsubscribe(&connection.response)
            .await
            .map_err(|error| error.to_string());
        match (result, unsubscribe) {
            (Ok(host), _) => Ok(host),
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(unsubscribe_error)) => {
                Err(format!("{error}; unsubscribe failed: {unsubscribe_error}"))
            }
        }
    }
}

async fn probe_local_host_by_readback(
    peripheral: &Peripheral,
    request: &Characteristic,
    response: &Characteristic,
) -> Result<Option<HostId>, String> {
    let mut client = ManagementClient::new(0xa0);
    let pending = client
        .begin(ManagementCommand::GetClientSession)
        .map_err(|error| format!("{error:?}"))?;
    peripheral
        .write(request, &pending.encode(), WriteType::WithResponse)
        .await
        .map_err(|error| error.to_string())?;
    let deadline = tokio::time::Instant::now() + core::time::Duration::from_secs(3);
    loop {
        if tokio::time::Instant::now() >= deadline {
            return Err("Bluetooth identity request timed out".into());
        }
        let bytes = peripheral
            .read(response)
            .await
            .map_err(|error| error.to_string())?;
        if let Ok(Some(response)) = client.accept_notification(&bytes) {
            return Ok(client_session_host(response.payload));
        }
        tokio::time::sleep(core::time::Duration::from_millis(50)).await;
    }
}

fn client_session_host(payload: ManagementResponsePayload) -> Option<HostId> {
    match payload {
        ManagementResponsePayload::ClientSession(session) => session.host_id,
        _ => None,
    }
}

fn parse_uuid(value: &str) -> Result<Uuid, String> {
    Uuid::parse_str(value).map_err(|error| error.to_string())
}

fn characteristic(peripheral: &Peripheral, uuid: &str) -> Result<Characteristic, String> {
    let uuid = parse_uuid(uuid)?;
    peripheral
        .characteristics()
        .into_iter()
        .find(|item| item.uuid == uuid)
        .ok_or_else(|| format!("missing characteristic {uuid}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::cell::Cell;

    #[test]
    fn shared_value_is_created_once_and_reused() {
        let cell = tokio::sync::OnceCell::new();
        let created = Cell::new(0);
        for _ in 0..3 {
            let value = get_or_create(&cell, || async {
                created.set(created.get() + 1);
                Ok(7)
            })
            .now_or_never()
            .unwrap();
            assert_eq!(value, Ok(7));
        }
        assert_eq!(created.get(), 1);
    }

    #[test]
    fn failed_creation_is_retried() {
        let cell = tokio::sync::OnceCell::new();
        let first = get_or_create(&cell, || async { Err::<u8, _>("no D-Bus".to_string()) })
            .now_or_never()
            .unwrap();
        assert_eq!(first, Err("no D-Bus".into()));
        let second = get_or_create(&cell, || async { Ok(3) })
            .now_or_never()
            .unwrap();
        assert_eq!(second, Ok(3));
    }
}
