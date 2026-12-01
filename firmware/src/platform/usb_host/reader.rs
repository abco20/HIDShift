use super::{
    FirmwareBusHandle, HOST_STATE, MAX_ACTIVE_USB_INTERFACES, MAX_REPORT_EVENTS, MAX_REPORT_FIELDS,
    REPORT_BUF_LEN,
};
use crate::platform::usb_transport::UsbHidReader;
use core::sync::atomic::{AtomicU32, Ordering};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_usb_host::class::hid::HidError;
use embassy_usb_synopsys_otg::host::on_host_interrupt;
use esp_hal::otg_fs::Usb;
use esp_synopsys_usb_otg::UsbPeripheral;
use hidshift::ids::{DeviceId, InterfaceId};

pub(super) struct UsbReaderFailure {
    pub(super) device_id: DeviceId,
    pub(super) interface_id: InterfaceId,
    pub(super) error: HidError,
}

pub(super) static USB_READER_FAILURES: Channel<
    CriticalSectionRawMutex,
    UsbReaderFailure,
    MAX_ACTIVE_USB_INTERFACES,
> = Channel::new();

static READER_GENERATIONS: [AtomicU32; MAX_ACTIVE_USB_INTERFACES] =
    [const { AtomicU32::new(0) }; MAX_ACTIVE_USB_INTERFACES];

#[derive(Clone, Copy)]
pub(crate) struct ReaderGeneration {
    slot: u8,
    generation: u32,
}

impl ReaderGeneration {
    pub(super) fn attach(slot: usize) -> Self {
        Self {
            slot: slot as u8,
            generation: READER_GENERATIONS[slot]
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1),
        }
    }

    pub(super) fn detach(slot: usize) {
        READER_GENERATIONS[slot].fetch_add(1, Ordering::Release);
    }

    #[inline]
    pub(crate) fn is_current(self) -> bool {
        READER_GENERATIONS[usize::from(self.slot)].load(Ordering::Acquire) == self.generation
    }
}

pub(super) struct UsbInputDecoder {
    pub(super) reader: ReaderGeneration,
    pub(super) endpoint: u8,
    pub(super) descriptor: hidshift::usb_hid::report::HidReportDescriptor<MAX_REPORT_FIELDS>,
}

#[embassy_executor::task(pool_size = 5)]
pub(super) async fn usb_interface_reader_task(
    mut pipe: UsbHidReader<'static, FirmwareBusHandle<'static>>,
    device_id: DeviceId,
    interface_id: InterfaceId,
    decoder: UsbInputDecoder,
) {
    let mut bytes = [0u8; REPORT_BUF_LEN];
    let mut sequence = 0u16;
    loop {
        let result = pipe.read(&mut bytes).await;
        if !decoder.reader.is_current() {
            return;
        }
        let len = match result {
            Ok(len) => len,
            Err(error) => {
                USB_READER_FAILURES
                    .send(UsbReaderFailure {
                        device_id,
                        interface_id,
                        error,
                    })
                    .await;
                return;
            }
        };
        sequence = sequence.wrapping_add(1).max(1);
        if let Some(input) = decoder.decode(device_id, interface_id, sequence, &bytes[..len]) {
            crate::runtime_task::REALTIME.send(input).await;
        }
    }
}

impl UsbInputDecoder {
    fn decode(
        &self,
        device_id: DeviceId,
        interface_id: InterfaceId,
        sequence: u16,
        bytes: &[u8],
    ) -> Option<crate::runtime_task::Input> {
        let report =
            hidshift::interchip::RawEndpointReport::new(self.endpoint, sequence, bytes).ok()?;
        let standard = hidshift::usb_hid::frame::decode_standard_input_frame::<
            MAX_REPORT_FIELDS,
            MAX_REPORT_EVENTS,
        >(device_id, interface_id, &self.descriptor, bytes)
        .ok();
        let report_id = if self.descriptor.has_report_ids {
            bytes.first().copied().map(hidshift::ReportId)
        } else {
            None
        };
        Some(crate::runtime_task::Input::usb(
            hidshift::runtime::message::RealtimeInput::RawEndpoint {
                device_id,
                interface_id,
                report_id,
                report,
                standard,
            },
            self.reader,
        ))
    }
}

#[esp_hal::handler(priority = esp_hal::interrupt::Priority::max())]
pub(super) fn usb_interrupt_handler() {
    let regs = unsafe {
        embassy_usb_synopsys_otg::otg_v1::Otg::from_ptr(
            <Usb<'static> as UsbPeripheral>::REGISTERS.cast_mut(),
        )
    };
    unsafe { on_host_interrupt(regs, &HOST_STATE.as_host_state()) };
}
