use super::*;
use crate::ble::reconnect::BlePeerAdmission;
use crate::ble::test_fixtures::{peer, stored_host};
use crate::bridge::NotifyReason;
use crate::reports::{BleHidReport, BleKeyboard6KroReport};

fn restored() -> BleControlState {
    let mut storage = StorageState::new(1);
    for id in [8, 1, 4] {
        storage.push_host(stored_host(id, peer(id))).unwrap();
    }
    BleControlState::new(Some(&storage))
}

#[test]
fn handoff_protects_the_active_link_and_expires_only_the_reserved_slot() {
    let mut state = restored();
    let mut slots = BleConnectionSlots::<2>::new();
    for id in [1, 4] {
        slots.connect_first_free(HostId(id), peer(id)).unwrap();
        state.connected(HostId(id));
    }
    let activate = |id| BleTaskCommand::ActivateInput {
        host_id: HostId(id),
    };
    let first = state.apply_command(activate(1), &slots, || 0);
    assert!(!first.restart_advertising);
    assert_eq!(first.disconnect_slot, None);
    let handoff = state.apply_command(activate(8), &slots, || 500);
    assert!(handoff.restart_advertising);
    assert_eq!(handoff.disconnect_slot, Some(1));
    slots.set_disconnected(1).unwrap();
    assert_eq!(state.request_deadline_ms(), Some(30_500));
    let before = state.connection_policy(&slots, 30_499);
    assert!(matches!(
        before.admit(state.profiles(), peer(4)),
        BlePeerAdmission::RejectBonded(_)
    ));
    assert!(matches!(
        before.admit(state.profiles(), peer(8)),
        BlePeerAdmission::Reconnect(_)
    ));
    let after = state.connection_policy(&slots, 30_500);
    assert_eq!(state.request_deadline_ms(), None);
    assert!(matches!(
        after.admit(state.profiles(), peer(4)),
        BlePeerAdmission::Reconnect(_)
    ));
}

#[test]
fn pairing_owns_its_deadline_and_closing_it_clears_backoff() {
    let mut state = restored();
    let slots = BleConnectionSlots::<1>::new();
    let _ = state.apply_command(
        BleTaskCommand::ActivateInput { host_id: HostId(8) },
        &slots,
        || 1,
    );
    let host_id = HostId(5);
    let _ = state.apply_command(BleTaskCommand::AllowPairing { host_id }, &slots, || {
        panic!("pairing owns its deadline")
    });
    assert_eq!(state.request_deadline_ms(), None);
    assert_eq!(
        state
            .connection_policy(&slots, 3)
            .admit(state.profiles(), peer(5)),
        BlePeerAdmission::Pair(host_id)
    );
    state.record_pairing_failure(peer(5), 4);
    assert!(state.pairing_backoff_remaining_ms(peer(5), 5).is_some());
    let _ = state.apply_command(BleTaskCommand::RejectPairing { host_id }, &slots, || 5);
    assert_eq!(state.pairing_host(), None);
    assert_eq!(state.pairing_backoff_remaining_ms(peer(5), 6), None);
}

#[test]
fn release_passes_before_old_input_is_dropped_and_activation_reopens_the_gate() {
    let host_id = HostId(8);
    let slots = BleConnectionSlots::<1>::new();
    let mut state = restored();
    let notify = |reason| BleTaskCommand::Notify {
        host_id,
        reason,
        report: BleHidReport::Keyboard(BleKeyboard6KroReport::release()),
    };
    let no_clock = || panic!("notifications must not read the clock");
    for reason in [
        NotifyReason::TargetSwitchRelease,
        NotifyReason::SafetyRelease,
    ] {
        assert!(
            !state
                .apply_command(notify(reason), &slots, no_clock)
                .drop_notification
        );
        assert!(
            state
                .apply_command(notify(NotifyReason::InputEdge), &slots, no_clock)
                .drop_notification
        );
        let _ = state.apply_command(BleTaskCommand::ActivateInput { host_id }, &slots, || 10);
        assert!(
            !state
                .apply_command(notify(NotifyReason::Input), &slots, no_clock)
                .drop_notification
        );
        state.connected(host_id);
        assert_eq!(state.request_deadline_ms(), None);
    }
}

#[test]
fn clearing_a_replaced_bond_forgets_the_live_peer_and_cancels_its_reservation() {
    let mut state = restored();
    let slots = BleConnectionSlots::<1>::new();
    let host_id = HostId(8);
    let old = state.profile(host_id).unwrap().bond;
    let replacement = stored_host(8, peer(9)).bond.unwrap();
    assert!(state.record_bond(host_id, replacement));
    assert!(!state.record_bond(host_id, replacement));
    let _ = state.apply_command(BleTaskCommand::ActivateInput { host_id }, &slots, || 10);
    let effect = state.apply_command(
        BleTaskCommand::ClearBond { host_id, bond: old },
        &slots,
        || 11,
    );
    assert_eq!(effect.forget_peer, Some(peer(9)));
    assert!(state.profile(host_id).is_none());
    assert_eq!(state.request_deadline_ms(), None);
    assert!(state.profile(HostId(1)).is_some());
}

#[test]
fn a_new_bond_retains_early_subscriptions_only_for_its_own_host() {
    let mut state = restored();
    let host = HostId(5);
    let mouse = BleHidAttribute::MouseInputCccd;
    state.update_subscription(host, mouse, &[1, 0]);
    state.update_subscription(host, mouse, &[0]);
    assert!(state.profile(host).is_none());
    assert!(state.record_bond(host, stored_host(5, peer(5)).bond.unwrap()));
    let profile = state.profile(host).unwrap();
    assert!(profile.bonded);
    assert!(profile.mouse_cccd_enabled);
    assert!(!profile.keyboard_cccd_enabled);
    assert!(!state.profile(HostId(4)).unwrap().mouse_cccd_enabled);
    state.update_subscription(host, mouse, &[0, 0]);
    assert!(!state.profile(host).unwrap().mouse_cccd_enabled);
}

#[test]
fn pausing_cancels_a_request_and_resuming_works_with_global_reconnect_off() {
    let mut state = restored();
    let slots = BleConnectionSlots::<1>::new();
    let host_id = HostId(8);
    let pause = |paused| BleTaskCommand::SetHostReconnectPaused { host_id, paused };
    let _ = state.apply_command(
        BleTaskCommand::SetAutoReconnect { enabled: false },
        &slots,
        || 0,
    );
    let _ = state.apply_command(BleTaskCommand::ActivateInput { host_id }, &slots, || 20);
    assert_eq!(state.request_deadline_ms(), Some(30_020));
    let _ = state.apply_command(pause(true), &slots, || 30);
    assert_eq!(state.request_deadline_ms(), None);
    assert!(matches!(
        state
            .connection_policy(&slots, 31)
            .admit(state.profiles(), peer(8)),
        BlePeerAdmission::RejectBonded(_)
    ));
    let effect = state.apply_command(pause(false), &slots, || 40);
    assert!(effect.restart_advertising);
    assert_eq!(state.request_deadline_ms(), Some(30_040));
    assert!(matches!(
        state
            .connection_policy(&slots, 30_040)
            .admit(state.profiles(), peer(8)),
        BlePeerAdmission::Reconnect(_)
    ));
}
