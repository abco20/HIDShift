use std::collections::VecDeque;
use std::time::Duration;

use hidshift::{
    ids::{BondGeneration, HostId},
    management::{
        ManagementBondHostName, ManagementBondState, ManagementClientSession, ManagementCommand,
        ManagementHostName, ManagementResponse, ManagementResponsePayload as Payload,
        ManagementResult, ManagementStatus,
    },
    output_target::OutputTarget,
    settings::{SettingId, SettingTarget},
};
use tokio::time::Instant;

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const RETRY_DELAYS_SECONDS: [u64; 5] = [2, 5, 15, 30, 60];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ComputerBond {
    device: [u8; 6],
    pub host: HostId,
    generation: BondGeneration,
}

impl ComputerBond {
    fn from_session(session: ManagementClientSession) -> Option<Self> {
        let host = session.host_id?;
        host.validated().ok()?;
        Some(Self {
            device: session.device_id,
            host,
            generation: session.bond_generation?,
        })
    }
}

#[derive(Clone, Copy)]
pub struct ComputerSyncContext {
    pub usb: bool,
    pub wired: bool,
    pub name: Option<ManagementHostName>,
    pub platform: i32,
}

pub struct ComputerSync {
    device: Option<[u8; 6]>,
    candidate: Option<ComputerBond>,
    bonds: Option<ManagementBondState>,
    extended: bool,
    lower_page: Option<ManagementBondState>,
    supported: bool,
    settings_schema_matches: bool,
    pending: VecDeque<ManagementCommand>,
    next_cycle: Option<Instant>,
    refresh_requested: bool,
    cycle_failed: bool,
    failures: usize,
}

impl Default for ComputerSync {
    fn default() -> Self {
        Self {
            device: None,
            candidate: None,
            bonds: None,
            extended: false,
            lower_page: None,
            supported: false,
            settings_schema_matches: false,
            pending: VecDeque::new(),
            next_cycle: Some(Instant::now()),
            refresh_requested: false,
            cycle_failed: false,
            failures: 0,
        }
    }
}

impl ComputerSync {
    pub fn transport_changed(&mut self, candidate: Option<ComputerBond>) {
        *self = Self {
            candidate,
            ..Self::default()
        };
    }

    pub fn identity(&self) -> Option<ComputerBond> {
        let candidate = self.candidate?;
        (self.device == Some(candidate.device)
            && self.bonds?.generation(candidate.host) == Some(candidate.generation))
        .then_some(candidate)
    }

    pub fn probe_device(&self) -> Option<[u8; 6]> {
        (self.supported && self.candidate.is_none())
            .then_some(self.device)
            .flatten()
    }

    pub fn observe_probe(&mut self, session: ManagementClientSession, now: Instant) -> bool {
        let Some(bond) = ComputerBond::from_session(session) else {
            return false;
        };
        if self.device != Some(bond.device) || self.candidate == Some(bond) {
            return false;
        }
        self.candidate = Some(bond);
        self.refresh(now);
        true
    }

    fn observe_session(&mut self, session: ManagementClientSession, usb: bool) {
        let device = (session.device_id != [0; 6]).then_some(session.device_id);
        if self.device != device {
            self.bonds = None;
            self.device = device;
        }
        if !usb {
            self.candidate = ComputerBond::from_session(session);
        }
        if self
            .candidate
            .is_some_and(|bond| Some(bond.device) != device)
        {
            self.invalidate_bond();
        }
    }

    fn observe_bonds(&mut self, bonds: ManagementBondState) {
        if self
            .candidate
            .is_some_and(|bond| bonds.generation(bond.host) != Some(bond.generation))
        {
            self.invalidate_bond();
        }
        self.bonds = Some(bonds);
    }

    pub fn observe_registration(&mut self, status: ManagementStatus, now: Instant) {
        if let Some(bond) = self.candidate
            && !bond
                .host
                .slot_index()
                .is_some_and(|i| status.hosts[i].bonded)
        {
            self.invalidate_bond();
            self.refresh(now);
        }
    }

    fn invalidate_bond(&mut self) {
        self.candidate = None;
        // All slot-specific work is scoped to the candidate that produced it.
        self.pending.retain(|&command| !is_bond_work(command));
    }

    pub fn refresh(&mut self, now: Instant) {
        if self.failures == 0 {
            if self.next_cycle.is_some() {
                self.next_cycle = Some(now);
            } else {
                self.refresh_requested = true;
            }
        }
    }

    pub fn next(&mut self, now: Instant, local_wired: bool) -> Option<ManagementCommand> {
        if let Some(due) = self.next_cycle {
            if now < due {
                return None;
            }
            self.next_cycle = None;
            return Some(ManagementCommand::GetSchema);
        }
        while let Some(command) = self.pending.pop_front() {
            if local_wired || !requires_wired(command) {
                return Some(command);
            }
        }
        self.finish_cycle(now);
        None
    }

