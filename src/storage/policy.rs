use super::flash::{StorageSlotBackend, StorageWriteResult, persist_storage_state};
use super::schema::{StorageError, StorageState};

pub const STORAGE_RETRY_BASE_MS: u64 = 1_000;
pub const STORAGE_RETRY_MAX_MS: u64 = 60_000;
pub const STORAGE_RETRY_FAILURE_LIMIT: u8 = 6;

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageHealth {
    Initializing = 0,
    Persistent = 1,
    VolatileTest = 2,
    Unavailable = 3,
    Degraded = 4,
}

impl StorageHealth {
    pub const fn allows_persistent_mutation(self) -> bool {
        matches!(self, Self::Persistent | Self::VolatileTest)
    }

    pub const fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Initializing),
            1 => Some(Self::Persistent),
            2 => Some(Self::VolatileTest),
            3 => Some(Self::Unavailable),
            4 => Some(Self::Degraded),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoragePersistence {
    normal_delay_ms: u64,
    lazy_delay_ms: u64,
    pending_state: Option<StorageState>,
    pending_priority: Option<StoragePersistPriority>,
    deadline_ms: Option<u64>,
    consecutive_failures: u8,
    retry_suspended: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum StoragePersistPriority {
    Lazy,
    Normal,
    Critical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageTaskPolicy {
    pub active_ble_retry_ms: u64,
    pub critical_force_quiesce_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageTaskAction {
    AwaitCommand,
    WaitForDeadline { delay_ms: u64 },
    DeferForActiveBle { delay_ms: u64 },
    QuiesceAndPersist { forced: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuiescedPersistCompletionAction {
    /// Let the runtime consume input again before sending anything to its
    /// bounded queue. Otherwise a full queue creates a circular wait between
    /// storage, the quiesced runtime, and the transport owner.
    ReleaseQuiesce,
    ReportStorageHealth(StorageHealth),
    ReportFlashWrite {
        success: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuiescedPersistCompletion {
    next_health: Option<StorageHealth>,
    write_succeeded: bool,
    phase: u8,
}

impl QuiescedPersistCompletion {
    pub const fn new(next_health: Option<StorageHealth>, write_succeeded: bool) -> Self {
        Self {
            next_health,
            write_succeeded,
            phase: 0,
        }
    }
}

impl Iterator for QuiescedPersistCompletion {
    type Item = QuiescedPersistCompletionAction;

    fn next(&mut self) -> Option<Self::Item> {
        let action = match self.phase {
            0 => QuiescedPersistCompletionAction::ReleaseQuiesce,
            1 => match self.next_health {
                Some(health) => QuiescedPersistCompletionAction::ReportStorageHealth(health),
                None => QuiescedPersistCompletionAction::ReportFlashWrite {
                    success: self.write_succeeded,
                },
            },
            2 if self.next_health.is_some() => QuiescedPersistCompletionAction::ReportFlashWrite {
                success: self.write_succeeded,
            },
            _ => return None,
        };
        self.phase = self.phase.saturating_add(1);
        if self.phase == 2 && self.next_health.is_none() {
            self.phase = 3;
        }
        Some(action)
    }
}

impl StoragePersistence {
    pub const fn new(normal_delay_ms: u64, lazy_delay_ms: u64) -> Self {
        Self {
            normal_delay_ms,
            lazy_delay_ms,
            pending_state: None,
            pending_priority: None,
            deadline_ms: None,
            consecutive_failures: 0,
            retry_suspended: false,
        }
    }

    pub fn stage(&mut self, state: StorageState, priority: StoragePersistPriority, now_ms: u64) {
        if self.retry_suspended
            && self
                .pending_state
                .as_ref()
                .is_none_or(|pending| pending.generation != state.generation)
        {
            self.consecutive_failures = 0;
            self.retry_suspended = false;
        }
        let previous_priority = self.pending_priority;
        let merged_priority = previous_priority.map_or(priority, |current| current.max(priority));
        self.pending_state = Some(state);
        self.pending_priority = Some(merged_priority);
        // A newer snapshot coalesces into the retry already scheduled for the flash.
        if self.consecutive_failures != 0 {
            if priority == StoragePersistPriority::Critical && previous_priority != Some(priority) {
                // An overdue noncritical retry must still give this bond its BLE grace period.
                self.deadline_ms = self.deadline_ms.map(|deadline| deadline.max(now_ms));
            }
            return;
        }

        let new_deadline = now_ms.saturating_add(self.delay_for(merged_priority));
        self.deadline_ms = Some(match self.deadline_ms {
            Some(current_deadline)
                if previous_priority == Some(StoragePersistPriority::Critical)
                    || merged_priority != priority =>
            {
                current_deadline.min(new_deadline)
            }
            _ => new_deadline,
        });
    }

    pub fn stage_quiesce_snapshot(&mut self, state: StorageState, now_ms: u64) {
        if self
            .pending_state
            .as_ref()
            .is_some_and(|pending| pending.generation == state.generation)
        {
            self.pending_state = Some(state);
            return;
        }
        self.pending_state = Some(state);
        self.pending_priority = Some(StoragePersistPriority::Critical);
        if self.consecutive_failures == 0 {
            self.deadline_ms = Some(now_ms);
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending_state.is_some()
    }

    pub fn remaining_ms(&self, now_ms: u64) -> Option<u64> {
        self.deadline_ms
            .map(|deadline| deadline.saturating_sub(now_ms))
    }

    pub fn persist_due<B: StorageSlotBackend>(
        &mut self,
        backend: &mut B,
        now_ms: u64,
    ) -> Result<Option<StorageWriteResult>, StorageError> {
        let Some(deadline_ms) = self.deadline_ms else {
            return Ok(None);
        };
        if now_ms < deadline_ms {
            return Ok(None);
        }
        let Some(state) = self.pending_state.clone() else {
            return Ok(None);
        };
        match persist_storage_state(backend, &state) {
            Ok(result) => {
                self.clear_pending();
                Ok(Some(result))
            }
            Err(error) => {
                self.record_failure(now_ms);
                Err(error)
            }
        }
    }

    pub fn flush<B: StorageSlotBackend>(
        &mut self,
        backend: &mut B,
    ) -> Result<Option<StorageWriteResult>, StorageError> {
        let Some(state) = self.pending_state.clone() else {
            return Ok(None);
        };
        let result = persist_storage_state(backend, &state)?;
        self.clear_pending();
        Ok(Some(result))
    }

    pub fn pending_priority(&self) -> Option<StoragePersistPriority> {
        self.pending_priority
    }

    pub fn overdue_ms(&self, now_ms: u64) -> Option<u64> {
        let deadline_ms = self.deadline_ms?;
        Some(now_ms.saturating_sub(deadline_ms))
    }

    pub const fn consecutive_failures(&self) -> u8 {
        self.consecutive_failures
    }

    pub const fn retry_suspended(&self) -> bool {
        self.retry_suspended
    }

    pub const fn effective_health(&self, backend_health: StorageHealth) -> StorageHealth {
        if matches!(backend_health, StorageHealth::Persistent) && self.consecutive_failures > 0 {
            StorageHealth::Degraded
        } else {
            backend_health
        }
    }

    fn record_failure(&mut self, now_ms: u64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= STORAGE_RETRY_FAILURE_LIMIT {
            self.retry_suspended = true;
            self.deadline_ms = None;
            return;
        }
        let shift = u32::from(self.consecutive_failures.saturating_sub(1));
        let delay = STORAGE_RETRY_BASE_MS
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX))
            .min(STORAGE_RETRY_MAX_MS);
        self.deadline_ms = Some(now_ms.saturating_add(delay));
    }

    fn take_pending(&mut self) -> Option<StorageState> {
        self.deadline_ms = None;
        self.pending_priority = None;
        self.pending_state.take()
    }

    fn clear_pending(&mut self) {
        let _ = self.take_pending();
        self.consecutive_failures = 0;
        self.retry_suspended = false;
    }

    const fn delay_for(&self, priority: StoragePersistPriority) -> u64 {
        match priority {
            StoragePersistPriority::Critical => 0,
            StoragePersistPriority::Normal => self.normal_delay_ms,
            StoragePersistPriority::Lazy => self.lazy_delay_ms,
        }
    }
}

impl StorageTaskPolicy {
    pub fn evaluate(
        &self,
        persistence: &StoragePersistence,
        now_ms: u64,
        active_ble_connections: usize,
    ) -> StorageTaskAction {
        if !persistence.is_pending() {
            return StorageTaskAction::AwaitCommand;
        }
        if persistence.retry_suspended() {
            return StorageTaskAction::AwaitCommand;
        }

        match persistence.remaining_ms(now_ms) {
            Some(delay_ms) if delay_ms > 0 => {
                return StorageTaskAction::WaitForDeadline { delay_ms };
            }
            _ => {}
        }

        if active_ble_connections == 0 {
            return StorageTaskAction::QuiesceAndPersist { forced: false };
        }

        if persistence.pending_priority() == Some(StoragePersistPriority::Critical)
            && persistence.overdue_ms(now_ms).unwrap_or(0) >= self.critical_force_quiesce_ms
        {
            return StorageTaskAction::QuiesceAndPersist { forced: true };
        }

        StorageTaskAction::DeferForActiveBle {
            delay_ms: self.active_ble_retry_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::flash::{StorageSlotIndex, restore_latest_storage_state, tests::TestBackend};
    use super::super::schema::STORAGE_IMAGE_LEN;
    use super::*;

    #[test]
    fn storage_persistence_writes_only_after_debounce_deadline() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(persistence.persist_due(&mut backend, 1_099), Ok(None));
        assert_eq!(backend.write_count, 0);

        let result = persistence
            .persist_due(&mut backend, 1_100)
            .unwrap()
            .unwrap();

        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(result.state.generation, 1);
        assert_eq!(backend.write_count, 1);
    }

    #[test]
    fn storage_persistence_coalesces_multiple_snapshots_before_write() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);
        persistence.stage(StorageState::new(2), StoragePersistPriority::Normal, 1_050);
        persistence.stage(StorageState::new(3), StoragePersistPriority::Normal, 1_075);

        assert_eq!(persistence.persist_due(&mut backend, 1_174), Ok(None));
        let result = persistence
            .persist_due(&mut backend, 1_175)
            .unwrap()
            .unwrap();

        assert_eq!(result.state.generation, 3);
        assert_eq!(backend.write_count, 1);
        assert_eq!(
            restore_latest_storage_state(&backend).unwrap().generation,
            3
        );
    }

    #[test]
    fn quiesce_snapshot_replaces_pending_state_and_is_due_immediately() {
        let mut persistence = StoragePersistence::new(1_000, 5_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 0);

        persistence.stage_quiesce_snapshot(StorageState::new(2), 100);

        assert_eq!(
            persistence.pending_priority(),
            Some(StoragePersistPriority::Critical)
        );
        let mut backend = CountingBackend::empty();
        let result = persistence.persist_due(&mut backend, 100).unwrap().unwrap();
        assert_eq!(result.state.generation, 2);
    }

    #[test]
    fn storage_persistence_flush_writes_pending_snapshot_immediately() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(10_000, 60_000);
        persistence.stage(StorageState::new(7), StoragePersistPriority::Lazy, 1);

        let result = persistence.flush(&mut backend).unwrap().unwrap();

        assert_eq!(result.state.generation, 7);
        assert_eq!(backend.write_count, 1);
        assert_eq!(persistence.flush(&mut backend), Ok(None));
    }

    #[test]
    fn critical_persistence_is_due_immediately() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(5),
            StoragePersistPriority::Critical,
            1_000,
        );

        let result = persistence
            .persist_due(&mut backend, 1_000)
            .unwrap()
            .unwrap();

        assert_eq!(result.state.generation, 5);
        assert_eq!(backend.write_count, 1);
    }

    #[test]
    fn newer_lazy_snapshot_keeps_older_critical_urgency() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(5),
            StoragePersistPriority::Critical,
            1_000,
        );
        persistence.stage(StorageState::new(6), StoragePersistPriority::Lazy, 1_010);

        assert_eq!(
            persistence.pending_priority(),
            Some(StoragePersistPriority::Critical)
        );

        let result = persistence
            .persist_due(&mut backend, 1_010)
            .unwrap()
            .unwrap();

        assert_eq!(result.state.generation, 6);
        assert_eq!(backend.write_count, 1);
    }

    #[test]
    fn flash_write_failure_keeps_critical_pending() {
        let mut backend = FailOnceBackend::new();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(9),
            StoragePersistPriority::Critical,
            1_000,
        );

        let first = persistence.persist_due(&mut backend, 1_000);
        assert_eq!(first, Err(StorageError::FlashWrite));
        assert!(persistence.is_pending());
        assert_eq!(
            persistence.pending_priority(),
            Some(StoragePersistPriority::Critical)
        );
        assert_eq!(
            persistence.effective_health(StorageHealth::Persistent),
            StorageHealth::Degraded
        );

        let retried = persistence
            .persist_due(&mut backend, 2_000)
            .unwrap()
            .unwrap();
        assert_eq!(retried.state.generation, 9);
        assert_eq!(backend.write_count, 2);
        assert!(!persistence.is_pending());
        assert_eq!(
            persistence.effective_health(StorageHealth::Persistent),
            StorageHealth::Persistent
        );
    }

    #[test]
    fn critical_restage_keeps_the_first_force_quiesce_deadline() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 1_000,
            critical_force_quiesce_ms: 5_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Critical, 0);
        persistence.stage(
            StorageState::new(2),
            StoragePersistPriority::Critical,
            4_999,
        );

        assert_eq!(
            policy.evaluate(&persistence, 5_000, 1),
            StorageTaskAction::QuiesceAndPersist { forced: true }
        );
    }

    #[test]
    fn first_critical_snapshot_gets_a_full_ble_grace_period() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 1_000,
            critical_force_quiesce_ms: 5_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Lazy, 0);
        persistence.stage(
            StorageState::new(2),
            StoragePersistPriority::Critical,
            6_000,
        );

        assert_eq!(
            policy.evaluate(&persistence, 6_000, 1),
            StorageTaskAction::DeferForActiveBle { delay_ms: 1_000 }
        );
        assert_eq!(
            policy.evaluate(&persistence, 11_000, 1),
            StorageTaskAction::QuiesceAndPersist { forced: true }
        );
    }

    #[test]
    fn overdue_noncritical_retry_does_not_force_a_new_critical_snapshot_immediately() {
        let mut backend = AlwaysFailBackend::new();
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 1_000,
            critical_force_quiesce_ms: 5_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 0);
        assert_eq!(
            persistence.persist_due(&mut backend, 100),
            Err(StorageError::FlashWrite)
        );
        persistence.stage(
            StorageState::new(2),
            StoragePersistPriority::Critical,
            7_000,
        );

        assert_eq!(
            policy.evaluate(&persistence, 7_000, 1),
            StorageTaskAction::DeferForActiveBle { delay_ms: 1_000 }
        );
        assert_eq!(persistence.consecutive_failures(), 1);
    }

    #[test]
    fn newer_pairing_snapshots_keep_flash_failure_backoff() {
        let mut backend = AlwaysFailBackend::new();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Critical, 0);
        assert_eq!(
            persistence.persist_due(&mut backend, 0),
            Err(StorageError::FlashWrite)
        );

        persistence.stage(StorageState::new(2), StoragePersistPriority::Normal, 100);
        persistence.stage(StorageState::new(2), StoragePersistPriority::Critical, 200);
        assert_eq!(persistence.persist_due(&mut backend, 999), Ok(None));
        assert_eq!(persistence.consecutive_failures(), 1);

        persistence.stage_quiesce_snapshot(StorageState::new(3), 1_000);
        assert_eq!(
            persistence.persist_due(&mut backend, 1_000),
            Err(StorageError::FlashWrite)
        );
        assert_eq!(persistence.consecutive_failures(), 2);
        assert_eq!(persistence.remaining_ms(1_000), Some(2_000));
    }

    #[test]
    fn persistent_failure_uses_backoff_then_suspends_until_new_snapshot() {
        let mut backend = AlwaysFailBackend::new();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(9),
            StoragePersistPriority::Critical,
            1_000,
        );

        let mut now = 1_000;
        for failure in 1..=STORAGE_RETRY_FAILURE_LIMIT {
            assert_eq!(
                persistence.persist_due(&mut backend, now),
                Err(StorageError::FlashWrite)
            );
            assert_eq!(persistence.consecutive_failures(), failure);
            if failure < STORAGE_RETRY_FAILURE_LIMIT {
                let delay = STORAGE_RETRY_BASE_MS
                    .saturating_mul(1 << u32::from(failure - 1))
                    .min(STORAGE_RETRY_MAX_MS);
                assert_eq!(persistence.remaining_ms(now), Some(delay));
                assert_eq!(persistence.persist_due(&mut backend, now), Ok(None));
                now = now.saturating_add(delay);
            }
        }

        assert!(persistence.retry_suspended());
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        assert_eq!(
            policy.evaluate(&persistence, now.saturating_add(1_000_000), 0),
            StorageTaskAction::AwaitCommand
        );

        persistence.stage(StorageState::new(10), StoragePersistPriority::Critical, now);
        assert!(!persistence.retry_suspended());
        assert_eq!(persistence.consecutive_failures(), 0);
    }

    #[test]
    fn storage_task_policy_waits_for_command_without_pending_snapshot() {
        let persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };

        assert_eq!(
            policy.evaluate(&persistence, 1_000, 0),
            StorageTaskAction::AwaitCommand
        );
    }

    #[test]
    fn storage_task_policy_waits_for_pending_deadline() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(
            policy.evaluate(&persistence, 1_050, 0),
            StorageTaskAction::WaitForDeadline { delay_ms: 50 }
        );
    }

    #[test]
    fn storage_task_policy_quiesces_due_snapshot_when_ble_is_idle() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(
            policy.evaluate(&persistence, 1_100, 0),
            StorageTaskAction::QuiesceAndPersist { forced: false }
        );
    }

    #[test]
    fn storage_task_policy_defers_noncritical_due_snapshot_while_ble_is_active() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(
            policy.evaluate(&persistence, 1_100, 1),
            StorageTaskAction::DeferForActiveBle { delay_ms: 250 }
        );
    }

    #[test]
    fn storage_task_policy_forces_quiesce_for_overdue_critical_snapshot() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(
            StorageState::new(1),
            StoragePersistPriority::Critical,
            1_000,
        );

        assert_eq!(
            policy.evaluate(&persistence, 3_000, 1),
            StorageTaskAction::QuiesceAndPersist { forced: true }
        );
    }

    #[test]
    fn quiesced_persist_completion_releases_runtime_before_reporting_success() {
        let actions = QuiescedPersistCompletion::new(None, true).collect::<heapless::Vec<_, 3>>();

        assert_eq!(
            actions.as_slice(),
            [
                QuiescedPersistCompletionAction::ReleaseQuiesce,
                QuiescedPersistCompletionAction::ReportFlashWrite { success: true },
            ]
        );
    }

    #[test]
    fn quiesced_persist_completion_reports_health_only_after_release() {
        let actions = QuiescedPersistCompletion::new(Some(StorageHealth::Degraded), false)
            .collect::<heapless::Vec<_, 3>>();

        assert_eq!(
            actions.as_slice(),
            [
                QuiescedPersistCompletionAction::ReleaseQuiesce,
                QuiescedPersistCompletionAction::ReportStorageHealth(StorageHealth::Degraded),
                QuiescedPersistCompletionAction::ReportFlashWrite { success: false },
            ]
        );
    }

    #[test]
    fn storage_health_distinguishes_retrying_flash_from_healthy_flash() {
        assert!(StorageHealth::Persistent.allows_persistent_mutation());
        assert!(StorageHealth::VolatileTest.allows_persistent_mutation());
        assert!(!StorageHealth::Degraded.allows_persistent_mutation());
        assert!(!StorageHealth::Unavailable.allows_persistent_mutation());
        assert_eq!(StorageHealth::from_byte(4), Some(StorageHealth::Degraded));
    }

    #[derive(Clone)]
    struct CountingBackend {
        inner: TestBackend,
        write_count: usize,
    }

    impl CountingBackend {
        fn empty() -> Self {
            Self {
                inner: TestBackend::empty(),
                write_count: 0,
            }
        }
    }

    impl StorageSlotBackend for CountingBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            self.write_count += 1;
            self.inner.write_slot(index, image)
        }
    }

    #[derive(Clone)]
    struct FailOnceBackend {
        inner: TestBackend,
        fail_next_write: bool,
        write_count: usize,
    }

    #[derive(Clone)]
    struct AlwaysFailBackend {
        inner: TestBackend,
    }

    impl AlwaysFailBackend {
        fn new() -> Self {
            Self {
                inner: TestBackend::empty(),
            }
        }
    }

    impl StorageSlotBackend for AlwaysFailBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            _index: StorageSlotIndex,
            _image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            Err(StorageError::FlashWrite)
        }
    }
    impl FailOnceBackend {
        fn new() -> Self {
            Self {
                inner: TestBackend::empty(),
                fail_next_write: true,
                write_count: 0,
            }
        }
    }

    impl StorageSlotBackend for FailOnceBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            self.write_count += 1;
            if self.fail_next_write {
                self.fail_next_write = false;
                return Err(StorageError::FlashWrite);
            }

            self.inner.write_slot(index, image)
        }
    }
}
