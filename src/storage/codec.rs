use super::schema::{
    FixedName, MAX_HOST_NAME_LEN, STORAGE_BODY_PREFIX_LEN, STORAGE_HEADER_LEN, STORAGE_IMAGE_LEN,
    STORAGE_MAGIC, STORAGE_SCHEMA_VERSION, STORED_BOND_LEN, STORED_HOST_RECORD_LEN,
    STORED_HOSTS_MAX, STORED_INPUT_PROFILE_LEN, StorageError, StorageState, StoredAddressKind,
    StoredBond, StoredHostProfile, StoredSecurityLevel,
};
use crate::ids::{BondGeneration, HostId, HostSlot};
use crate::input_profile::{INPUT_PROFILE_CAPACITY, InputIdentity, InputProfile, InputProfileId};
use crate::key_mapping::{
    ChordRemap, ConsumerRemap, DestinationMappingSettings, HostKeyboardLayout, HostPlatform,
    KeyChord, KeyRemap, ModifierPreset, PhysicalKeyboardLayout,
};
use crate::output_target::{
    MIRROR_PORT_PATH_MAX_LEN, MirrorStableId, StoredMirrorTarget, StoredOutputTarget,
    StoredPresentationConfig,
};
use crate::settings::{GlobalSettings, InputSettings};

const HOST_RECONNECT_PAUSED: u8 = 0x01;
const HOST_AUTOMATIC_NAME: u8 = 0x02;
const BOND_SEQUENCE_OFFSET: usize = 34;
const HOST_BOND_GENERATION_OFFSET: usize = 83;

pub fn encode_storage_image(state: &StorageState) -> Result<[u8; STORAGE_IMAGE_LEN], StorageError> {
    state.validate()?;
    validate_global_settings(state.global_settings)?;
    validate_destination_mapping(state.wired_mapping)?;
    for host in state.hosts() {
        validate_destination_mapping(host.mapping)?;
    }
    for profile in state.input_profiles.profiles() {
        validate_input_settings(profile.settings)?;
        if crate::settings::KeyboardShortcut::from_packed(
            profile.settings.target_switch_shortcut.packed(),
        )
        .is_none()
        {
            return Err(StorageError::InvalidLength);
        }
    }
    let mut image = [0u8; STORAGE_IMAGE_LEN];
    image[0..4].copy_from_slice(&STORAGE_MAGIC);
    write_u16(&mut image[4..6], STORAGE_SCHEMA_VERSION);
    let body_len = storage_body_len(state.hosts().len());
    write_u16(&mut image[6..8], body_len as u16);
    write_u32(&mut image[8..12], state.generation);
    image[16] = state.hosts().len() as u8;
    image[17] = state.last_active_host.map_or(0xff, |host| host.0);
    encode_global_settings(state.global_settings, &mut image[18..30]);
    image[30] = state.input_profiles.profiles().len() as u8;
    encode_destination_mapping(state.wired_mapping, &mut image[448..480]);
    encode_output_target(state.presentation.output_target, &mut image[32..33]);
    encode_wired_ble_host(state.presentation.wired_ble_host, &mut image[33..34]);
    image[BOND_SEQUENCE_OFFSET..BOND_SEQUENCE_OFFSET + 3]
        .copy_from_slice(&state.last_bond_generation.to_le_bytes()[..3]);
    encode_mirror_target(state.presentation.mirror_target, &mut image[40..64]);
    for (index, profile) in state.input_profiles.profiles().iter().enumerate() {
        let offset = 64 + index * STORED_INPUT_PROFILE_LEN;
        encode_input_profile(
            profile,
            &mut image[offset..offset + STORED_INPUT_PROFILE_LEN],
        );
    }

    for (index, host) in state.hosts().iter().copied().enumerate() {
        let offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + index * STORED_HOST_RECORD_LEN;
        encode_host_record(host, &mut image[offset..offset + STORED_HOST_RECORD_LEN])?;
    }

    let crc32 = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + body_len]);
    write_u32(&mut image[12..16], crc32);
    Ok(image)
}

