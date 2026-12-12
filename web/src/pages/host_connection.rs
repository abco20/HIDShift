use hidshift::{
    ids::HostId,
    management::{
        ManagementCommand, ManagementHostStatus, ManagementOutputTarget,
        ManagementOutputTargetStatus, ManagementStatus,
    },
};
use hidshift_client::host_index;
use leptos::prelude::*;

use crate::app::{CommandSender, text};
use crate::state::Locale;

#[derive(Clone, Copy)]
pub(super) enum ConnectionState {
    Connected,
    Standby,
    Paused,
    Disconnected,
}

impl ConnectionState {
    pub(super) fn ready(active: bool) -> Self {
        if active {
            Self::Connected
        } else {
            Self::Standby
        }
    }

    pub(super) fn for_unready_host(flags: ManagementHostStatus) -> Self {
        if flags.reconnect_paused {
            Self::Paused
        } else if flags.connected {
            Self::Standby
        } else {
            Self::Disconnected
        }
    }

    fn label(self, locale: Locale) -> &'static str {
        match self {
            Self::Connected => text(locale, "接続中", "Connected"),
            Self::Standby => text(locale, "待機中", "Standby"),
            Self::Paused => text(locale, "一時停止中", "Paused"),
            Self::Disconnected => text(locale, "未接続", "Disconnected"),
        }
    }

    pub(super) fn badge(self, locale: Locale) -> impl IntoView {
        let class = match self {
            Self::Connected | Self::Standby => "state connected",
            Self::Paused => "state waiting",
            Self::Disconnected => "state",
        };
        view! { <span class=class>{self.label(locale)}</span> }
    }
}

pub(super) fn ready_output(
    status: ManagementStatus,
    mut output: ManagementOutputTargetStatus,
) -> ManagementOutputTargetStatus {
    // A connection command returns host flags before the next output status arrives.
    for (index, host) in status.hosts.iter().enumerate() {
        if !host.connected || host.reconnect_paused {
            output.ready_ble_mask &= !(1 << index);
        }
    }
    if let Some(ManagementOutputTarget::Ble(host)) = output.active
        && host_index(host).is_some_and(|index| output.ready_ble_mask & (1 << index) == 0)
    {
        output.active = None;
    }
    output
}

pub(super) fn unready_hosts(
    status: ManagementStatus,
    ready_ble_mask: u8,
) -> impl Iterator<Item = (usize, ManagementHostStatus)> {
    status
        .hosts
        .into_iter()
        .take(usize::from(status.host_count))
        .enumerate()
        .filter(move |(index, host)| host.known && ready_ble_mask & (1 << index) == 0)
}

fn connection_action(
    host: HostId,
    flags: ManagementHostStatus,
    locale: Locale,
) -> Option<(ManagementCommand, &'static str)> {
    flags.bonded.then(|| {
        if flags.reconnect_paused {
            (
                ManagementCommand::ConnectHost(host),
                text(locale, "接続", "Connect"),
            )
        } else if !flags.connected {
            (
                ManagementCommand::DisconnectHost(host),
                text(locale, "再接続を停止", "Pause reconnect"),
            )
        } else {
            (
                ManagementCommand::DisconnectHost(host),
                text(locale, "切断", "Disconnect"),
            )
        }
    })
}

pub(super) fn connection_button(
    host: HostId,
    flags: ManagementHostStatus,
    busy: RwSignal<bool>,
    send: CommandSender,
    locale: Locale,
) -> impl IntoView {
    connection_action(host, flags, locale).map(|(command, label)| {
        view! {
            <button type="button" class="secondary compact" disabled=move || busy.get()
                on:click=move |_| send(command)>{label}</button>
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift::{
        management::ManagementUsbPresentationKind, output_target::OutputTargetAvailability,
    };

    #[test]
    fn host_badges_are_localized_for_each_connection_state() {
        let disconnected = ManagementHostStatus::empty();
        let connected = ManagementHostStatus {
            connected: true,
            ..disconnected
        };
        let paused = ManagementHostStatus {
            reconnect_paused: true,
            ..connected
        };
        for (state, ja, en) in [
            (ConnectionState::ready(true), "接続中", "Connected"),
            (ConnectionState::ready(false), "待機中", "Standby"),
            (
                ConnectionState::for_unready_host(connected),
                "待機中",
                "Standby",
            ),
            (
                ConnectionState::for_unready_host(paused),
                "一時停止中",
                "Paused",
            ),
            (
                ConnectionState::for_unready_host(disconnected),
                "未接続",
                "Disconnected",
            ),
        ] {
            assert_eq!(state.label(Locale::Ja), ja);
            assert_eq!(state.label(Locale::En), en);
        }
    }

    #[test]
    fn bonded_hosts_offer_the_matching_command_and_label() {
        let host = HostId(3);
        let unbonded = ManagementHostStatus {
            known: true,
            ..ManagementHostStatus::empty()
        };
        let disconnected = ManagementHostStatus {
            bonded: true,
            ..unbonded
        };
        let connected = ManagementHostStatus {
            connected: true,
            ..disconnected
        };
        let paused = ManagementHostStatus {
            reconnect_paused: true,
            ..disconnected
        };
        for (locale, connect, disconnect) in [
            (Locale::Ja, "接続", "切断"),
            (Locale::En, "Connect", "Disconnect"),
        ] {
            assert_eq!(connection_action(host, unbonded, locale), None);
            assert_eq!(
                connection_action(host, paused, locale),
                Some((ManagementCommand::ConnectHost(host), connect))
            );
            assert_eq!(
                connection_action(host, connected, locale),
                Some((ManagementCommand::DisconnectHost(host), disconnect))
            );
            assert_eq!(
                connection_action(host, disconnected, locale),
                Some((
                    ManagementCommand::DisconnectHost(host),
                    text(locale, "再接続を停止", "Pause reconnect")
                ))
            );
        }
    }

    #[test]
    fn new_host_flags_hide_select_even_before_the_output_status_refreshes() {
        let mut status = ManagementStatus::empty(4);
        let connected = ManagementHostStatus {
            known: true,
            connected: true,
            bonded: true,
            ..ManagementHostStatus::empty()
        };
        status.hosts[0] = ManagementHostStatus {
            reconnect_paused: true,
            ..connected
        };
        status.hosts[1] = ManagementHostStatus {
            connected: false,
            ..connected
        };
        status.hosts[2] = connected;
        let target = ManagementOutputTarget::Ble(HostId(1));
        let output = ready_output(
            status,
            ManagementOutputTargetStatus {
                selected: target,
                active: Some(target),
                availability: OutputTargetAvailability::Ready,
                wired_ready: true,
                ready_ble_mask: 0b0111,
                effective_presentation: ManagementUsbPresentationKind::Fallback,
                mirror_configured: false,
                operation_id: 0,
            },
        );
        assert_eq!(output.ready_ble_mask, 0b0100);
        assert_eq!(output.active, None);
        assert_eq!(output.selected, target);
        assert!(output.wired_ready);
        assert_eq!(
            unready_hosts(status, output.ready_ble_mask)
                .map(|(index, _)| index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
    }
}
