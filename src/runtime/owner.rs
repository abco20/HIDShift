use super::DeviceTaskCommand;
use super::message::RealtimeInput;
use super::{
    BridgeRuntime, DEFAULT_RUNTIME_CAPACITIES, DefaultRuntimeCommandQueues,
    RUNTIME_BLE_COMMAND_QUEUE_CAPACITY, RUNTIME_BLE_EVENT_CAPACITY, RUNTIME_BRIDGE_ACTION_CAPACITY,
    RUNTIME_COMMAND_CAPACITY, RUNTIME_HOSTS_MAX, RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
    RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY, RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    RUNTIME_USB_INTERFACES_MAX, RuntimeCapacities, RuntimeCommand, RuntimeCommandQueues,
    RuntimeDispatchError, RuntimeError, RuntimeInput, message::RuntimeInputMessage,
};
use crate::bridge::ControlDemand;
use crate::dataplane::{ActiveRoute, DataPlaneOutput, PreparedInput};
use crate::output_target::OutputTarget;
#[cfg(test)]
use crate::runtime::message::ControlMessage;
use crate::storage::{StorageError, StoragePersistPriority, StorageState};

pub type DefaultRuntimeOwner = RuntimeOwner<
    RUNTIME_HOSTS_MAX,
    RUNTIME_USB_INTERFACES_MAX,
    RUNTIME_COMMAND_CAPACITY,
    RUNTIME_BRIDGE_ACTION_CAPACITY,
    RUNTIME_BLE_EVENT_CAPACITY,
    RUNTIME_BLE_COMMAND_QUEUE_CAPACITY,
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY,
    RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
>;

pub(super) struct PreparedRealtime {
    input: PreparedInput,
    target: Option<OutputTarget>,
    #[cfg(test)]
    pub(super) demand: ControlDemand,
}

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct RuntimeOwner<
    const HOSTS: usize,
    const USB_KEYBOARDS: usize,
    const COMMANDS: usize,
    const ACTIONS: usize,
    const EVENTS: usize,
    const BLE: usize,
    const USB: usize,
    const STORAGE: usize,
    const STATUS: usize,
> {
    runtime: BridgeRuntime<HOSTS, USB_KEYBOARDS>,
    commands: heapless::Vec<RuntimeCommand, COMMANDS>,
    queues: RuntimeCommandQueues<BLE, USB, STORAGE, STATUS>,
}

impl<
    const HOSTS: usize,
    const USB_KEYBOARDS: usize,
    const COMMANDS: usize,
    const ACTIONS: usize,
    const EVENTS: usize,
    const BLE: usize,
    const USB: usize,
    const STORAGE: usize,
    const STATUS: usize,