    fn link_command(&self, wired: bool) -> Option<ManagementCommand> {
        let bond = self.identity().filter(|_| wired)?;
        (self.bonds?.wired_host != Some(bond.host)).then_some(ManagementCommand::SetWiredHostLink {
            ble_host: Some(bond.host),
            expected_generation: Some(bond.generation),
        })
    }

    pub fn complete(
        &mut self,
        command: ManagementCommand,
        response: Option<ManagementResponse>,
        context: ComputerSyncContext,
        now: Instant,
    ) {
        if let Some(response) = response.filter(|response| response.result == ManagementResult::Ok)
        {
            self.observe_success(command, response.payload, context);
        } else {
            self.cycle_failed = true;
            if response.is_some_and(|response| response.result == ManagementResult::BondChanged) {
                self.invalidate_bond();
            }
        }
        if self.pending.is_empty() {
            self.finish_cycle(now);
        }
    }

    fn finish_cycle(&mut self, now: Instant) {
        let delay = if self.cycle_failed {
            let seconds = RETRY_DELAYS_SECONDS[self.failures.min(RETRY_DELAYS_SECONDS.len() - 1)];
            self.failures = self.failures.saturating_add(1);
            Duration::from_secs(seconds)
        } else {
            self.failures = 0;
            if self.refresh_requested {
                Duration::ZERO
            } else {
                REFRESH_INTERVAL
            }
        };
        self.next_cycle = Some(now + delay);
        self.cycle_failed = false;
        self.refresh_requested = false;
    }

    fn sync_destinations(&mut self, bonds: ManagementBondState, context: ComputerSyncContext) {
        use ManagementCommand::*;
        self.observe_bonds(bonds);
        self.pending.extend(self.link_command(context.wired));
        if let Some(bond) = self.identity() {
            if context.name.is_some() {
                self.pending.push_back(GetHostInfo(bond.host));
            }
            if self.settings_schema_matches {
                self.pending
                    .push_back(platform_read(OutputTarget::Ble(bond.host)));
            }
        }
        if self.settings_schema_matches && context.wired {
            self.pending.push_back(platform_read(OutputTarget::Wired));
        }
    }

    fn observe_success(
        &mut self,
        command: ManagementCommand,
        payload: Payload,
        context: ComputerSyncContext,
    ) {
        use ManagementCommand::*;
        match (command, payload) {
            (GetSchema, Payload::Schema(schema)) => {
                self.extended = schema.has_upper_bond_page();
                self.supported = schema.capabilities
                    & hidshift::management::MANAGEMENT_CAPABILITY_GUARDED_COMPUTER_SYNC
                    != 0;
                self.settings_schema_matches = schema.matches_settings_schema();
                if self.supported {
                    self.pending.push_back(GetClientSession);
                } else {
                    self.invalidate_bond();
                    self.device = None;
                    self.bonds = None;
                }
            }
            (GetClientSession, Payload::ClientSession(session)) => {
                self.observe_session(session, context.usb);
                if self.device.is_some() {
                    self.pending.push_back(GetBondState);
                } else {
                    self.cycle_failed = true;
                }
            }
            (GetBondState, Payload::BondState(bonds)) if self.extended => {
                self.lower_page = Some(bonds);
                self.pending.push_back(GetUpperBondState);
            }
            (GetBondState, Payload::BondState(bonds)) => self.sync_destinations(bonds, context),
            (GetUpperBondState, Payload::UpperBondState(page)) => {
                let Some(mut bonds) = self.lower_page.take() else {
                    self.cycle_failed = true;
                    return;
                };
                bonds.set_upper_page(page);
                self.sync_destinations(bonds, context);
            }
            (GetHostInfo(host), Payload::HostInfo(info)) if host == info.host_id => {
                if let Some(bond) = self.identity().filter(|bond| bond.host == host)
                    && let Some(name) = context.name
                    && info.name_source != 2
                    && name != info.name
                {
                    self.pending
                        .push_front(SetBondHostName(ManagementBondHostName::new(
                            bond.generation,
                            name,
                        )));
                }
            }
            (GetSetting { id, target }, Payload::Setting(setting))
                if id == setting.id && target == setting.target =>
            {
                if setting.value == context.platform {
                    return;
                }
                let expected_generation = match target {
                    SettingTarget::Destination(OutputTarget::Wired) if context.wired => None,
                    SettingTarget::Destination(OutputTarget::Ble(host)) => {
                        let Some(bond) = self.identity().filter(|bond| bond.host == host) else {
                            return;
                        };
                        Some(bond.generation)
                    }
                    _ => return,
                };
                self.pending.push_front(SetSetting {
                    id,
                    target,
                    value: context.platform,
                    expected_generation,
                });
            }
            (SetWiredHostLink { .. }, Payload::OutputTargetStatus(_)) => {}
            (SetBondHostName(update), Payload::HostInfo(info))
                if self.identity().is_some_and(|bond| {
                    bond.host == info.host_id && Some(bond.generation) == update.generation()
                }) && update.name() == info.name => {}
            (
                SetSetting {
                    id, target, value, ..
                },
                Payload::Setting(setting),
            ) if id == setting.id && target == setting.target && value == setting.value => {}
            _ => self.cycle_failed = true,
        }
    }
}

