use embassy_time::{Duration, Timer, with_timeout};
use embassy_usb::control::Request;
use embassy_usb_driver::host::{
    HostError, PipeError, SplitInfo, SplitSpeed, UsbHostAllocator, UsbPipe, pipe,
};
use embassy_usb_driver::{Direction, EndpointInfo, EndpointType, Speed};
use embassy_usb_host::control::{ControlType, Recipient, RequestType, SetupPacket};
use embassy_usb_host::descriptor::{ConfigurationDescriptor, USBDescriptor};
use embassy_usb_host::handler::{EnumerationInfo, RegisterError};
use embassy_usb_host::{BusHandle, BusRoute, EnumerationError};

const HUB_CLASS: u8 = 0x09;
const HUB_DESCRIPTOR_TYPE: u8 = 0x29;
const PORT_POWER: u16 = 8;
const PORT_RESET: u16 = 4;
const PORT_CONNECTED: u16 = 1 << 0;
const PORT_LOW_SPEED: u16 = 1 << 9;
const PORT_HIGH_SPEED: u16 = 1 << 10;
const C_PORT_CONNECTION: u16 = 16;
const C_PORT_RESET: u16 = 20;
const CHANGE_CONNECTION: u16 = 1 << 0;
const HUB_CONTROL_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Eq, PartialEq)]
pub(super) enum HubEvent {
    DeviceDetected { port: u8 },
    DeviceRemoved { port: u8 },
}

pub(super) struct Hub<'d, A: UsbHostAllocator<'d>, const MAX_PORTS: usize> {
    bus: BusHandle<'d, A>,
    control: A::Pipe<pipe::Control, pipe::InOut>,
    interrupt: A::Pipe<pipe::Interrupt, pipe::In>,
    info: EnumerationInfo,
    port_count: u8,
    next_initial_port: u8,
    changes: [u8; 32],
}

