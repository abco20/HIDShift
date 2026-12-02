use embassy_time::{Duration, Instant, Timer, with_timeout};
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
const PORT_ENABLE: u16 = 1;
const PORT_POWER: u16 = 8;
const PORT_RESET: u16 = 4;
const PORT_CONNECTED: u16 = 1 << 0;
const PORT_ENABLED: u16 = 1 << 1;
const PORT_OVERCURRENT: u16 = 1 << 3;
const PORT_RESETTING: u16 = 1 << 4;
const PORT_POWERED: u16 = 1 << 8;
const PORT_LOW_SPEED: u16 = 1 << 9;
const PORT_HIGH_SPEED: u16 = 1 << 10;
const C_PORT_CONNECTION: u16 = 16;
const C_PORT_ENABLE: u16 = 17;
const C_PORT_RESET: u16 = 20;
const CHANGE_CONNECTION: u16 = 1 << 0;
const CHANGE_ENABLE: u16 = 1 << 1;
const CHANGE_OVERCURRENT: u16 = 1 << 3;
const CHANGE_RESET: u16 = 1 << 4;
const HUB_OVERCURRENT: u16 = 1 << 1;
const HUB_CONTROL_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_POLL_ERRORS: u8 = 3;
const MAX_ENUMERATION_ATTEMPTS: usize = 4;
const ENUMERATION_TIMEOUT: Duration = Duration::from_secs(5);
const DEBOUNCE_INTERVAL: Duration = Duration::from_millis(25);
const DEBOUNCE_STABLE: Duration = Duration::from_millis(100);
const DEBOUNCE_TIMEOUT: Duration = Duration::from_millis(1_500);
const PORT_RESET_TIMEOUT: Duration = Duration::from_millis(150);
const PORT_RESET_RECOVERY: Duration = Duration::from_millis(10);

#[derive(Debug, Eq, PartialEq)]
pub(super) enum HubEvent {
    DeviceDetected { port: u8 },
    DeviceRemoved { port: u8 },
}

#[derive(Debug)]
pub(super) enum HubPollError {
    Disconnected,
    Retry(HostError),
    Recover(HostError),
}

#[derive(Debug)]
pub(super) enum HubChildError {
    Enumeration(EnumerationError),
    Isolation(HostError),
}

