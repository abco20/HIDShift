use super::codec::{decode_storage_image, encode_storage_image};
use super::schema::{STORAGE_IMAGE_LEN, StorageError, StorageState};

pub const STORAGE_FLASH_SLOT_SIZE: usize = 4096;
pub const STORAGE_FLASH_SLOT_COUNT: usize = 2;
pub const STORAGE_FLASH_LEN: usize = STORAGE_FLASH_SLOT_SIZE * STORAGE_FLASH_SLOT_COUNT;
pub const STORAGE_PARTITION_REQUIRED_LEN: usize = STORAGE_FLASH_LEN;
pub const STORAGE_FLASH_RECORDS_PER_SLOT: usize = STORAGE_FLASH_SLOT_SIZE / STORAGE_IMAGE_LEN;

pub trait StorageSlotBackend {
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN];

    /// Whether the sector has a fresh record available without an erase.
    fn can_append(&self, _index: StorageSlotIndex) -> bool {
        false
    }

    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageWriteResult {
    pub index: StorageSlotIndex,
    pub state: StorageState,
    pub image: [u8; STORAGE_IMAGE_LEN],
}

pub fn select_newest_valid_storage_image<'a>(
    slot_a: &'a [u8],
    slot_b: &'a [u8],
) -> Option<StorageSlot<'a>> {
    let decoded_a = decode_storage_image(slot_a).ok();
    let decoded_b = decode_storage_image(slot_b).ok();

    match (decoded_a, decoded_b) {
        (Some(a), Some(b)) => {
            if generation_is_newer_or_equal(a.generation, b.generation) {
                Some(StorageSlot {
                    index: StorageSlotIndex::A,
                    image: slot_a,
                    state: a,
                })
            } else {
                Some(StorageSlot {
                    index: StorageSlotIndex::B,
                    image: slot_b,
                    state: b,
                })
            }
        }
        (Some(state), None) => Some(StorageSlot {
            index: StorageSlotIndex::A,
            image: slot_a,
            state,
        }),
        (None, Some(state)) => Some(StorageSlot {
            index: StorageSlotIndex::B,
            image: slot_b,
            state,
        }),
        (None, None) => None,
    }
}

pub fn restore_latest_storage_state<B: StorageSlotBackend>(backend: &B) -> Option<StorageState> {
    select_newest_valid_storage_image(
        backend.slot(StorageSlotIndex::A),
        backend.slot(StorageSlotIndex::B),
    )
    .map(|slot| slot.state)
}

