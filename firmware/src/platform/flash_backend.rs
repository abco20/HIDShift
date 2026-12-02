use embassy_time::Instant;
use esp_bootloader_esp_idf::partitions::{
    DataPartitionSubType, PARTITION_TABLE_MAX_LEN, PartitionType, read_partition_table,
};
use esp_hal::peripherals::CPU_CTRL;
use esp_hal::system::{Cpu, CpuControl};
use esp_hal::xtensa_lx::interrupt;
use esp_storage::FlashStorage;
use hidshift::storage::{
    NorFlashStorageBackend, STORAGE_PARTITION_REQUIRED_LEN, StorageFlashLayout, StorageHealth,
};
use hidshift::storage::{STORAGE_IMAGE_LEN, StorageError, StorageSlotBackend, StorageSlotIndex};

pub const STORAGE_PARTITION_LABEL: &str = "bridge";

pub enum FirmwareStorageBackend {
    Flash(NorFlashStorageBackend<FlashStorage<'static>>),
    Volatile(InMemoryStorageBackend),
    Unavailable(InMemoryStorageBackend),
}

impl FirmwareStorageBackend {
    pub const fn health(&self) -> StorageHealth {
        match self {
            Self::Flash(_) => StorageHealth::Persistent,
            Self::Volatile(_) => StorageHealth::VolatileTest,
            Self::Unavailable(_) => StorageHealth::Unavailable,
        }
    }

    pub fn factory_reset(&mut self) -> Result<(), StorageError> {
        match self {
            Self::Flash(backend) => with_flash_access(|| backend.erase_all()),
            Self::Volatile(backend) => {
                backend.clear();
                Ok(())
            }
            Self::Unavailable(_) => Err(StorageError::Unavailable),
        }
    }
}

impl StorageSlotBackend for FirmwareStorageBackend {
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
        match self {
            Self::Flash(backend) => backend.slot(index),
            Self::Volatile(backend) | Self::Unavailable(backend) => backend.slot(index),
        }
    }

    fn refresh(&mut self) -> Result<(), StorageError> {
        match self {
            Self::Flash(backend) if backend.needs_recovery() => {
                with_flash_access(|| backend.refresh())
            }
            _ => Ok(()),
        }
    }

    fn can_append(&self, index: StorageSlotIndex) -> bool {
        match self {
            Self::Flash(backend) => backend.can_append(index),
            Self::Volatile(_) | Self::Unavailable(_) => false,
        }
    }

    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError> {
        match self {
            Self::Flash(backend) => {
                let erase = !backend.can_append(index);
                let start = Instant::now();
                let result = with_flash_access(|| backend.write_slot(index, image));
                log::info!(
                    "firmware: flash journal sector={:?} erase={} elapsed_us={} success={}",
                    index,
                    erase,
                    start.elapsed().as_micros(),
                    result.is_ok()
                );
                result
            }
            Self::Volatile(backend) => backend.write_slot(index, image),
            Self::Unavailable(_) => Err(StorageError::Unavailable),
        }
    }
}

fn with_flash_access<T>(operation: impl FnOnce() -> T) -> T {
    critical_section::with(|_| {
        // Acquire the shared lock before parking AppCpu so it cannot hold the lock
        // while parked. Mask all local interrupt sources, including those above
        // the critical section's interrupt level, while the ROM can disable cache.
        interrupt::free(|| {
            // SAFETY: The storage task runs on ProCpu. Startup is the only other
            // user of the CPU control registers and returns before any write.
            let mut cpu_control = CpuControl::new(unsafe { CPU_CTRL::steal() });
            unsafe { cpu_control.park_core(Cpu::AppCpu) };
            let result = operation();
            cpu_control.unpark_core(Cpu::AppCpu);
            result
        })
    })
}

pub fn new_storage_backend(flash: esp_hal::peripherals::FLASH<'static>) -> FirmwareStorageBackend {
    if crate::telemetry::WIRED_TEST_MODE {
        log::info!("firmware: Mirror E2E uses volatile Host settings storage");
        return FirmwareStorageBackend::Volatile(InMemoryStorageBackend::new());
    }
    // BLE startup waits for the restore, and AppCpu starts after BLE is ready.
    match interrupt::free(|| new_flash_storage_backend(flash)) {
        Ok(backend) => {
            log::info!(
                "firmware: storage backend flash partition={}",
                STORAGE_PARTITION_LABEL
            );
            FirmwareStorageBackend::Flash(backend)
        }
        Err(error) => {
            log::error!(
                "firmware: storage backend flash unavailable {:?}; persistent mutations disabled",
                error
            );
            FirmwareStorageBackend::Unavailable(InMemoryStorageBackend::new())
        }
    }
}

fn new_flash_storage_backend(
    flash: esp_hal::peripherals::FLASH<'static>,
) -> Result<NorFlashStorageBackend<FlashStorage<'static>>, FirmwareStorageInitError> {
    // SAFETY: Boot reads happen before AppCpu starts. All later flash accesses,
    // including write verification reads, run while with_flash_access parks AppCpu.
    let mut flash = unsafe { FlashStorage::new(flash).multicore_ignore() };
    let mut partition_table = [0u8; PARTITION_TABLE_MAX_LEN];
    let table = read_partition_table(&mut flash, &mut partition_table)
        .map_err(|_| FirmwareStorageInitError::PartitionTable)?;
    let partition = table
        .iter()
        .find(|partition| {
            partition.label_as_str() == STORAGE_PARTITION_LABEL
                && partition.partition_type()
                    == PartitionType::Data(DataPartitionSubType::Undefined)
        })
        .ok_or(FirmwareStorageInitError::PartitionMissing)?;

    if partition.len() < STORAGE_PARTITION_REQUIRED_LEN as u32 {
        return Err(FirmwareStorageInitError::PartitionTooSmall {
            len: partition.len(),
        });
    }

    NorFlashStorageBackend::new(flash, StorageFlashLayout::new(partition.offset()))
        .map_err(FirmwareStorageInitError::Storage)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FirmwareStorageInitError {
    PartitionTable,
    PartitionMissing,
    PartitionTooSmall { len: u32 },
    Storage(StorageError),
}

pub struct InMemoryStorageBackend {
    slots: [[u8; STORAGE_IMAGE_LEN]; 2],
}

impl InMemoryStorageBackend {
    pub const fn new() -> Self {
        Self {
            slots: [[0; STORAGE_IMAGE_LEN]; 2],
        }
    }

    fn clear(&mut self) {
        self.slots = [[0; STORAGE_IMAGE_LEN]; 2];
    }
}

impl StorageSlotBackend for InMemoryStorageBackend {
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
        let slot = match index {
            StorageSlotIndex::A => 0,
            StorageSlotIndex::B => 1,
        };
        &self.slots[slot]
    }

    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError> {
        let slot = match index {
            StorageSlotIndex::A => 0,
            StorageSlotIndex::B => 1,
        };
        self.slots[slot] = image;
        Ok(())
    }
}
