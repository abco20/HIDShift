mod advertising;
mod connection;
mod gatt;
mod notify;

use crate::{notification_queue, telemetry};
use bt_hci::cmd::le::{LeAddDeviceToFilterAcceptList, LeClearFilterAcceptList};
use bt_hci::controller::ControllerCmdSync;
use connection::accept_ble_connections;
use core::sync::atomic::{AtomicUsize, Ordering};
use embassy_futures::join::join;
use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, Sender};
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Timer, with_timeout};
use esp_hal::rng::{Trng, TrngSource};
use esp_radio::ble::Config as BleControllerConfig;
use esp_radio::ble::controller::BleConnector;
use gatt::retain_gatt_service_fields;
use hidshift::BlePairingBackoff;
use hidshift::ids::HostId;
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
const BLE_NOTIFY_TIMEOUT_MS: u64 = 30;
const BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS: u64 = 100;
const HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST: u8 = 0x16;
const MANAGEMENT_NOTIFY_TIMEOUT_MS: u64 = 1_000;
const RUNTIME_BARRIER_TIMEOUT_MS: u64 = 2_000;
const STORAGE_QUIESCE_OPERATION_TIMEOUT_MS: u64 = 10_000;
const USB_QUIESCE_OPERATION_TIMEOUT_MS: u64 = 30_000;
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
static BLE_ACTIVE_HOST_MASK: AtomicUsize = AtomicUsize::new(0);
static BLE_CONTROLLER_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub async fn wait_for_controller_ready() {
    BLE_CONTROLLER_READY.wait().await;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleRuntimeSnapshot {
    pub storage: Option<StorageState>,
    pub pairable_host: Option<HostId>,
}
pub fn active_ble_connections() -> usize {
    BLE_ACTIVE_CONNECTIONS.load(Ordering::Relaxed)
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
    quiesce_request: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    quiesce_ready: Sender<'static, CriticalSectionRawMutex, Option<StorageState>, 1>,
    quiesce_done: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    usb_quiesce_request: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    usb_quiesce_ready: Sender<'static, CriticalSectionRawMutex, (), 1>,
    usb_quiesce_done: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    runtime_barrier_request: Sender<'static, CriticalSectionRawMutex, usize, 1>,
    runtime_barrier_done: Receiver<'static, CriticalSectionRawMutex, BleRuntimeSnapshot, 1>,
    runtime_barrier_resume: Sender<'static, CriticalSectionRawMutex, (), 1>,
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
    let mut current_storage = restored_state;
    let mut pairable_host = None;
    let mut pairing_backoff = BlePairingBackoff::<RUNTIME_HOSTS_MAX>::new();
    let mut bt = Some(bt);
    retain_gatt_service_fields(server);

    loop {
        let connector = match BleConnector::new(
            match bt.take() {
                Some(bt) => bt,
                None => unsafe { esp_hal::peripherals::BT::steal() },
            },
            ble_controller_config(),
        ) {
            Ok(connector) => connector,
            Err(error) => {
                log::error!(
                    "firmware: BLE controller initialization failed: {:?}; retrying",
                    error
                );
                Timer::after_secs(1).await;
                continue;
            }
        };
        let controller: ExternalController<_, 20> = ExternalController::new(connector);

        match select3(
            run_ble_host_events(
                controller,
                &mut trng,
                sender,
                control_receiver,
                server,
                current_storage.as_ref(),
                pairable_host,
                &mut pairing_backoff,
            ),
            quiesce_request.receive(),
            usb_quiesce_request.receive(),
        )
        .await
        {
            Either3::First(()) => {}
            Either3::Second(()) => {
                notification_queue::clear();
                let snapshot = disconnect_runtime_hosts_before_quiesce(
                    runtime_barrier_request,
                    runtime_barrier_done,
                    control_receiver,
                )
                .await;
                if let Some(storage) = snapshot.storage.clone() {
                    current_storage = Some(storage);
                }
                pairable_host = snapshot.pairable_host;
                log::info!("firmware: ble quiesced for flash write");
                if with_timeout(
                    Duration::from_millis(STORAGE_QUIESCE_OPERATION_TIMEOUT_MS),
                    async {
                        quiesce_ready.send(snapshot.storage).await;
                        quiesce_done.receive().await;
                    },
                )
                .await
                .is_err()
                {
                    log::error!("firmware: storage quiesce operation timed out; rebooting");
                    esp_hal::system::software_reset();
                }
                resume_runtime_or_reset(runtime_barrier_resume).await;
            }
            Either3::Third(()) => {
                notification_queue::clear();
                let snapshot = disconnect_runtime_hosts_before_quiesce(
                    runtime_barrier_request,
                    runtime_barrier_done,
                    control_receiver,
                )
                .await;
                if let Some(storage) = snapshot.storage {
                    current_storage = Some(storage);
                }
                pairable_host = snapshot.pairable_host;
                log::info!("firmware: ble quiesced for usb enumeration");
                if with_timeout(
                    Duration::from_millis(USB_QUIESCE_OPERATION_TIMEOUT_MS),
                    async {
                        usb_quiesce_ready.send(()).await;
                        usb_quiesce_done.receive().await;
                    },
                )
                .await
                .is_err()
                {
                    log::error!("firmware: USB quiesce operation timed out; rebooting");
                    esp_hal::system::software_reset();
                }
                resume_runtime_or_reset(runtime_barrier_resume).await;
            }
        }
    }
}

async fn disconnect_runtime_hosts_before_quiesce(
    barrier_request: Sender<'static, CriticalSectionRawMutex, usize, 1>,
    barrier_done: Receiver<'static, CriticalSectionRawMutex, BleRuntimeSnapshot, 1>,
    control_receiver: Receiver<
        'static,
        CriticalSectionRawMutex,
        BleTaskCommand,
        RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    >,
) -> BleRuntimeSnapshot {
    let host_mask = BLE_ACTIVE_HOST_MASK.swap(0, Ordering::AcqRel);
    BLE_ACTIVE_CONNECTIONS.store(0, Ordering::Release);
    match with_timeout(Duration::from_millis(RUNTIME_BARRIER_TIMEOUT_MS), async {
        barrier_request.send(host_mask).await;
        // The controller is stopped. Drain work for the old connections so a
        // blocked sender can reach the barrier and publish current state.
        loop {
            if let Either3::First(snapshot) = select3(
                barrier_done.receive(),
                control_receiver.receive(),
                notification_queue::receive(),
            )
            .await
            {
                control_receiver.clear();
                notification_queue::clear();
                break snapshot;
            }
        }
    })
    .await
    {
        Ok(snapshot) => snapshot,
        Err(_) => {
            log::error!("firmware: runtime quiesce barrier timed out; rebooting");
            esp_hal::system::software_reset();
        }
    }
}

async fn resume_runtime_or_reset(barrier_resume: Sender<'static, CriticalSectionRawMutex, (), 1>) {
    if with_timeout(
        Duration::from_millis(RUNTIME_BARRIER_TIMEOUT_MS),
        barrier_resume.send(()),
    )
    .await
    .is_err()
    {
        log::error!("firmware: runtime quiesce resume timed out; rebooting");
        esp_hal::system::software_reset();
    }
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
    pairable_host: Option<HostId>,
    pairing_backoff: &mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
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
    let accept = accept_ble_connections(
        &stack,
        &mut peripheral,
        server,
        sender,
        control_receiver,
        restored_state,
        pairable_host,
        pairing_backoff,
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
        }
    }
}
