use super::connection::record_ble_disconnected;
use super::{BLE_ATTRIBUTE_TABLE_SIZE, BLE_CONNECTIONS_MAX, BLE_DEVICE_NAME};
use crate::telemetry;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_time::Instant;
use hidshift::ble::runtime::{
    BleHidAttributeHandles, BleManagementReadback, gatt_write_message, security_changed_message,
};
use hidshift::ids::HostId;
use hidshift::management::{
    MANAGEMENT_EVENT_LEN, MANAGEMENT_REQUEST_LEN, MANAGEMENT_RESPONSE_LEN, ManagementDestination,
    ManagementRequest,
};
use hidshift::reports::{
    CONSUMER_REPORT_ID, CONSUMER_REPORT_LEN, HID_INFORMATION, INPUT_REPORT_TYPE,
    KEYBOARD_REPORT_ID, KEYBOARD_REPORT_LEN, MOUSE_REPORT_ID, MOUSE_REPORT_LEN, OUTPUT_REPORT_TYPE,
    V1_COMBINED_REPORT_MAP,
};
use hidshift::runtime::message::ControlMessage;
use hidshift::storage::StoredHostProfile;
use static_cell::StaticCell;
use trouble_host::att::{AttClient, AttReq, AttRsp};
use trouble_host::prelude::*;

// The GATT macro generates service fields that are consumed through generated
// attribute metadata, which rustc's dead-code analysis cannot see.
#[allow(dead_code)]
#[gatt_server(
    connections_max = BLE_CONNECTIONS_MAX,
    mutex_type = NoopRawMutex,
    attribute_table_size = BLE_ATTRIBUTE_TABLE_SIZE
)]
pub(crate) struct Server {
    pub(super) hid: HidService,
    pub(super) device_information: DeviceInformationService,
    pub(super) management: ManagementService,
}

static BLE_SERVER: StaticCell<Server> = StaticCell::new();

// Keep the generated attribute-table construction out of the BLE task's
// poll frame so its temporaries only occupy stack during startup.
#[inline(never)]
pub(crate) fn init_gatt_server() -> Result<&'static Server<'static>, &'static str> {
    let server = Server::new_with_config(GapConfig::Peripheral(PeripheralConfig {
        name: BLE_DEVICE_NAME,
        appearance: &appearance::human_interface_device::KEYBOARD,
    }))?;
    Ok(BLE_SERVER.init(server))
}

#[gatt_service(uuid = "7f510000-1b15-4f0d-9f4b-5b6d4f3a0001")]
pub(super) struct ManagementService {
    #[characteristic(
        uuid = "7f510001-1b15-4f0d-9f4b-5b6d4f3a0001",
        write,
        write_without_response,
        permissions(encrypted),
        value = [0; MANAGEMENT_REQUEST_LEN]
    )]
    request: [u8; MANAGEMENT_REQUEST_LEN],
    #[characteristic(
        uuid = "7f510002-1b15-4f0d-9f4b-5b6d4f3a0001",
        read,
        notify,
        permissions(encrypted),
        value = [0; MANAGEMENT_RESPONSE_LEN]
    )]
    pub(super) response: [u8; MANAGEMENT_RESPONSE_LEN],
    #[characteristic(
        uuid = "7f510003-1b15-4f0d-9f4b-5b6d4f3a0001",
        notify,
        permissions(encrypted),
        value = [0; MANAGEMENT_EVENT_LEN]
    )]
    pub(super) event: [u8; MANAGEMENT_EVENT_LEN],
}

#[gatt_service(uuid = "1812")]
pub(super) struct HidService {
    #[characteristic(uuid = "2a4a", read, permissions(encrypted), value = HID_INFORMATION)]
    hid_information: [u8; 4],
    #[characteristic(uuid = "2a4b", read, permissions(encrypted), value = V1_COMBINED_REPORT_MAP)]
    report_map: &'static [u8],
    #[characteristic(
        uuid = "2a4c",
        write_without_response,
        permissions(encrypted),
        value = 0
    )]
    control_point: u8,
    #[descriptor(uuid = "2908", read, value = [KEYBOARD_REPORT_ID, INPUT_REPORT_TYPE])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted), value = [0; KEYBOARD_REPORT_LEN])]
    pub(super) keyboard_input_report: [u8; KEYBOARD_REPORT_LEN],
    #[descriptor(uuid = "2908", read, value = [KEYBOARD_REPORT_ID, OUTPUT_REPORT_TYPE])]
    #[characteristic(
        uuid = "2a4d",
        read,
        write,
        write_without_response,
        permissions(encrypted),
        value = [0]
    )]
    keyboard_output_report: [u8; 1],
    #[descriptor(uuid = "2908", read, value = [MOUSE_REPORT_ID, INPUT_REPORT_TYPE])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted), value = [0; MOUSE_REPORT_LEN])]
    pub(super) mouse_input_report: [u8; MOUSE_REPORT_LEN],
    #[descriptor(uuid = "2908", read, value = [CONSUMER_REPORT_ID, INPUT_REPORT_TYPE])]
    #[characteristic(uuid = "2a4d", read, notify, permissions(encrypted), value = [0; CONSUMER_REPORT_LEN])]
    pub(super) consumer_input_report: [u8; CONSUMER_REPORT_LEN],
}

