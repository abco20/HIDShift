use super::{OutputTarget, OutputTargetAvailability};
use crate::ids::{HOST_SLOT_COUNT, HostId};

use OutputTarget::{Ble, Wired};
use OutputTargetAvailability::{Ready, Unavailable};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransitionReason {
    Select,
    LinkChanged,
    WiredLost,
    BleDisconnected(HostId),
    Pause(HostId),
    Forget(HostId),
    ReadinessChanged,
}

#[derive(Clone, Copy)]
pub(crate) struct RoutingInputs {
    pub(crate) selected: OutputTarget,
    pub(crate) linked: Option<HostId>,
    pub(crate) wired: OutputTargetAvailability,
    pub(crate) unconfigured_timed_out: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedRoute {
    pub(crate) selected: OutputTarget,
    pub(crate) active: Option<OutputTarget>,
    pub(crate) availability: OutputTargetAvailability,
}

impl ResolvedRoute {
    fn new(
        selected: OutputTarget,
        route: OutputTarget,
        availability: OutputTargetAvailability,
    ) -> Self {
        Self {
            selected,
            active: (availability == Ready).then_some(route),
            availability,
        }
    }

    /// A selected BLE host still supplies status and LEDs while waiting for readiness.
    pub(crate) fn tracked_ble_host(self) -> Option<HostId> {
        match (self.active, self.selected) {
            (Some(Ble(host)), _) | (_, Ble(host)) => Some(host),
            _ => None,
        }
    }
}

pub(crate) fn computer_selection(target: OutputTarget, linked: Option<HostId>) -> OutputTarget {
    match target {
        Ble(host) if linked == Some(host) => Wired,
        target => target,
    }
}

impl RoutingInputs {
    /// No change, or the new BLE slot to suppress (None restores normal reconnect).
    pub(crate) fn suppression_change(
        self,
        selected: OutputTarget,
        previous: Option<HostId>,
    ) -> Option<Option<HostId>> {
        let suppressed = match (selected, self.wired) {
            (Wired, Ready) => self.linked,
            // Preserve suppression through re-enumeration, but don't start it during USB setup.
            (Wired, OutputTargetAvailability::ConnectedNotReady)
                if !self.unconfigured_timed_out =>
            {
                previous.filter(|host| Some(*host) == self.linked)
            }
            _ => None,
        };
        (suppressed != previous).then_some(suppressed)
    }

    pub(crate) fn after_event(
        self,
        previous_active: Option<OutputTarget>,
        reason: TransitionReason,
        ble: impl Fn(HostId) -> OutputTargetAvailability,
    ) -> ResolvedRoute {
        let selected = computer_selection(self.selected, self.linked);
        // USB setup may delay a new BLE route, but it must not interrupt the
        // linked BLE route already carrying input.
        let keep_linked_ble = self
            .linked
            .is_some_and(|host| previous_active == Some(Ble(host)));
        let route = self.resolve_computer(selected, keep_linked_ble, &ble);
        if route.active.is_some() {
            return route;
        }

        match selected {
            Wired
                if self.linked.is_some()
                    && self.wired_allows_ble()
                    && (reason == TransitionReason::WiredLost || keep_linked_ble) =>
            {
                self.next_ready_route(selected, keep_linked_ble, &ble)
                    .unwrap_or(route)
            }
            Ble(host) if reason == TransitionReason::Pause(host) => self
                .next_ready_route(selected, keep_linked_ble, &ble)
                .unwrap_or_else(|| self.resolve_computer(Wired, keep_linked_ble, &ble)),
            Ble(_)
                if matches!(reason, TransitionReason::BleDisconnected(host)
                if previous_active == Some(Ble(host))) =>
            {
                self.next_ready_route(selected, keep_linked_ble, &ble)
                    .unwrap_or(route)
            }
            _ => route,
        }
    }

    pub(crate) fn resolve(self, ble: impl Fn(HostId) -> OutputTargetAvailability) -> ResolvedRoute {
        self.resolve_computer(computer_selection(self.selected, self.linked), false, &ble)
    }

    pub(crate) fn next_ready_target(
        self,
        ble: impl Fn(HostId) -> OutputTargetAvailability,
    ) -> Option<OutputTarget> {
        self.next_ready_route(computer_selection(self.selected, self.linked), false, &ble)?
            .active
    }

    fn wired_allows_ble(self) -> bool {
        self.wired == Unavailable || self.unconfigured_timed_out
    }

    fn resolve_computer(
        self,
        selected: OutputTarget,
        keep_linked_ble: bool,
        ble: &impl Fn(HostId) -> OutputTargetAvailability,
    ) -> ResolvedRoute {
        match selected {
            Ble(host) => ResolvedRoute::new(selected, selected, ble(host)),
            Wired => {
                if self.wired != Ready
                    && (self.wired_allows_ble() || keep_linked_ble)
                    && let Some(host) = self.linked
                {
                    let availability = ble(host);
                    if availability == Ready || self.wired == Unavailable {
                        return ResolvedRoute::new(Wired, Ble(host), availability);
                    }
                }
                ResolvedRoute::new(Wired, Wired, self.wired)
            }
        }
    }

