#![no_std]
#![no_main]

extern crate alloc;

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use embassy_executor::SendSpawner;
use embassy_executor::{SpawnError, SpawnToken, Spawner};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use esp_backtrace as _;
use hidshift::runtime::message::ControlMessage;
mod notification_queue;
mod platform;
mod runtime_sink;
mod runtime_task;
mod telemetry;
mod wired_management;
use esp_hal::clock::CpuClock;
use esp_hal::interrupt::software::SoftwareInterruptControl;
use esp_hal::ram;
use esp_hal::system::Stack;
use esp_hal::timer::timg::{MwdtStage, TimerGroup, Wdt};
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    RuntimeDiagnosticsEvent, UsbHostTaskCommand,
};
use hidshift::runtime::{DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY};
use hidshift::storage::StorageState;
use platform::ble_hid::active_ble_connections;
use platform::ble_hid::{BleRuntimeSnapshot, BleTaskResources};
use platform::button_task::control_task;
use platform::mirror_uart::{MirrorUartResources, WIRED_INPUT_QUEUE_CAPACITY, WiredInput};
use platform::storage_task::storage_command_task;
use platform::usb_host::usb_input_task;
use static_cell::StaticCell;

esp_bootloader_esp_idf::esp_app_desc!();

static RUNTIME_TICK_PENDING: hidshift::runtime::RuntimeTickPending =
    hidshift::runtime::RuntimeTickPending::new();
static RUNTIME_HEARTBEAT: AtomicU32 = AtomicU32::new(0);
static BLE_EXECUTOR_HEARTBEAT: AtomicU32 = AtomicU32::new(0);
static RUNTIME_QUIESCED: AtomicBool = AtomicBool::new(false);
static BLE_CONTROL_COMMAND_CHANNEL: Channel<
    CriticalSectionRawMutex,
    BleTaskCommand,
    RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
static USB_COMMAND_CHANNEL: Channel<
    CriticalSectionRawMutex,
    UsbHostTaskCommand,
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
static WIRED_INPUT_CHANNEL: Channel<
    CriticalSectionRawMutex,
    WiredInput,
    WIRED_INPUT_QUEUE_CAPACITY,
> = Channel::new();
static DEVICE_COMMAND_CHANNEL: Channel<
    CriticalSectionRawMutex,
    DeviceTaskCommand,
    RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
static FACTORY_RESET_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static BLE_RESTORE_CHANNEL: Channel<CriticalSectionRawMutex, Option<StorageState>, 1> =
    Channel::new();
static BLE_QUIESCE_REQUEST_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static BLE_QUIESCE_READY_CHANNEL: Channel<CriticalSectionRawMutex, Option<StorageState>, 1> =
    Channel::new();
static BLE_QUIESCE_DONE_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static USB_BLE_QUIESCE_REQUEST_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static USB_BLE_QUIESCE_READY_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static USB_BLE_QUIESCE_DONE_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static BLE_RUNTIME_BARRIER_REQUEST_CHANNEL: Channel<CriticalSectionRawMutex, usize, 1> =
    Channel::new();
static BLE_RUNTIME_BARRIER_DONE_CHANNEL: Channel<CriticalSectionRawMutex, BleRuntimeSnapshot, 1> =
    Channel::new();
static BLE_RUNTIME_BARRIER_RESUME_CHANNEL: Channel<CriticalSectionRawMutex, (), 1> = Channel::new();
static EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
// Thread mode and interrupt execution share the 24 KiB AppCpu stack.
// Allocate it outside the DRAM shared with the IRAM code and radio.
const WIRED_CORE_STACK_SIZE: usize = 24 * 1024;
static WIRED_EXECUTOR: StaticCell<esp_rtos::embassy::Executor> = StaticCell::new();
static WIRED_INTERRUPT_EXECUTOR: StaticCell<esp_rtos::embassy::InterruptExecutor<2>> =
    StaticCell::new();
static WIRED_IO_SPAWNER: embassy_sync::once_lock::OnceLock<SendSpawner> =
    embassy_sync::once_lock::OnceLock::new();
#[unsafe(link_section = ".wired_work_ram.stack")]
static mut WIRED_CORE_STACK: core::mem::MaybeUninit<Stack<WIRED_CORE_STACK_SIZE>> =
    core::mem::MaybeUninit::uninit();
struct WiredCoreResources {
    cpu_control: esp_hal::peripherals::CPU_CTRL<'static>,
    interrupt: esp_hal::interrupt::software::SoftwareInterrupt<'static, 1>,
    io_interrupt: esp_hal::interrupt::software::SoftwareInterrupt<'static, 2>,
    usb0: esp_hal::peripherals::USB0<'static>,
    gpio20: esp_hal::peripherals::GPIO20<'static>,
    gpio19: esp_hal::peripherals::GPIO19<'static>,
    boot_session_id: u32,
    mirror_uart: MirrorUartResources,
}

