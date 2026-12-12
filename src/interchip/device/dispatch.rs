use super::{
    DeviceLinkEvent, MANAGEMENT_EVENT_LEN, MANAGEMENT_RESPONSE_LEN, MirrorControlResponse,
    RawEndpointReport, StandardInputReport,
};
use crate::interchip::LINK_LOSS_TIMEOUT_MS;
use crate::interchip::{
    DeviceUpdateMode, ProfileResult, ProfileResultStatus, ProfileTransferCommand,
    ProfileTransferError,
};
use crate::mirror::{MirrorRejectReason, ProfileCommitOutcome, ProfileStoreError};

#[derive(Debug, PartialEq, Eq)]
pub enum DeviceAction {
    Ignore,
    LookupProfile(u32),
    RestartFallback,
    Update(DeviceUpdateMode),
    Transfer(ProfileTransferCommand),
    Usb(UsbEvent),
}

#[derive(Debug, PartialEq, Eq)]
pub enum UsbEvent {
    StandardInput(StandardInputReport),
    ReleaseAll,
    DropInput,
    RawEndpointIn(RawEndpointReport),
    ControlResponse(MirrorControlResponse),
    ManagementResponse([u8; MANAGEMENT_RESPONSE_LEN]),
    ManagementEvent([u8; MANAGEMENT_EVENT_LEN]),
}

impl UsbEvent {
    #[inline(always)]
    pub fn has_activity(&self) -> bool {
        match self {
            Self::StandardInput(report) => report.report.has_activity(),
            // Mirrored reports are opaque, including report IDs and vendor data.
            Self::RawEndpointIn(report) => !report.data().is_empty(),
            _ => false,
        }
    }
}

#[inline]
pub fn peer_timed_out(now_ms: u64, last_peer_ms: u64) -> bool {
    now_ms.saturating_sub(last_peer_ms) >= LINK_LOSS_TIMEOUT_MS
}

impl DeviceLinkEvent {
    #[inline(always)]
    pub fn action(self, fallback: bool, active_hash: u32) -> DeviceAction {
        use DeviceAction::*;
        match self {
            Self::ActivateProfile(a) if a.profile_hash != active_hash => {
                LookupProfile(a.profile_hash)
            }
            Self::ForceFallback { .. } if !fallback => RestartFallback,
            Self::ActivateProfile(_) | Self::ForceFallback { .. } => Ignore,
            Self::EnterUpdateMode(mode) => Update(mode),
            Self::ProfileBegin(begin) => Transfer(ProfileTransferCommand::Begin(begin)),
            Self::ProfileChunk(chunk) => Transfer(ProfileTransferCommand::Chunk(chunk)),
            Self::ProfileCommit { transfer_id } => {
                Transfer(ProfileTransferCommand::Commit { transfer_id })
            }

            Self::StandardInput(report) => Usb(UsbEvent::StandardInput(report)),
            Self::RawEndpointIn(report) => Usb(UsbEvent::RawEndpointIn(report)),
            Self::ReleaseAll if fallback => Usb(UsbEvent::ReleaseAll),
            Self::ReleaseAll => Usb(UsbEvent::DropInput),
            Self::ControlResponse(response) => Usb(UsbEvent::ControlResponse(response)),
            Self::ManagementResponse(payload) => Usb(UsbEvent::ManagementResponse(payload)),
            Self::ManagementEvent(payload) => Usb(UsbEvent::ManagementEvent(payload)),
        }
    }
}

pub fn storage_error(transfer_id: u32, profile_hash: u32, detail: u16) -> ProfileResult {
    ProfileResult {
        transfer_id,
        profile_hash,
        status: ProfileResultStatus::StorageError,
        reject_reason: MirrorRejectReason::StorageFailure as u8,
        detail,
    }
}

pub fn stored_result<E>(
    result: ProfileResult,
    outcome: Result<ProfileCommitOutcome, ProfileStoreError<E>>,
    backend_detail: impl FnOnce(E) -> u16,
) -> ProfileResult {
    let detail = match outcome {
        Ok(ProfileCommitOutcome::Stored(_)) => return result,
        Ok(ProfileCommitOutcome::AlreadyStored(_)) => {
            return ProfileResult {
                status: ProfileResultStatus::AlreadyStored,
                ..result
            };
        }
        Err(ProfileStoreError::Backend(e)) => backend_detail(e),
        Err(ProfileStoreError::ImageTooLarge) => 5,
        Err(ProfileStoreError::ReadBackMismatch) => 6,
    };
    storage_error(result.transfer_id, result.profile_hash, detail)
}

