use super::codec::{decode_storage_image, encode_storage_image};
use super::schema::{STORAGE_IMAGE_LEN, StorageError, StorageState};

pub const STORAGE_FLASH_SLOT_SIZE: usize = 4096;
pub const STORAGE_FLASH_SLOT_COUNT: usize = 2;
pub const STORAGE_FLASH_LEN: usize = STORAGE_FLASH_SLOT_SIZE * STORAGE_FLASH_SLOT_COUNT;
pub const STORAGE_PARTITION_REQUIRED_LEN: usize = STORAGE_FLASH_LEN;
pub const STORAGE_FLASH_RECORDS_PER_SLOT: usize = STORAGE_FLASH_SLOT_SIZE / STORAGE_IMAGE_LEN;

pub trait StorageSlotBackend {
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN];

    /// Reconcile cached records after a flash operation with an uncertain outcome.
    fn refresh(&mut self) -> Result<(), StorageError> {
        Ok(())
    }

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
    let image = encode_storage_image(state)?;
    backend.refresh()?;
    let latest = select_newest_valid_storage_image(
        backend.slot(StorageSlotIndex::A),
        backend.slot(StorageSlotIndex::B),
    );
    if let Some(slot) = &latest {
        if slot.image == image {
            return Ok(StorageWriteResult {
                index: slot.index,
                state: state.clone(),
                image,
            });
        }
        if state.generation == slot.state.generation
            || !generation_is_newer_or_equal(state.generation, slot.state.generation)
        {
            return Err(StorageError::StaleGeneration);
        }
    }

    let target = match latest {
        Some(slot) if backend.can_append(slot.index) => slot.index,
        Some(slot) => slot.index.other(),
        None if !backend.can_append(StorageSlotIndex::A)
            && backend.can_append(StorageSlotIndex::B) =>
        {
            StorageSlotIndex::B
        }
        None => StorageSlotIndex::A,
    };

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
        self.slot_size
            .saturating_mul(STORAGE_FLASH_SLOT_COUNT as u32)
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn records_per_slot(&self) -> u32 {
        self.slot_size / STORAGE_IMAGE_LEN as u32
    }

    pub const fn slot_offset(&self, index: StorageSlotIndex) -> u32 {
        self.base_offset.saturating_add(match index {
            StorageSlotIndex::A => 0,
            StorageSlotIndex::B => self.slot_size,
        })
    }

    pub const fn record_offset(&self, index: StorageSlotIndex, record_index: u32) -> u32 {
        self.slot_offset(index)
            .saturating_add(record_index.saturating_mul(STORAGE_IMAGE_LEN as u32))
    }

    pub fn validate_for_flash<F>(&self, flash: &F) -> Result<(), StorageError>
    where
        F: embedded_storage::nor_flash::NorFlash,
    {
        let end = self
            .slot_size
            .checked_mul(STORAGE_FLASH_SLOT_COUNT as u32)
            .and_then(|len| self.base_offset.checked_add(len))
            .ok_or(StorageError::FlashLayout)?;
        if self.slot_size < STORAGE_IMAGE_LEN as u32
            || usize::try_from(end).map_or(true, |end| end > flash.capacity())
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
    uncertain_slot: Option<StorageSlotIndex>,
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
            uncertain_slot: None,
        })
    }

    pub fn release(self) -> F {
        self.flash
    }

    pub fn needs_recovery(&self) -> bool {
        self.uncertain_slot.is_some()
    }

    pub fn erase_all(&mut self) -> Result<(), StorageError> {
        self.refresh()?;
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
        self.next_record[slot_number] = self.layout.records_per_slot();
        if self
            .flash
            .erase(offset, offset + self.layout.slot_size)
            .is_err()
        {
            self.recover_after_error(index);
            return Err(StorageError::FlashErase);
        }
        self.slots[slot_number] = [0xff; STORAGE_IMAGE_LEN];
        self.next_record[slot_number] = 0;
        Ok(())
    }

    fn recover_after_error(&mut self, index: StorageSlotIndex) {
        self.uncertain_slot = Some(index);
        let _ = self.refresh();
    }

    fn program_record(
        &mut self,
        offset: u32,
        image: &[u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError> {
        self.flash
            .write(offset, image)
            .map_err(|_| StorageError::FlashWrite)?;
        let mut verified = [0; STORAGE_IMAGE_LEN];
        self.flash
            .read(offset, &mut verified)
            .map_err(|_| StorageError::FlashRead)?;
        if &verified != image {
            return Err(StorageError::FlashVerify);
        }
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

    fn refresh(&mut self) -> Result<(), StorageError> {
        let Some(index) = self.uncertain_slot else {
            return Ok(());
        };
        let mut image = [0xff; STORAGE_IMAGE_LEN];
        let mut next_record = 0;
        scan_flash_slot(
            &mut self.flash,
            &self.layout,
            index,
            &mut image,
            &mut next_record,
        )?;
        let slot_number = storage_slot_number(index);
        self.slots[slot_number] = image;
        // Keep records consumed by failed writes and keep failed erases non-appendable.
        self.next_record[slot_number] = self.next_record[slot_number].max(next_record);
        self.uncertain_slot = None;
        Ok(())
    }

    fn can_append(&self, index: StorageSlotIndex) -> bool {
        self.uncertain_slot != Some(index)
            && self.next_record[storage_slot_number(index)] < self.layout.records_per_slot()
    }

    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError> {
        self.refresh()?;
        let slot_number = storage_slot_number(index);
        if !self.can_append(index) {
            self.erase_slot(index)?;
        }
        let offset = self
            .layout
            .record_offset(index, self.next_record[slot_number]);
        // A partially programmed record must never be programmed again.
        self.next_record[slot_number] += 1;
        if let Err(error) = self.program_record(offset, &image) {
            self.recover_after_error(index);
            return Err(error);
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
        // v1/v2 appended two independent records in the space of one v3 record.
        // Only accept a legacy second half, never a misaligned v3 record.
        let legacy = super::schema::LEGACY_IMAGE_LEN;
        for start in [0, legacy] {
            let record = &image[start..];
            if let Ok(state) = decode_storage_image(record)
                && newest_generation
                    .is_none_or(|old| generation_is_newer_or_equal(state.generation, old))
            {
                latest_image.fill(0xff);
                latest_image[..record.len()].copy_from_slice(record);
                newest_generation = Some(state.generation);
                if record[4..6] == super::schema::STORAGE_SCHEMA_VERSION.to_le_bytes() {
                    break;
                }
            }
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

pub(super) fn generation_is_newer_or_equal(left: u32, right: u32) -> bool {
    left.wrapping_sub(right) < 0x8000_0000
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::input_profile::InputIdentity;
    use crate::storage::STORAGE_HEADER_LEN;
    use embedded_storage::nor_flash::{
        ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash, check_erase, check_read, check_write,
    };

    #[test]
    fn flash_layout_rejects_length_overflow() {
        let layout = StorageFlashLayout {
            base_offset: 0,
            slot_size: u32::MAX,
        };
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        assert_eq!(
            layout.validate_for_flash(&flash),
            Err(StorageError::FlashLayout)
        );
    }

    #[test]
    fn stale_write_does_not_replace_the_cached_sector_head() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let committed = StorageState::new(100);
        persist_storage_state(&mut backend, &committed).unwrap();
        assert_eq!(
            persist_storage_state(&mut backend, &StorageState::new(99)),
            Err(StorageError::StaleGeneration)
        );
        let mut conflict = committed.clone();
        conflict.global_settings.auto_reconnect = false;
        assert_eq!(
            persist_storage_state(&mut backend, &conflict),
            Err(StorageError::StaleGeneration)
        );
        assert_eq!(restore_latest_storage_state(&backend), Some(committed));
        assert_eq!(backend.flash.write_calls, 1);
    }

    #[test]
    fn failing_erase_preserves_the_readable_sector_head() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let committed = StorageState::new(100);
        persist_storage_state(&mut backend, &committed).unwrap();
        backend.flash.interrupted_erase = Some((1, 0));
        assert_eq!(backend.erase_all(), Err(StorageError::FlashErase));
        assert_eq!(restore_latest_storage_state(&backend), Some(committed));
    }

    #[test]
    fn verification_read_failure_does_not_hide_a_committed_write() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        persist_storage_state(&mut backend, &StorageState::new(1)).unwrap();
        let committed = StorageState::new(2);
        backend.flash.failed_reads = 1;
        assert_eq!(
            persist_storage_state(&mut backend, &committed),
            Err(StorageError::FlashRead)
        );
        assert_eq!(
            restore_latest_storage_state(&backend),
            Some(committed.clone())
        );
        persist_storage_state(&mut backend, &committed).unwrap();
        assert_eq!(backend.flash.write_calls, 2);
    }

    #[test]
    fn every_torn_write_boundary_recovers_the_last_complete_record() {
        let layout = StorageFlashLayout::new(0);
        for writes in [1, 2 * STORAGE_FLASH_RECORDS_PER_SLOT] {
            let mut initial =
                NorFlashStorageBackend::new(TestNorFlash::<STORAGE_FLASH_LEN>::new(), layout)
                    .unwrap();
            for generation in 1..=writes as u32 {
                persist_storage_state(&mut initial, &StorageState::new(generation)).unwrap();
            }
            let previous = StorageState::new(writes as u32);
            let next = StorageState::new(previous.generation + 1);
            let initial = initial.release();
            for boundary in 0..=STORAGE_IMAGE_LEN {
                let mut backend = NorFlashStorageBackend::new(initial.clone(), layout).unwrap();
                backend.flash.interrupted_write = Some(boundary);
                assert_eq!(
                    persist_storage_state(&mut backend, &next),
                    Err(StorageError::FlashWrite)
                );
                let expected = if boundary == STORAGE_IMAGE_LEN {
                    &next
                } else {
                    &previous
                };
                assert_eq!(
                    restore_latest_storage_state(&backend).as_ref(),
                    Some(expected),
                    "live, boundary {boundary}"
                );
                let mut reloaded = NorFlashStorageBackend::new(backend.release(), layout).unwrap();
                assert_eq!(
                    restore_latest_storage_state(&reloaded).as_ref(),
                    Some(expected),
                    "reboot, boundary {boundary}"
                );
                persist_storage_state(&mut reloaded, &next).unwrap();
                assert_eq!(
                    restore_latest_storage_state(&reloaded).as_ref(),
                    Some(&next)
                );
            }
        }
    }

    #[test]
    fn any_single_bit_flip_in_the_newest_record_falls_back_to_older_records() {
        let layout = StorageFlashLayout::new(0);
        let fallback = StorageState::new(u32::MAX);
        let latest = encode_storage_image(&StorageState::new(0)).unwrap();
        for older_slot in [StorageSlotIndex::A, StorageSlotIndex::B] {
            let mut baseline = TestNorFlash::<STORAGE_FLASH_LEN>::new();
            baseline.seed(
                layout.record_offset(older_slot, 0),
                &encode_storage_image(&fallback).unwrap(),
            );
            let latest_offset = layout.record_offset(StorageSlotIndex::A, 1);
            baseline.seed(latest_offset, &latest);
            for bit in 0..STORAGE_IMAGE_LEN * 8 {
                let mut flash = baseline.clone();
                flash.bytes[latest_offset as usize + bit / 8] ^= 1 << (bit % 8);
                let backend = NorFlashStorageBackend::new(flash, layout).unwrap();
                assert_eq!(
                    restore_latest_storage_state(&backend).as_ref(),
                    Some(&fallback),
                    "bit {bit}"
                );
            }
        }
    }

    #[test]
    fn rollover_recovers_from_interrupted_erase_at_every_flash_word() {
        let layout = StorageFlashLayout::new(0);
        let mut baseline =
            NorFlashStorageBackend::new(TestNorFlash::<STORAGE_FLASH_LEN>::new(), layout).unwrap();
        let previous = StorageState::new(2 * STORAGE_FLASH_RECORDS_PER_SLOT as u32);
        let next = StorageState::new(previous.generation + 1);
        for generation in 1..=previous.generation {
            persist_storage_state(&mut baseline, &StorageState::new(generation)).unwrap();
        }
        let baseline = baseline.release();
        for boundary in
            (0..=STORAGE_FLASH_SLOT_SIZE).step_by(TestNorFlash::<STORAGE_FLASH_LEN>::WRITE_SIZE)
        {
            let mut backend = NorFlashStorageBackend::new(baseline.clone(), layout).unwrap();
            backend.flash.interrupted_erase = Some((0, boundary));
            assert_eq!(
                persist_storage_state(&mut backend, &next),
                Err(StorageError::FlashErase)
            );
            assert_eq!(
                restore_latest_storage_state(&backend).as_ref(),
                Some(&previous)
            );
            let mut reloaded = NorFlashStorageBackend::new(backend.release(), layout).unwrap();
            assert_eq!(
                restore_latest_storage_state(&reloaded).as_ref(),
                Some(&previous)
            );
            persist_storage_state(&mut reloaded, &next).unwrap();
            assert_eq!(
                restore_latest_storage_state(&reloaded).as_ref(),
                Some(&next)
            );
        }
    }

    #[test]
    fn successive_sector_reuses_remain_ordered_through_generation_wrap() {
        let layout = StorageFlashLayout::new(0);
        let mut backend =
            NorFlashStorageBackend::new(TestNorFlash::<STORAGE_FLASH_LEN>::new(), layout).unwrap();
        let initial = u32::MAX - 2;
        let writes = STORAGE_FLASH_RECORDS_PER_SLOT * 40;
        for step in 0..writes {
            let state = StorageState::new(initial.wrapping_add(step as u32));
            let result = persist_storage_state(&mut backend, &state).unwrap();
            let expected_slot = if (step / STORAGE_FLASH_RECORDS_PER_SLOT).is_multiple_of(2) {
                StorageSlotIndex::A
            } else {
                StorageSlotIndex::B
            };
            assert_eq!(result.index, expected_slot);
            backend = NorFlashStorageBackend::new(backend.release(), layout).unwrap();
            assert_eq!(restore_latest_storage_state(&backend), Some(state));
        }
        assert_eq!(backend.flash.erase_calls, 38);
    }

    #[test]
    fn unknown_schema_uses_an_older_valid_record_and_can_recover_from_dual_corruption() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<STORAGE_FLASH_LEN>::new();
        let older = StorageState::new(6);
        let mut mismatched = encode_storage_image(&StorageState::new(7)).unwrap();
        mismatched[4..6]
            .copy_from_slice(&(crate::storage::STORAGE_SCHEMA_VERSION + 1).to_le_bytes());
        assert_eq!(
            decode_storage_image(&mismatched),
            Err(StorageError::UnsupportedVersion)
        );
        flash.seed(
            layout.record_offset(StorageSlotIndex::A, 0),
            &encode_storage_image(&older).unwrap(),
        );
        flash.seed(layout.record_offset(StorageSlotIndex::B, 0), &mismatched);
        let backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(restore_latest_storage_state(&backend), Some(older));
        let mut flash = backend.release();
        flash.bytes[0] ^= 1;
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(restore_latest_storage_state(&backend), None);
        let next = StorageState::new(8);
        persist_storage_state(&mut backend, &next).unwrap();
        assert_eq!(restore_latest_storage_state(&backend), Some(next));
    }

    #[test]
    fn uncertain_sector_is_rescanned_before_choosing_which_sector_to_erase() {
        let layout = StorageFlashLayout::new(0);
        let mut backend =
            NorFlashStorageBackend::new(TestNorFlash::<STORAGE_FLASH_LEN>::new(), layout).unwrap();
        for generation in 1..=(2 * STORAGE_FLASH_RECORDS_PER_SLOT - 1) as u32 {
            persist_storage_state(&mut backend, &StorageState::new(generation)).unwrap();
        }

        let committed = StorageState::new((2 * STORAGE_FLASH_RECORDS_PER_SLOT) as u32);
        backend.flash.failed_reads = 3;
        assert_eq!(
            persist_storage_state(&mut backend, &committed),
            Err(StorageError::FlashRead)
        );
        assert!(backend.needs_recovery());
        let next = StorageState::new(committed.generation + 1);
        assert_eq!(
            persist_storage_state(&mut backend, &next),
            Err(StorageError::FlashRead)
        );
        assert_eq!(backend.flash.erase_calls, 0);

        // The unverified last record filled B. Protect it while reusing A.
        backend.flash.interrupted_write = Some(1);
        assert_eq!(
            persist_storage_state(&mut backend, &next),
            Err(StorageError::FlashWrite)
        );
        assert_eq!(
            backend.flash.last_erased,
            Some((0, STORAGE_FLASH_SLOT_SIZE as u32))
        );
        assert_eq!(restore_latest_storage_state(&backend), Some(committed));
    }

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
        // v2 could append four 1 KiB records per sector. The fourth may be the only valid one.
        let base = layout.record_offset(StorageSlotIndex::B, 0);
        let mut state = StorageState::new(8);
        state.last_bond_generation = 7;
        state
            .push_host(crate::storage::StoredHostProfile {
                host_id: crate::ids::HostId(4),
                bonded: true,
                bond_generation: crate::ids::BondGeneration::new(7),
                ..crate::storage::StoredHostProfile::empty()
            })
            .unwrap();
        let mut legacy = encode_storage_image(&state).unwrap();
        legacy[4..6].copy_from_slice(&2u16.to_le_bytes());
        let end = 16 + usize::from(u16::from_le_bytes([legacy[6], legacy[7]]));
        let crc = super::super::codec::crc32_without_header_crc(&legacy[..end]);
        legacy[12..16].copy_from_slice(&crc.to_le_bytes());
        let len = super::super::schema::LEGACY_IMAGE_LEN;
        flash.seed(base + 3 * len as u32, &legacy[..len]);
        legacy[16] ^= 1;
        flash.seed(base + 2 * len as u32, &legacy[..len]);

        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(restore_latest_storage_state(&backend), Some(state.clone()));
        state.generation += 1;
        for id in [1, 2, 3, 5, 6, 7, 8] {
            state
                .push_host(crate::storage::StoredHostProfile {
                    host_id: crate::ids::HostId(id),
                    ..crate::storage::StoredHostProfile::empty()
                })
                .unwrap();
        }
        let result = persist_storage_state(&mut backend, &state).unwrap();
        let backend = NorFlashStorageBackend::new(backend.release(), layout).unwrap();
        assert_eq!(restore_latest_storage_state(&backend), Some(state));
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
        interrupted_erase: Option<(usize, usize)>,
        interrupted_write: Option<usize>,
        failed_reads: usize,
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
                interrupted_erase: None,
                interrupted_write: None,
                failed_reads: 0,
            }
        }

        fn seed(&mut self, offset: u32, bytes: &[u8]) {
            let offset = offset as usize;
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl<const SIZE: usize> ErrorType for TestNorFlash<SIZE> {
        type Error = NorFlashErrorKind;
    }

    impl<const SIZE: usize> ReadNorFlash for TestNorFlash<SIZE> {
        const READ_SIZE: usize = 1;

        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            check_read(self, offset, bytes.len())?;
            if self.failed_reads != 0 {
                self.failed_reads -= 1;
                return Err(NorFlashErrorKind::Other);
            }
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
            check_erase(self, from, to)?;
            self.erase_calls += 1;
            self.last_erased = Some((from, to));
            if let Some((skip, len)) = self.interrupted_erase.as_mut() {
                if *skip == 0 {
                    self.bytes[from as usize..from as usize + *len].fill(0xff);
                    self.interrupted_erase = None;
                    return Err(NorFlashErrorKind::Other);
                }
                *skip -= 1;
            }
            self.bytes[from as usize..to as usize].fill(0xff);
            Ok(())
        }

        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            check_write(self, offset, bytes.len())?;
            self.write_calls += 1;
            self.last_written = Some((offset, bytes.len()));
            let offset = offset as usize;
            let prefix_len = self.interrupted_write.take();
            let programmed = prefix_len.unwrap_or(bytes.len());
            for (cell, &byte) in self.bytes[offset..offset + programmed]
                .iter_mut()
                .zip(bytes)
            {
                assert_eq!(*cell, 0xff, "an append must program fresh NOR flash");
                *cell &= byte;
            }
            if prefix_len.is_some() {
                return Err(NorFlashErrorKind::Other);
            }
            if self.corrupt_next_write {
                self.corrupt_next_write = false;
                self.bytes[offset] ^= 0x01;
            }

            Ok(())
        }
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
