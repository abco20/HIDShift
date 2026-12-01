use crate::bridge::BridgeEvent;
use crate::ids::HostId;
use crate::reports::ReportKind;

use super::{BridgeRuntime, RuntimeCommand, RuntimeError};

pub fn prepare_ready_host<
    const HOSTS: usize,
    const USB_KEYBOARDS: usize,
    const COMMANDS: usize,
    const ACTIONS: usize,
    const EVENTS: usize,
>(
    runtime: &mut BridgeRuntime<HOSTS, USB_KEYBOARDS>,
    host_id: HostId,
    reports: &[ReportKind],
    commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
) -> Result<(), RuntimeError> {
    for event in [
        BridgeEvent::HostConnected { host_id },
        BridgeEvent::HostSecurityChanged {
            host_id,
            encrypted: true,
            bonded: true,
            bond: None,
        },
    ] {
        runtime.handle_input::<COMMANDS, ACTIONS, EVENTS>(
            super::RuntimeInput::BridgeEvent(event),
            commands,
        )?;
    }

    for report in reports.iter().copied() {
        runtime.handle_input::<COMMANDS, ACTIONS, EVENTS>(
            super::RuntimeInput::BridgeEvent(BridgeEvent::CccdChanged {
                host_id,
                report,
                enabled: true,
            }),
            commands,
        )?;
    }

    runtime.handle_input::<COMMANDS, ACTIONS, EVENTS>(
        super::RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: host_id }),
        commands,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{RuntimeCommand, StatusSnapshot};

    #[test]
    fn prepare_ready_host_marks_target_ready_for_all_requested_reports() {
        let mut runtime = BridgeRuntime::<2, 0>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        prepare_ready_host::<2, 0, 8, 8, 2>(
            &mut runtime,
            HostId(1),
            &[
                ReportKind::Keyboard,
                ReportKind::Mouse,
                ReportKind::Consumer,
            ],
            &mut commands,
        )
        .unwrap();

        assert!(runtime.bridge().can_send(HostId(1), ReportKind::Keyboard));
        assert!(runtime.bridge().can_send(HostId(1), ReportKind::Mouse));
        assert!(runtime.bridge().can_send(HostId(1), ReportKind::Consumer));
        assert!(matches!(
            commands.last(),
            Some(RuntimeCommand::StatusChanged(StatusSnapshot {
                active_host: Some(HostId(1)),
                pairing_host: None,
                ..
            }))
        ));
    }
}