#[gatt_service(uuid = "180a")]
pub(super) struct DeviceInformationService {
    #[characteristic(uuid = "2a29", read, value = "HIDShift")]
    manufacturer_name: &'static str,
    #[characteristic(uuid = "2a24", read, value = "firmware")]
    model_number: &'static str,
}

pub(super) fn retain_gatt_service_fields(server: &Server) {
    let _ = &server.hid;
    let _ = &server.device_information;
    let _ = &server.management;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConnectionProgress {
    Stay,
    SecurityEstablished { bond_ready: bool },
    SecurityFailed,
    Disconnected { reason: u8 },
}

// One GATT event can publish a write plus an encryption update, or a
// disconnect plus its diagnostic. The connection loop drains these in order.
pub(super) type GattPublications = heapless::Deque<ControlMessage, 2>;

pub(super) fn restore_hid_subscriptions(
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    host: Option<&StoredHostProfile>,
) {
    let Some(mut table) = server.get_cccd_table(conn.raw()) else {
        log::warn!("firmware: missing CCCD table for admitted BLE peer");
        return;
    };
    let handles = ble_hid_attribute_handles(server);
    for (handle, enabled) in [
        (
            handles.keyboard_input_cccd,
            host.is_some_and(|host| host.keyboard_cccd_enabled),
        ),
        (
            handles.mouse_input_cccd,
            host.is_some_and(|host| host.mouse_cccd_enabled),
        ),
        (
            handles.consumer_input_cccd,
            host.is_some_and(|host| host.consumer_cccd_enabled),
        ),
        (
            handles.keyboard_output_cccd,
            host.is_some_and(|host| host.keyboard_output_cccd_enabled),
        ),
    ] {
        if let Some(handle) = handle {
            table.set_notify(handle, enabled);
        }
    }
    server.set_cccd_table(conn.raw(), table);
}

pub(super) async fn process_gatt_event<P>(
    event: GattConnectionEvent<'_, '_, P>,
    slot: usize,
    host_id: HostId,
    conn: &GattConnection<'_, '_, P>,
    server: &Server<'_>,
    publications: &mut GattPublications,
    encryption_reported: &mut bool,
    management_response: &mut BleManagementReadback,
) -> ConnectionProgress
where
    P: PacketPool,
{
    match event {
        GattConnectionEvent::Disconnected { reason } => {
            let reason = u8::from(reason);
            let active = record_ble_disconnected(host_id);
            let _ = publications.push_back(hidshift::ble::runtime::disconnected_message(host_id));
            let _ = publications.push_back(ControlMessage::DiagnosticsEvent(
                hidshift::runtime::RuntimeDiagnosticsEvent::BleDisconnected { host_id, reason },
            ));
            log::info!(
                "firmware: ble slot {} disconnected reason=0x{:02x} active_ble={}",
                slot,
                reason,
                active
            );
            ConnectionProgress::Disconnected { reason }
        }
        GattConnectionEvent::Gatt { event } => {
            // ATT has a short response deadline. Never wait for the shared runtime
            // queue before acknowledging a GATT request: USB input can legitimately
            // fill that queue and used to stall descriptor reads and CCCD writes.
            let runtime_message = match event {
                GattEvent::Read(event) if event.handle() == server.management.response.handle => {
                    let response = match event.payload().incoming() {
                        AttClient::Request(AttReq::ReadBlob { offset, .. }) => management_response
                            .value(offset)
                            .map(|data| AttRsp::ReadBlob { data }),
                        _ => management_response
                            .value(0)
                            .map(|data| AttRsp::Read { data }),
                    };
                    if let Some(response) = response {
                        let _ = event.into_payload().reply(response).await;
                    } else if let Ok(reply) = event.reject(AttErrorCode::INVALID_OFFSET) {
                        reply.send().await;
                    }
                    None
                }
                GattEvent::Read(event) => {
                    if let Ok(reply) = event.accept() {
                        reply.send().await;
                    }
                    None
                }
                GattEvent::Write(event) => {
                    let encrypted = conn
                        .raw()
                        .security_level()
                        .is_ok_and(|level| level.encrypted());
                    if !encrypted {
                        log::warn!(
                            "firmware: rejected unencrypted gatt write slot={} handle={}",
                            slot,
                            event.handle()
                        );
                        if let Ok(reply) = event.reject(AttErrorCode::INSUFFICIENT_ENCRYPTION) {
                            reply.send().await;
                        }
                        None
                    } else {
                        let message = if event.handle() == server.management.request.handle {
                            match ManagementRequest::decode(event.data()) {
                                Ok(request) => {
                                    management_response.clear();
                                    Some(ControlMessage::ManagementRequest {
                                        destination: ManagementDestination::Ble(host_id),
                                        request,
                                        now_ms: Instant::now().as_millis(),
                                    })
                                }
                                Err(err) => {
                                    log::warn!(
                                        "firmware: invalid management request slot={} err={:?}",
                                        slot,
                                        err
                                    );
                                    None
                                }
                            }
                        } else {
                            let handles = ble_hid_attribute_handles(server);
                            match gatt_write_message(
                                host_id,
                                true,
                                handles,
                                event.handle(),
                                event.data(),
                            ) {
                                Ok(message) => Some(message),
                                Err(err) => {
                                    log::warn!(
                                        "firmware: ble gatt write adapter failed slot={} handle={} err={:?}",
                                        slot,
                                        event.handle(),
                                        err
                                    );
                                    None
                                }
                            }
                        };
                        let reply = if event.handle() == server.management.request.handle
                            && message.is_none()
                        {
                            event.reject(AttErrorCode::INVALID_ATTRIBUTE_VALUE_LENGTH)
                        } else {
                            event.accept()
                        };
                        if let Ok(reply) = reply {
                            reply.send().await;
                        }
                        message
                    }
                }
                _ => {
                    if let Ok(reply) = event.accept() {
                        reply.send().await;
                    }
                    None
                }
            };

            // Once the peer has its ATT response, backpressure here is safe.
            if let Some(message) = runtime_message {
                let _ = publications.push_back(message);
            }
            if report_encryption_if_ready(slot, conn, publications, host_id, encryption_reported) {
                ConnectionProgress::SecurityEstablished { bond_ready: false }
            } else {
                ConnectionProgress::Stay
            }
        }
        GattConnectionEvent::BondedEncryptionEstablished => {
            if report_encryption_if_ready(slot, conn, publications, host_id, encryption_reported) {
                ConnectionProgress::SecurityEstablished { bond_ready: false }
            } else {
                ConnectionProgress::Stay
            }
        }
        GattConnectionEvent::PairingComplete {
            security_level,
            bond,
        } => {
            let bonded = bond.is_some();
            if security_level.encrypted() {
                *encryption_reported = true;
            }
            if let Some(bond) = bond.as_ref() {
                log::debug!(
                    "firmware: ble slot {} pairing bond bonded={} level={:?}",
                    slot,
                    bond.is_bonded,
                    bond.security_level
                );
            }
            let _ = publications.push_back(security_changed_message(
                host_id,
                security_level.encrypted(),
                bonded,
                bond.map(crate::platform::ble_bonds::from_trouble),
            ));
            log::info!(
                "firmware: ble slot {} pairing complete level={:?} bonded={}",
                slot,
                security_level,
                bonded
            );
            if security_level.encrypted() {
                ConnectionProgress::SecurityEstablished { bond_ready: bonded }
            } else {
                ConnectionProgress::Stay
            }
        }
        GattConnectionEvent::PairingFailed(err) => {
            log::warn!("firmware: ble slot {} pairing failed: {:?}", slot, err);
            ConnectionProgress::SecurityFailed
        }
        GattConnectionEvent::ConnectionParamsUpdated {
            conn_interval,
            peripheral_latency,
            supervision_timeout,
        } => {
            telemetry::ble_connection_parameters(
                conn_interval.as_micros() as u32,
                peripheral_latency,
                supervision_timeout.as_millis() as u32,
            );
            log::info!(
                "firmware: ble slot {} connection parameters interval={}us latency={} timeout={}ms",
                slot,
                conn_interval.as_micros(),
                peripheral_latency,
                supervision_timeout.as_millis()
            );
            ConnectionProgress::Stay
        }
        GattConnectionEvent::PhyUpdated { tx_phy, rx_phy } => {
            telemetry::ble_phy(tx_phy, rx_phy);
            log::info!(
                "firmware: ble slot {} phy updated tx={:?} rx={:?}",
                slot,
                tx_phy,
                rx_phy
            );
            ConnectionProgress::Stay
        }
        _ => ConnectionProgress::Stay,
    }
}

fn report_encryption_if_ready<P>(
    slot: usize,
    conn: &GattConnection<'_, '_, P>,
    publications: &mut GattPublications,
    host_id: HostId,
    encryption_reported: &mut bool,
) -> bool
where
    P: PacketPool,
{
    if *encryption_reported {
        return false;
    }
    match conn.raw().security_level() {
        Ok(level) if level.encrypted() => {
            *encryption_reported = true;
            log::info!(
                "firmware: ble slot {} encryption observed level={:?}",
                slot,
                level
            );
            let _ = publications.push_back(security_changed_message(host_id, true, false, None));
            true
        }
        Ok(_) => false,
        Err(err) => {
            log::debug!(
                "firmware: ble slot {} security level read failed during event: {:?}",
                slot,
                err
            );
            false
        }
    }
}

fn ble_hid_attribute_handles(server: &Server<'_>) -> BleHidAttributeHandles {
    BleHidAttributeHandles {
        keyboard_input_cccd: server.hid.keyboard_input_report.cccd_handle,
        mouse_input_cccd: server.hid.mouse_input_report.cccd_handle,
        consumer_input_cccd: server.hid.consumer_input_report.cccd_handle,
        keyboard_output_cccd: server.hid.keyboard_output_report.cccd_handle,
        keyboard_output_report: server.hid.keyboard_output_report.handle,
        boot_keyboard_output_report: None,
    }
}
