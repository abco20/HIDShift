use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use btleplug::api::{
    Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures_util::Stream;
use hidshift::{
    HostId, MANAGEMENT_EVENT_UUID, MANAGEMENT_REQUEST_UUID, MANAGEMENT_RESPONSE_UUID,
    MANAGEMENT_SERVICE_UUID, ManagementCommand, ManagementResponsePayload, ManagementResult,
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
}

impl NativeBluetooth {
    pub async fn connect(manager: &BluetoothManager) -> Result<(Self, NotificationStream), String> {
        let connection = Self::connect_transport(manager).await?;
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
        Ok((connection, Box::pin(notifications)))
    }

    async fn connect_transport(manager: &BluetoothManager) -> Result<Self, String> {
        let adapter = first_adapter(manager).await?;
        let service = parse_uuid(MANAGEMENT_SERVICE_UUID)?;
        let peripheral = if let Some(peripheral) = find_peripheral(&adapter, service, true).await? {
            peripheral
        } else {
            adapter
                .start_scan(ScanFilter {
                    services: vec![service],
                })
                .await
                .map_err(|error| error.to_string())?;
            tokio::time::sleep(core::time::Duration::from_secs(2)).await;
            let selected = find_peripheral(&adapter, service, false).await;
            adapter
                .stop_scan()
                .await
                .map_err(|error| error.to_string())?;
            selected?.ok_or("HIDShift not found")?
        };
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
        services(peripheral).await
    }

    pub async fn link_lost(&self) -> bool {
        matches!(
            tokio::time::timeout(
                core::time::Duration::from_millis(500),
                self.peripheral.is_connected(),
            )
            .await,
            Ok(Ok(false))
        )
    }

    pub async fn probe_local_host(manager: BluetoothManager) -> Result<Option<HostId>, String> {
        tokio::time::timeout(core::time::Duration::from_secs(3), async {
            let adapter = first_adapter(&manager).await?;
            let Some(peripheral) =
                find_peripheral(&adapter, parse_uuid(MANAGEMENT_SERVICE_UUID)?, true).await?
            else {
                return Ok(None);
            };
            // Wired management may identify an existing OS BLE link with a readback.
            // Changing CCCD here can interfere with a subsequent management session.
            let connection = services(peripheral).await?;
            probe_local_host_by_readback(
                &connection.peripheral,
                &connection.request,
                &connection.response,
            )
            .await
        })
        .await
        .map_err(|_| "Bluetooth identity request timed out".to_string())?
    }
}

async fn first_adapter(manager: &BluetoothManager) -> Result<Adapter, String> {
    manager
        .get()
        .await?
        .adapters()
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .next()
        .ok_or_else(|| "no Bluetooth adapter".to_string())
}

async fn find_peripheral(
    adapter: &Adapter,
    service: Uuid,
    connected_only: bool,
) -> Result<Option<Peripheral>, String> {
    for peripheral in adapter
        .peripherals()
        .await
        .map_err(|error| error.to_string())?
    {
        let Ok(Some(properties)) = peripheral.properties().await else {
            continue;
        };
        if (properties.local_name.as_deref() == Some("HIDShift")
            || properties.services.contains(&service))
            && (!connected_only || matches!(peripheral.is_connected().await, Ok(true)))
        {
            return Ok(Some(peripheral));
        }
    }
    Ok(None)
}

async fn services(peripheral: Peripheral) -> Result<NativeBluetooth, String> {
    peripheral
        .discover_services()
        .await
        .map_err(|error| error.to_string())?;
    let request = characteristic(&peripheral, MANAGEMENT_REQUEST_UUID)?;
    let response = characteristic(&peripheral, MANAGEMENT_RESPONSE_UUID)?;
    Ok(NativeBluetooth {
        peripheral,
        request,
        response,
    })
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
    tokio::time::sleep(core::time::Duration::from_millis(50)).await;
    loop {
        let bytes = peripheral
            .read(response)
            .await
            .map_err(|error| error.to_string())?;
        if let Ok(Some(response)) = client.accept_notification(&bytes) {
            return if response.result == ManagementResult::Ok {
                Ok(client_session_host(response.payload))
            } else {
                Err(format!(
                    "Bluetooth identity request failed: {:?}",
                    response.result
                ))
            };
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