    fn next_ready_route(
        self,
        selected: OutputTarget,
        keep_linked_ble: bool,
        ble: &impl Fn(HostId) -> OutputTargetAvailability,
    ) -> Option<ResolvedRoute> {
        let selected_index = match selected {
            Wired => 0,
            Ble(host) => usize::from(host.0.min(HOST_SLOT_COUNT as u8)),
        };
        for offset in 1..=HOST_SLOT_COUNT {
            let index = (selected_index + offset) % (HOST_SLOT_COUNT + 1);
            let computer = if index == 0 {
                Wired
            } else {
                let host = HostId(index as u8);
                if self.linked == Some(host) {
                    continue;
                }
                Ble(host)
            };
            let route = self.resolve_computer(computer, keep_linked_ble, ble);
            if route.active.is_some() {
                return Some(route);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use OutputTargetAvailability::ConnectedNotReady;

    const LINKED: HostId = HostId(1);
    const OTHER: HostId = HostId(2);
    const INPUTS: RoutingInputs = RoutingInputs {
        selected: Wired,
        linked: Some(LINKED),
        wired: Unavailable,
        unconfigured_timed_out: false,
    };

    #[test]
    fn wired_has_priority_even_when_the_linked_ble_route_was_active() {
        let inputs = RoutingInputs {
            selected: Ble(LINKED),
            wired: Ready,
            ..INPUTS
        };
        assert_eq!(
            inputs.after_event(
                Some(Ble(LINKED)),
                TransitionReason::ReadinessChanged,
                |_| Ready
            ),
            ResolvedRoute {
                selected: Wired,
                active: Some(Wired),
                availability: Ready,
            }
        );
    }

    #[test]
    fn unconfigured_usb_uses_ble_after_grace_or_to_keep_an_existing_route() {
        let inputs = RoutingInputs {
            wired: ConnectedNotReady,
            ..INPUTS
        };
        let resolve = |inputs: RoutingInputs, active| {
            inputs.after_event(active, TransitionReason::ReadinessChanged, |_| Ready)
        };
        assert_eq!(
            resolve(inputs, None),
            ResolvedRoute {
                selected: Wired,
                active: None,
                availability: ConnectedNotReady,
            }
        );
        assert_eq!(resolve(inputs, Some(Ble(LINKED))).active, Some(Ble(LINKED)));
        assert_eq!(
            resolve(
                RoutingInputs {
                    unconfigured_timed_out: true,
                    ..inputs
                },
                None
            )
            .active,
            Some(Ble(LINKED))
        );
        assert_eq!(
            RoutingInputs {
                unconfigured_timed_out: true,
                ..inputs
            }
            .resolve(|_| Unavailable)
            .availability,
            ConnectedNotReady
        );
    }

    #[test]
    fn wired_computer_falls_back_only_on_loss_of_its_last_usable_transport() {
        let ready = |host| if host == OTHER { Ready } else { Unavailable };
        assert_eq!(
            INPUTS
                .after_event(None, TransitionReason::Select, ready)
                .selected,
            Wired
        );
        assert_eq!(
            INPUTS
                .after_event(None, TransitionReason::WiredLost, ready)
                .active,
            Some(Ble(OTHER))
        );
        assert_eq!(
            INPUTS
                .after_event(
                    Some(Ble(LINKED)),
                    TransitionReason::BleDisconnected(LINKED),
                    ready
                )
                .active,
            Some(Ble(OTHER))
        );
        assert_eq!(
            RoutingInputs {
                linked: None,
                ..INPUTS
            }
            .after_event(None, TransitionReason::WiredLost, ready)
            .selected,
            Wired
        );
    }

    #[test]
    fn pause_can_move_off_an_unready_ble_selection_but_disconnect_requires_an_active_route() {
        let inputs = RoutingInputs {
            selected: Ble(OTHER),
            ..INPUTS
        };
        assert_eq!(
            inputs
                .after_event(None, TransitionReason::BleDisconnected(OTHER), |_| {
                    Unavailable
                })
                .selected,
            Ble(OTHER)
        );
        assert_eq!(
            inputs
                .after_event(None, TransitionReason::Pause(OTHER), |_| Unavailable)
                .selected,
            Wired
        );
        assert_eq!(
            inputs
                .after_event(
                    Some(Ble(OTHER)),
                    TransitionReason::BleDisconnected(OTHER),
                    |_| Ready
                )
                .selected,
            Ble(OTHER)
        );
        assert_eq!(
            inputs.after_event(
                Some(Ble(OTHER)),
                TransitionReason::BleDisconnected(OTHER),
                |host| { if host == LINKED { Ready } else { Unavailable } }
            ),
            ResolvedRoute {
                selected: Wired,
                active: Some(Ble(LINKED)),
                availability: Ready
            }
        );
    }

    #[test]
    fn physical_cycle_collapses_wired_and_linked_ble_into_one_computer() {
        let ready = |host| {
            if host == LINKED || host == OTHER {
                Ready
            } else {
                Unavailable
            }
        };
        for selected in [Wired, Ble(LINKED)] {
            assert_eq!(
                RoutingInputs { selected, ..INPUTS }.next_ready_target(ready),
                Some(Ble(OTHER))
            );
            assert_eq!(
                RoutingInputs { selected, ..INPUTS }.next_ready_target(|host| if host == LINKED {
                    Ready
                } else {
                    Unavailable
                }),
                None
            );
        }
        assert_eq!(
            RoutingInputs {
                selected: Ble(OTHER),
                ..INPUTS
            }
            .next_ready_target(ready),
            Some(Ble(LINKED))
        );
    }

    #[test]
    fn ble_only_cycle_skips_unready_slots_and_wraps() {
        let ready = |host| {
            if host == LINKED || host == HostId(3) {
                Ready
            } else {
                Unavailable
            }
        };
        for (selected, next) in [(LINKED, HostId(3)), (HostId(3), LINKED)] {
            assert_eq!(
                RoutingInputs {
                    selected: Ble(selected),
                    linked: None,
                    ..INPUTS
                }
                .next_ready_target(ready),
                Some(Ble(next))
            );
        }
    }
}