> RuntimeOwner<HOSTS, USB_KEYBOARDS, COMMANDS, ACTIONS, EVENTS, BLE, USB, STORAGE, STATUS>
{
    pub const fn new(storage_generation: u32) -> Self {
        Self {
            runtime: BridgeRuntime::new(storage_generation),
            commands: heapless::Vec::new(),
            queues: RuntimeCommandQueues::new(),
        }
    }

    pub const fn from_runtime(runtime: BridgeRuntime<HOSTS, USB_KEYBOARDS>) -> Self {
        Self {
            runtime,
            commands: heapless::Vec::new(),
            queues: RuntimeCommandQueues::new(),
        }
    }

    pub const fn runtime(&self) -> &BridgeRuntime<HOSTS, USB_KEYBOARDS> {
        &self.runtime
    }

    pub const fn commands(&self) -> &heapless::Vec<RuntimeCommand, COMMANDS> {
        &self.commands
    }

    pub const fn queues(&self) -> &RuntimeCommandQueues<BLE, USB, STORAGE, STATUS> {
        &self.queues
    }

    /// Return the last state of this transaction with its highest requested priority.
    pub fn pending_storage_snapshot(
        &self,
    ) -> Result<Option<(StorageState, StoragePersistPriority)>, StorageError> {
        self.queues
            .storage_priority()
            .map(|priority| self.runtime.storage_state().map(|state| (state, priority)))
            .transpose()
    }

    pub fn process_input(
        &mut self,
        input: RuntimeInput<'_>,
    ) -> Result<&RuntimeCommandQueues<BLE, USB, STORAGE, STATUS>, RuntimeOwnerError> {
        if let Some(input) = input.realtime() {
            self.process_realtime(input)?;
            return Ok(&self.queues);
        }
        self.control_demand(&input)?;
        self.process_validated_control(input)
    }

    pub(super) fn process_validated_control(
        &mut self,
        input: RuntimeInput<'_>,
    ) -> Result<&RuntimeCommandQueues<BLE, USB, STORAGE, STATUS>, RuntimeOwnerError> {
        self.runtime
            .handle_validated_input::<COMMANDS, ACTIONS, EVENTS>(input, &mut self.commands)?;
        self.queues.dispatch_from(self.commands.as_slice())?;
        Ok(&self.queues)
    }

    pub(super) fn control_demand(
        &self,
        input: &RuntimeInput<'_>,
    ) -> Result<ControlDemand, RuntimeOwnerError> {
        let demand = self.runtime.control_demand::<ACTIONS, EVENTS>(input)?;
        if demand.total() > COMMANDS {
            return Err(RuntimeError::CommandCapacity.into());
        }
        self.queues.validate_demand(demand)?;
        Ok(demand)
    }

    pub fn process_message(
        &mut self,
        message: &RuntimeInputMessage,
    ) -> Result<&RuntimeCommandQueues<BLE, USB, STORAGE, STATUS>, RuntimeOwnerError> {
        if let Some(input) = message.realtime() {
            self.process_realtime(input)?;
            Ok(&self.queues)
        } else {
            self.process_input(message.as_runtime_input())
        }
    }

    #[inline(never)]
    pub fn process_realtime(&mut self, input: RealtimeInput) -> Result<(), RuntimeOwnerError> {
        let prepared = self.prepare_realtime(input)?;
        self.commit_realtime(prepared)
    }

    pub(super) fn prepare_realtime(
        &self,
        input: RealtimeInput,
    ) -> Result<PreparedRealtime, RuntimeOwnerError> {
        let input = self.runtime.prepare_data_plane(
            input,
            super::RELEASE_REPORTS_MAX,
            super::RELEASE_REPORTS_MAX,
        )?;
        let (target, mut demand) = self.runtime.shortcut_demand::<ACTIONS>(&input.output)?;
        if demand.total() > COMMANDS {
            return Err(RuntimeError::CommandCapacity.into());
        }
        demand.append(input.output.report_demand());
        self.queues.validate_demand(demand)?;
        Ok(PreparedRealtime {
            input,
            target,
            #[cfg(test)]
            demand,
        })
    }

    pub(super) fn commit_realtime(
        &mut self,
        prepared: PreparedRealtime,
    ) -> Result<(), RuntimeOwnerError> {
        let output = self.runtime.commit_data_plane(prepared.input);
        self.commands.clear();
        self.queues.clear();
        match output {
            DataPlaneOutput::Standard { route, reports, .. } => {
                for (report, reason) in reports {
                    match route {
                        ActiveRoute::Ble(host_id) => self
                            .queues
                            .ble
                            .push(super::BleTaskCommand::Notify {
                                host_id,
                                report: report.into(),
                                reason,
                            })
                            .map_err(|_| RuntimeDispatchError::BleQueueCapacity)?,
                        ActiveRoute::Wired => self
                            .queues
                            .device
                            .push(DeviceTaskCommand::StandardReport { report, reason })
                            .map_err(|_| RuntimeDispatchError::DeviceQueueCapacity)?,
                        _ => {}
                    }
                }
            }
            DataPlaneOutput::MirrorRaw(report) => {
                self.queues
                    .device
                    .push(DeviceTaskCommand::RawEndpointIn(report))
                    .map_err(|_| RuntimeDispatchError::DeviceQueueCapacity)?;
            }
            _ => {}
        }
        if let Some(target) = prepared.target {
            self.dispatch_shortcut(target)?;
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn dispatch_shortcut(&mut self, target: crate::OutputTarget) -> Result<(), RuntimeOwnerError> {
        self.runtime
            .handle_shortcut_target_switch::<COMMANDS, ACTIONS>(target, &mut self.commands)?;
        for command in &self.commands {
            self.queues.dispatch_one(command)?;
        }
        Ok(())
    }

    pub fn mark_host_disconnected_for_quiesce(&mut self, host_id: crate::ids::HostId) {
        self.runtime.mark_host_disconnected_for_quiesce(host_id);
    }

    pub fn prepare_for_quiesce(&mut self) -> Result<(), RuntimeOwnerError> {
        self.runtime.prepare_for_quiesce()?;
        Ok(())
    }

    pub fn observe_transport_metrics(&mut self, metrics: super::RuntimeTransportMetrics) {
        self.runtime.observe_transport_metrics(metrics);
    }

    pub fn into_inner(self) -> BridgeRuntime<HOSTS, USB_KEYBOARDS> {
        self.runtime
    }
}

impl DefaultRuntimeOwner {
    pub fn default_capacities(&self) -> RuntimeCapacities {
        DEFAULT_RUNTIME_CAPACITIES
    }

    pub fn default_queues(&self) -> &DefaultRuntimeCommandQueues {
        &self.queues
    }
}

impl<
    const HOSTS: usize,
    const USB_KEYBOARDS: usize,
    const COMMANDS: usize,
    const ACTIONS: usize,
    const EVENTS: usize,
    const BLE: usize,
    const USB: usize,
    const STORAGE: usize,
    const STATUS: usize,
> Default
    for RuntimeOwner<HOSTS, USB_KEYBOARDS, COMMANDS, ACTIONS, EVENTS, BLE, USB, STORAGE, STATUS>
{
    fn default() -> Self {
        Self::new(0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeOwnerError {
    Runtime(RuntimeError),
    Dispatch(RuntimeDispatchError),
}

impl From<RuntimeError> for RuntimeOwnerError {
    fn from(error: RuntimeError) -> Self {
        Self::Runtime(error)
    }
}

impl From<RuntimeDispatchError> for RuntimeOwnerError {
    fn from(error: RuntimeDispatchError) -> Self {
        Self::Dispatch(error)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn task_messages_and_owner_have_bounded_inline_storage() {
        use super::*;
        use crate::runtime::StorageTaskCommand;

        let sizes = [
            (
                "StorageState",
                size_of::<crate::storage::StorageState>(),
                usize::MAX,
            ),
            ("RuntimeInputMessage", size_of::<RuntimeInputMessage>(), 320),
            ("ControlMessage", size_of::<crate::ControlMessage>(), 280),
            ("RealtimeInput", size_of::<RealtimeInput>(), 128),
            ("RuntimeCommand", size_of::<RuntimeCommand>(), 320),
            ("StorageTaskCommand", size_of::<StorageTaskCommand>(), 8),
            (
                "RuntimeCommandQueues",
                size_of::<DefaultRuntimeCommandQueues>(),
                13 * 1024,
            ),
            ("RuntimeOwner", size_of::<DefaultRuntimeOwner>(), 23 * 1024),
        ];
        for (name, size, _) in sizes {
            eprintln!("{name}: {size} bytes");
        }
        for (name, size, max) in sizes {
            assert!(size <= max, "{name}: {size} bytes exceeds {max}");
        }
    }

    use super::*;
    use crate::UsbHostTaskCommand;
    use crate::ble::BleHidAttribute;
    use crate::bridge::{BridgeError, BridgeEvent, BridgeStatus};
    use crate::ids::{DeviceId, HostId, InterfaceId};
    use crate::input::KeyboardLedState;
    use crate::reports::ReportKind;
    use crate::storage::StorageState;
    use crate::usb_hid::output::KeyboardLedOutputReport;

    type TestOwner = RuntimeOwner<2, 1, 8, 8, 2, 8, 8, 2, 8>;

    #[test]
    fn owner_processes_runtime_input_into_task_outboxes() {
        let mut owner = ready_owner();

        let queues = owner
            .process_input(RuntimeInput::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            })
            .unwrap();

        assert_eq!(queues.usb_host.len(), 1);
        assert_eq!(queues.usb_host[0].target_device_id(), Some(DeviceId(7)));
        assert_eq!(queues.ble.len(), 0);
        assert_eq!(queues.storage.len(), 0);
        assert_eq!(queues.status.len(), 0);
    }

    #[test]
    fn owner_clears_stale_outboxes_between_inputs() {
        let mut owner = TestOwner::new(0);

        let queues = owner
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::OutputTarget::Ble(HostId(1)),
            }))
            .unwrap();
        assert_eq!(queues.storage.len(), 1);
        assert_eq!(queues.status.len(), 1);
        let (snapshot, priority) = owner.pending_storage_snapshot().unwrap().unwrap();
        assert_eq!(snapshot.generation, 1);
        assert_eq!(snapshot.last_active_host, Some(HostId(1)));
        assert_eq!(priority, StoragePersistPriority::Normal);

        let queues = owner
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::HostConnected {
                host_id: HostId(1),
            }))
            .unwrap();
        assert_eq!(queues.storage.len(), 0);
        assert_eq!(queues.status.len(), 1);
        assert_eq!(
            queues.status[0].status,
            BridgeStatus {
                active_target: Some(HostId(1)),
                pairable_host: None,
            }
        );
        assert_eq!(owner.pending_storage_snapshot().unwrap(), None);
    }

    #[test]
    fn in_place_input_frame_dispatches_directly_to_typed_ble_queue() {
        let mut expected = ready_owner();
        let mut actual = expected.clone();
        let mut keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::empty());
        keyboard.push_key(crate::input::KeyUsage(4)).unwrap();
        let message = RuntimeInputMessage::Realtime(
            crate::runtime::message::RealtimeInput::Standard(crate::input::StandardInputFrame {
                device_id: DeviceId(7),
                interface_id: InterfaceId(1),
                keyboard: Some(keyboard),
                mouse: None,
                consumer: None,
            }),
        );

        expected.process_message(&message).unwrap();
        actual.process_message(&message).unwrap();

        assert_eq!(actual.runtime(), expected.runtime());
        assert_eq!(actual.queues(), expected.queues());
        assert!(actual.commands().is_empty());
    }

    #[test]
    fn serial_key_press_and_release_all_produce_ordered_ble_keyboard_reports() {
        use crate::bridge::NotifyReason;
        use crate::e2e::{E2eCommand, E2ePacket};
        use crate::input::InputFrame;
        use crate::reports::{BleHidReport, BleKeyboard6KroReport};
        use crate::runtime::{BleCommandLane, BleTaskCommand};
        use crate::support::SerialLineBuffer;

        let mut owner = ready_owner();
        let mut lines = SerialLineBuffer::<160>::new();
        let mut reports = std::vec::Vec::new();
        for (sequence, command) in [
            E2eCommand::ReleaseAll,
            E2eCommand::Keyboard {
                modifiers: 0,
                keys: [4, 0, 0, 0, 0, 0],
            },
            E2eCommand::ReleaseAll,
        ]
        .into_iter()
        .enumerate()
        {
            let packet = E2ePacket {
                sequence: sequence as u32,
                command,
            };
            for byte in packet.encode_line().into_iter().chain([b'\n']) {
                let Some(line) = lines.push(byte) else {
                    continue;
                };
                let parsed = E2ePacket::decode_line(lines.line(line)).unwrap();
                for frame in parsed.input_frames().unwrap().into_iter().flatten() {
                    let InputFrame::Standard(frame) = frame else {
                        panic!("expected a standard input frame");
                    };
                    owner
                        .process_realtime(RealtimeInput::Standard(frame))
                        .unwrap();
                    for command in &owner.queues().ble {
                        if let BleTaskCommand::Notify {
                            host_id,
                            report: BleHidReport::Keyboard(report),
                            reason,
                        } = command
                        {
                            assert_eq!(*host_id, HostId(1));
                            assert_eq!(command.lane(), BleCommandLane::Notify);
                            reports.push((*report, *reason));
                        }
                    }
                }
            }
        }

        let release = BleKeyboard6KroReport::release();
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0], (release, NotifyReason::Input));
        assert_eq!(reports[1].0.as_bytes(), &[0, 0, 4, 0, 0, 0, 0, 0]);
        assert_eq!(reports[1].1, NotifyReason::Input);
        assert_eq!(reports[2], (release, NotifyReason::InputRelease));
    }

    #[test]
    fn in_place_input_preflights_typed_ble_capacity_before_committing_state() {
        let setup = ready_owner();
        let mut owner = RuntimeOwner::<2, 1, 8, 8, 2, 0, 8, 2, 8>::from_runtime(setup.into_inner());
        let before = owner.runtime().clone();
        let mut keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::empty());
        keyboard.push_key(crate::input::KeyUsage(4)).unwrap();
        let message = RuntimeInputMessage::Realtime(
            crate::runtime::message::RealtimeInput::Standard(crate::input::StandardInputFrame {
                device_id: DeviceId(7),
                interface_id: InterfaceId(1),
                keyboard: Some(keyboard),
                mouse: None,
                consumer: None,
            }),
        );

        assert_eq!(
            owner.process_message(&message).map(|_| ()),
            Err(RuntimeOwnerError::Dispatch(
                RuntimeDispatchError::BleQueueCapacity
            ))
        );
        assert_eq!(owner.runtime(), &before);
        assert!(owner.queues().ble.is_empty());
    }

    #[test]
    fn owner_reports_dispatch_errors_at_task_boundary() {
        let mut owner = RuntimeOwner::<2, 1, 8, 8, 2, 8, 8, 0, 8>::new(0);
        let before = owner.clone();

        let err = owner
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::OutputTarget::Ble(HostId(1)),
            }))
            .unwrap_err();

        assert_eq!(
            err,
            RuntimeOwnerError::Dispatch(RuntimeDispatchError::StorageQueueCapacity)
        );
        assert_eq!(owner, before);
    }

    #[test]
    fn action_and_command_capacity_errors_roll_back_the_owner() {
        let mut action_limited = RuntimeOwner::<2, 1, 16, 0, 2, 16, 16, 16, 16>::new(0);
        let before = action_limited.clone();
        assert!(matches!(
            action_limited.process_input(RuntimeInput::BridgeEvent(
                BridgeEvent::SelectOutputTarget {
                    target: crate::OutputTarget::Ble(HostId(1))
                }
            )),
            Err(RuntimeOwnerError::Runtime(RuntimeError::Bridge(
                BridgeError::ActionCapacity
            )))
        ));
        assert_eq!(action_limited, before);

        let mut command_limited = RuntimeOwner::<2, 1, 0, 16, 2, 16, 16, 16, 16>::new(0);
        let before = command_limited.clone();
        assert_eq!(
            command_limited.process_input(RuntimeInput::BridgeEvent(
                BridgeEvent::SelectOutputTarget {
                    target: crate::OutputTarget::Ble(HostId(1))
                }
            )),
            Err(RuntimeOwnerError::Runtime(RuntimeError::CommandCapacity))
        );
        assert_eq!(command_limited, before);
    }

    #[test]
    fn every_task_outbox_capacity_error_rolls_back_runtime_state() {
        let mut status_limited = RuntimeOwner::<2, 1, 16, 16, 2, 16, 16, 16, 0>::new(0);
        let before = status_limited.clone();
        assert!(matches!(
            status_limited.process_input(RuntimeInput::BridgeEvent(BridgeEvent::HostConnected {
                host_id: HostId(1)
            })),
            Err(RuntimeOwnerError::Dispatch(
                RuntimeDispatchError::StatusQueueCapacity
            ))
        ));
        assert_eq!(status_limited, before);

        let mut usb_limited = RuntimeOwner::<2, 1, 16, 16, 2, 16, 0, 16, 16>::new(0);
        usb_limited
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::OutputTarget::Ble(HostId(1)),
            }))
            .unwrap();
        let before = usb_limited.clone();
        assert!(matches!(
            usb_limited.process_input(RuntimeInput::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            }),
            Err(RuntimeOwnerError::Dispatch(
                RuntimeDispatchError::UsbQueueCapacity
            ))
        ));
        assert_eq!(usb_limited, before);

        let mut setup = RuntimeOwner::<2, 1, 16, 16, 2, 16, 16, 16, 16>::new(0);
        for event in [
            BridgeEvent::SelectOutputTarget {
                target: crate::OutputTarget::Ble(HostId(1)),
            },
            BridgeEvent::HostConnected { host_id: HostId(1) },
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id: HostId(1),
                report: ReportKind::Keyboard,
                enabled: true,
            },
        ] {
            setup
                .process_input(RuntimeInput::BridgeEvent(event))
                .unwrap();
        }
        let mut ble_limited =
            RuntimeOwner::<2, 1, 16, 16, 2, 0, 16, 16, 16>::from_runtime(setup.into_inner());
        let before = ble_limited.clone();
        let mut keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::empty());
        keyboard.push_key(crate::input::KeyUsage(4)).unwrap();
        assert!(matches!(
            ble_limited.process_input(RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                crate::input::InputFrame::Standard(crate::input::StandardInputFrame {
                    device_id: DeviceId(7),
                    interface_id: InterfaceId(1),
                    keyboard: Some(keyboard),
                    mouse: None,
                    consumer: None,
                })
            ))),
            Err(RuntimeOwnerError::Dispatch(
                RuntimeDispatchError::BleQueueCapacity
            ))
        ));
        assert_eq!(ble_limited, before);
    }

    #[test]
    fn quiesce_disconnect_only_clears_ble_session_state() {
        let mut owner = TestOwner::new(0);

        owner
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::HostConnected {
                host_id: HostId(1),
            }))
            .unwrap();
        assert!(
            owner
                .runtime()
                .bridge()
                .state()
                .hosts
                .host(HostId(1))
                .unwrap()
                .connected
        );
        let commands = owner.commands().clone();
        let queues = owner.queues().clone();

        owner.mark_host_disconnected_for_quiesce(HostId(1));
        assert!(
            !owner
                .runtime()
                .bridge()
                .state()
                .hosts
                .host(HostId(1))
                .unwrap()
                .connected
        );
        assert_eq!(owner.commands(), &commands);
        assert_eq!(owner.queues(), &queues);
    }

    #[test]
    fn owner_keeps_ble_gatt_adaptation_out_of_firmware_tasks() {
        let mut owner = ready_owner_with_usb();

        let queues = owner
            .process_message(&RuntimeInputMessage::Control(
                ControlMessage::BleHostEvent {
                    host_id: HostId(1),
                    event: crate::runtime::message::RuntimeBleHostEvent::GattWrite {
                        encrypted: true,
                        attribute: BleHidAttribute::BootKeyboardOutputReport,
                        data: crate::runtime::message::RuntimeBleGattWrite::from_slice(&[
                            0b0000_0010,
                        ])
                        .unwrap(),
                    },
                },
            ))
            .unwrap();

        assert_eq!(queues.usb_host.len(), 1);
        assert!(matches!(
            queues.usb_host[0],
            UsbHostTaskCommand::KeyboardLedWrite { bytes, .. }
                if bytes
                    == KeyboardLedOutputReport::boot_keyboard()
                        .build(KeyboardLedState::CAPS_LOCK)
                        .unwrap()
        ));
        assert_eq!(queues.ble.len(), 0);
        assert_eq!(queues.storage.len(), 0);
    }

    #[test]
    fn owner_accepts_static_storage_restore_message() {
        let mut owner = TestOwner::new(0);
        static STORAGE: std::sync::OnceLock<StorageState> = std::sync::OnceLock::new();
        let storage = STORAGE.get_or_init(|| {
            let mut storage = StorageState::new(22);
            storage.last_active_host = Some(HostId(2));
            storage
                .push_host(crate::StoredHostProfile {
                    host_id: HostId(2),
                    ..crate::StoredHostProfile::empty()
                })
                .unwrap();
            storage
        });

        let queues = owner
            .process_message(&RuntimeInputMessage::Control(
                ControlMessage::RestoreStorage(storage),
            ))
            .unwrap();

        assert_eq!(queues.ble.len(), 0);
        assert_eq!(queues.usb_host.len(), 0);
        assert_eq!(queues.storage.len(), 0);
        assert_eq!(queues.status.len(), 0);
        assert_eq!(owner.runtime().storage_generation(), 22);
        assert_eq!(
            owner.runtime().bridge().state().hosts.active_target(),
            Some(HostId(2))
        );
    }

    fn ready_owner() -> TestOwner {
        let mut owner = TestOwner::new(0);
        owner
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::OutputTarget::Ble(HostId(1)),
            }))
            .unwrap();
        owner
            .process_input(RuntimeInput::BridgeEvent(BridgeEvent::HostConnected {
                host_id: HostId(1),
            }))
            .unwrap();
        owner
            .process_input(RuntimeInput::BridgeEvent(
                BridgeEvent::HostSecurityChanged {
                    host_id: HostId(1),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
            ))
            .unwrap();
        for report in [
            ReportKind::Keyboard,
            ReportKind::Mouse,
            ReportKind::Consumer,
            ReportKind::KeyboardOutput,
        ] {
            owner
                .process_input(RuntimeInput::BridgeEvent(BridgeEvent::CccdChanged {
                    host_id: HostId(1),
                    report,
                    enabled: true,
                }))
                .unwrap();
        }
        owner
    }

    fn ready_owner_with_usb() -> TestOwner {
        let mut owner = ready_owner();
        owner
            .process_input(RuntimeInput::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            })
            .unwrap();
        owner
    }
}