pub fn decode_storage_image(image: &[u8]) -> Result<StorageState, StorageError> {
    if image.len() < super::schema::LEGACY_IMAGE_LEN {
        return Err(StorageError::ImageTooShort);
    }
    if image[0..4] != STORAGE_MAGIC {
        return Err(StorageError::InvalidMagic);
    }

    let version = read_u16(&image[4..6]);
    if !(1..=STORAGE_SCHEMA_VERSION).contains(&version) {
        return Err(StorageError::UnsupportedVersion);
    }

    let body_len = read_u16(&image[6..8]) as usize;
    let image_len = if version < 3 {
        super::schema::LEGACY_IMAGE_LEN
    } else {
        STORAGE_IMAGE_LEN
    };
    if image.len() < image_len {
        return Err(StorageError::ImageTooShort);
    }
    if !body_len_is_valid(body_len) || STORAGE_HEADER_LEN + body_len > image_len {
        return Err(StorageError::InvalidLength);
    }

    let total_len = STORAGE_HEADER_LEN + body_len;
    let expected_crc32 = read_u32(&image[12..16]);
    let actual_crc32 = crc32_without_header_crc(&image[..total_len]);
    if expected_crc32 != actual_crc32 {
        return Err(StorageError::CrcMismatch);
    }

    // All writers program the entire fixed-size record, including its zero padding.
    // Without this check a torn write of only the CRC-covered prefix can look committed.
    if image[total_len..image_len].iter().any(|&byte| byte != 0) {
        return Err(StorageError::InvalidLength);
    }

    let host_count = image[16] as usize;
    if host_count > STORED_HOSTS_MAX {
        return Err(StorageError::HostCountTooLarge);
    }
    if storage_body_len(host_count) != body_len {
        return Err(StorageError::InvalidLength);
    }

    let mut state = StorageState::new(read_u32(&image[8..12]));
    if version >= 2 {
        state.last_bond_generation =
            BondGeneration::decode(&image[BOND_SEQUENCE_OFFSET..]).map_or(0, BondGeneration::get);
    }
    state.last_active_host = match image[17] {
        0xff => None,
        id => Some(HostId(id)),
    };
    state.global_settings = decode_global_settings(&image[18..30])?;
    state.wired_mapping = decode_destination_mapping(&image[448..480])?;
    let input_profile_count = image[30] as usize;
    if input_profile_count > INPUT_PROFILE_CAPACITY {
        return Err(StorageError::InvalidLength);
    }
    state.presentation = StoredPresentationConfig {
        output_target: decode_output_target(&image[32..33])?,
        wired_ble_host: decode_wired_ble_host(&image[33..34])?,
        mirror_target: decode_mirror_target(&image[40..64])?,
    };
    for index in 0..input_profile_count {
        let offset = 64 + index * STORED_INPUT_PROFILE_LEN;
        let profile = decode_input_profile(&image[offset..offset + STORED_INPUT_PROFILE_LEN])?;
        state
            .input_profiles
            .restore(profile)
            .map_err(|_| StorageError::InvalidLength)?;
    }

    for index in 0..host_count {
        let offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + index * STORED_HOST_RECORD_LEN;
        let mut host = decode_host_record(
            &image[offset..offset + STORED_HOST_RECORD_LEN],
            version >= 2,
        )?;
        if version == 1 && (host.bonded || host.bond.is_some()) {
            // V1 had no generations. Assign one per retained slot before accepting guarded writes.
            host.bond_generation = BondGeneration::new(u32::from(host.host_id.0));
            state.last_bond_generation = state.last_bond_generation.max(u32::from(host.host_id.0));
        }
        state.push_host(host)?;
    }

    state.validate()?;

    Ok(state)
}

fn encode_output_target(target: StoredOutputTarget, out: &mut [u8]) {
    out[0] = match target {
        StoredOutputTarget::Wired => 0,
        StoredOutputTarget::Ble(slot) => slot.get(),
    };
}

fn decode_output_target(bytes: &[u8]) -> Result<StoredOutputTarget, StorageError> {
    Ok(match bytes[0] {
        0 => StoredOutputTarget::Wired,
        slot @ 1..=crate::ids::HOST_SLOT_MAX => StoredOutputTarget::Ble(
            HostSlot::try_from(slot).map_err(|_| StorageError::InvalidOutputTarget)?,
        ),
        _ => return Err(StorageError::InvalidOutputTarget),
    })
}

fn encode_wired_ble_host(host: Option<HostSlot>, out: &mut [u8]) {
    out[0] = host.map_or(0, HostSlot::get);
}

fn decode_wired_ble_host(bytes: &[u8]) -> Result<Option<HostSlot>, StorageError> {
    match bytes[0] {
        0 => Ok(None),
        slot @ 1..=crate::ids::HOST_SLOT_MAX => HostSlot::try_from(slot)
            .map(Some)
            .map_err(|_| StorageError::InvalidOutputTarget),
        _ => Err(StorageError::InvalidOutputTarget),
    }
}

