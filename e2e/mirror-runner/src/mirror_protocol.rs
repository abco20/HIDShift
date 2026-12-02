use std::error::Error;
use std::time::{Duration, Instant};

use hidshift::checksum::crc32_ieee;
use hidshift::e2e_mirror::{
    MIRROR_E2E_PAYLOAD_MAX, MirrorE2ePacket, OPCODE_INJECT_ENDPOINT_IN,
    OPCODE_INJECT_LINK_CRC_FAILURE, OPCODE_MUTE_LINK, OPCODE_READ_MOCK_STATUS,
    OPCODE_REGISTER_BEGIN, OPCODE_REGISTER_CHUNK, OPCODE_REGISTER_COMMIT, OPCODE_RESET_MOCK_STATUS,
    OPCODE_SET_CONTROL_RESPONSE, raw_injection_transfer_id,
};
use hidshift::management::{
    ManagementCommand, ManagementOutputTarget, ManagementResponsePayload, ManagementResult,
};
use hidshift::output_target::MirrorCandidateId;
use hidshift_client::{ManagementClient, debug_serial::encode_serial_request};
use serialport::SerialPort;

use crate::host::{send_management_command, send_mirror, wait_for_text, wait_management_response};

pub(super) fn inject_endpoint(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    endpoint_address: u8,
    data: &[u8],
) -> Result<(), Box<dyn Error>> {
    let total_length = u8::try_from(data.len()).map_err(|_| "raw report exceeds 255 bytes")?;
    let transfer_id = raw_injection_transfer_id(endpoint_address, total_length);
    let mut offset = 0;
    let mut final_sequence = 0;
    for chunk in data.chunks(MIRROR_E2E_PAYLOAD_MAX) {
        final_sequence = *sequence;
        send_mirror(
            serial,
            MirrorE2ePacket::new(
                OPCODE_INJECT_ENDPOINT_IN,
                final_sequence,
                transfer_id,
                offset as u32,
                chunk,
            )
            .map_err(|error| format!("INJECT_ENDPOINT_IN packet: {error:?}"))?,
        )?;
        *sequence = sequence.wrapping_add(1);
        offset += chunk.len();
    }
    let expected = format!("@HIDSHIFT-MIRROR:INJECTED,{final_sequence}");
    wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3))
}

pub(super) fn set_control_response(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    status: u8,
    data: &[u8],
) -> Result<(), Box<dyn Error>> {
    if data.len() + 1 > MIRROR_E2E_PAYLOAD_MAX {
        return Err("synthetic control response exceeds one Mirror E2E packet".into());
    }
    let mut payload = [0u8; MIRROR_E2E_PAYLOAD_MAX];
    payload[0] = status;
    payload[1..1 + data.len()].copy_from_slice(data);
    let sent_sequence = *sequence;
    let expected = format!("@HIDSHIFT-MIRROR:CONTROL_RESPONSE_SET,{sent_sequence}");
    for attempt in 1..=3 {
        send_mirror(
            serial,
            MirrorE2ePacket::new(
                OPCODE_SET_CONTROL_RESPONSE,
                sent_sequence,
                0,
                0,
                &payload[..1 + data.len()],
            )
            .map_err(|error| format!("SET_CONTROL_RESPONSE packet: {error:?}"))?,
        )?;
        match wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3)) {
            Ok(()) => {
                *sequence = sequence.wrapping_add(1);
                return Ok(());
            }
            Err(error) if attempt < 3 => {
                eprintln!(
                    "SET_CONTROL_RESPONSE {sent_sequence} acknowledgement attempt {attempt} failed: {error}; retrying"
                );
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

pub(super) fn reset_mock_status(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
) -> Result<(), Box<dyn Error>> {
    let sent_sequence = *sequence;
    send_mirror(
        serial,
        MirrorE2ePacket::new(OPCODE_RESET_MOCK_STATUS, sent_sequence, 0, 0, &[])
            .map_err(|error| format!("RESET_MOCK_STATUS packet: {error:?}"))?,
    )?;
    *sequence = sequence.wrapping_add(1);
    let expected = format!("@HIDSHIFT-MIRROR:MOCK_STATUS_RESET,{sent_sequence}");
    wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3))
}

pub(super) fn arm_link_crc_failure(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
) -> Result<(), Box<dyn Error>> {
    let sent_sequence = *sequence;
    send_mirror(
        serial,
        MirrorE2ePacket::new(OPCODE_INJECT_LINK_CRC_FAILURE, sent_sequence, 1, 0, &[])
            .map_err(|error| format!("INJECT_LINK_CRC_FAILURE packet: {error:?}"))?,
    )?;
    *sequence = sequence.wrapping_add(1);
    let expected = format!("@HIDSHIFT-MIRROR:LINK_CRC_ARMED,{sent_sequence},1");
    wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3))
}

