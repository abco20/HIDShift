use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use btleplug::api::{
    Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures_util::Stream;
use hidshift::management::{
    MANAGEMENT_EVENT_UUID, MANAGEMENT_REQUEST_UUID, MANAGEMENT_RESPONSE_UUID,
    MANAGEMENT_SERVICE_UUID, ManagementClientSession, ManagementCommand, ManagementResponsePayload,
    ManagementResult,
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
        let adapter =
            with_ble_timeout("Bluetooth adapter discovery", first_adapter(manager)).await?;
        let service = parse_uuid(MANAGEMENT_SERVICE_UUID)?;
        let connected = with_ble_timeout(
            "connected Bluetooth device discovery",
            find_peripherals(&adapter, service, true),
        )
        .await?;
        if let Ok(connection) = first_usable(connected, Self::open).await {
            return Ok(connection);
        }

        with_ble_timeout("Bluetooth scan start", async {
            adapter
                .start_scan(ScanFilter {
                    services: vec![service],
                })
                .await
                .map_err(|error| error.to_string())
        })
        .await?;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let candidates = with_ble_timeout(
            "Bluetooth scan results",
            find_peripherals(&adapter, service, false),
        )
        .await;
        let stop = with_ble_timeout("Bluetooth scan stop", async {
            adapter.stop_scan().await.map_err(|error| error.to_string())
        })
        .await;
        let candidates = candidates?;
        stop?;
        first_usable(candidates, Self::open).await
    }

    async fn open(peripheral: Peripheral) -> Result<(Self, NotificationStream), String> {
        let (connection, notifications) = with_ble_timeout("Bluetooth management setup", async {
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
            let connection = services(peripheral).await?;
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
            Ok((connection, Box::pin(notifications) as NotificationStream))
        })
        .await?;
        if let Ok(event) = characteristic(&connection.peripheral, MANAGEMENT_EVENT_UUID)
            && let Err(error) = with_ble_timeout("Bluetooth event subscription", async {
                connection
                    .peripheral
                    .subscribe(&event)
                    .await
                    .map_err(|error| error.to_string())
            })
            .await
        {
            eprintln!("Bluetooth management event subscription failed: {error}");
        }
        Ok((connection, notifications))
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

    pub async fn probe_local_host(
        manager: BluetoothManager,
        expected_device: [u8; 6],
    ) -> Result<Option<ManagementClientSession>, String> {
        let connected = with_ble_timeout("connected Bluetooth device discovery", async {
            let adapter = first_adapter(&manager).await?;
            find_peripherals(&adapter, parse_uuid(MANAGEMENT_SERVICE_UUID)?, true).await
        })
        .await?;
        let mut last_error = None;
        for peripheral in connected {
            // Read the existing BLE link without changing its CCCD.
            let result = with_ble_timeout("Bluetooth identity request", async {
                let connection = services(peripheral).await?;
                probe_local_host_by_readback(&connection).await
            })
            .await;
            match result {
                Ok(session)
                    if session.device_id == expected_device
                        && session.host_id.is_some()
                        && session.bond_generation.is_some() =>
                {
                    return Ok(Some(session));
                }
                Ok(_) => {}
                Err(error) => last_error = Some(error),
            }
        }
        last_error.map_or(Ok(None), Err)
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

async fn find_peripherals(
    adapter: &Adapter,
    service: Uuid,
    connected_only: bool,
) -> Result<Vec<Peripheral>, String> {
    let mut candidates = Vec::new();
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
            candidates.push(peripheral);
        }
    }
    Ok(candidates)
}

async fn first_usable<T, U, Fut>(
    candidates: impl IntoIterator<Item = T>,
    mut open: impl FnMut(T) -> Fut,
) -> Result<U, String>
where
    Fut: Future<Output = Result<U, String>>,
{
    let mut last_error = "HIDShift not found".into();
    for candidate in candidates {
        match open(candidate).await {
            Ok(connection) => return Ok(connection),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

async fn with_ble_timeout<T>(
    operation: &str,
    future: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(Duration::from_secs(4), future)
        .await
        .map_err(|_| format!("{operation} timed out"))?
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
    connection: &NativeBluetooth,
) -> Result<ManagementClientSession, String> {
    static NEXT_PROBE_ID: AtomicU8 = AtomicU8::new(0xa0);
    let previous = connection
        .peripheral
        .read(&connection.response)
        .await
        .map_err(|error| error.to_string())?;
    let mut request_id = NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed);
    if previous.get(1) == Some(&request_id) {
        request_id = NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed);
    }
    let mut client = ManagementClient::new(request_id);
    let pending = client
        .begin(ManagementCommand::GetClientSession)
        .map_err(|error| format!("{error:?}"))?;
    connection
        .peripheral
        .write(
            &connection.request,
            &pending.encode(),
            WriteType::WithResponse,
        )
        .await
        .map_err(|error| error.to_string())?;
    tokio::time::sleep(core::time::Duration::from_millis(50)).await;
    loop {
        let bytes = connection
            .peripheral
            .read(&connection.response)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(response) = client
            .accept_notification(&bytes)
            .map_err(|error| format!("{error:?}"))?
        {
            return match response.payload {
                ManagementResponsePayload::ClientSession(session)
                    if response.result == ManagementResult::Ok =>
                {
                    Ok(session)
                }
                _ => Err(format!(
                    "Bluetooth identity request failed: {:?}",
                    response.result
                )),
            };
        }
        tokio::time::sleep(core::time::Duration::from_millis(50)).await;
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
    fn failed_candidate_does_not_hide_a_usable_peripheral() {
        let attempted = std::cell::RefCell::new(Vec::new());
        let result = first_usable([1, 2, 3], |candidate| {
            attempted.borrow_mut().push(candidate);
            std::future::ready(if candidate == 2 {
                Ok(candidate)
            } else {
                Err("connection failed".into())
            })
        })
        .now_or_never();
        assert_eq!(result, Some(Ok(2)));
        assert_eq!(attempted.into_inner(), [1, 2]);
    }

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