pub(super) struct Hub<'d, A: UsbHostAllocator<'d>, const MAX_PORTS: usize> {
    bus: BusHandle<'d, A>,
    control: A::Pipe<pipe::Control, pipe::InOut>,
    interrupt: A::Pipe<pipe::Interrupt, pipe::In>,
    info: EnumerationInfo,
    port_count: u8,
    next_initial_port: u8,
    changes: [u8; 32],
    overcurrent_ports: [u8; 32],
    hub_overcurrent: bool,
    power_on_delay: Duration,
    interrupt_address: u8,
    poll_errors: u8,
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
            overcurrent_ports: [0; 32],
            hub_overcurrent: false,
            power_on_delay: Duration::from_millis(u64::from(descriptor[5]) * 2),
            interrupt_address: endpoint.addr.into(),
            poll_errors: 0,
        };
        for port in 1..=port_count {
            hub.feature(Recipient::Other, port, PORT_POWER, true)
                .await?;
        }
        Timer::after(hub.power_on_delay).await;
        Ok(hub)
    }

    pub(super) async fn wait_for_event(&mut self) -> Result<HubEvent, HubPollError> {
        match self.next_event().await {
            Ok(event) => Ok(event),
            Err(HostError::PipeError(PipeError::Disconnected)) => Err(HubPollError::Disconnected),
            Err(error) => {
                self.poll_errors = self.poll_errors.saturating_add(1);
                Err(if self.poll_errors >= MAX_POLL_ERRORS {
                    HubPollError::Recover(error)
                } else {
                    HubPollError::Retry(error)
                })
            }
        }
    }

    async fn next_event(&mut self) -> Result<HubEvent, HostError> {
        loop {
            if usize::from(self.next_initial_port) < MAX_PORTS
                && self.next_initial_port < self.port_count
            {
                let index = self.next_initial_port + 1;
                let event = self.port_event(index, true).await?;
                self.next_initial_port += 1;
                self.poll_errors = 0;
                if let Some(event) = event {
                    return Ok(event);
                }
                continue;
            }

            let Some(index) = first_change(&self.changes) else {
                self.read_changes().await?;
                continue;
            };
            let event = match index {
                0 => {
                    self.update_hub_status().await?;
                    None
                }
                index if index <= self.port_count => self.port_event(index, false).await?,
                _ => None,
            };
            // Keep the bit queued if reading status or recovering power fails.
            set_bit(&mut self.changes, index, false);
            self.poll_errors = 0;
            if let Some(event) = event {
                return Ok(event);
            }
        }
    }

    async fn read_changes(&mut self) -> Result<(), HostError> {
        let bitmap_len = usize::from(self.port_count) / 8 + 1;
        let mut bitmap = [0; 32];
        let received = match self.interrupt.request_in(&mut bitmap[..bitmap_len]).await {
            Ok(received) => received,
            Err(PipeError::Stall) => {
                self.control_feature(
                    ControlType::Standard,
                    Recipient::Endpoint,
                    self.interrupt_address,
                    0, // ENDPOINT_HALT
                    false,
                )
                .await?;
                self.interrupt.reset_data_toggle();
                return Err(PipeError::Stall.into());
            }
            Err(error) => return Err(error.into()),
        };
        let valid = received.min(bitmap_len);
        self.changes[..valid].copy_from_slice(&bitmap[..valid]);
        if first_change(&self.changes).is_none() {
            self.poll_errors = 0;
        }
        Ok(())
    }

    async fn update_hub_status(&mut self) -> Result<(), HostError> {
        let (status, changes) = self.status(Recipient::Device, 0).await?;
        for feature in 0..2 {
            if changes & (1 << feature) != 0 {
                self.feature(Recipient::Device, 0, feature, false).await?;
            }
        }
        let overcurrent = status & HUB_OVERCURRENT != 0;
        if self.hub_overcurrent != overcurrent {
            self.hub_overcurrent = overcurrent;
            // Global overcurrent can remove power from every downstream port.
            for index in 1..=self.port_count {
                set_bit(&mut self.changes, index, true);
            }
        }
        Ok(())
    }

    async fn port_event(
        &mut self,
        index: u8,
        initial: bool,
    ) -> Result<Option<HubEvent>, HostError> {
        let (mut status, changes) = self.take_port_status(index).await?;
        let port = index - 1;
        let tracked = usize::from(port) < MAX_PORTS;
        if self.hub_overcurrent || status & PORT_OVERCURRENT != 0 {
            set_bit(&mut self.overcurrent_ports, index, true);
            if status & PORT_POWERED != 0 {
                self.feature(Recipient::Other, index, PORT_POWER, false)
                    .await?;
            }
            return Ok(tracked.then_some(HubEvent::DeviceRemoved { port }));
        }
        let repower = bit_is_set(&self.overcurrent_ports, index);
        if repower {
            // Retain the recovery state if SET_FEATURE or the status read fails.
            set_bit(&mut self.overcurrent_ports, index, true);
            self.feature(Recipient::Other, index, PORT_POWER, true)
                .await?;
            Timer::after(self.power_on_delay).await;
            (status, _) = self.status(Recipient::Other, index).await?;
            if status & PORT_OVERCURRENT != 0 {
                return Ok(tracked.then_some(HubEvent::DeviceRemoved { port }));
            }
            set_bit(&mut self.overcurrent_ports, index, false);
        }
        if !tracked {
            return Ok(None);
        }
        if status & PORT_CONNECTED == 0 {
            return Ok((!initial && changes & CHANGE_CONNECTION != 0)
                .then_some(HubEvent::DeviceRemoved { port }));
        }
        let needs_reset = changes & CHANGE_ENABLE != 0 && status & PORT_ENABLED == 0;
        Ok(
            (initial || repower || changes & CHANGE_CONNECTION != 0 || needs_reset)
                .then_some(HubEvent::DeviceDetected { port }),
        )
    }

    pub(super) async fn isolate_port(&mut self, port: u8) -> Result<(), HostError> {
        let index = port + 1;
        self.feature(Recipient::Other, index, PORT_ENABLE, false)
            .await?;
        self.feature(Recipient::Other, index, C_PORT_ENABLE, false)
            .await?;
        let (status, _) = self.status(Recipient::Other, index).await?;
        if status & PORT_ENABLED != 0 {
            return Err(HostError::RequestFailed);
        }
        Ok(())
    }

    async fn debounce(&mut self, index: u8) -> Result<(), HostError> {
        let mut stable_since = Instant::now();
        with_timeout(DEBOUNCE_TIMEOUT, async {
            loop {
                let (status, changes) = self.status(Recipient::Other, index).await?;
                connected_without_overcurrent(status)?;
                if changes & CHANGE_CONNECTION != 0 {
                    self.feature(Recipient::Other, index, C_PORT_CONNECTION, false)
                        .await?;
                    stable_since = Instant::now();
                } else if stable_since.elapsed() >= DEBOUNCE_STABLE {
                    return Ok(());
                }
                Timer::after(DEBOUNCE_INTERVAL).await;
            }
        })
        .await
        .map_err(|_| PipeError::Timeout)?
    }

    pub(super) async fn enumerate_port_with_retries(
        &mut self,
        config: &mut [u8],
        port: u8,
    ) -> Result<(EnumerationInfo, usize), HubChildError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let error =
                match with_timeout(ENUMERATION_TIMEOUT, self.enumerate_port(config, port)).await {
                    Ok(Ok(result)) => return Ok(result),
                    Ok(Err(error @ EnumerationError::Transfer(PipeError::Disconnected))) => {
                        return Err(HubChildError::Enumeration(error));
                    }
                    Ok(Err(error)) => error,
                    Err(_) => EnumerationError::Transfer(PipeError::Timeout),
                };

            // SET_ADDRESS may have succeeded. Prevent replies at the address
            // returned to the bus pool until the next reset on this port.
            self.isolate_port(port)
                .await
                .map_err(HubChildError::Isolation)?;
            if attempt == MAX_ENUMERATION_ATTEMPTS {
                return Err(HubChildError::Enumeration(error));
            }
            Timer::after_millis(100).await;
        }
    }

    async fn enumerate_port(
        &mut self,
        config: &mut [u8],
        port: u8,
    ) -> Result<(EnumerationInfo, usize), EnumerationError> {
        let index = port + 1;
        self.debounce(index).await?;
        let (_, changes) = self.status(Recipient::Other, index).await?;
        if changes & CHANGE_RESET != 0 {
            self.feature(Recipient::Other, index, C_PORT_RESET, false)
                .await?;
        }
        self.feature(Recipient::Other, index, PORT_RESET, true)
            .await?;
        with_timeout(PORT_RESET_TIMEOUT, async {
            loop {
                let (status, changes) = self.status(Recipient::Other, index).await?;
                connected_without_overcurrent(status)?;
                if status & PORT_RESETTING == 0 && changes & CHANGE_RESET != 0 {
                    self.feature(Recipient::Other, index, C_PORT_RESET, false)
                        .await?;
                    return require_enabled(status).map_err(HostError::from);
                }
                Timer::after_millis(5).await;
            }
        })
        .await
        .map_err(|_| PipeError::Timeout)??;

        Timer::after(PORT_RESET_RECOVERY).await;
        let (status, _) = self.status(Recipient::Other, index).await?;
        connected_without_overcurrent(status)?;
        require_enabled(status)?;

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
        let result @ (status, changes) = self.status(Recipient::Other, index).await?;
        if status & PORT_OVERCURRENT != 0
            || (changes & CHANGE_OVERCURRENT != 0 && status & PORT_POWERED == 0)
        {
            set_bit(&mut self.overcurrent_ports, index, true);
        }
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
        self.control_feature(ControlType::Class, recipient, index, value, set)
            .await
    }

    async fn control_feature(
        &mut self,
        control_type: ControlType,
        recipient: Recipient,
        index: u8,
        value: u16,
        set: bool,
    ) -> Result<(), HostError> {
        let setup = SetupPacket {
            request_type: RequestType {
                direction: Direction::Out,
                control_type,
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

fn connected_without_overcurrent(status: u16) -> Result<(), PipeError> {
    if status & (PORT_CONNECTED | PORT_OVERCURRENT) == PORT_CONNECTED {
        Ok(())
    } else {
        Err(PipeError::Disconnected)
    }
}

fn require_enabled(status: u16) -> Result<(), PipeError> {
    if status & PORT_ENABLED != 0 {
        Ok(())
    } else {
        Err(PipeError::BadResponse)
    }
}

fn first_change(bitmap: &[u8; 32]) -> Option<u8> {
    let (index, byte) = bitmap.iter().enumerate().find(|(_, byte)| **byte != 0)?;
    Some((index * 8 + byte.trailing_zeros() as usize) as u8)
}

fn bit_is_set(bitmap: &[u8; 32], index: u8) -> bool {
    bitmap[usize::from(index / 8)] & (1 << (index % 8)) != 0
}

fn set_bit(bitmap: &mut [u8; 32], index: u8, value: bool) {
    let byte = &mut bitmap[usize::from(index / 8)];
    let mask = 1 << (index % 8);
    if value {
        *byte |= mask;
    } else {
        *byte &= !mask;
    }
}