fn encode_mirror_target(target: Option<StoredMirrorTarget>, out: &mut [u8]) {
    out.fill(0);
    let Some(StoredMirrorTarget(identity)) = target else {
        return;
    };
    out[0] = 1 | u8::from(identity.serial_hash.is_some()) << 1;
    out[1] = identity.port_path_len();
    write_u16(&mut out[2..4], identity.vendor_id);
    write_u16(&mut out[4..6], identity.product_id);
    write_u32(&mut out[6..10], identity.serial_hash.unwrap_or(0));
    write_u32(&mut out[10..14], identity.descriptor_hash);
    out[14..14 + MIRROR_PORT_PATH_MAX_LEN].copy_from_slice(identity.port_path_bytes());
}

fn decode_mirror_target(bytes: &[u8]) -> Result<Option<StoredMirrorTarget>, StorageError> {
    if bytes[0] & 1 == 0 {
        return Ok(None);
    }
    let path_len = usize::from(bytes[1]);
    if path_len > MIRROR_PORT_PATH_MAX_LEN {
        return Err(StorageError::InvalidOutputTarget);
    }
    let serial_hash = (bytes[0] & 2 != 0).then(|| read_u32(&bytes[6..10]));
    let identity = MirrorStableId::new(
        read_u16(&bytes[2..4]),
        read_u16(&bytes[4..6]),
        serial_hash,
        read_u32(&bytes[10..14]),
        &bytes[14..14 + path_len],
    )
    .map_err(|_| StorageError::InvalidOutputTarget)?;
    Ok(Some(StoredMirrorTarget(identity)))
}

fn encode_host_record(host: StoredHostProfile, out: &mut [u8]) -> Result<(), StorageError> {
    out[0] = host.host_id.0;
    out[1] = bool_byte(host.bonded);
    out[2] = bool_byte(host.keyboard_cccd_enabled);
    out[3] = bool_byte(host.mouse_cccd_enabled);
    out[4] = bool_byte(host.consumer_cccd_enabled);
    out[5] = bool_byte(host.keyboard_output_cccd_enabled);
    out[6] = host.name.as_bytes().len() as u8;
    out[7] = (u8::from(host.reconnect_paused) * HOST_RECONNECT_PAUSED)
        | (u8::from(host.automatic_name) * HOST_AUTOMATIC_NAME);
    out[8..8 + MAX_HOST_NAME_LEN].copy_from_slice(host.name.storage_bytes());
    encode_bond(host.bond, &mut out[40..40 + STORED_BOND_LEN])?;
    BondGeneration::encode(
        host.bond_generation,
        &mut out[HOST_BOND_GENERATION_OFFSET..HOST_BOND_GENERATION_OFFSET + 3],
    );
    encode_destination_mapping(host.mapping, &mut out[88..120]);
    Ok(())
}

fn encode_destination_mapping(settings: DestinationMappingSettings, out: &mut [u8]) {
    out.fill(0);
    out[0] = settings.platform as u8;
    out[1] = settings.keyboard_layout as u8;
    out[2] = settings.modifier_preset as u8;
    let mut offset = 3;
    for mapping in settings.key_remaps {
        out[offset] = mapping.from.0;
        out[offset + 1] = mapping.to.0;
        offset += 2;
    }
    for mapping in settings.consumer_remaps {
        write_u16(&mut out[offset..offset + 2], mapping.from.0);
        write_u16(&mut out[offset + 2..offset + 4], mapping.to.0);
        offset += 4;
    }
    for mapping in settings.chord_remaps {
        write_u16(&mut out[offset..offset + 2], mapping.from.packed());
        write_u16(&mut out[offset + 2..offset + 4], mapping.to.packed());
        offset += 4;
    }
}

fn validate_destination_mapping(settings: DestinationMappingSettings) -> Result<(), StorageError> {
    if settings.chord_remaps.iter().any(|mapping| {
        KeyChord::try_from_packed(mapping.from.packed()).is_none()
            || KeyChord::try_from_packed(mapping.to.packed()).is_none()
    }) {
        return Err(StorageError::InvalidLength);
    }
    Ok(())
}

