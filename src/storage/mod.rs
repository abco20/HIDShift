mod codec;
mod flash;
mod policy;
mod schema;

pub use codec::{decode_storage_image, encode_storage_image};
pub use flash::{
    NorFlashStorageBackend, STORAGE_FLASH_LEN, STORAGE_FLASH_RECORDS_PER_SLOT,
    STORAGE_FLASH_SLOT_COUNT, STORAGE_FLASH_SLOT_SIZE, STORAGE_PARTITION_REQUIRED_LEN,
    StorageFlashLayout, StorageSlot, StorageSlotBackend, StorageSlotIndex, StorageWriteResult,
    persist_storage_state, restore_latest_storage_state, select_newest_valid_storage_image,
};
pub use policy::{
    QuiescedPersistCompletion, QuiescedPersistCompletionAction, STORAGE_RETRY_BASE_MS,
    STORAGE_RETRY_FAILURE_LIMIT, STORAGE_RETRY_MAX_MS, StorageHealth, StoragePersistPriority,
    StoragePersistence, StorageTaskAction, StorageTaskPolicy,
};
pub use schema::{
    FixedName, MAX_HOST_NAME_LEN, STORAGE_BODY_PREFIX_LEN, STORAGE_HEADER_LEN, STORAGE_IMAGE_LEN,
    STORAGE_MAGIC, STORAGE_SCHEMA_VERSION, STORED_BOND_LEN, STORED_HOST_RECORD_LEN,
    STORED_HOSTS_MAX, STORED_INPUT_PROFILE_LEN, StorageError, StorageHeader, StorageState,
    StoredAddressKind, StoredBond, StoredHostProfile, StoredSecurityLevel,
};
