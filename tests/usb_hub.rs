use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use embassy_usb_driver::host::{
    DeviceEvent, HostError, PipeError, SplitInfo, SplitSpeed, TimeoutConfig, UsbHostAllocator,
    UsbHostController, UsbPipe, pipe,
};
use embassy_usb_driver::{EndpointInfo, Speed};
use embassy_usb_host::descriptor::{DeviceDescriptor, USBDescriptor};
use embassy_usb_host::handler::EnumerationInfo;
use embassy_usb_host::{BusRoute, BusState, bus};

#[path = "../firmware/src/platform/usb_host/hub.rs"]
mod hub;

use hub::{Hub, HubEvent};

const CONFIG: [u8; 25] = [
    9, 2, 25, 0, 1, 1, 0, 0xe0, 0, // configuration
    9, 4, 0, 0, 1, 9, 0, 0, 0, // hub interface
    7, 5, 0x81, 3, 1, 0, 12, // status change endpoint
];
const MOUSE_CONFIG: [u8; 25] = [
    9, 2, 25, 0, 1, 1, 0, 0x80, 25, 9, 4, 0, 0, 1, 3, 1, 2, 0, 7, 5, 0x81, 3, 8, 0, 10,
];
const MOUSE_DESCRIPTOR: [u8; 18] = [
    18, 1, 0, 2, 0, 0, 0, 8, 0x6d, 0x04, 0x47, 0xc5, 0, 0, 0, 0, 0, 1,
];

#[derive(Default)]
struct HubState {
    interrupts: VecDeque<Result<u8, PipeError>>,
    ports: [[u16; 2]; 2],
    hub_status: [u16; 2],
    port_features: Vec<(u8, u8, u8)>,
    never_enable: bool,
    ignore_disable: bool,
    block_at: Option<u8>,
    stall_full_config: bool,
    addresses: Vec<u8>,
    halt_clears: usize,
}

#[derive(Clone, Default)]
struct MockHub(Rc<RefCell<HubState>>);

impl<'d> UsbHostController<'d> for MockHub {
    type Allocator = Self;

    fn allocator(&self) -> Self {
        self.clone()
    }

    async fn wait_for_device_event(&mut self) -> DeviceEvent {
        unreachable!()
    }

    async fn bus_reset(&mut self) {
        unreachable!()
    }
}

impl<'d> UsbHostAllocator<'d> for MockHub {
    type Pipe<T: pipe::Type, D: pipe::Direction> = Self;

    fn alloc_pipe<T: pipe::Type, D: pipe::Direction>(
        &self,
        _addr: u8,
        _endpoint: &EndpointInfo,
        _split: Option<SplitInfo>,
    ) -> Result<Self, HostError> {
        Ok(self.clone())
    }
}

impl<T: pipe::Type, D: pipe::Direction> UsbPipe<T, D> for MockHub {
    async fn control_in(&mut self, setup: &[u8; 8], buf: &mut [u8]) -> Result<usize, PipeError> {
        let block = self.0.borrow().block_at == Some(setup[3]);
        if setup[0] == 0x80 && setup[1] == 6 {
            if setup[3] == 2 && buf.len() > 9 && self.0.borrow().stall_full_config {
                return Err(PipeError::Stall);
            }
            if block {
                std::future::pending::<()>().await;
            }
        }
        let mut port_status = [0; 4];
        let reply: &[u8] = match (setup[0], setup[1], setup[3]) {
            (0x80, 6, 1) => &MOUSE_DESCRIPTOR,
            (0x80, 6, 2) => &MOUSE_CONFIG,
            (0xa0, 6, 0x29) => &[9, 0x29, 2, 1, 0, 0, 0, 0, 0xff],
            (0xa0, 0, _) => {
                let [status, change] = self.0.borrow().hub_status;
                port_status[..2].copy_from_slice(&status.to_le_bytes());
                port_status[2..].copy_from_slice(&change.to_le_bytes());
                &port_status
            }
            (0xa3, 0, _) => {
                let [status, change] = self.0.borrow().ports[usize::from(setup[4] - 1)];
                port_status[..2].copy_from_slice(&status.to_le_bytes());
                port_status[2..].copy_from_slice(&change.to_le_bytes());
                &port_status
            }
            _ => panic!("unexpected control IN: {setup:02x?}"),
        };
        let count = reply.len().min(buf.len());
        buf[..count].copy_from_slice(&reply[..count]);
        Ok(count)
    }