fn decode_destination_mapping(bytes: &[u8]) -> Result<DestinationMappingSettings, StorageError> {
    let mut settings = DestinationMappingSettings::DEFAULT;
    settings.platform = HostPlatform::from_u8(bytes[0]).ok_or(StorageError::InvalidLength)?;
    settings.keyboard_layout =
        HostKeyboardLayout::from_u8(bytes[1]).ok_or(StorageError::InvalidLength)?;
    settings.modifier_preset =
        ModifierPreset::from_u8(bytes[2]).ok_or(StorageError::InvalidLength)?;
    let mut offset = 3;
    for mapping in &mut settings.key_remaps {
        *mapping = KeyRemap {
            from: crate::input::KeyUsage(bytes[offset]),
            to: crate::input::KeyUsage(bytes[offset + 1]),
        };
        offset += 2;
    }
    for mapping in &mut settings.consumer_remaps {
        *mapping = ConsumerRemap {
            from: crate::input::ConsumerUsage(read_u16(&bytes[offset..offset + 2])),
            to: crate::input::ConsumerUsage(read_u16(&bytes[offset + 2..offset + 4])),
        };
        offset += 4;
    }
    for mapping in &mut settings.chord_remaps {
        *mapping = ChordRemap {
            from: KeyChord::try_from_packed(read_u16(&bytes[offset..offset + 2]))
                .ok_or(StorageError::InvalidLength)?,
            to: KeyChord::try_from_packed(read_u16(&bytes[offset + 2..offset + 4]))
                .ok_or(StorageError::InvalidLength)?,
        };
        offset += 4;
    }
    Ok(settings)
}

fn encode_global_settings(settings: GlobalSettings, out: &mut [u8]) {
    out.fill(0);
    out[0] = settings.boot_target;
    out[1] = bool_byte(settings.restore_last_target);
    out[2] = bool_byte(settings.auto_reconnect);
    write_u16(&mut out[3..5], settings.switch_release_delay_ms);
    out[5] = settings.button_short_action;
    out[6] = settings.button_long_action;
    out[7] = settings.button_very_long_action;
    out[8] = settings.log_level;
}

fn decode_global_settings(bytes: &[u8]) -> Result<GlobalSettings, StorageError> {
    let settings = GlobalSettings {
        boot_target: bytes[0],
        restore_last_target: bytes[1] != 0,
        auto_reconnect: bytes[2] != 0,
        switch_release_delay_ms: read_u16(&bytes[3..5]),
        button_short_action: bytes[5],
        button_long_action: bytes[6],
        button_very_long_action: bytes[7],
        log_level: bytes[8],
    };
    validate_global_settings(settings)?;
    Ok(settings)
}

fn validate_global_settings(settings: GlobalSettings) -> Result<(), StorageError> {
    if settings.boot_target > crate::ids::HOST_SLOT_MAX
        || settings.switch_release_delay_ms > 1000
        || settings.button_short_action > 3
        || settings.button_long_action > 3
        || settings.button_very_long_action > 3
        || settings.log_level > 4
    {
        return Err(StorageError::InvalidLength);
    }
    Ok(())
}

fn encode_input_settings(settings: InputSettings, out: &mut [u8]) {
    out.fill(0);
    out[0] = settings.physical_layout as u8;
    write_u16(&mut out[2..4], settings.mouse_sensitivity_percent);
    write_u16(&mut out[4..6], settings.scroll_multiplier_percent);
    let mut offset = 6;
    for mapping in settings.key_corrections {
        out[offset] = mapping.from.0;
        out[offset + 1] = mapping.to.0;
        offset += 2;
    }
    for mapping in settings.consumer_corrections {
        write_u16(&mut out[offset..offset + 2], mapping.from.0);
        write_u16(&mut out[offset + 2..offset + 4], mapping.to.0);
        offset += 4;
    }
}

fn decode_input_settings(bytes: &[u8]) -> Result<InputSettings, StorageError> {
    let mut settings = InputSettings {
        physical_layout: PhysicalKeyboardLayout::from_u8(bytes[0])
            .ok_or(StorageError::InvalidLength)?,
        key_corrections: [KeyRemap::DISABLED; crate::key_mapping::KEY_REMAP_CAPACITY],
        mouse_sensitivity_percent: read_u16(&bytes[2..4]),
        scroll_multiplier_percent: read_u16(&bytes[4..6]),
        consumer_corrections: [ConsumerRemap::DISABLED;
            crate::key_mapping::CONSUMER_REMAP_CAPACITY],
        target_switch_shortcut: crate::settings::KeyboardShortcut::DISABLED,
    };
    let mut offset = 6;
    for mapping in &mut settings.key_corrections {
        *mapping = KeyRemap {
            from: crate::input::KeyUsage(bytes[offset]),
            to: crate::input::KeyUsage(bytes[offset + 1]),
        };
        offset += 2;
    }
    for mapping in &mut settings.consumer_corrections {
        *mapping = ConsumerRemap {
            from: crate::input::ConsumerUsage(read_u16(&bytes[offset..offset + 2])),
            to: crate::input::ConsumerUsage(read_u16(&bytes[offset + 2..offset + 4])),
        };
        offset += 4;
    }
    validate_input_settings(settings)?;
    Ok(settings)
}

