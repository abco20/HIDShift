use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Result, ensure};
use hidshift::e2e::E2eCommand;
use hidshift::ids::HostId;
use hidshift::management::{ManagementCommand, ManagementResponsePayload};

use crate::bluetooth::{
    bluetoothctl, discover_hidshift_address, pair_linux_host, power_on_linux_bluetooth,
    wait_linux_link,
};
use crate::cli::Args;
use crate::evdev::LinuxInputObserver;
use crate::flash::{DUT_CHIP, build_and_flash, resolve_ports};
use crate::latency::{run_latency_tests, synchronize_dut_clock, synchronize_probe_clock};
use crate::management::{read_management_status, select_ble_host, start_pairing};
use crate::report::{ClockSyncStats, RadioMeasurements, TestResult, write_radio_report};
use crate::serial::{Harness, Source, open_harness, wait_for_dut_readiness};
use crate::stability::run_stability_test;

pub(super) fn run_suite(args: &Args, repo: &Path) -> Result<()> {
    let (dut, probe, probe_chip) = resolve_ports(args, repo)?;

    println!("DUT   {} ({DUT_CHIP})", dut.display());
    println!("Probe {} ({})", probe.display(), probe_chip.espflash_name());
    if !args.skip_flash {
        build_and_flash(repo, &dut, &probe, probe_chip)?;
    } else {
        let _ = bluetoothctl(&["power", "off"], 10);
    }

    let mut harness = open_harness(&dut, &probe)?;
    // Opening a CH340 serial port can reset the DUT. A sequence-tagged,
    // idempotent Hello retry proves that the current boot is accepting UART
    // commands without replaying any input or management mutation.
    wait_for_dut_readiness(&mut harness, Duration::from_secs(12))?;
    if !args.skip_flash {
        for attempt in 1..=3 {
            start_pairing(&mut harness, HostId(1))?;
            match harness.wait_marker(
                Source::Probe,
                "@HIDSHIFT-PROBE:SUBSCRIBED",
                Duration::from_secs(35),
            ) {
                Ok(_) => break,
                Err(error) if attempt < 3 => {
                    println!(
                        "Probe pairing attempt {attempt} did not reach subscriptions: {error}; retrying"
                    );
                    thread::sleep(Duration::from_secs(2));
                }
                Err(error) => return Err(error),
            }
        }
    }
    // Fresh pairing performs a planned BLE restart for the critical bond
    // write. A restored bond does not. Wait past that window, then prove the
    // current subscription with a real report instead of inferring state from
    // boot logs that may still be buffered by a USB/UART bridge.
    harness.drain_for(Duration::from_secs(7));
    select_ble_host(&mut harness, HostId(1))?;
    harness.wait_transport_ready(Duration::from_secs(45))?;

    let mut tests = run_functional_raw_tests(&mut harness)?;
    // The functional suite ends with ReleaseAll, whose notification can still
    // be queued on the Probe serial stream. Do not let that tail satisfy the
    // first latency measurements.
    harness.drain_for(Duration::from_millis(250));
    if args.skip_linux {
        tests.push(TestResult {
            name: "linux_evdev".into(),
            passed: true,
            detail: "skipped by --skip-linux".into(),
        });
    } else {
        tests.extend(run_linux_evdev_test(&mut harness)?);
        // Let the host switch settle before measuring the retained two-host session.
        harness.drain_for(Duration::from_secs(3));
    }

    const CLOCK_SAMPLES: usize = 20;
    let probe_clock = synchronize_probe_clock(&mut harness, CLOCK_SAMPLES)?;
    let dut_clock = synchronize_dut_clock(&mut harness, CLOCK_SAMPLES)?;
    let (keyboard, mouse) =
        run_latency_tests(&mut harness, args.latency_samples, probe_clock, dut_clock)?;
    let stability = run_stability_test(&mut harness, Duration::from_secs(args.stability_seconds))?;
    let clock_sync = ClockSyncStats {
        samples_per_device: CLOCK_SAMPLES,
        probe_best_round_trip_ms: probe_clock.round_trip.as_secs_f64() * 1_000.0,
        dut_best_round_trip_ms: dut_clock.round_trip.as_secs_f64() * 1_000.0,
        combined_uncertainty_ms: (probe_clock.round_trip + dut_clock.round_trip).as_secs_f64()
            * 500.0,
    };
    write_radio_report(
        args,
        repo,
        &dut,
        &probe,
        tests,
        RadioMeasurements {
            keyboard,
            mouse,
            clock_sync,
            stability,
        },
    )
}