pub(super) fn mute_link(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    duration_ms: u32,
) -> Result<(), Box<dyn Error>> {
    let sent_sequence = *sequence;
    send_mirror(
        serial,
        MirrorE2ePacket::new(OPCODE_MUTE_LINK, sent_sequence, duration_ms, 0, &[])
            .map_err(|error| format!("MUTE_LINK packet: {error:?}"))?,
    )?;
    *sequence = sequence.wrapping_add(1);
    let expected = format!("@HIDSHIFT-MIRROR:LINK_MUTE_ARMED,{sent_sequence},{duration_ms}");
    wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3))
}

pub(super) fn assert_link_crc_retry(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
) -> Result<(), Box<dyn Error>> {
    let sent_sequence = *sequence;
    send_mirror(
        serial,
        MirrorE2ePacket::new(OPCODE_READ_MOCK_STATUS, sent_sequence, 0, 0, &[])
            .map_err(|error| format!("READ_MOCK_STATUS packet: {error:?}"))?,
    )?;
    *sequence = sequence.wrapping_add(1);
    let expected = format!("@HIDSHIFT-MIRROR:MOCK_STATUS,{sent_sequence},0,1,1");
    wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3))
}

pub(super) fn register_profile(
    serial: &mut dyn SerialPort,
    image: &[u8],
    transfer_id: u32,
    sequence: &mut u32,
    expect_accept: bool,
) -> Result<(), Box<dyn Error>> {
    let profile_hash = nonzero_hash(crc32_ieee(image));
    let mut begin_payload = [0; 8];
    begin_payload[..4].copy_from_slice(&crc32_ieee(image).to_le_bytes());
    begin_payload[4..].copy_from_slice(&profile_hash.to_le_bytes());
    send_mirror(
        serial,
        MirrorE2ePacket::new(
            OPCODE_REGISTER_BEGIN,
            *sequence,
            transfer_id,
            image.len() as u32,
            &begin_payload,
        )
        .map_err(|error| format!("REGISTER_BEGIN packet: {error:?}"))?,
    )?;
    *sequence = sequence.wrapping_add(1);
    wait_for_text(serial, b"@HIDSHIFT-MIRROR:BEGIN", Duration::from_secs(3))?;
    for (index, chunk) in image.chunks(47).enumerate() {
        let offset = (index * 47) as u32;
        let chunk_sequence = *sequence;
        let expected = format!("@HIDSHIFT-MIRROR:CHUNK,{chunk_sequence},{offset}");
        for attempt in 1..=3 {
            send_mirror(
                serial,
                MirrorE2ePacket::new(
                    OPCODE_REGISTER_CHUNK,
                    chunk_sequence,
                    transfer_id,
                    offset,
                    chunk,
                )
                .map_err(|error| format!("REGISTER_CHUNK packet: {error:?}"))?,
            )?;
            match wait_for_text(serial, expected.as_bytes(), Duration::from_secs(3)) {
                Ok(()) => break,
                Err(error) if attempt < 3 => eprintln!(
                    "REGISTER_CHUNK {chunk_sequence} acknowledgement attempt {attempt} failed: {error}; retrying"
                ),
                Err(error) => return Err(error),
            }
        }
        *sequence = sequence.wrapping_add(1);
    }
    send_mirror(
        serial,
        MirrorE2ePacket::new(OPCODE_REGISTER_COMMIT, *sequence, transfer_id, 0, &[])
            .map_err(|error| format!("REGISTER_COMMIT packet: {error:?}"))?,
    )?;
    *sequence = sequence.wrapping_add(1);
    let expected = if expect_accept {
        b"@HIDSHIFT-MIRROR:REGISTERED".as_slice()
    } else {
        // ProfileResultStatus::InvalidImage and
        // MirrorRejectReason::DuplicateEndpointAddress.
        b"commit,2,8".as_slice()
    };
    wait_for_text(serial, expected, Duration::from_secs(10))?;
    Ok(())
}

pub(super) fn activate_candidate_zero(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
) -> Result<(), Box<dyn Error>> {
    send_management_command(
        serial,
        client,
        ManagementCommand::SetMirrorTarget(MirrorCandidateId(0)),
        "SET_MIRROR_TARGET",
    )?;
    send_management_command(
        serial,
        client,
        ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
        "SELECT_OUTPUT_TARGET(Wired)",
    )?;
    Ok(())
}

pub(super) fn wait_for_mirror_candidate(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    expected_profile_hash: u32,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let pending = client
            .begin(ManagementCommand::GetMirrorCandidate(MirrorCandidateId(0)))
            .map_err(|error| format!("GET_MIRROR_CANDIDATE request: {error:?}"))?;
        serial.write_all(&encode_serial_request(pending))?;
        let response = wait_management_response(serial, client, Duration::from_secs(1))?;
        if response.result == ManagementResult::Ok
            && matches!(
                response.payload,
                ManagementResponsePayload::MirrorCandidate(candidate)
                    if candidate.profile_hash == expected_profile_hash
            )
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("Mirror candidate 0 did not publish profile {expected_profile_hash:08x}").into())
}

pub(super) const fn nonzero_hash(hash: u32) -> u32 {
    if hash == 0 { 1 } else { hash }
}