fn validate_input_settings(settings: InputSettings) -> Result<(), StorageError> {
    if !(10..=400).contains(&settings.mouse_sensitivity_percent)
        || !(10..=400).contains(&settings.scroll_multiplier_percent)
        || settings
            .consumer_corrections
            .iter()
            .any(|mapping| mapping.from.0 > 1023 || mapping.to.0 > 1023)
    {
        return Err(StorageError::InvalidLength);
    }
    Ok(())
}

fn encode_input_profile(profile: &InputProfile, out: &mut [u8]) {
    out.fill(0);
    out[0] = profile.id.get();
    write_u16(&mut out[2..4], profile.identity.vendor_id);
    write_u16(&mut out[4..6], profile.identity.product_id);
    write_u64(&mut out[6..14], profile.identity.instance_hash);
    write_u64(&mut out[14..22], profile.last_seen);
    write_u16(
        &mut out[22..24],
        profile.settings.target_switch_shortcut.packed(),
    );
    encode_input_settings(profile.settings, &mut out[24..48]);
}

fn decode_input_profile(bytes: &[u8]) -> Result<InputProfile, StorageError> {
    let id = InputProfileId::new(bytes[0]).ok_or(StorageError::InvalidLength)?;
    Ok(InputProfile::restored(
        id,
        InputIdentity {
            vendor_id: read_u16(&bytes[2..4]),
            product_id: read_u16(&bytes[4..6]),
            instance_hash: read_u64(&bytes[6..14]),
        },
        read_u64(&bytes[14..22]),
        {
            let mut settings = decode_input_settings(&bytes[24..48])?;
            settings.target_switch_shortcut =
                crate::settings::KeyboardShortcut::from_packed(read_u16(&bytes[22..24]))
                    .ok_or(StorageError::InvalidLength)?;
            settings
        },
    ))
}

fn decode_host_record(
    record: &[u8],
    has_bond_generations: bool,
) -> Result<StoredHostProfile, StorageError> {
    let allowed_flags = HOST_RECONNECT_PAUSED
        | if has_bond_generations {
            HOST_AUTOMATIC_NAME
        } else {
            0
        };
    if record[7] & !allowed_flags != 0 {
        return Err(StorageError::InvalidHostFlags);
    }
    let name_len = record[6] as usize;
    let bytes = record[8..8 + MAX_HOST_NAME_LEN]
        .try_into()
        .map_err(|_| StorageError::InvalidName)?;
    let name = FixedName::from_storage_bytes(name_len, bytes)?;

    Ok(StoredHostProfile {
        host_id: HostId(record[0]),
        bonded: record[1] != 0,
        reconnect_paused: record[7] & HOST_RECONNECT_PAUSED != 0,
        keyboard_cccd_enabled: record[2] != 0,
        mouse_cccd_enabled: record[3] != 0,
        consumer_cccd_enabled: record[4] != 0,
        keyboard_output_cccd_enabled: record[5] != 0,
        name,
        bond: decode_bond(&record[40..40 + STORED_BOND_LEN])?,
        bond_generation: if has_bond_generations {
            BondGeneration::decode(&record[HOST_BOND_GENERATION_OFFSET..])
        } else {
            None
        },
        automatic_name: record[7] & HOST_AUTOMATIC_NAME != 0,
        mapping: decode_destination_mapping(&record[88..120])?,
    })
}

fn encode_bond(bond: Option<StoredBond>, out: &mut [u8]) -> Result<(), StorageError> {
    out.fill(0);
    let Some(bond) = bond else {
        return Ok(());
    };
    out[0] = 1;
    out[1..7].copy_from_slice(&bond.peer_address);
    out[7] = bool_byte(bond.peer_irk.is_some());
    if let Some(irk) = bond.peer_irk {
        out[8..24].copy_from_slice(&irk);
    }
    out[24..40].copy_from_slice(&bond.ltk);
    out[40] = bool_byte(bond.is_bonded);
    out[41] = bond.security_level as u8;
    out[42] = bond.peer_address_kind as u8;
    Ok(())
}

