use crate::{
    now_ms,
    profile_store::DeviceProfileStore,
    usb_service::{UsbService, restart_presentation},
};
use esp_hal::{Blocking, uart::Uart};
use hidshift::interchip::device::dispatch::{
    DeviceAction, peer_timed_out, storage_error, stored_result, transfer_error,
};
use hidshift::interchip::{
    DeviceLink, DeviceLinkEvent, DeviceUpdateMode, LINK_FRAME_CAPACITY, LinkFrameParser,
    ProfileCommitCache, ProfileResult, ProfileResultStatus, ProfileTransferCommand,
    ProfileTransferReceiver, UsbState,
};
use usb_device::bus::UsbBus;

pub struct UartLink {
    uart: Uart<'static, Blocking>,
    pub protocol: DeviceLink,
    last_peer_ms: u64,
    parser: LinkFrameParser,
    rx: [u8; LINK_FRAME_CAPACITY],
    tx: heapless::Vec<u8, LINK_FRAME_CAPACITY>,
    tx_offset: usize,
    profiles: Profiles,
    update: Option<(DeviceUpdateMode, u64)>,
}

impl UartLink {
    pub fn new(
        uart: Uart<'static, Blocking>,
        session_id: u32,
        state: UsbState,
        store: Option<DeviceProfileStore>,
        receiver: ProfileTransferReceiver<'static>,
    ) -> Self {
        let protocol = if store.is_some() {
            DeviceLink::new_with_profile_storage(session_id, state, state.active_profile_hash)
        } else {
            DeviceLink::new(session_id, state)
        };
        Self {
            uart,
            protocol,
            last_peer_ms: now_ms(),
            parser: LinkFrameParser::default(),
            rx: [0; LINK_FRAME_CAPACITY],
            tx: heapless::Vec::new(),
            tx_offset: 0,
            profiles: Profiles {
                store,
                receiver,
                pending: None,
                cache: ProfileCommitCache::new(),
            },
            update: None,
        }
    }

    #[inline(always)]
    pub fn receive<B: UsbBus>(&mut self, usb: &mut UsbService<'_, B>) {
        let link = &mut self.protocol;
        let parser = &mut self.parser;
        let rx = &mut self.rx;
        let length = match self.uart.read_buffered(rx) {
            Ok(length) => length,
            Err(_) => {
                parser.discard_until_delimiter();
                0
            }
        };
        for frame in rx[..length]
            .iter()
            .filter_map(|&byte| parser.push(byte))
            .flatten()
        {
            let received_ms = now_ms();
            let mut events = heapless::Vec::<DeviceLinkEvent, 4>::new();
            let previous_session = link.host_session();
            link.handle_frame_with_capacity(
                &frame,
                received_ms,
                &mut events,
                usb.standard_input_capacity(),
            );
            if link.host_session() != previous_session {
                self.profiles.receiver.cancel();
                self.profiles.pending = None;
            }
            for event in events {
                if self.update.is_some() {
                    break;
                }

                if let DeviceLinkEvent::ActivateProfile(activate) = event {
                    log::info!(
                        "device-presentation: activate op={} hash={:08x}",
                        activate.operation_id,
                        activate.profile_hash
                    );
                }
                let state = usb.state();
                match event.action(state.fallback_active, state.active_profile_hash) {
                    DeviceAction::Update(mode) => {
                        // Leave time for the reliable ACK before detaching.
                        self.update = Some((mode, received_ms + 20));
                    }
                    DeviceAction::Transfer(command) => self.profiles.transfer(command),
                    DeviceAction::LookupProfile(hash) => {
                        if self
                            .profiles
                            .store
                            .as_mut()
                            .and_then(|store| store.find(hash).ok().flatten())
                            .is_some()
                        {
                            usb.restart(Some(hash));
                        }
                    }
                    DeviceAction::RestartFallback => usb.restart(None),
                    DeviceAction::Usb(event) => usb.enqueue(event, received_ms),
                    DeviceAction::Ignore => {}
                }
            }
            // Synchronous local flash work can outlast the peer timeout.
            if link.is_peer_frame(&frame) {
                self.last_peer_ms = now_ms();
            }
        }
    }

    #[inline(always)]
    pub fn transmit(&mut self) -> Option<DeviceUpdateMode> {
        let link = &mut self.protocol;
        let now_ms = now_ms();
        if peer_timed_out(now_ms, self.last_peer_ms) {
            log::warn!("device-link: peer lost; restarting in fallback");
            restart_presentation();
        }
        if let Some(result) = self.profiles.pending
            && link.queue_profile_result(result, now_ms)
        {
            self.profiles.pending = None;
        }
        if self.tx_offset == self.tx.len()
            && let Some(frame) = link.next_frame(now_ms)
            && let Ok(bytes) = frame.encode()
        {
            self.tx = bytes;
            self.tx_offset = 0;
        }
        if self.tx_offset < self.tx.len()
            && self.uart.write_ready()
            && let Ok(written) = self.uart.write(&self.tx[self.tx_offset..])
        {
            self.tx_offset += written;
        }

        self.update
            .filter(|&(_, deadline)| now_ms >= deadline)
            .map(|(mode, _)| mode)
    }
}

struct Profiles {
    store: Option<DeviceProfileStore>,
    receiver: ProfileTransferReceiver<'static>,
    pending: Option<ProfileResult>,
    cache: ProfileCommitCache,
}

impl Profiles {
    // Keep infrequent flash and profile validation work out of the IRAM loop.
    #[inline(never)]
    fn transfer(&mut self, command: ProfileTransferCommand) {
        match command {
            ProfileTransferCommand::Begin(begin) => {
                self.cache.clear();
                if self.store.is_none() {
                    self.pending = Some(storage_error(begin.transfer_id, begin.profile_hash, 0));
                } else if let Err(error) = self.receiver.begin(begin) {
                    self.pending =
                        Some(transfer_error(error, begin.transfer_id, begin.profile_hash));
                }
            }
            ProfileTransferCommand::Chunk(chunk) => {
                if let Err(error) = self.receiver.chunk(chunk.as_borrowed()) {
                    self.pending = Some(transfer_error(error, chunk.transfer_id(), 0));
                }
            }
            ProfileTransferCommand::Commit { transfer_id } => self.commit(transfer_id),
        }
    }

    fn commit(&mut self, transfer_id: u32) {
        if let Some(result) = self.cache.replay(transfer_id) {
            self.pending = Some(result);
            log::info!(
                "device-profile: replaying transfer={} status={} reason={}",
                result.transfer_id,
                result.status as u8,
                result.reject_reason
            );
            return;
        }
        let mut result = self.receiver.commit(transfer_id);
        if result.status == ProfileResultStatus::Accepted {
            result = match (self.store.as_mut(), self.receiver.committed()) {
                (Some(store), Some((metadata, image))) => stored_result(
                    result,
                    store.commit(image, metadata.profile_hash),
                    |error| error as u16,
                ),
                _ => storage_error(transfer_id, result.profile_hash, 0),
            };
            self.receiver.clear_committed();
        }
        self.cache.record(result);
        self.pending = Some(result);
        log::info!(
            "device-profile: transfer={} status={} reason={}",
            result.transfer_id,
            result.status as u8,
            result.reject_reason
        );
    }
}