fn platform_read(target: OutputTarget) -> ManagementCommand {
    ManagementCommand::GetSetting {
        id: SettingId::DestinationPlatform,
        target: SettingTarget::Destination(target),
    }
}

fn requires_wired(command: ManagementCommand) -> bool {
    matches!(
        command,
        ManagementCommand::SetWiredHostLink { .. }
            | ManagementCommand::GetSetting {
                target: SettingTarget::Destination(OutputTarget::Wired),
                ..
            }
            | ManagementCommand::SetSetting {
                target: SettingTarget::Destination(OutputTarget::Wired),
                ..
            }
    )
}

fn is_bond_work(command: ManagementCommand) -> bool {
    matches!(
        command,
        ManagementCommand::GetHostInfo(_)
            | ManagementCommand::SetBondHostName(_)
            | ManagementCommand::SetWiredHostLink { .. }
            | ManagementCommand::GetSetting {
                target: SettingTarget::Destination(OutputTarget::Ble(_)),
                ..
            }
            | ManagementCommand::SetSetting {
                target: SettingTarget::Destination(OutputTarget::Ble(_)),
                ..
            }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: [u8; 6] = [1, 2, 3, 4, 5, 6];
    const SLOT: HostId = HostId(2);

    fn session(device_id: [u8; 6], generation: u32) -> ManagementClientSession {
        ManagementClientSession {
            device_id,
            host_id: Some(SLOT),
            bond_generation: BondGeneration::new(generation),
        }
    }

    fn bonds(generation: u32, linked: bool) -> ManagementBondState {
        ManagementBondState {
            generations: [
                None,
                BondGeneration::new(generation),
                None,
                None,
                None,
                None,
                None,
                None,
            ],
            wired_host: linked.then_some(SLOT),
        }
    }

    #[test]
    fn slot_eight_is_validated_only_after_receiving_the_second_page() {
        let mut sync = ComputerSync {
            extended: true,
            next_cycle: None,
            ..Default::default()
        };
        sync.observe_session(
            ManagementClientSession {
                host_id: Some(HostId(8)),
                ..session(DEVICE, 7)
            },
            false,
        );
        sync.observe_success(
            ManagementCommand::GetBondState,
            Payload::BondState(bonds(1, false)),
            WIRED,
        );
        assert_eq!(sync.identity(), None);
        complete_ok(
            &mut sync,
            ManagementCommand::GetUpperBondState,
            Payload::UpperBondState([None, None, None, BondGeneration::new(7)]),
            WIRED,
            Instant::now(),
        );
        assert_eq!(sync.identity().map(|b| b.host), Some(HostId(8)));
    }

    #[test]
    fn usb_identity_requires_the_same_device_and_live_generation() {
        let mut sync = ComputerSync::default();
        sync.observe_session(
            ManagementClientSession {
                host_id: None,
                bond_generation: None,
                device_id: DEVICE,
            },
            true,
        );
        assert!(!sync.observe_probe(session([9; 6], 1), Instant::now()));
        sync.observe_bonds(bonds(1, false));
        assert_eq!(sync.identity(), None);
        assert!(sync.observe_probe(session(DEVICE, 1), Instant::now()));
        assert_eq!(sync.identity().map(|bond| bond.host), Some(SLOT));

        sync.pending.push_back(ManagementCommand::SetWiredHostLink {
            ble_host: Some(SLOT),
            expected_generation: BondGeneration::new(1),
        });
        sync.observe_bonds(bonds(2, false));
        assert_eq!(sync.identity(), None);
        assert!(sync.pending.is_empty());
    }

    fn complete_ok(
        sync: &mut ComputerSync,
        command: ManagementCommand,
        payload: Payload,
        context: ComputerSyncContext,
        now: Instant,
    ) {
        assert_eq!(sync.next(now, context.wired), Some(command));
        sync.complete(
            command,
            Some(ManagementResponse {
                request_id: 1,
                result: ManagementResult::Ok,
                payload,
            }),
            context,
            now,
        );
    }

    fn identify(
        sync: &mut ComputerSync,
        state: ManagementBondState,
        context: ComputerSyncContext,
        settings_match: bool,
        now: Instant,
    ) {
        complete_ok(
            sync,
            ManagementCommand::GetSchema,
            Payload::Schema(hidshift::management::ManagementSchema {
                version: hidshift::settings::SETTINGS_SCHEMA_VERSION,
                setting_count: hidshift::settings::SETTING_COUNT as u8,
                history_capacity: 0,
                usb_capacity: 0,
                hash: if settings_match {
                    hidshift::settings::SETTINGS_SCHEMA_HASH
                } else {
                    0
                },
                firmware_major: 0,
                firmware_minor: 0,
                firmware_patch: 0,
                capabilities: hidshift::management::MANAGEMENT_CAPABILITY_GUARDED_COMPUTER_SYNC,
            }),
            context,
            now,
        );
        let mut client_session = session(DEVICE, 1);
        if context.usb {
            client_session.host_id = None;
            client_session.bond_generation = None;
        }
        complete_ok(
            sync,
            ManagementCommand::GetClientSession,
            Payload::ClientSession(client_session),
            context,
            now,
        );
        if context.usb && sync.identity().is_none() {
            assert!(sync.observe_probe(session(DEVICE, 1), now));
        }
        complete_ok(
            sync,
            ManagementCommand::GetBondState,
            Payload::BondState(state),
            context,
            now,
        );
    }

    const WIRED: ComputerSyncContext = ComputerSyncContext {
        usb: true,
        wired: true,
        name: None,
        platform: 3,
    };

    #[test]
    fn a_failed_link_is_retried_and_an_external_clear_is_reconciled() {
        let mut sync = ComputerSync::default();
        let now = Instant::now();
        let expected = ManagementCommand::SetWiredHostLink {
            ble_host: Some(SLOT),
            expected_generation: BondGeneration::new(1),
        };

        identify(&mut sync, bonds(1, false), WIRED, false, now);
        assert_eq!(sync.next(now, true), Some(expected));
        sync.complete(
            expected,
            Some(ManagementResponse {
                request_id: 1,
                result: ManagementResult::HostNotFound,
                payload: Payload::None,
            }),
            WIRED,
            now,
        );
        assert_eq!(sync.next(now + Duration::from_secs(1), true), None);

        let retry = now + Duration::from_secs(2);
        identify(&mut sync, bonds(1, false), WIRED, false, retry);
        assert_eq!(sync.next(retry, true), Some(expected));
        // An acknowledgement can be lost after the write applied. Read back the
        // association on the next retry and avoid issuing the same write again.
        sync.complete(expected, None, WIRED, retry);
        assert_eq!(sync.next(retry + Duration::from_secs(4), true), None);
        let retry = retry + Duration::from_secs(5);
        identify(&mut sync, bonds(1, true), WIRED, false, retry);
        assert_eq!(sync.next(retry, true), None);

        let externally_cleared = retry + REFRESH_INTERVAL;
        identify(&mut sync, bonds(1, false), WIRED, false, externally_cleared);
        assert_eq!(sync.next(externally_cleared, true), Some(expected));
    }

    #[test]
    fn a_schema_timeout_retries_on_the_same_transport() {
        let mut sync = ComputerSync::default();
        let now = Instant::now();
        assert_eq!(sync.next(now, true), Some(ManagementCommand::GetSchema));
        sync.complete(ManagementCommand::GetSchema, None, WIRED, now);
        assert_eq!(sync.next(now, true), None);
        assert_eq!(
            sync.next(now + Duration::from_secs(2), true),
            Some(ManagementCommand::GetSchema)
        );
    }

    #[test]
    fn a_manual_name_and_matching_platform_need_no_write() {
        let mut sync = ComputerSync::default();
        let now = Instant::now();
        let context = ComputerSyncContext {
            usb: false,
            wired: false,
            name: Some(ManagementHostName::from_ascii("Desktop").unwrap()),
            platform: 3,
        };
        identify(&mut sync, bonds(1, false), context, true, now);
        complete_ok(
            &mut sync,
            ManagementCommand::GetHostInfo(SLOT),
            Payload::HostInfo(hidshift::management::ManagementHostInfo {
                host_id: SLOT,
                name: ManagementHostName::from_ascii("Manual").unwrap(),
                name_source: 2,
                status: hidshift::management::ManagementHostStatus::empty(),
            }),
            context,
            now,
        );
        let target = OutputTarget::Ble(SLOT);
        complete_ok(
            &mut sync,
            platform_read(target),
            Payload::Setting(hidshift::management::ManagementSetting {
                id: SettingId::DestinationPlatform,
                target: SettingTarget::Destination(target),
                value: context.platform,
            }),
            context,
            now,
        );
        assert_eq!(sync.next(now, false), None);
    }
}