    async fn control_out(&mut self, setup: &[u8; 8], _buf: &[u8]) -> Result<(), PipeError> {
        match (setup[0], setup[1], setup[2]) {
            (0x23, request, feature) => {
                let mut state = self.0.borrow_mut();
                let port = usize::from(setup[4] - 1);
                state.port_features.push((setup[4], request, feature));
                match (request, feature) {
                    (3, 4) => {
                        if !state.never_enable {
                            state.ports[port][0] |= 2;
                        }
                        state.ports[port][1] |= 1 << 4;
                    }
                    (1, 1) if !state.ignore_disable => state.ports[port][0] &= !2,
                    (1, 1) => {}
                    (1, 16..=20) => state.ports[port][1] &= !(1 << (feature - 16)),
                    (3, 8) => state.ports[port][0] |= 1 << 8,
                    (1, 8) => state.ports[port][0] &= !0x0102,
                    _ => panic!("unexpected port request: {setup:02x?}"),
                }
            }
            (0x20, 1, feature @ 0..=1) => self.0.borrow_mut().hub_status[1] &= !(1 << feature),
            (0x02, 1, 0) if setup[4] == 0x81 => self.0.borrow_mut().halt_clears += 1,
            (0x00, 5, addr) => self.0.borrow_mut().addresses.push(addr),
            (0x00, 9, _) => {}
            _ => panic!("unexpected control OUT: {setup:02x?}"),
        }
        Ok(())
    }

    async fn request_in(&mut self, buf: &mut [u8]) -> Result<usize, PipeError> {
        let interrupt = self.0.borrow_mut().interrupts.pop_front();
        match interrupt {
            Some(result) => {
                buf[0] = result?;
                Ok(1)
            }
            None => std::future::pending().await,
        }
    }

    async fn request_out(
        &mut self,
        _buf: &[u8],
        _ensure_transaction_end: bool,
    ) -> Result<(), PipeError> {
        unreachable!()
    }

    fn set_timeout(&mut self, _timeout: TimeoutConfig) {}

    fn reset_data_toggle(&mut self) {}
}

fn run<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        assert!(Instant::now() < deadline, "hub future did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn hub_info() -> EnumerationInfo {
    EnumerationInfo {
        device_address: 42,
        route: BusRoute::Direct(Speed::Full),
        device_desc: DeviceDescriptor::try_from_bytes(&[
            18, 1, 0, 2, 9, 0, 0, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
        ])
        .unwrap(),
    }
}

#[test]
fn downstream_removal_clears_enable_change_and_keeps_polling_for_the_mouse() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    // The keyboard was attached before startup, with no interrupt latched.
    mock.0.borrow_mut().ports[0] = [0x101, 0];
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceDetected { port: 0 }
    );
    let mut event = Box::pin(hub.wait_for_event());
    assert!(
        event
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    drop(event);
    {
        let mut state = mock.0.borrow_mut();
        // An unplug can report both connection and enable changes. The next
        // bitmap can still contain the old port if either change is latched.
        state.ports = [[0x100, 0b11], [0x101, 0b01]];
        state.interrupts.extend([Ok(0b010), Ok(0b110)]);
    }
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceRemoved { port: 0 }
    );
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceDetected { port: 1 }
    );
    assert_eq!(mock.0.borrow().ports.map(|[_, change]| change), [0, 0]);

    let mut config = [0; MOUSE_CONFIG.len()];
    let (child, len) = run(hub.enumerate_port_with_retries(&mut config, 1)).unwrap();
    assert_eq!(child.route, BusRoute::Direct(Speed::Full));
    assert_eq!(
        (child.device_desc.vendor_id, child.device_desc.product_id),
        (0x046d, 0xc547)
    );
    assert_eq!(&config[..len], &MOUSE_CONFIG);
}

#[test]
fn low_speed_child_uses_the_hub_port_for_pre_routing() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    mock.0.borrow_mut().ports[1] = [0x301, 1];
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceDetected { port: 1 }
    );
    let (child, _) = run(hub.enumerate_port_with_retries(&mut [0; MOUSE_CONFIG.len()], 1)).unwrap();
    assert_eq!(
        child.split(),
        Some(SplitInfo::new(
            hub_info().device_address,
            2,
            SplitSpeed::Low
        ))
    );
}

#[test]
fn connected_port_without_enable_does_not_allocate_an_address() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    mock.0.borrow_mut().ports[0] = [0x101, 0];
    mock.0.borrow_mut().never_enable = true;
    assert!(matches!(
        run(hub.enumerate_port_with_retries(&mut [0; MOUSE_CONFIG.len()], 0)),
        Err(hub::HubChildError::Enumeration(
            embassy_usb_host::EnumerationError::Transfer(PipeError::BadResponse)
        ))
    ));
    assert!(mock.0.borrow().addresses.is_empty());
}

