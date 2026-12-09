mod advertising;
mod connection;
mod gatt;
mod notify;

use crate::telemetry;
use bt_hci::cmd::le::{LeAddDeviceToFilterAcceptList, LeClearFilterAcceptList};
use bt_hci::controller::ControllerCmdSync;
use connection::accept_ble_connections;
use core::sync::atomic::AtomicUsize;
use embassy_futures::join::join;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Receiver;
use embassy_sync::signal::Signal;
use embassy_time::Timer;
use esp_hal::rng::{Trng, TrngSource};
use esp_radio::ble::Config as BleControllerConfig;
use esp_radio::ble::controller::BleConnector;
use hidshift::BlePairingBackoff;
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RUNTIME_HOSTS_MAX,
};
use hidshift::storage::StorageState;
use trouble_host::prelude::*;

pub(crate) use gatt::{Server, init_gatt_server};

const BLE_DEVICE_NAME: &str = "HIDShift";
const BLE_CONNECTIONS_MAX: usize = RUNTIME_HOSTS_MAX;
// ESP32-S3 counts advertising in the controller activity limit. Four
// simultaneous peripheral links therefore require one additional activity.
const BLE_CONTROLLER_ACTIVITIES_MAX: u8 = BLE_CONNECTIONS_MAX as u8 + 1;
// One ATT bearer plus one spare control/data lane per connection.
const BLE_L2CAP_CHANNELS_MAX: usize = BLE_CONNECTIONS_MAX * 2;
const BLE_ATTRIBUTE_TABLE_SIZE: usize = 76;
const BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS: u64 = 100;
const HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST: u8 = 0x16;
const MANAGEMENT_NOTIFY_TIMEOUT_MS: u64 = 1_000;
const MANAGEMENT_SERVICE_UUID_LE: [u8; 16] = [
    0x01, 0x00, 0x3a, 0x4f, 0x6d, 0x5b, 0x4b, 0x9f, 0x0d, 0x4f, 0x15, 0x1b, 0x00, 0x00, 0x51, 0x7f,
];

pub fn ble_controller_config() -> BleControllerConfig {
    BleControllerConfig::default()
        .with_max_connections(BLE_CONTROLLER_ACTIVITIES_MAX)
        // HIDShift is a BLE peripheral only. Central scanning and Direct Test
        // Mode reserve sizeable controller heaps but are never exercised.
        .with_scan(false)
        .with_dtm(false)
}

static BLE_ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
static BLE_CONTROLLER_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub async fn wait_for_controller_ready() {
    BLE_CONTROLLER_READY.wait().await;
}

pub(crate) struct BleTaskResources {
    pub bt: esp_hal::peripherals::BT<'static>,
    pub rng: esp_hal::peripherals::RNG<'static>,
    pub adc1: esp_hal::peripherals::ADC1<'static>,
}

#[embassy_executor::task]
pub async fn ble_host_event_task(
    sender: crate::runtime_task::ControlSender,
    control_receiver: Receiver<
        'static,
        CriticalSectionRawMutex,
        BleTaskCommand,
        RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    >,
    restore_receiver: Receiver<'static, CriticalSectionRawMutex, Option<StorageState>, 1>,
    resources: BleTaskResources,
    server: &'static Server<'static>,
) {
    log::info!("firmware: ble host event task boot");

    let BleTaskResources { bt, rng, adc1 } = resources;
    let _trng_source = TrngSource::new(rng, adc1);
    let mut trng = match Trng::try_new() {
        Ok(trng) => trng,
        Err(error) => {
            log::error!(
                "firmware: TRNG initialization failed: {:?}; resetting",
                error
            );
            Timer::after_secs(1).await;
            esp_hal::system::software_reset();
        }
    };
    let restored_state = restore_receiver.receive().await;
    let connector = match BleConnector::new(bt, ble_controller_config()) {
        Ok(connector) => connector,
        Err(error) => {
            log::error!(
                "firmware: BLE controller initialization failed: {:?}; resetting",
                error
            );
            Timer::after_secs(1).await;
            esp_hal::system::software_reset();
        }
    };
    let controller: ExternalController<_, 20> = ExternalController::new(connector);
    run_ble_host_events(
        controller,
        &mut trng,
        sender,
        control_receiver,
        server,
        restored_state.as_ref(),
    )
    .await;
}

async fn run_ble_host_events<'server, C>(
    controller: C,
    rng: &mut Trng,
    sender: crate::runtime_task::ControlSender,
    control_receiver: Receiver<
        'static,
        CriticalSectionRawMutex,
        BleTaskCommand,
        RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    >,
    server: &'server Server<'server>,
    restored_state: Option<&StorageState>,
) where
    C: Controller
        + ControllerCmdSync<LeClearFilterAcceptList>
        + ControllerCmdSync<LeAddDeviceToFilterAcceptList>,
{
    let mut resources: HostResources<
        DefaultPacketPool,
        BLE_CONNECTIONS_MAX,
        BLE_L2CAP_CHANNELS_MAX,
    > = HostResources::new();
    let stack = trouble_host::new(controller, &mut resources).set_random_generator_seed(rng);
    stack.set_io_capabilities(IoCapabilities::NoInputNoOutput);
    let Host {
        mut peripheral,
        runner,
        ..
    } = stack.build();
    if let Some(restored_state) = restored_state {
        crate::platform::ble_bonds::restore(&stack, restored_state);
    }

    log::info!("firmware: ble advertising as {}", BLE_DEVICE_NAME);
    let mut pairing_backoff = BlePairingBackoff::new();
    let accept = accept_ble_connections(
        &stack,
        &mut peripheral,
        server,
        sender,
        control_receiver,
        restored_state,
        &mut pairing_backoff,
    );
    // Poll application/GATT work before the controller runner. A notification
    // queued by `accept` can then be drained by the runner in the same executor
    // poll. The reverse order leaves it pending until the next wake and can
    // miss an entire 7.5-ms connection event.
    let _ = join(accept, ble_runner_task(runner)).await;
}

async fn ble_runner_task<C, P>(mut runner: Runner<'_, C, P>)
where
    C: Controller,
    P: PacketPool,
{
    loop {
        let result = telemetry::run_ble(&mut runner).await;
        if let Err(err) = result {
            log::error!("firmware: ble runner failed: {:?}", err);
            // A persistent controller failure can return synchronously on every retry.
            Timer::after_millis(50).await;
        }
    }
}