fn run_functional_raw_tests(harness: &mut Harness) -> Result<Vec<TestResult>> {
    harness.send(E2eCommand::ReleaseAll)?;
    harness.drain_for(Duration::from_millis(100));
    let cases = [
        (
            "raw_keyboard_modifier_6kro",
            E2eCommand::Keyboard {
                modifiers: 0x02,
                keys: [4, 5, 6, 7, 8, 9],
            },
            "keyboard",
            vec![0x02, 0, 4, 5, 6, 7, 8, 9],
        ),
        (
            "raw_mouse",
            E2eCommand::Mouse {
                buttons: 3,
                x: 10,
                y: -7,
                wheel: 2,
                pan: -1,
            },
            "mouse",
            vec![3, 10, 0, 249, 255, 2, 255],
        ),
        (
            "raw_consumer",
            E2eCommand::Consumer { usage: 0x00e9 },
            "consumer",
            vec![0xe9, 0],
        ),
    ];
    let mut results = Vec::new();
    for (name, command, kind, expected) in cases {
        harness.send(command)?;
        harness.await_notification(kind, &expected, Duration::from_secs(2))?;
        results.push(TestResult {
            name: name.into(),
            passed: true,
            detail: format!("received {kind} {expected:02x?}"),
        });
    }
    harness.send(E2eCommand::ReleaseAll)?;
    Ok(results)
}

fn run_linux_evdev_test(harness: &mut Harness) -> Result<Vec<TestResult>> {
    power_on_linux_bluetooth()?;
    // A fresh Probe bond is persisted through a planned BLE-stack restart.
    // trouble-host 0.6 releases its single global pairing state on that
    // disconnect, so wait for the bonded Probe transport before pairing the
    // second host.
    thread::sleep(Duration::from_secs(10));
    harness.wait_transport_ready(Duration::from_secs(30))?;
    let status = read_management_status(harness)?;
    let linux_bonded = status.hosts[1].bonded;
    if !linux_bonded {
        start_pairing(harness, HostId(2))?;
    }
    println!("provisioning: LinuxAdvertising");
    let address = discover_hidshift_address()?;
    if !linux_bonded {
        println!("provisioning: LinuxPair");
        pair_linux_host(&address, || start_pairing(harness, HostId(2)))?;
    } else {
        println!("provisioning: LinuxPair reused bonded host 2 ({address})");
    }
    bluetoothctl(&["trust", &address], 10)?;
    // A fresh DUT bond is persisted by a planned BLE stack restart. Let that
    // finish before asking BlueZ to restore the encrypted connection.
    println!("provisioning: LinuxLink");
    wait_linux_link(&address, Duration::from_secs(60))?;
    select_ble_host(harness, HostId(2))?;
    thread::sleep(Duration::from_secs(2));

    let mut input = LinuxInputObserver::open_bluetooth("HIDShift", Duration::from_secs(10))?;
    input.drain();
    harness.send(E2eCommand::Keyboard {
        modifiers: 0,
        keys: [4, 0, 0, 0, 0, 0],
    })?;
    let event = input.wait_for(1, 30, 1, Duration::from_secs(3))?;
    harness.send(E2eCommand::ReleaseAll)?;
    select_ble_host(harness, HostId(1))?;
    harness.wait_transport_ready(Duration::from_secs(10))?;
    let request_id = harness.send_management(ManagementCommand::GetStatus)?;
    let response = harness.wait_management_response(request_id, Duration::from_secs(3))?;
    let both_connected = matches!(
        response.payload,
        ManagementResponsePayload::Status(status)
            if status.hosts[0].connected
                && status.hosts[0].encrypted
                && status.hosts[1].connected
                && status.hosts[1].encrypted
                && status.active_host == Some(HostId(1))
    );
    ensure!(
        both_connected,
        "DUT did not retain encrypted Probe and Linux sessions"
    );
    Ok(vec![
        TestResult {
            name: "linux_evdev_keyboard".into(),
            passed: true,
            detail: format!(
                "{} HIDShift event devices; type={} code={} value={}",
                input.device_count(),
                event.event_type,
                event.code,
                event.value
            ),
        },
        TestResult {
            name: "two_encrypted_sessions".into(),
            passed: true,
            detail: "Probe active while Linux remains connected".into(),
        },
    ])
}
