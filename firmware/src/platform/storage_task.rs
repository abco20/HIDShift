use core::future::pending;

use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, Sender};
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use esp_hal::peripherals::FLASH;
use hidshift::runtime::RuntimeDiagnosticsEvent;
use hidshift::runtime::message::ControlMessage;
use hidshift::storage::{
    StorageHealth, StoragePersistPriority, StoragePersistence, StorageState, StorageTaskAction,
    StorageTaskPolicy, restore_latest_storage_state,
};

use super::flash_backend::new_storage_backend;

pub const STORAGE_PERSIST_DEBOUNCE_MS: u64 = 1_000;
pub const STORAGE_PERSIST_LAZY_MS: u64 = 5_000;
static RESTORED_STORAGE: static_cell::StaticCell<StorageState> = static_cell::StaticCell::new();
static PERSIST_SLOT: critical_section::Mutex<
    core::cell::RefCell<Option<(StorageState, StoragePersistPriority)>>,
> = critical_section::Mutex::new(core::cell::RefCell::new(None));
static PERSIST_READY: Signal<CriticalSectionRawMutex, ()> = Signal::new();

pub fn publish_storage_snapshot(state: StorageState, priority: StoragePersistPriority) {
    critical_section::with(|cs| {
        let mut slot = PERSIST_SLOT.borrow_ref_mut(cs);
        let priority = slot
            .as_ref()
            .map_or(priority, |(_, old)| (*old).max(priority));
        *slot = Some((state, priority));
    });
    PERSIST_READY.signal(());
}

pub fn storage_pending() -> bool {
    critical_section::with(|cs| PERSIST_SLOT.borrow_ref(cs).is_some())
}

async fn next_snapshot() -> (StorageState, StoragePersistPriority) {
    loop {
        if let Some(snapshot) = critical_section::with(|cs| PERSIST_SLOT.borrow_ref_mut(cs).take())
        {
            return snapshot;
        }
        PERSIST_READY.wait().await;
    }
}

#[embassy_executor::task]
pub async fn storage_command_task(
    factory_reset: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    runtime_input: crate::runtime_task::ControlSender,
    ble_restore: Sender<'static, CriticalSectionRawMutex, Option<&'static StorageState>, 1>,
    flash: FLASH<'static>,
) {
    let mut backend = new_storage_backend(flash);
    let mut persistence =
        StoragePersistence::new(STORAGE_PERSIST_DEBOUNCE_MS, STORAGE_PERSIST_LAZY_MS);
    log::info!("firmware: storage command task boot");

    let backend_health = backend.health();
    let mut reported_storage_health = backend_health;
    let restored_state = restore_latest_storage_state(&backend);
    let have_restored_state = restored_state.is_some();
    let state = restored_state.unwrap_or_else(|| {
        log::info!("firmware: storage empty; restoring default wired target");
        StorageState::new(0)
    });
    // The two executors consume the same immutable boot snapshot.
    let stored: &'static StorageState = RESTORED_STORAGE.init(state);
    ble_restore
        .send(have_restored_state.then_some(stored))
        .await;
    runtime_input
        .send(ControlMessage::RestoreStorage(stored))
        .await;
    runtime_input
        .send(ControlMessage::StorageHealthChanged(backend_health))
        .await;
    loop {
        let action = StorageTaskPolicy::next_action(&persistence, Instant::now().as_millis());
        // Check reset and the snapshot mailbox before a due write so that a
        // snapshot published during the debounce interval can replace it.
        let event = select3(factory_reset.receive(), next_snapshot(), async {
            match action {
                StorageTaskAction::AwaitCommand => pending().await,
                StorageTaskAction::WaitForDeadline { delay_ms } => {
                    Timer::after_millis(delay_ms).await
                }
                StorageTaskAction::Persist => {}
            }
        })
        .await;

        if backend_health == StorageHealth::Unavailable {
            log::error!("firmware: rejected storage request because flash is unavailable");
            report_flash_write(runtime_input, false).await;
            continue;
        }

        match event {
            Either3::First(()) => match backend.factory_reset() {
                Ok(()) => {
                    log::warn!("firmware: factory reset complete; rebooting");
                    esp_hal::system::software_reset();
                }
                Err(error) => {
                    log::error!("firmware: factory reset failed {:?}", error);
                    report_flash_write(runtime_input, false).await;
                }
            },
            Either3::Second((state, priority)) => {
                persistence.stage(state, priority, Instant::now().as_millis());
            }
            Either3::Third(()) => {
                let success =
                    match persistence.persist_due(&mut backend, Instant::now().as_millis()) {
                        Ok(Some(_)) => true,
                        Ok(None) => continue,
                        Err(error) => {
                            log::error!("firmware: storage persist failed {:?}", error);
                            false
                        }
                    };
                let next_health = persistence.effective_health(backend_health);
                if next_health != reported_storage_health {
                    reported_storage_health = next_health;
                    runtime_input
                        .send(ControlMessage::StorageHealthChanged(next_health))
                        .await;
                }
                report_flash_write(runtime_input, success).await;
            }
        }
    }
}

async fn report_flash_write(runtime_input: crate::runtime_task::ControlSender, success: bool) {
    runtime_input
        .send(ControlMessage::DiagnosticsEvent(
            RuntimeDiagnosticsEvent::FlashWrite { success },
        ))
        .await;
}