fn spawn_or_reset<S>(
    spawner: &Spawner,
    task: Result<SpawnToken<S>, SpawnError>,
    task_name: &'static str,
) {
    match task {
        Ok(token) => spawner.spawn(token),
        Err(error) => {
            log::error!(
                "firmware: failed to create task name={} error={:?}; resetting",
                task_name,
                error
            );
            esp_hal::system::software_reset();
        }
    }
}

fn spawn_wired_io<S: Send>(task: Result<SpawnToken<S>, SpawnError>, task_name: &'static str) {
    match (WIRED_IO_SPAWNER.try_get(), task) {
        (Some(spawner), Ok(token)) => spawner.spawn(token),
        _ => {
            log::error!("firmware: failed to start Wired I/O task {}", task_name);
            esp_hal::system::software_reset();
        }
    }
}

#[esp_hal::main]
fn main() -> ! {
    esp_println::logger::init_logger_from_env();

    // Keep the heap in the bootloader-reclaimed DRAM2 region so the regular
    // DRAM segment retains enough headroom for the dual-S3 executor stack.
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: 72 * 1024);

    let reset_reason = esp_hal::system::reset_reason();
    let reset_reason_code = reset_reason.map_or(0, |reason| reason as u8);
    let was_brownout = matches!(
        reset_reason,
        Some(esp_hal::rtc_cntl::SocResetReason::SysBrownOut)
    );
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    let boot_session_id = esp_hal::rng::Rng::new().random();
    telemetry::boot(boot_session_id, reset_reason_code, was_brownout);
    run_firmware(
        peripherals,
        reset_reason_code,
        was_brownout,
        boot_session_id,
    )
}

#[inline(never)]
fn run_firmware(
    peripherals: esp_hal::peripherals::Peripherals,
    reset_reason_code: u8,
    was_brownout: bool,
    boot_session_id: u32,
) -> ! {
    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let watchdog = timg0.wdt;
    let sw_ints = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    let scheduler_interrupt = sw_ints.software_interrupt0;
    let secondary_core_interrupt = sw_ints.software_interrupt1;
    let cpu_control = peripherals.CPU_CTRL;
    let (bt, rng, adc1) = (peripherals.BT, peripherals.RNG, peripherals.ADC1);
    esp_rtos::start(timg0.timer0, scheduler_interrupt);
    // Initialize BLE on the primary core before starting the I/O core.
    let ble_resources = BleTaskResources { bt, rng, adc1 };

    let gpio0 = peripherals.GPIO0;
    let uart0 = peripherals.UART0;
    let gpio44 = peripherals.GPIO44;
    let usb0 = peripherals.USB0;
    let gpio20 = peripherals.GPIO20;
    let gpio19 = peripherals.GPIO19;
    let mirror_uart = MirrorUartResources {
        uart: peripherals.UART1,
        tx: peripherals.GPIO40,
        rx: peripherals.GPIO42,
    };
    let wired_core = WiredCoreResources {
        cpu_control,
        interrupt: secondary_core_interrupt,
        io_interrupt: sw_ints.software_interrupt2,
        usb0,
        gpio20,
        gpio19,
        boot_session_id,
        mirror_uart,
    };
    let flash = peripherals.FLASH;

    let executor = EXECUTOR.init(esp_rtos::embassy::Executor::new());
    executor.run(|spawner| {
        spawn_or_reset(
            &spawner,
            startup_task(
                spawner,
                reset_reason_code,
                was_brownout,
                gpio0,
                uart0,
                gpio44,
                boot_session_id,
                flash,
                watchdog,
                ble_resources,
                wired_core,
            ),
            "startup",
        );
    })
}

#[inline(never)]
fn spawn_ble(spawner: &Spawner, resources: BleTaskResources) {
    let server = match platform::ble_hid::init_gatt_server() {
        Ok(server) => server,
        Err(error) => {
            log::error!(
                "firmware: GATT initialization failed {:?}; resetting",
                error
            );
            esp_hal::system::software_reset();
        }
    };
    spawn_or_reset(
        spawner,
        ble_executor_heartbeat_task(),
        "ble-executor-heartbeat",
    );
    spawn_or_reset(
        spawner,
        platform::ble_hid::ble_host_event_task(
            runtime_task::CONTROL.sender(),
            BLE_CONTROL_COMMAND_CHANNEL.receiver(),
            BLE_RESTORE_CHANNEL.receiver(),
            BLE_QUIESCE_REQUEST_CHANNEL.receiver(),
            BLE_QUIESCE_READY_CHANNEL.sender(),
            BLE_QUIESCE_DONE_CHANNEL.receiver(),
            USB_BLE_QUIESCE_REQUEST_CHANNEL.receiver(),
            USB_BLE_QUIESCE_READY_CHANNEL.sender(),
            USB_BLE_QUIESCE_DONE_CHANNEL.receiver(),
            BLE_RUNTIME_BARRIER_REQUEST_CHANNEL.sender(),
            BLE_RUNTIME_BARRIER_DONE_CHANNEL.receiver(),
            BLE_RUNTIME_BARRIER_RESUME_CHANNEL.sender(),
            resources,
            server,
        ),
        "ble-host-event",
    );
}