fn decode_bond(record: &[u8]) -> Result<Option<StoredBond>, StorageError> {
    if record.first().copied().unwrap_or(0) == 0 {
        return Ok(None);
    }

    let security_level = match record[41] {
        0 => StoredSecurityLevel::NoEncryption,
        1 => StoredSecurityLevel::Encrypted,
        2 => StoredSecurityLevel::EncryptedAuthenticated,
        _ => return Err(StorageError::InvalidLength),
    };
    let peer_address_kind = match record[42] {
        0 => StoredAddressKind::Public,
        1 => StoredAddressKind::Random,
        _ => return Err(StorageError::InvalidLength),
    };

    let mut peer_address = [0u8; 6];
    peer_address.copy_from_slice(&record[1..7]);
    let peer_irk = if record[7] == 0 {
        None
    } else {
        let mut irk = [0u8; 16];
        irk.copy_from_slice(&record[8..24]);
        Some(irk)
    };
    let mut ltk = [0u8; 16];
    ltk.copy_from_slice(&record[24..40]);

    Ok(Some(StoredBond {
        peer_address,
        peer_address_kind,
        peer_irk,
        ltk,
        is_bonded: record[40] != 0,
        security_level,
    }))
}

const fn storage_body_len(host_count: usize) -> usize {
    STORAGE_BODY_PREFIX_LEN + host_count * STORED_HOST_RECORD_LEN
}

const fn body_len_is_valid(body_len: usize) -> bool {
    body_len >= STORAGE_BODY_PREFIX_LEN
        && body_len <= storage_body_len(STORED_HOSTS_MAX)
        && STORAGE_HEADER_LEN + body_len <= STORAGE_IMAGE_LEN
}