pub fn transfer_error(
    error: ProfileTransferError,
    transfer_id: u32,
    profile_hash: u32,
) -> ProfileResult {
    ProfileResult {
        transfer_id,
        profile_hash,
        status: if error == ProfileTransferError::Busy {
            ProfileResultStatus::Busy
        } else {
            ProfileResultStatus::InvalidImage
        },
        reject_reason: MirrorRejectReason::MalformedImage as u8,
        detail: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interchip::{ActivateProfile, RawEndpointReport};

    #[test]
    fn only_changed_presentations_require_work() {
        let activate = DeviceLinkEvent::ActivateProfile(ActivateProfile {
            operation_id: 1,
            profile_hash: 42,
        });
        assert_eq!(activate.action(false, 42), DeviceAction::Ignore);
        assert_eq!(activate.action(true, 0), DeviceAction::LookupProfile(42));
        let fallback = DeviceLinkEvent::ForceFallback { operation_id: 2 };
        assert_eq!(fallback.action(true, 0), DeviceAction::Ignore);
        assert_eq!(fallback.action(false, 42), DeviceAction::RestartFallback);
    }

    #[test]
    fn mirrored_activity_depends_on_length_only() {
        for (bytes, expected) in [(&[0u8][..], true), (&[][..], false)] {
            let report = RawEndpointReport::new(0x81, 1, bytes).unwrap();
            assert_eq!(UsbEvent::RawEndpointIn(report).has_activity(), expected);
        }
        assert!(!UsbEvent::ReleaseAll.has_activity());
    }

    #[test]
    fn release_only_applies_to_fallback() {
        assert_eq!(
            DeviceLinkEvent::ReleaseAll.action(true, 0),
            DeviceAction::Usb(UsbEvent::ReleaseAll)
        );
        assert_eq!(
            DeviceLinkEvent::ReleaseAll.action(false, 42),
            DeviceAction::Usb(UsbEvent::DropInput)
        );
    }

    #[test]
    fn link_loss_starts_at_one_and_a_half_seconds() {
        assert!(!peer_timed_out(1599, 100));
        assert!(peer_timed_out(1600, 100));
    }

    #[test]
    fn repeated_storage_changes_only_status() {
        use crate::mirror::{ProfileSlot, StoredProfile};
        let result = ProfileResult {
            transfer_id: 7,
            profile_hash: 8,
            status: ProfileResultStatus::Accepted,
            reject_reason: 0,
            detail: 0,
        };
        let profile = StoredProfile {
            slot: ProfileSlot::A,
            generation: 1,
            profile_hash: 8,
            length: 50,
            crc32: 0,
        };
        let map = |outcome| stored_result(result, Ok(outcome), |_: ()| 0);
        assert_eq!(map(ProfileCommitOutcome::Stored(profile)), result);
        assert_eq!(
            map(ProfileCommitOutcome::AlreadyStored(profile)),
            ProfileResult {
                status: ProfileResultStatus::AlreadyStored,
                ..result
            }
        );
    }

    #[test]
    fn profile_errors_preserve_wire_details() {
        let busy = transfer_error(ProfileTransferError::Busy, 7, 8);
        assert_eq!(
            (busy.transfer_id, busy.profile_hash, busy.status),
            (7, 8, ProfileResultStatus::Busy)
        );
        assert_eq!(
            transfer_error(ProfileTransferError::InvalidLength, 7, 0).status,
            ProfileResultStatus::InvalidImage
        );
        let failure = stored_result(busy, Err(ProfileStoreError::ReadBackMismatch), |_: ()| 0);
        assert_eq!(failure.status, ProfileResultStatus::StorageError);
        assert_eq!(
            failure.reject_reason,
            MirrorRejectReason::StorageFailure as u8
        );
        assert_eq!(failure.detail, 6);
    }
}