#[embassy_executor::task]
async fn ble_executor_heartbeat_task() {
    loop {
        BLE_EXECUTOR_HEARTBEAT.fetch_add(1, Ordering::Relaxed);
        embassy_time::Timer::after_millis(500).await;
    }
}

#[inline(never)]
fn start_wired_core(resources: WiredCoreResources) {
    let WiredCoreResources {
        cpu_control,
        interrupt,
        io_interrupt,
        usb0,
        gpio20,
        gpio19,
        boot_session_id,
        mirror_uart,
    } = resources;
    // SAFETY: startup calls this once, after esp-hal configured the cache.
    // Nothing else accesses this storage before it becomes the AppCpu stack.
    let wired_stack =
        unsafe { (&mut *core::ptr::addr_of_mut!(WIRED_CORE_STACK)).write(Stack::new()) };
    esp_rtos::start_second_core(cpu_control, interrupt, wired_stack, move || {
        // SWI0/1 are reserved for RTOS scheduling. SWI2 runs on AppCpu
        // below the DWC2 interrupt (level 3), away from the BLE controller.
        let io = WIRED_INTERRUPT_EXECUTOR
            .init(esp_rtos::embassy::InterruptExecutor::new(io_interrupt))
            .start(esp_hal::interrupt::Priority::Priority2);
        let _ = WIRED_IO_SPAWNER.init(io);
        let uart = platform::mirror_uart::init(mirror_uart, boot_session_id);
        let executor = WIRED_EXECUTOR.init(esp_rtos::embassy::Executor::new());
        executor.run(|spawner| {
            spawn_or_reset(
                &spawner,
                runtime_task::run(
                    BLE_RUNTIME_BARRIER_REQUEST_CHANNEL.receiver(),
                    BLE_RUNTIME_BARRIER_DONE_CHANNEL.sender(),
                    BLE_RUNTIME_BARRIER_RESUME_CHANNEL.receiver(),
                    runtime_sink::init(),
                ),
                "runtime-owner",
            );
            telemetry::spawn_wired();
            spawn_or_reset(
                &spawner,
                usb_input_task(
                    spawner,
                    runtime_task::CONTROL.sender(),
                    USB_COMMAND_CHANNEL.receiver(),
                    DEVICE_COMMAND_CHANNEL.sender(),
                    usb0,
                    gpio20,
                    gpio19,
                    USB_BLE_QUIESCE_REQUEST_CHANNEL.sender(),
                    USB_BLE_QUIESCE_READY_CHANNEL.receiver(),
                    USB_BLE_QUIESCE_DONE_CHANNEL.sender(),
                ),
                "usb-input",
            );
            spawn_wired_io(
                platform::mirror_uart::mirror_uart_task(
                    WIRED_INPUT_CHANNEL.receiver(),
                    DEVICE_COMMAND_CHANNEL.receiver(),
                    runtime_task::CONTROL.sender(),
                    uart,
                ),
                "mirror-uart",
            );
        })
    });
}

