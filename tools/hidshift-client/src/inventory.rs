use hidshift::{
    ids::{HOST_SLOT_MIN, HostId},
    input_profile::InputProfileId,
    management::{ManagementOutputTargetStatus, ManagementStatus, ManagementUsbDevice},
};

pub fn host_index(host: HostId) -> Option<usize> {
    host.validated()
        .ok()
        .map(|slot| usize::from(slot.get() - HOST_SLOT_MIN))
}

/// Yields the slot index and whether its registration changed. A connection
/// change invalidates timing, and a registration change also invalidates
/// the host's identity and destination settings.
pub fn changed_host_slots(
    previous: &ManagementStatus,
    current: &ManagementStatus,
) -> impl Iterator<Item = (usize, bool)> {
    previous
        .hosts
        .iter()
        .zip(&current.hosts)
        .enumerate()
        .filter_map(|(index, (old, new))| {
            let registration_changed = old.known != new.known;
            (registration_changed || old.connected != new.connected)
                .then_some((index, registration_changed))
        })
}

pub fn mirror_inventory_changed(
    previous: ManagementOutputTargetStatus,
    current: ManagementOutputTargetStatus,
) -> bool {
    previous.mirror_configured != current.mirror_configured
        || previous.effective_presentation != current.effective_presentation
        || (current.mirror_configured && previous.operation_id != current.operation_id)
}

/// Firmware can recycle the profile ID of an unplugged device.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UsbInputIdentity {
    pub profile: InputProfileId,
    pub device_id: u8,
    pub vendor_id: u16,
    pub product_id: u16,
}

impl From<ManagementUsbDevice> for UsbInputIdentity {
    fn from(device: ManagementUsbDevice) -> Self {
        Self {
            profile: device.input_profile_id,
            device_id: device.device_id,
            vendor_id: device.vendor_id,
            product_id: device.product_id,
        }
    }
}

pub(crate) fn same_usb_name_source(first: ManagementUsbDevice, page: ManagementUsbDevice) -> bool {
    UsbInputIdentity::from(first) == UsbInputIdentity::from(page) && first.name_len == page.name_len
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UsbNamePageError {
    InconsistentPage,
    InvalidChunk,
}

/// Validates page identity and cursor progress before the caller appends bytes.
pub fn usb_name_page_end(
    first: Option<ManagementUsbDevice>,
    page: ManagementUsbDevice,
    index: u8,
    offset: u8,
) -> Result<u8, UsbNamePageError> {
    if page.index != index
        || page.name_offset != offset
        || first.is_some_and(|first| !same_usb_name_source(first, page))
        || (page.name_chunk_len == 0 && offset != page.name_len)
    {
        return Err(UsbNamePageError::InconsistentPage);
    }
    offset
        .checked_add(page.name_chunk_len)
        .filter(|end| {
            *end <= page.name_len && usize::from(page.name_chunk_len) <= page.name_chunk.len()
        })
        .ok_or(UsbNamePageError::InvalidChunk)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_name_chunks_cannot_mix_devices_after_index_reuse() {
        let device = ManagementUsbDevice {
            index: 1,
            device_id: 2,
            flags: 1,
            vendor_id: 4,
            product_id: 5,
            input_profile_id: InputProfileId::new(1).unwrap(),
            name_len: 4,
            name_offset: 0,
            name_chunk_len: 2,
            name_chunk: Default::default(),
        };
        assert_eq!(usb_name_page_end(None, device, 1, 0), Ok(2));
        let second = ManagementUsbDevice {
            name_offset: 2,
            ..device
        };
        assert_eq!(usb_name_page_end(Some(device), second, 1, 2), Ok(4));
        assert!(usb_name_page_end(Some(device), second, 1, 0).is_err());
        let replacement = ManagementUsbDevice {
            device_id: 3,
            ..second
        };
        assert!(usb_name_page_end(Some(device), replacement, 1, 2).is_err());
    }
}