pub(super) fn crc32_without_header_crc(image: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for (index, byte) in image.iter().copied().enumerate() {
        if (12..16).contains(&index) {
            continue;
        }
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

const fn bool_byte(value: bool) -> u8 {
    if value { 1 } else { 0 }
}

fn write_u16(out: &mut [u8], value: u16) {
    out.copy_from_slice(&value.to_le_bytes());
}

fn write_u32(out: &mut [u8], value: u32) {
    out.copy_from_slice(&value.to_le_bytes());
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn write_u64(out: &mut [u8], value: u64) {
    out.copy_from_slice(&value.to_le_bytes());
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_version_is_rejected_even_with_a_matching_crc() {
        let mut image = encode_storage_image(&StorageState::new(u32::MAX)).unwrap();
        write_u16(&mut image[4..6], STORAGE_SCHEMA_VERSION + 1);
        let crc = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN]);
        write_u32(&mut image[12..16], crc);
        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::UnsupportedVersion)
        );
    }

    #[test]
    fn v1_bonds_names_and_wired_link_are_restored_with_generations() {
        let host_id = HostId(2);
        let mut state = StorageState::new(7);
        state.presentation.wired_ble_host = Some(host_id.validated().unwrap());
        let name = FixedName::from_ascii("Existing PC").unwrap();
        state
            .push_host(StoredHostProfile {
                host_id,
                bonded: true,
                reconnect_paused: true,
                name,
                ..StoredHostProfile::empty()
            })
            .unwrap();
        let mut image = encode_storage_image(&state).unwrap();
        write_u16(&mut image[4..6], 1);
        let len = STORAGE_HEADER_LEN + storage_body_len(1);
        let crc = crc32_without_header_crc(&image[..len]);
        write_u32(&mut image[12..16], crc);

        let restored = decode_storage_image(&image).unwrap();
        assert_eq!(restored.presentation, state.presentation);
        assert_eq!(restored.last_bond_generation, 2);
        assert_eq!(restored.hosts()[0].bond_generation, BondGeneration::new(2));
        assert_eq!(restored.hosts()[0].name, name);
        assert!(restored.hosts()[0].reconnect_paused);
        assert!(!restored.hosts()[0].automatic_name);
        assert_eq!(
            decode_storage_image(&encode_storage_image(&restored).unwrap()),
            Ok(restored)
        );
    }

    #[test]
    fn codec_rejects_an_invalid_snapshot_before_it_can_be_written() {
        let mut state = StorageState::new(2);
        state.global_settings.log_level = u8::MAX;
        assert_eq!(
            encode_storage_image(&state),
            Err(StorageError::InvalidLength)
        );
    }

    #[test]
    fn v1_record_checks_the_zero_padding_written_by_the_encoder() {
        let mut image = encode_storage_image(&StorageState::new(2)).unwrap();
        image[STORAGE_IMAGE_LEN - 1] = 0xff;
        assert!(decode_storage_image(&image).is_err());
    }

    #[test]
    fn host_record_rejects_unknown_flags() {
        let mut record = [0; STORED_HOST_RECORD_LEN];
        record[0] = 1;
        for flags in [0x04, 0x05, 0x80] {
            record[7] = flags;
            assert_eq!(
                decode_host_record(&record, true),
                Err(StorageError::InvalidHostFlags)
            );
        }
    }

    #[test]
    fn host_reconnect_pause_uses_bit_zero() {
        let flags_offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + 7;
        for (reconnect_paused, expected_flags) in [(false, 0), (true, 0x01)] {
            let mut state = StorageState::new(42);
            state
                .push_host(StoredHostProfile {
                    host_id: HostId(1),
                    bonded: true,
                    reconnect_paused,
                    ..StoredHostProfile::empty()
                })
                .unwrap();
            let image = encode_storage_image(&state).unwrap();
            assert_eq!(&image[4..6], &STORAGE_SCHEMA_VERSION.to_le_bytes());
            assert_eq!(image[flags_offset], expected_flags);
            assert_eq!(decode_storage_image(&image), Ok(state));
        }
    }

    #[test]
    fn storage_image_round_trips_profiles_cccd_and_last_active_host() {
        let mut state = StorageState::new(42);
        state.last_active_host = Some(HostId(1));
        state
            .push_host(StoredHostProfile {
                bond_generation: None,
                automatic_name: false,
                host_id: HostId(1),
                bonded: true,
                reconnect_paused: false,
                keyboard_cccd_enabled: true,
                mouse_cccd_enabled: false,
                consumer_cccd_enabled: true,
                keyboard_output_cccd_enabled: true,
                name: FixedName::from_ascii("laptop").unwrap(),
                bond: None,
                mapping: DestinationMappingSettings::DEFAULT,
            })
            .unwrap();

        let image = encode_storage_image(&state).unwrap();
        let decoded = decode_storage_image(&image).unwrap();

        assert_eq!(decoded, state);
        assert_eq!(&image[0..4], &STORAGE_MAGIC);
    }

    #[test]
    fn storage_image_round_trips_output_and_mirror_independently() {
        let mut state = StorageState::new(43);
        state.presentation = StoredPresentationConfig {
            output_target: StoredOutputTarget::Ble(HostSlot::try_from(3).unwrap()),
            wired_ble_host: Some(HostSlot::try_from(1).unwrap()),
            mirror_target: Some(StoredMirrorTarget(
                crate::output_target::MirrorStableId::new(
                    0x046d,
                    0xc547,
                    Some(0x1122_3344),
                    0x5566_7788,
                    &[1, 3],
                )
                .unwrap(),
            )),
        };

        let decoded = decode_storage_image(&encode_storage_image(&state).unwrap()).unwrap();

        assert_eq!(decoded.presentation, state.presentation);
        assert_eq!(
            decoded.presentation.output_target.as_output_target(),
            crate::output_target::OutputTarget::Ble(HostId(3))
        );
    }

    #[test]
    fn storage_image_round_trips_global_and_input_settings() {
        let mut state = StorageState::new(8);
        state.global_settings.auto_reconnect = false;
        state.global_settings.switch_release_delay_ms = 125;
        state.global_settings.log_level = 3;
        let id = state
            .input_profiles
            .observe(InputIdentity::from_port_path(0x1234, 0xabcd, &[2]), 42)
            .unwrap();
        let settings = &mut state.input_profiles.get_mut(id).unwrap().settings;
        settings.physical_layout = PhysicalKeyboardLayout::JapaneseJis;
        settings.mouse_sensitivity_percent = 175;
        settings.key_corrections[0] = KeyRemap {
            from: crate::input::KeyUsage(0x39),
            to: crate::input::KeyUsage(0xe0),
        };
        settings.key_corrections[1] = KeyRemap {
            from: crate::input::KeyUsage(0xe7),
            to: crate::input::KeyUsage(0x39),
        };
        settings.consumer_corrections[0] = ConsumerRemap {
            from: crate::input::ConsumerUsage(0x0e9),
            to: crate::input::ConsumerUsage(0x0ea),
        };
        settings.target_switch_shortcut = crate::settings::KeyboardShortcut::new(
            crate::input::ModifierState::LEFT_CTRL,
            crate::input::KeyUsage(0x0e),
        )
        .unwrap();
        state.input_profiles.disconnect(id, 43).unwrap();

        assert_eq!(
            decode_storage_image(&encode_storage_image(&state).unwrap()),
            Ok(state)
        );
    }

    #[test]
    fn disabled_shortcut_round_trips_as_disabled() {
        let mut state = StorageState::new(1);
        let id = state
            .input_profiles
            .observe(InputIdentity::from_port_path(1, 2, &[3]), 1)
            .unwrap();
        state.input_profiles.disconnect(id, 2).unwrap();
        let image = encode_storage_image(&state).unwrap();
        let decoded = decode_storage_image(&image).unwrap();
        assert_eq!(
            decoded
                .input_profiles
                .get(id)
                .unwrap()
                .settings
                .target_switch_shortcut,
            crate::settings::KeyboardShortcut::DISABLED
        );
    }

    #[test]
    fn storage_image_round_trips_bond_payload() {
        let mut state = StorageState::new(7);
        state.wired_mapping.platform = HostPlatform::Linux;
        state
            .push_host(StoredHostProfile {
                bond_generation: None,
                automatic_name: false,
                host_id: HostId(1),
                bonded: true,
                reconnect_paused: false,
                keyboard_cccd_enabled: true,
                mouse_cccd_enabled: true,
                consumer_cccd_enabled: false,
                keyboard_output_cccd_enabled: false,
                name: FixedName::from_ascii("desktop").unwrap(),
                bond: Some(StoredBond {
                    peer_address: [1, 2, 3, 4, 5, 6],
                    peer_address_kind: StoredAddressKind::Random,
                    peer_irk: Some([0x11; 16]),
                    ltk: [0x22; 16],
                    is_bonded: true,
                    security_level: StoredSecurityLevel::EncryptedAuthenticated,
                }),
                mapping: DestinationMappingSettings {
                    platform: HostPlatform::MacOs,
                    keyboard_layout: HostKeyboardLayout::Us,
                    modifier_preset: ModifierPreset::MacPhysicalPositions,
                    key_remaps: [
                        KeyRemap {
                            from: crate::input::KeyUsage(0xe0),
                            to: crate::input::KeyUsage(0x39),
                        },
                        KeyRemap {
                            from: crate::input::KeyUsage(0x39),
                            to: crate::input::KeyUsage(0xe7),
                        },
                        KeyRemap::DISABLED,
                        KeyRemap::DISABLED,
                    ],
                    consumer_remaps: [
                        ConsumerRemap {
                            from: crate::input::ConsumerUsage(0xe9),
                            to: crate::input::ConsumerUsage(0xea),
                        },
                        ConsumerRemap::DISABLED,
                    ],
                    chord_remaps: [
                        ChordRemap {
                            from: KeyChord {
                                modifiers: crate::input::ModifierState::LEFT_CTRL,
                                key: crate::input::KeyUsage(0x06),
                            },
                            to: KeyChord {
                                modifiers: crate::input::ModifierState::LEFT_GUI,
                                key: crate::input::KeyUsage(0x06),
                            },
                        },
                        ChordRemap::DISABLED,
                    ],
                },
            })
            .unwrap();

        let image = encode_storage_image(&state).unwrap();
        let decoded = decode_storage_image(&image).unwrap();

        assert_eq!(decoded, state);
    }

    #[test]
    fn storage_image_rejects_bad_crc32() {
        let state = StorageState::new(1);
        let mut image = encode_storage_image(&state).unwrap();
        image[17] ^= 0x55;

        assert_eq!(decode_storage_image(&image), Err(StorageError::CrcMismatch));
    }

    #[test]
    fn storage_image_rejects_unsupported_version() {
        let state = StorageState::new(1);
        let mut image = encode_storage_image(&state).unwrap();
        image[4] = 0xff;

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::UnsupportedVersion)
        );
    }

    #[test]
    fn decode_rejects_duplicate_host_id_records() {
        let mut state = StorageState::new(2);
        let mut first = StoredHostProfile::empty();
        first.host_id = HostId(1);
        state.push_host(first).unwrap();
        let mut image = encode_storage_image(&state).unwrap();

        let duplicate = first;
        let offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + STORED_HOST_RECORD_LEN;
        encode_host_record(
            duplicate,
            &mut image[offset..offset + STORED_HOST_RECORD_LEN],
        )
        .unwrap();
        image[16] = 2;
        write_u16(&mut image[6..8], storage_body_len(2) as u16);
        let crc32 = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + storage_body_len(2)]);
        write_u32(&mut image[12..16], crc32);

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::DuplicateHostId)
        );
    }

    #[test]
    fn storage_image_rejects_invalid_body_length() {
        let state = StorageState::new(1);
        let mut image = encode_storage_image(&state).unwrap();
        write_u16(&mut image[6..8], 7);

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::InvalidLength)
        );
    }

    #[test]
    fn storage_image_rejects_host_count_body_length_mismatch() {
        let mut state = StorageState::new(1);
        let mut host = StoredHostProfile::empty();
        host.host_id = HostId(1);
        state.push_host(host).unwrap();
        let mut image = encode_storage_image(&state).unwrap();
        write_u16(&mut image[6..8], storage_body_len(0) as u16);
        let crc32 = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + storage_body_len(0)]);
        write_u32(&mut image[12..16], crc32);

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::InvalidLength)
        );
    }
}