impl<'d, A: UsbHostAllocator<'d>, const MAX_PORTS: usize> Hub<'d, A, MAX_PORTS> {
    pub(super) async fn register(
        bus: &BusHandle<'d, A>,
        info: EnumerationInfo,
        config_bytes: &[u8],
    ) -> Result<Self, RegisterError> {
        let header = ConfigurationDescriptor::try_from_bytes(config_bytes)
            .map_err(|_| RegisterError::InvalidDescriptor)?;
        if usize::from(header.len) < ConfigurationDescriptor::SIZE
            || header.total_len < u16::from(header.len)
            || usize::from(header.total_len) != config_bytes.len()
        {
            return Err(RegisterError::InvalidDescriptor);
        }
        let config = ConfigurationDescriptor::try_from_slice(config_bytes)?;
        let endpoint: EndpointInfo = config
            .iter_interface()
            .filter(|interface| {
                interface.interface_class == HUB_CLASS && interface.alternate_setting == 0
            })
            .find_map(|interface| {
                interface
                    .iter_endpoints()
                    .find(|ep| {
                        ep.ep_type() == EndpointType::Interrupt && ep.ep_dir() == Direction::In
                    })
                    .map(EndpointInfo::from)
            })
            .ok_or(RegisterError::NoSupportedInterface)?;
        let mut control = bus.alloc_pipe::<pipe::Control, pipe::InOut>(
            info.device_address,
            &EndpointInfo {
                addr: 0.into(),
                ep_type: EndpointType::Control,
                max_packet_size: info.device_desc.max_packet_size0.into(),
                interval_ms: 0,
            },
            info.split(),
        )?;
        let mut descriptor = [0; 7];
        let request =
            SetupPacket::get_descriptor(true, HUB_DESCRIPTOR_TYPE, 0, descriptor.len() as u16);
        let len = with_timeout(
            HUB_CONTROL_TIMEOUT,
            control.control_in(&request.to_bytes(), &mut descriptor),
        )
        .await
        .map_err(|_| HostError::PipeError(PipeError::Timeout))?
        .map_err(HostError::from)?;
        let port_count = descriptor[2];
        if len != descriptor.len() || descriptor[1] != HUB_DESCRIPTOR_TYPE || port_count == 0 {
            return Err(RegisterError::InvalidDescriptor);
        }

        let interrupt = bus.alloc_pipe::<pipe::Interrupt, pipe::In>(
            info.device_address,
            &endpoint,
            info.split(),
        )?;
        let mut hub = Self {
            bus: bus.clone(),
            control,
            interrupt,
            info,
            port_count,
            next_initial_port: 0,
            changes: [0; 32],
        };
        for port in 1..=port_count {
            hub.feature(Recipient::Other, port, PORT_POWER, true)
                .await?;
        }
        Timer::after_millis(u64::from(descriptor[5]) * 2).await;
        Ok(hub)
    }

    pub(super) async fn wait_for_event(&mut self) -> Result<HubEvent, HostError> {
        loop {
            if usize::from(self.next_initial_port) < MAX_PORTS
                && self.next_initial_port < self.port_count
            {
                let port = self.next_initial_port;
                let (status, _) = self.take_port_status(port + 1).await?;
                self.next_initial_port += 1;
                if status & PORT_CONNECTED != 0 {
                    return Ok(HubEvent::DeviceDetected { port });
                }
                continue;
            }
            let Some(index) = take_change(&mut self.changes) else {
                let bitmap_len = usize::from(self.port_count) / 8 + 1;
                let mut bitmap = [0; 32];
                let received = self.interrupt.request_in(&mut bitmap[..bitmap_len]).await?;
                let valid = received.min(bitmap_len);
                self.changes[..valid].copy_from_slice(&bitmap[..valid]);
                continue;
            };
            if index == 0 {
                let (_, changes) = self.status(Recipient::Device, 0).await?;
                for feature in 0..2 {
                    if changes & (1 << feature) != 0 {
                        self.feature(Recipient::Device, 0, feature, false).await?;
                    }
                }
                continue;
            }
            if index > self.port_count {
                continue;
            }
            let (status, changes) = self.take_port_status(index).await?;
            let port = index - 1;
            if usize::from(port) < MAX_PORTS && changes & CHANGE_CONNECTION != 0 {
                return Ok(if status & PORT_CONNECTED != 0 {
                    HubEvent::DeviceDetected { port }
                } else {
                    HubEvent::DeviceRemoved { port }
                });
            }
        }
    }

    pub(super) async fn enumerate_port(
        &mut self,
        config: &mut [u8],
        port: u8,
    ) -> Result<(EnumerationInfo, usize), EnumerationError> {
        let index = port + 1;
        self.feature(Recipient::Other, index, PORT_RESET, true)
            .await?;
        Timer::after_millis(50).await;
        self.feature(Recipient::Other, index, C_PORT_RESET, false)
            .await?;
        let (status, _) = self.status(Recipient::Other, index).await?;
        if status & PORT_CONNECTED == 0 {
            return Err(PipeError::Disconnected.into());
        }
        let speed = match status {
            status if status & PORT_LOW_SPEED != 0 => Speed::Low,
            status if status & PORT_HIGH_SPEED != 0 => Speed::High,
            _ => Speed::Full,
        };
        let route = match (self.info.speed(), speed) {
            (Speed::Full | Speed::High, Speed::Low) => BusRoute::Translated(SplitInfo::new(
                self.info.device_address,
                index,
                SplitSpeed::Low,
            )),
            (Speed::High, Speed::Full) => BusRoute::Translated(SplitInfo::new(
                self.info.device_address,
                index,
                SplitSpeed::Full,
            )),
            _ => BusRoute::Direct(speed),
        };
        self.bus.enumerate(route, config).await
    }

    async fn take_port_status(&mut self, index: u8) -> Result<(u16, u16), HostError> {
        let result = self.status(Recipient::Other, index).await?;
        // Keep C_PORT_CONNECTION latched until the other change bits have been
        // acknowledged, so a failed request cannot hide the attach/detach.
        for bit in [1, 2, 3, 4, 0] {
            if result.1 & (1 << bit) != 0 {
                self.feature(Recipient::Other, index, C_PORT_CONNECTION + bit, false)
                    .await?;
            }
        }
        Ok(result)
    }

    async fn status(&mut self, recipient: Recipient, index: u8) -> Result<(u16, u16), HostError> {
        let setup = SetupPacket {
            request_type: RequestType {
                direction: Direction::In,
                control_type: ControlType::Class,
                recipient,
            },
            request: Request::GET_STATUS,
            value: 0,
            index: index.into(),
            length: 4,
        };
        let mut bytes = [0; 4];
        let count = with_timeout(
            HUB_CONTROL_TIMEOUT,
            self.control.control_in(&setup.to_bytes(), &mut bytes),
        )
        .await
        .map_err(|_| PipeError::Timeout)??;
        if count != bytes.len() {
            return Err(HostError::RequestFailed);
        }
        let [s0, s1, c0, c1] = bytes;
        Ok((u16::from_le_bytes([s0, s1]), u16::from_le_bytes([c0, c1])))
    }

    async fn feature(
        &mut self,
        recipient: Recipient,
        index: u8,
        value: u16,
        set: bool,
    ) -> Result<(), HostError> {
        let setup = SetupPacket {
            request_type: RequestType {
                direction: Direction::Out,
                control_type: ControlType::Class,
                recipient,
            },
            request: if set {
                Request::SET_FEATURE
            } else {
                Request::CLEAR_FEATURE
            },
            value,
            index: index.into(),
            length: 0,
        };
        with_timeout(
            HUB_CONTROL_TIMEOUT,
            self.control.control_out(&setup.to_bytes(), &[]),
        )
        .await
        .map_err(|_| PipeError::Timeout)??;
        Ok(())
    }
}

fn take_change(bitmap: &mut [u8; 32]) -> Option<u8> {
    let (index, byte) = bitmap
        .iter_mut()
        .enumerate()
        .find(|(_, byte)| **byte != 0)?;
    let bit = byte.trailing_zeros();
    *byte &= !(1 << bit);
    Some((index * 8 + bit as usize) as u8)
}