#[embassy_executor::task]
async fn startup_task(
    spawner: Spawner,
    reset_reason_code: u8,
    was_brownout: bool,
    gpio0: esp_hal::peripherals::GPIO0<'static>,
    uart0: esp_hal::peripherals::UART0<'static>,
    gpio44: esp_hal::peripherals::GPIO44<'static>,
    boot_session_id: u32,
    flash: esp_hal::peripherals::FLASH<'static>,
    watchdog: Wdt<esp_hal::peripherals::TIMG0<'static>>,
    ble_resources: BleTaskResources,
    wired_core: WiredCoreResources,
) {
    spawn_or_reset(&spawner, watchdog_task(watchdog), "watchdog");
    {
        spawn_ble(&spawner, ble_resources);
    }
    let storage_sender = runtime_task::CONTROL.sender();
    let _ = runtime_task::CONTROL.try_send(ControlMessage::DiagnosticsEvent(
        RuntimeDiagnosticsEvent::ResetReason(reset_reason_code),
    ));
    let _ = runtime_task::CONTROL.try_send(ControlMessage::StorageHealthChanged(
        hidshift::storage::StorageHealth::Initializing,
    ));
    if was_brownout {
        let _ = runtime_task::CONTROL.try_send(ControlMessage::DiagnosticsEvent(
            RuntimeDiagnosticsEvent::Brownout,
        ));
    }
    spawn_or_reset(
        &spawner,
        control_task(
            runtime_task::CONTROL.sender(),
            FACTORY_RESET_CHANNEL.sender(),
            &RUNTIME_TICK_PENDING,
            gpio0,
        ),
        "control",
    );
    telemetry::spawn_serial(&spawner, DEVICE_COMMAND_CHANNEL.sender());
    spawn_or_reset(
        &spawner,
        platform::serial_management_task::serial_management_task(
            runtime_task::CONTROL.sender(),
            uart0,
            gpio44,
            boot_session_id,
        ),
        "serial-management",
    );
    spawn_or_reset(
        &spawner,
        storage_command_task(
            FACTORY_RESET_CHANNEL.receiver(),
            storage_sender,
            BLE_RESTORE_CHANNEL.sender(),
            BLE_QUIESCE_REQUEST_CHANNEL.sender(),
            BLE_QUIESCE_READY_CHANNEL.receiver(),
            BLE_QUIESCE_DONE_CHANNEL.sender(),
            active_ble_connections,
            flash,
        ),
        "storage-command",
    );
    spawn_or_reset(
        &spawner,
        runtime_sink::status_command_task(
            BLE_CONTROL_COMMAND_CHANNEL.sender(),
            DEVICE_COMMAND_CHANNEL.sender(),
        ),
        "status-command",
    );
    {
        platform::ble_hid::wait_for_controller_ready().await;
        start_wired_core(wired_core);
    }
    core::future::pending::<()>().await;
}

#[embassy_executor::task]
async fn watchdog_task(mut watchdog: Wdt<esp_hal::peripherals::TIMG0<'static>>) {
    const WATCHDOG_TIMEOUT_SECONDS: u64 = 5;
    const HEARTBEAT_SAMPLE_SECONDS: u64 = 1;
    const ALLOWED_MISSED_INTERVALS: u8 = 2;
    const MAX_QUIESCED_INTERVALS: u8 = 31;

    watchdog.set_timeout(
        MwdtStage::Stage0,
        esp_hal::time::Duration::from_secs(WATCHDOG_TIMEOUT_SECONDS),
    );
    watchdog.enable();
    watchdog.feed();
    let mut heartbeat_group = hidshift::support::HeartbeatGroup::new(
        [
            RUNTIME_HEARTBEAT.load(Ordering::Relaxed),
            BLE_EXECUTOR_HEARTBEAT.load(Ordering::Relaxed),
        ],
        ALLOWED_MISSED_INTERVALS,
    );
    let mut minimum_heap_free = esp_alloc::HEAP.free();
    let mut heap_log_interval = 0u8;
    let mut quiesced_intervals = 0u8;
    log::info!(
        "firmware: watchdog enabled timeout_s={}",
        WATCHDOG_TIMEOUT_SECONDS
    );

    loop {
        embassy_time::Timer::after_secs(HEARTBEAT_SAMPLE_SECONDS).await;
        // Resume publishes runtime progress before clearing the quiesce flag.
        let quiesced = RUNTIME_QUIESCED.load(Ordering::Acquire);
        let heartbeat = RUNTIME_HEARTBEAT.load(Ordering::Relaxed);
        let ble_executor_heartbeat = BLE_EXECUTOR_HEARTBEAT.load(Ordering::Relaxed);
        if quiesced {
            quiesced_intervals = quiesced_intervals.saturating_add(1);
        } else {
            quiesced_intervals = 0;
        }
        let task_heartbeats_healthy = heartbeat_group
            .should_feed_watchdog([heartbeat, ble_executor_heartbeat], [!quiesced, true]);
        let healthy = task_heartbeats_healthy && quiesced_intervals <= MAX_QUIESCED_INTERVALS;
        if healthy {
            watchdog.feed();
            minimum_heap_free = minimum_heap_free.min(esp_alloc::HEAP.free());
            heap_log_interval = heap_log_interval.saturating_add(1);
            if heap_log_interval >= 30 {
                heap_log_interval = 0;
                log::info!(
                    "firmware: heap free={} minimum_free={}",
                    esp_alloc::HEAP.free(),
                    minimum_heap_free
                );
            }
        } else {
            log::error!(
                "firmware: task heartbeat stalled runtime={} ble_executor={} quiesced_intervals={}; watchdog reset pending",
                heartbeat,
                ble_executor_heartbeat,
                quiesced_intervals
            );
            core::future::pending::<()>().await;
        }
    }
}