pub fn persist_storage_state<B: StorageSlotBackend>(
    backend: &mut B,
    state: &StorageState,
) -> Result<StorageWriteResult, StorageError> {
    let target = match select_newest_valid_storage_image(
        backend.slot(StorageSlotIndex::A),
        backend.slot(StorageSlotIndex::B),
    ) {
        Some(slot) if backend.can_append(slot.index) => slot.index,
        Some(slot) => slot.index.other(),
        None if !backend.can_append(StorageSlotIndex::A)
            && backend.can_append(StorageSlotIndex::B) =>
        {
            StorageSlotIndex::B
        }
        None => StorageSlotIndex::A,
    };

    let image = encode_storage_image(state)?;
    backend.write_slot(target, image)?;
    let verified = backend.slot(target);
    // Runtime-only profile state (for example connection and transform state)
    // is intentionally normalized by the storage codec. Verify the durable
    // representation rather than requiring the decoded projection to equal
    // the live runtime snapshot.
    if verified != &image {
        return Err(StorageError::FlashVerify);
    }

    Ok(StorageWriteResult {
        index: target,
        state: state.clone(),
        image,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageSlot<'a> {
    pub index: StorageSlotIndex,
    pub image: &'a [u8],
    pub state: StorageState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageSlotIndex {
    A,
    B,
}

impl StorageSlotIndex {
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageFlashLayout {
    pub base_offset: u32,
    pub slot_size: u32,
}

impl StorageFlashLayout {
    pub const fn new(base_offset: u32) -> Self {
        Self {
            base_offset,
            slot_size: STORAGE_FLASH_SLOT_SIZE as u32,
        }
    }

    pub const fn len(&self) -> u32 {
        self.slot_size * STORAGE_FLASH_SLOT_COUNT as u32
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn records_per_slot(&self) -> u32 {
        self.slot_size / STORAGE_IMAGE_LEN as u32
    }

    pub const fn slot_offset(&self, index: StorageSlotIndex) -> u32 {
        self.base_offset
            + match index {
                StorageSlotIndex::A => 0,
                StorageSlotIndex::B => self.slot_size,
            }
    }

    pub const fn record_offset(&self, index: StorageSlotIndex, record_index: u32) -> u32 {
        self.slot_offset(index) + record_index * STORAGE_IMAGE_LEN as u32
    }

    pub fn validate_for_flash<F>(&self, flash: &F) -> Result<(), StorageError>
    where
        F: embedded_storage::nor_flash::NorFlash,
    {
        let capacity = flash.capacity() as u32;
        if self.slot_size < STORAGE_IMAGE_LEN as u32
            || self.base_offset.checked_add(self.len()).is_none()
            || self.base_offset + self.len() > capacity
            || !is_aligned(self.base_offset as usize, F::ERASE_SIZE)
            || !is_aligned(self.slot_size as usize, F::ERASE_SIZE)
            || !self.slot_size.is_multiple_of(STORAGE_IMAGE_LEN as u32)
            || !is_aligned(self.base_offset as usize, F::WRITE_SIZE)
            || !is_aligned(STORAGE_IMAGE_LEN, F::WRITE_SIZE)
            || !is_aligned(self.base_offset as usize, F::READ_SIZE)
            || !is_aligned(STORAGE_IMAGE_LEN, F::READ_SIZE)
        {
            return Err(StorageError::FlashLayout);
        }

        Ok(())
    }
}

pub struct NorFlashStorageBackend<F> {
    flash: F,
    layout: StorageFlashLayout,
    slots: [[u8; STORAGE_IMAGE_LEN]; STORAGE_FLASH_SLOT_COUNT],
    next_record: [u32; STORAGE_FLASH_SLOT_COUNT],
}

impl<F> NorFlashStorageBackend<F>
where
    F: embedded_storage::nor_flash::NorFlash,
{
    pub fn new(mut flash: F, layout: StorageFlashLayout) -> Result<Self, StorageError> {
        layout.validate_for_flash(&flash)?;

        let mut slots = [[0xffu8; STORAGE_IMAGE_LEN]; STORAGE_FLASH_SLOT_COUNT];
        let mut next_record = [0u32; STORAGE_FLASH_SLOT_COUNT];
        scan_flash_slot(
            &mut flash,
            &layout,
            StorageSlotIndex::A,
            &mut slots[0],
            &mut next_record[0],
        )?;
        scan_flash_slot(
            &mut flash,
            &layout,
            StorageSlotIndex::B,
            &mut slots[1],
            &mut next_record[1],
        )?;

        Ok(Self {
            flash,
            layout,
            slots,
            next_record,
        })
    }

    pub fn release(self) -> F {
        self.flash
    }

    pub fn erase_all(&mut self) -> Result<(), StorageError> {
        let newest = select_newest_valid_storage_image(&self.slots[0], &self.slots[1])
            .map_or(StorageSlotIndex::B, |slot| slot.index);
        // If reset is interrupted, leave the newest settings intact until the
        // older sector has been erased.
        self.erase_slot(newest.other())?;
        self.erase_slot(newest)
    }

    fn erase_slot(&mut self, index: StorageSlotIndex) -> Result<(), StorageError> {
        let slot_number = storage_slot_number(index);
        let offset = self.layout.slot_offset(index);
        self.slots[slot_number] = [0xff; STORAGE_IMAGE_LEN];
        self.next_record[slot_number] = self.layout.records_per_slot();
        self.flash
            .erase(offset, offset + self.layout.slot_size)
            .map_err(|_| StorageError::FlashErase)?;
        self.next_record[slot_number] = 0;
        Ok(())
    }
}

impl<F> StorageSlotBackend for NorFlashStorageBackend<F>
where
    F: embedded_storage::nor_flash::NorFlash,
{
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
        &self.slots[storage_slot_number(index)]
    }

    fn can_append(&self, index: StorageSlotIndex) -> bool {
        self.next_record[storage_slot_number(index)] < self.layout.records_per_slot()
    }

    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError> {
        let slot_number = storage_slot_number(index);
        if !self.can_append(index) {
            self.erase_slot(index)?;
        }
        let offset = self
            .layout
            .record_offset(index, self.next_record[slot_number]);
        // A partially programmed record must never be programmed again.
        self.next_record[slot_number] += 1;
        self.flash
            .write(offset, &image)
            .map_err(|_| StorageError::FlashWrite)?;
        let mut verified = [0u8; STORAGE_IMAGE_LEN];
        self.flash
            .read(offset, &mut verified)
            .map_err(|_| StorageError::FlashRead)?;
        if verified != image {
            return Err(StorageError::FlashVerify);
        }
        self.slots[slot_number] = image;
        Ok(())
    }
}

const fn storage_slot_number(index: StorageSlotIndex) -> usize {
    match index {
        StorageSlotIndex::A => 0,
        StorageSlotIndex::B => 1,
    }
}

fn scan_flash_slot<F>(
    flash: &mut F,
    layout: &StorageFlashLayout,
    index: StorageSlotIndex,
    latest_image: &mut [u8; STORAGE_IMAGE_LEN],
    next_record: &mut u32,
) -> Result<(), StorageError>
where
    F: embedded_storage::nor_flash::NorFlash,
{
    let mut image = [0xffu8; STORAGE_IMAGE_LEN];
    let mut newest_generation = None;

    for record_index in 0..layout.records_per_slot() {
        let offset = layout.record_offset(index, record_index);
        flash
            .read(offset, &mut image)
            .map_err(|_| StorageError::FlashRead)?;

        if !image_is_erased(&image) {
            *next_record = record_index + 1;
        }

        // A later append may have succeeded after a failed write. Also scan
        // past erased records in case a sector erase lost power partway through.
        if let Ok(state) = decode_storage_image(&image)
            && newest_generation
                .is_none_or(|old| generation_is_newer_or_equal(state.generation, old))
        {
            *latest_image = image;
            newest_generation = Some(state.generation);
        }
    }

    Ok(())
}

const fn image_is_erased(image: &[u8; STORAGE_IMAGE_LEN]) -> bool {
    let mut index = 0;
    while index < STORAGE_IMAGE_LEN {
        if image[index] != 0xff {
            return false;
        }
        index += 1;
    }
    true
}

const fn is_aligned(value: usize, align: usize) -> bool {
    align != 0 && value.is_multiple_of(align)
}

fn generation_is_newer_or_equal(left: u32, right: u32) -> bool {
    left.wrapping_sub(right) < 0x8000_0000
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::input_profile::InputIdentity;
    use crate::storage::STORAGE_HEADER_LEN;
    use core::convert::Infallible;
    use embedded_storage::nor_flash::{
        ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash, check_erase, check_read, check_write,
    };

    #[test]
    fn persistence_verifies_durable_profile_projection_not_live_connection_state() {
        let mut backend = TestBackend::empty();
        let mut state = StorageState::new(1);
        let profile_id = state
            .input_profiles
            .observe(InputIdentity::from_port_path(1, 2, &[3]), 10)
            .unwrap();
        assert!(state.input_profiles.get(profile_id).unwrap().connected);

        persist_storage_state(&mut backend, &state).unwrap();

        let restored = restore_latest_storage_state(&backend).unwrap();
        assert!(!restored.input_profiles.get(profile_id).unwrap().connected);
    }

    #[test]
    fn storage_slot_selection_chooses_newest_valid_generation() {
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let new = encode_storage_image(&StorageState::new(2)).unwrap();

        let selected = select_newest_valid_storage_image(&old, &new).unwrap();

        assert_eq!(selected.index, StorageSlotIndex::B);
        assert_eq!(selected.state.generation, 2);
    }

    #[test]
    fn storage_slot_generation_order_survives_wrap() {
        let before_wrap = encode_storage_image(&StorageState::new(u32::MAX)).unwrap();
        let after_wrap = encode_storage_image(&StorageState::new(0)).unwrap();
        let selected = select_newest_valid_storage_image(&before_wrap, &after_wrap).unwrap();
        assert_eq!(selected.index, StorageSlotIndex::B);
        assert_eq!(selected.state.generation, 0);
    }

    #[test]
    fn storage_slot_selection_ignores_invalid_newer_slot() {
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let mut new = encode_storage_image(&StorageState::new(2)).unwrap();
        new[17] ^= 0xaa;

        let selected = select_newest_valid_storage_image(&old, &new).unwrap();

        assert_eq!(selected.index, StorageSlotIndex::A);
        assert_eq!(selected.state.generation, 1);
    }

    #[test]
    fn storage_slot_selection_ignores_partially_written_newer_slot() {
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let mut new = encode_storage_image(&StorageState::new(2)).unwrap();
        let body_len = u16::from_le_bytes([new[6], new[7]]) as usize;
        new[STORAGE_HEADER_LEN + body_len - 1] ^= 0x5a;

        let selected = select_newest_valid_storage_image(&old, &new).unwrap();

        assert_eq!(selected.index, StorageSlotIndex::A);
        assert_eq!(selected.state.generation, 1);
    }

    #[test]
    fn persist_storage_state_writes_slot_a_first_when_both_slots_are_invalid() {
        let mut backend = TestBackend::empty();
        let state = StorageState::new(7);

        let result = persist_storage_state(&mut backend, &state).unwrap();

        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A)).unwrap(),
            state
        );
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::B)),
            Err(StorageError::InvalidMagic)
        );
    }

    #[test]
    fn persist_storage_state_alternates_away_from_newest_valid_slot() {
        let mut backend = TestBackend::empty();
        persist_storage_state(&mut backend, &StorageState::new(1)).unwrap();

        let result = persist_storage_state(&mut backend, &StorageState::new(2)).unwrap();

        assert_eq!(result.index, StorageSlotIndex::B);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A))
                .unwrap()
                .generation,
            1
        );
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::B))
                .unwrap()
                .generation,
            2
        );
    }

    #[test]
    fn restore_latest_storage_state_returns_newest_valid_generation() {
        let mut backend = TestBackend::empty();
        persist_storage_state(&mut backend, &StorageState::new(11)).unwrap();
        persist_storage_state(&mut backend, &StorageState::new(12)).unwrap();

        let restored = restore_latest_storage_state(&backend).unwrap();

        assert_eq!(restored.generation, 12);
    }

    #[test]
    fn read_back_mismatch_is_rejected_and_previous_slot_remains_selected() {
        let mut backend = CorruptingBackend::new();
        let old = StorageState::new(1);
        backend
            .inner
            .write_slot(StorageSlotIndex::A, encode_storage_image(&old).unwrap())
            .unwrap();

        assert_eq!(
            persist_storage_state(&mut backend, &StorageState::new(2)),
            Err(StorageError::FlashVerify)
        );
        assert_eq!(restore_latest_storage_state(&backend), Some(old));
    }

    #[test]
    fn flash_layout_places_two_erase_aligned_storage_slots() {
        let layout = StorageFlashLayout::new(0x10000);

        assert_eq!(layout.len(), STORAGE_FLASH_LEN as u32);
        assert_eq!(
            layout.records_per_slot(),
            STORAGE_FLASH_RECORDS_PER_SLOT as u32
        );
        assert_eq!(layout.slot_offset(StorageSlotIndex::A), 0x10000);
        assert_eq!(
            layout.slot_offset(StorageSlotIndex::B),
            0x10000 + STORAGE_FLASH_SLOT_SIZE as u32
        );
    }

    #[test]
    fn nor_flash_backend_restores_latest_slot_and_appends_to_that_slot() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let new = encode_storage_image(&StorageState::new(2)).unwrap();
        flash.seed(layout.slot_offset(StorageSlotIndex::A), &old);
        flash.seed(layout.slot_offset(StorageSlotIndex::B), &new);

        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(
            restore_latest_storage_state(&backend).unwrap().generation,
            2
        );

        let result = persist_storage_state(&mut backend, &StorageState::new(3)).unwrap();
        assert_eq!(result.index, StorageSlotIndex::B);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::B))
                .unwrap()
                .generation,
            3
        );

        let flash = backend.release();
        assert_eq!(flash.erase_calls, 0);
        assert_eq!(flash.write_calls, 1);
        assert_eq!(flash.last_erased, None);
        assert_eq!(
            flash.last_written,
            Some((
                layout.record_offset(StorageSlotIndex::B, 1),
                STORAGE_IMAGE_LEN
            ))
        );
    }

    #[test]
    fn nor_flash_backend_restores_latest_record_within_each_sector() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let a1 = encode_storage_image(&StorageState::new(1)).unwrap();
        let a3 = encode_storage_image(&StorageState::new(3)).unwrap();
        let b2 = encode_storage_image(&StorageState::new(2)).unwrap();
        flash.seed(layout.record_offset(StorageSlotIndex::A, 0), &a1);
        flash.seed(layout.record_offset(StorageSlotIndex::A, 1), &a3);
        flash.seed(layout.record_offset(StorageSlotIndex::B, 0), &b2);

        let backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A))
                .unwrap()
                .generation,
            3
        );
        assert_eq!(
            restore_latest_storage_state(&backend).unwrap().generation,
            3
        );
    }

    #[test]
    fn nor_flash_fills_current_sector_before_rotating_and_erases_only_on_reuse() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let records = STORAGE_FLASH_RECORDS_PER_SLOT as u32;
        for generation in 1..=2 * records {
            let result =
                persist_storage_state(&mut backend, &StorageState::new(generation)).unwrap();
            let expected = if generation <= records {
                StorageSlotIndex::A
            } else {
                StorageSlotIndex::B
            };
            assert_eq!(result.index, expected);
            assert_eq!(backend.flash.erase_calls, 0);
        }

        let result =
            persist_storage_state(&mut backend, &StorageState::new(2 * records + 1)).unwrap();
        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(backend.flash.erase_calls, 1);
        assert_eq!(
            backend.flash.last_erased,
            Some((0, STORAGE_FLASH_SLOT_SIZE as u32))
        );
        let reloaded = NorFlashStorageBackend::new(backend.release(), layout).unwrap();
        assert_eq!(restore_latest_storage_state(&reloaded), Some(result.state));
    }

    #[test]
    fn nor_flash_recovers_records_after_erased_and_corrupt_records() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let old = encode_storage_image(&StorageState::new(6)).unwrap();
        let mut corrupt = encode_storage_image(&StorageState::new(9)).unwrap();
        corrupt[16] ^= 1;
        let newest = encode_storage_image(&StorageState::new(8)).unwrap();
        flash.seed(layout.record_offset(StorageSlotIndex::B, 0), &old);
        flash.seed(layout.record_offset(StorageSlotIndex::B, 2), &corrupt);
        flash.seed(layout.record_offset(StorageSlotIndex::B, 3), &newest);

        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(
            restore_latest_storage_state(&backend),
            Some(StorageState::new(8))
        );
        let result = persist_storage_state(&mut backend, &StorageState::new(9)).unwrap();
        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(backend.flash.erase_calls, 0);
    }

    #[test]
    fn interrupted_program_during_rollover_keeps_previous_sector_on_reboot() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let previous = StorageState::new(2 * STORAGE_FLASH_RECORDS_PER_SLOT as u32);
        for generation in 1..=previous.generation {
            persist_storage_state(&mut backend, &StorageState::new(generation)).unwrap();
        }
        backend.flash.corrupt_next_write = true;
        let next = StorageState::new(previous.generation + 1);
        assert_eq!(
            persist_storage_state(&mut backend, &next),
            Err(StorageError::FlashVerify)
        );
        assert_eq!(backend.flash.erase_calls, 1);

        let mut reloaded = NorFlashStorageBackend::new(backend.release(), layout).unwrap();
        assert_eq!(restore_latest_storage_state(&reloaded), Some(previous));
        persist_storage_state(&mut reloaded, &next).unwrap();
        assert_eq!(reloaded.flash.erase_calls, 1);
        assert_eq!(
            reloaded.flash.last_written,
            Some((STORAGE_IMAGE_LEN as u32, STORAGE_IMAGE_LEN))
        );
    }

    #[test]
    fn nor_flash_backend_factory_reset_erases_both_journal_slots() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        persist_storage_state(&mut backend, &StorageState::new(1)).unwrap();

        backend.erase_all().unwrap();

        assert_eq!(restore_latest_storage_state(&backend), None);
        assert_eq!(
            backend.slot(StorageSlotIndex::A),
            &[0xff; STORAGE_IMAGE_LEN]
        );
        assert_eq!(
            backend.slot(StorageSlotIndex::B),
            &[0xff; STORAGE_IMAGE_LEN]
        );
        let flash = backend.release();
        assert_eq!(flash.erase_calls, 2);
        assert_eq!(flash.last_erased, Some((0, STORAGE_FLASH_SLOT_SIZE as u32)));
    }

    #[test]
    fn nor_flash_backend_skips_a_record_that_failed_verification() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        flash.corrupt_next_write = true;
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let state = StorageState::new(1);

        assert_eq!(
            persist_storage_state(&mut backend, &state),
            Err(StorageError::FlashVerify)
        );
        persist_storage_state(&mut backend, &state).unwrap();

        let flash = backend.release();
        assert_eq!(
            flash.last_written,
            Some((STORAGE_IMAGE_LEN as u32, STORAGE_IMAGE_LEN))
        );
    }

    #[test]
    fn nor_flash_backend_rejects_layout_that_does_not_fit_flash() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN - 1 }>::new();

        assert!(matches!(
            NorFlashStorageBackend::new(flash, layout),
            Err(StorageError::FlashLayout)
        ));
    }

    #[derive(Clone)]
    pub(in crate::storage) struct TestBackend {
        slot_a: [u8; STORAGE_IMAGE_LEN],
        slot_b: [u8; STORAGE_IMAGE_LEN],
    }

    impl TestBackend {
        pub(in crate::storage) fn empty() -> Self {
            Self {
                slot_a: [0; STORAGE_IMAGE_LEN],
                slot_b: [0; STORAGE_IMAGE_LEN],
            }
        }
    }

    impl StorageSlotBackend for TestBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            match index {
                StorageSlotIndex::A => &self.slot_a,
                StorageSlotIndex::B => &self.slot_b,
            }
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            match index {
                StorageSlotIndex::A => self.slot_a = image,
                StorageSlotIndex::B => self.slot_b = image,
            }

            Ok(())
        }
    }
    #[derive(Clone)]
    struct TestNorFlash<const SIZE: usize> {
        bytes: [u8; SIZE],
        erase_calls: usize,
        write_calls: usize,
        last_erased: Option<(u32, u32)>,
        last_written: Option<(u32, usize)>,
        corrupt_next_write: bool,
    }

    impl<const SIZE: usize> TestNorFlash<SIZE> {
        fn new() -> Self {
            Self {
                bytes: [0xff; SIZE],
                erase_calls: 0,
                write_calls: 0,
                last_erased: None,
                last_written: None,
                corrupt_next_write: false,
            }
        }

        fn seed(&mut self, offset: u32, bytes: &[u8]) {
            let offset = offset as usize;
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl<const SIZE: usize> ErrorType for TestNorFlash<SIZE> {
        type Error = Infallible;
    }

    impl<const SIZE: usize> ReadNorFlash for TestNorFlash<SIZE> {
        const READ_SIZE: usize = 1;

        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            check_read(self, offset, bytes.len()).map_err(infallible_flash_error)?;
            let offset = offset as usize;
            bytes.copy_from_slice(&self.bytes[offset..offset + bytes.len()]);
            Ok(())
        }

        fn capacity(&self) -> usize {
            SIZE
        }
    }

    impl<const SIZE: usize> NorFlash for TestNorFlash<SIZE> {
        const WRITE_SIZE: usize = 4;
        const ERASE_SIZE: usize = STORAGE_FLASH_SLOT_SIZE;

        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            check_erase(self, from, to).map_err(infallible_flash_error)?;
            self.erase_calls += 1;
            self.last_erased = Some((from, to));
            self.bytes[from as usize..to as usize].fill(0xff);
            Ok(())
        }

        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            check_write(self, offset, bytes.len()).map_err(infallible_flash_error)?;
            self.write_calls += 1;
            self.last_written = Some((offset, bytes.len()));
            let offset = offset as usize;
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
            if self.corrupt_next_write {
                self.corrupt_next_write = false;
                self.bytes[offset] ^= 0x01;
            }

            Ok(())
        }
    }

    fn infallible_flash_error(_: NorFlashErrorKind) -> Infallible {
        unreachable!("test flash layout should be valid")
    }

    #[derive(Clone)]
    struct CorruptingBackend {
        inner: TestBackend,
    }

    impl CorruptingBackend {
        fn new() -> Self {
            Self {
                inner: TestBackend::empty(),
            }
        }
    }

    impl StorageSlotBackend for CorruptingBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            mut image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            image[20] ^= 1;
            self.inner.write_slot(index, image)
        }
    }
}