#[test]
fn overcurrent_removes_the_child_then_repowers_and_redetects_it_on_clear() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    mock.0.borrow_mut().ports[0] = [0x103, 0];
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceDetected { port: 0 }
    );

    {
        let mut state = mock.0.borrow_mut();
        state.port_features.clear();
        state.ports[0] = [0x009, 0b1000];
        state.interrupts.push_back(Ok(0b010));
    }
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceRemoved { port: 0 }
    );
    assert!(!mock.0.borrow().port_features.contains(&(1, 3, 8)));

    {
        let mut state = mock.0.borrow_mut();
        state.ports[0] = [0x001, 0b1000];
        state.interrupts.push_back(Ok(0b010));
    }
    assert_eq!(
        run(hub.wait_for_event()).unwrap(),
        HubEvent::DeviceDetected { port: 0 }
    );
    assert!(mock.0.borrow().port_features.contains(&(1, 3, 8)));
    assert_eq!(mock.0.borrow().ports[0][1], 0);
}

#[test]
fn cancelled_and_failed_enumeration_release_the_same_address() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut config = [0; MOUSE_CONFIG.len()];

    mock.0.borrow_mut().block_at = Some(2);
    let result = run(embassy_time::with_timeout(
        embassy_time::Duration::from_millis(15),
        bus.enumerate(BusRoute::Direct(Speed::Full), &mut config),
    ));
    assert!(result.is_err());

    mock.0.borrow_mut().block_at = None;
    mock.0.borrow_mut().stall_full_config = true;
    assert!(run(bus.enumerate(BusRoute::Direct(Speed::Full), &mut config)).is_err());

    mock.0.borrow_mut().stall_full_config = false;
    let (child, _) = run(bus.enumerate(BusRoute::Direct(Speed::Full), &mut config)).unwrap();
    assert_eq!(child.device_address, 1);
    assert_eq!(mock.0.borrow().addresses, [1, 1, 1]);
}

#[test]
fn persistent_interrupt_stall_clears_halt_then_requests_session_recovery() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    mock.0.borrow_mut().interrupts.extend([
        Err(PipeError::Stall),
        Err(PipeError::Stall),
        Ok(0),
        Err(PipeError::Stall),
        Err(PipeError::Stall),
        Err(PipeError::Stall),
    ]);
    for _ in 0..4 {
        assert!(matches!(
            run(hub.wait_for_event()),
            Err(hub::HubPollError::Retry(HostError::PipeError(
                PipeError::Stall
            )))
        ));
    }
    assert!(matches!(
        run(hub.wait_for_event()),
        Err(hub::HubPollError::Recover(HostError::PipeError(
            PipeError::Stall
        )))
    ));
    assert_eq!(mock.0.borrow().halt_clears, 5);
}

#[test]
fn isolating_a_port_disables_its_address_without_acknowledging_hotplug() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    mock.0.borrow_mut().ports[1] = [0x103, 0b11];
    run(hub.isolate_port(1)).unwrap();
    assert_eq!(mock.0.borrow().ports[1], [0x101, 0b01]);
}

#[test]
fn unconfirmed_port_isolation_escalates_to_root_recovery() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    {
        let mut state = mock.0.borrow_mut();
        state.ports[0] = [0x101, 0];
        state.stall_full_config = true;
        state.ignore_disable = true;
    }
    assert!(matches!(
        run(hub.enumerate_port_with_retries(&mut [0; MOUSE_CONFIG.len()], 0)),
        Err(hub::HubChildError::Isolation(HostError::RequestFailed))
    ));
    assert_eq!(mock.0.borrow().addresses, [1]);
}

#[test]
fn hub_wide_overcurrent_removes_and_repowers_every_downstream_port() {
    let mock = MockHub::default();
    let bus_state = BusState::new();
    let (_, bus) = bus(mock.clone(), &bus_state);
    let mut hub = run(Hub::<_, 4>::register(&bus, hub_info(), &CONFIG)).unwrap();
    mock.0.borrow_mut().ports = [[0x103, 0]; 2];
    for port in 0..2 {
        assert_eq!(
            run(hub.wait_for_event()).unwrap(),
            HubEvent::DeviceDetected { port }
        );
    }

    {
        let mut state = mock.0.borrow_mut();
        state.port_features.clear();
        state.hub_status = [2, 2];
        state.interrupts.push_back(Ok(1));
    }
    for port in 0..2 {
        assert_eq!(
            run(hub.wait_for_event()).unwrap(),
            HubEvent::DeviceRemoved { port }
        );
    }
    assert_eq!(mock.0.borrow().port_features, [(1, 1, 8), (2, 1, 8)]);

    {
        let mut state = mock.0.borrow_mut();
        state.port_features.clear();
        state.hub_status = [0, 2];
        state.interrupts.push_back(Ok(1));
    }
    for port in 0..2 {
        assert_eq!(
            run(hub.wait_for_event()).unwrap(),
            HubEvent::DeviceDetected { port }
        );
    }
    assert_eq!(mock.0.borrow().port_features, [(1, 3, 8), (2, 3, 8)]);
}
