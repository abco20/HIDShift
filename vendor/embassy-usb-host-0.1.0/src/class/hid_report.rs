//! HID Report Descriptor parser.
//!
//! Parses a USB HID report descriptor byte stream and provides typed access to
//! field values inside raw report buffers, without heap allocation.
//!
//! # Usage
//!
//! ```ignore
//! use embassy_usb_host::class::hid::{HidHost, PROTOCOL_BOOT};
//! use embassy_usb_host::class::hid_report::{ReportDescriptor, usage_page, usage};
//!
//! // After enumeration, fetch the HID report descriptor:
//! let mut desc_buf = [0u8; 256];
//! let desc_bytes = hid.fetch_report_descriptor(&mut desc_buf).await?;
//! let report: ReportDescriptor<32> = ReportDescriptor::parse(desc_bytes);
//!
//! // In the read loop:
//! let mut buf = [0u8; 64];
//! hid.read(&mut buf).await?;
//!
//! let x = report.extract_i32(&buf, 0, usage_page::GENERIC_DESKTOP, usage::X);
//! let y = report.extract_i32(&buf, 0, usage_page::GENERIC_DESKTOP, usage::Y);
//! let btn1 = report.extract_bool(&buf, 0, usage_page::BUTTON, 1);
//! ```

use core::num::NonZeroU32;

// ── Usage page constants ───────────────────────────────────────────────────────

/// Common HID usage page identifiers.
pub mod usage_page {
    /// Generic Desktop Controls (pointers, mice, joysticks, gamepads, keyboards).
    pub const GENERIC_DESKTOP: u16 = 0x01;
    /// Keyboard / Keypad.
    pub const KEYBOARD: u16 = 0x07;
    /// LEDs.
    pub const LED: u16 = 0x08;
    /// Buttons. Usage 1 = Button 1, usage 2 = Button 2, etc.
    pub const BUTTON: u16 = 0x09;
    /// Consumer Controls (media keys, volume, etc.).
    pub const CONSUMER: u16 = 0x0C;
}

/// Generic Desktop usages (usage page [`usage_page::GENERIC_DESKTOP`]).
pub mod usage {
    /// Pointer collection.
    pub const POINTER: u16 = 0x01;
    /// Mouse collection.
    pub const MOUSE: u16 = 0x02;
    /// Joystick collection.
    pub const JOYSTICK: u16 = 0x04;
    /// Gamepad collection.
    pub const GAMEPAD: u16 = 0x05;
    /// Keyboard collection.
    pub const KEYBOARD: u16 = 0x06;
    /// X axis.
    pub const X: u16 = 0x30;
    /// Y axis.
    pub const Y: u16 = 0x31;
    /// Z axis.
    pub const Z: u16 = 0x32;
    /// X rotation axis.
    pub const RX: u16 = 0x33;
    /// Y rotation axis.
    pub const RY: u16 = 0x34;
    /// Z rotation axis.
    pub const RZ: u16 = 0x35;
    /// Slider control.
    pub const SLIDER: u16 = 0x36;
    /// Dial / rotary control.
    pub const DIAL: u16 = 0x37;
    /// Scroll wheel.
    pub const WHEEL: u16 = 0x38;
    /// Hat switch (POV).
    pub const HAT_SWITCH: u16 = 0x39;
    /// D-pad up.
    pub const DPAD_UP: u16 = 0x90;
    /// D-pad down.
    pub const DPAD_DOWN: u16 = 0x91;
    /// D-pad right.
    pub const DPAD_RIGHT: u16 = 0x92;
    /// D-pad left.
    pub const DPAD_LEFT: u16 = 0x93;
}

// ── Input item flag constants ──────────────────────────────────────────────────

/// Bit flags from a HID Input/Output/Feature item (bits 0–7 of the item data).
pub mod flags {
    /// The field carries no meaningful data (padding / filler).
    pub const CONSTANT: u8 = 1 << 0;
    /// Variable: each element represents one control. When clear, the field is
    /// an Array (each element *contains* a usage code rather than a state value).
    pub const VARIABLE: u8 = 1 << 1;
    /// Values are relative (e.g. mouse delta). When clear, absolute.
    pub const RELATIVE: u8 = 1 << 2;
    /// Values wrap around at the logical extents.
    pub const WRAP: u8 = 1 << 3;
    /// The control has a null state (out-of-range value means "not engaged").
    pub const NULL_STATE: u8 = 1 << 6;
}

// ── Parsed report field ────────────────────────────────────────────────────────

/// A single logical field decoded from a HID report descriptor.
///
/// A Variable field (e.g., buttons 1–16) assigns usages from
/// `usage_min..=usage_max` to consecutive elements. A Variable with equal
/// bounds can hold multiple elements of the same usage. An Array's range
/// describes the usages its elements select. Sparse Arrays have a field for each
/// contiguous range, with a shared bit offset and an explicit usage index. Use [`extract_u32`] or
/// [`extract_bool`] with the appropriate element index.
///
/// [`extract_u32`]: ReportField::extract_u32
/// [`extract_bool`]: ReportField::extract_bool
#[derive(Clone, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ReportField {
    /// Report ID this field belongs to (0 when the descriptor has no report IDs).
    pub report_id: u8,
    /// HID usage page (e.g. [`usage_page::GENERIC_DESKTOP`]).
    pub usage_page: u16,
    /// First (or only) usage for this field.
    pub usage_min: u16,
    /// Last usage for this field. Equals `usage_min` for single-usage fields.
    pub usage_max: u16,
    /// One-based position of `usage_min` in a sparse Array's usage list.
    pub array_usage_index: Option<NonZeroU32>,
    /// Bit offset of the first element from the start of the report payload
    /// (i.e. *after* the report-ID byte when [`ReportDescriptor::has_report_ids`] is true).
    pub bit_offset: u32,
    /// Bits per element.
    pub bit_size: u8,
    /// Number of consecutive elements (≥ 1).
    pub count: u16,
    /// Logical minimum (signed).
    pub logical_min: i32,
    /// Logical maximum. When the minimum is nonnegative, read these bits as `u32`.
    pub logical_max: i32,
    /// Input item flags — see the [`flags`] module.
    pub flags: u8,
}

impl ReportField {
    /// True if this field is padding / carries no data.
    pub fn is_constant(&self) -> bool {
        self.flags & flags::CONSTANT != 0
    }
    /// True if each element represents one control (Variable). False ⇒ Array.
    pub fn is_variable(&self) -> bool {
        self.flags & flags::VARIABLE != 0
    }
    /// True if values are relative (e.g. mouse motion delta).
    pub fn is_relative(&self) -> bool {
        self.flags & flags::RELATIVE != 0
    }
    /// True if values should be interpreted as signed (`logical_min < 0`).
    pub fn is_signed(&self) -> bool {
        self.logical_min < 0
    }

    /// Return the first element index (0-based) corresponding to `usage`.
    /// Returns `None` if the usage is outside the range or has no element.
    pub fn index_of_usage(&self, usage: u16) -> Option<usize> {
        if usage >= self.usage_min && usage <= self.usage_max {
            let index = usize::from(usage - self.usage_min);
            (index < usize::from(self.count)).then_some(index)
        } else {
            None
        }
    }

    /// Extract the `index`-th element as an unsigned integer from `report_payload`.
    ///
    /// `report_payload` is the raw report bytes **without** any leading report-ID byte.
    /// Returns `None` if the index, field width, or buffer length is out of bounds.
    pub fn extract_u32(&self, report_payload: &[u8], index: usize) -> Option<u32> {
        if index >= usize::from(self.count) {
            return None;
        }
        let width = usize::from(self.bit_size);
        let bit_start = usize::try_from(self.bit_offset)
            .ok()?
            .checked_add(index.checked_mul(width)?)?;
        extract_bits(report_payload, bit_start, width)
    }

    /// Extract the `index`-th element as a **signed** integer.
    ///
    /// Sign-extends from `bit_size` bits when `logical_min < 0`.
    /// Returns `None` if an unsigned value exceeds `i32::MAX`.
    pub fn extract_i32(&self, report_payload: &[u8], index: usize) -> Option<i32> {
        let raw = self.extract_u32(report_payload, index)?;
        if self.is_signed() {
            let shift = 32 - self.bit_size;
            return Some(((raw << shift) as i32) >> shift);
        }
        i32::try_from(raw).ok()
    }

    /// Extract the `index`-th element as a `bool` (non-zero ⇒ true).
    pub fn extract_bool(&self, report_payload: &[u8], index: usize) -> Option<bool> {
        self.extract_u32(report_payload, index).map(|v| v != 0)
    }
}

/// Extract `bit_count` bits starting at `bit_offset` from `data` (HID little-endian bit order).
fn extract_bits(data: &[u8], bit_offset: usize, bit_count: usize) -> Option<u32> {
    if bit_count == 0 || bit_count > 32 {
        return None;
    }
    let byte_start = bit_offset / 8;
    let byte_end = bit_offset.checked_add(bit_count)?.div_ceil(8);
    // Accumulate up to 5 bytes into a u64 (a 32-bit field can span 5 bytes).
    let mut val = 0u64;
    for (i, &byte) in data.get(byte_start..byte_end)?.iter().enumerate() {
        val |= u64::from(byte) << (i * 8);
    }
    val >>= bit_offset % 8;
    val &= (1u64 << bit_count) - 1;
    Some(val as u32)
}

// ── Parsed descriptor ─────────────────────────────────────────────────────────

/// Why an Input report layout could not be parsed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ParseError {
    /// The descriptor ends within a short or long item.
    TruncatedItem,
    /// An item value, collection, or usage range is malformed.
    InvalidItem,
    /// A Report ID is zero or out of range, or numbered and unnumbered reports are mixed.
    InvalidReportId,
    /// Global Push/Pop items are unbalanced or exceed the four-entry stack.
    GlobalStack,
    /// The Input size, count, or end offset exceeds the field representation.
    ReportLayoutOverflow,
    /// The Input layout requires more than the requested number of fields.
    TooManyFields,
    /// An Input uses alternate usage sets.
    UnsupportedUsages,
    /// An Input uses the Buffered Bytes flag.
    BufferedBytes,
}

/// Parsed HID report descriptor.
///
/// `N` is the maximum number of input fields to store. A typical gamepad
/// descriptor produces 8–20 fields; **32 is sufficient for most devices**.
///
/// Obtain one by calling [`ReportDescriptor::parse`].
#[derive(Debug)]
pub struct ReportDescriptor<const N: usize> {
    fields: [Option<ReportField>; N],
    count: usize,
    input_bits: [(u8, u32); N],
    input_bits_len: usize,
    /// `true` when the descriptor uses Report IDs for Input items.
    /// Each packet from the device will then begin with a one-byte report ID.
    pub has_report_ids: bool,
}

impl<const N: usize> ReportDescriptor<N> {
    /// Parse a raw HID report descriptor byte slice.
    ///
    /// Skips unrepresentable Input fields and retains fields that fit. Returns an
    /// empty layout if item boundaries, global state or Input numbering are invalid.
    /// Use [`Self::try_parse`] for diagnostics.
    pub fn parse(descriptor: &[u8]) -> Self {
        Self::parse_input_layout(descriptor, false).unwrap_or_else(|_| Self::empty())
    }

    /// Parse a complete descriptor, returning an error if its Input layout cannot be represented.
    pub fn try_parse(descriptor: &[u8]) -> Result<Self, ParseError> {
        Self::parse_input_layout(descriptor, true)
    }

    fn parse_input_layout(descriptor: &[u8], strict: bool) -> Result<Self, ParseError> {
        let mut global = GlobalState::default();
        let mut stack = [GlobalState::default(); 4];
        let mut stack_depth = 0usize;
        let mut collection_depth = 0usize;
        let mut input_numbering = None;
        let mut result = Self::empty();
        let mut items = ItemIter::new(descriptor);
        let mut locals = descriptor;
        while let Some(item) = items.next()? {
            match (item.item_type, item.tag) {
                (1, 0) => {
                    global.usage_page =
                        u16::try_from(item.value.data).map_err(|_| ParseError::InvalidItem)?
                }
                (1, 1) => global.logical_min = item.value.signed(),
                (1, 2) => global.logical_max = item.value,
                (1, 7) => global.report_size = item.value.data,
                (1, 8) => {
                    global.report_id =
                        u8::try_from(item.value.data).map_err(|_| ParseError::InvalidReportId)?;
                    if global.report_id == 0 {
                        return Err(ParseError::InvalidReportId);
                    }
                }
                (1, 9) => global.report_count = Some(item.value.data),
                (1, 10) => {
                    if item.value.size != 0 {
                        return Err(ParseError::InvalidItem);
                    }
                    *stack.get_mut(stack_depth).ok_or(ParseError::GlobalStack)? = global;
                    stack_depth += 1;
                }
                (1, 11) => {
                    if item.value.size != 0 {
                        return Err(ParseError::InvalidItem);
                    }
                    stack_depth = stack_depth.checked_sub(1).ok_or(ParseError::GlobalStack)?;
                    global = stack[stack_depth];
                }
                (0, 8) if global.report_count != Some(0) => {
                    let numbered = global.report_id != 0;
                    if *input_numbering.get_or_insert(numbered) != numbered {
                        return Err(ParseError::InvalidReportId);
                    }
                    result.has_report_ids = numbered;
                    let Some(slot_index) = result.input_bits_slot(global.report_id) else {
                        if strict {
                            return Err(ParseError::TooManyFields);
                        }
                        continue;
                    };
                    let mut offset = result.input_bits[slot_index].1;
                    let local_items = &locals[..locals.len() - items.remaining.len()];
                    let previous_count = result.count;
                    let input =
                        result.add_input(global, item.value.data, local_items, &mut offset, strict);
                    result.input_bits[slot_index].1 = offset;
                    match input {
                        Ok(()) => {}
                        Err(error) if strict => return Err(error),
                        Err(_) => {
                            result.fields[previous_count..result.count].fill(None);
                            result.count = previous_count;
                        }
                    }
                }
                (0, 10) => collection_depth += 1,
                (0, 12) => {
                    if item.value.size != 0 {
                        return Err(ParseError::InvalidItem);
                    }
                    collection_depth = collection_depth
                        .checked_sub(1)
                        .ok_or(ParseError::InvalidItem)?;
                }
                _ => {}
            }

            if item.item_type == 0 {
                // Every Main item consumes the preceding Local items.
                locals = items.remaining;
            }
        }

        if stack_depth != 0 {
            return Err(ParseError::GlobalStack);
        }
        if collection_depth != 0 {
            return Err(ParseError::InvalidItem);
        }
        Ok(result)
    }

    fn empty() -> Self {
        Self {
            fields: [const { None }; N],
            count: 0,
            input_bits: [(0, 0); N],
            input_bits_len: 0,
            has_report_ids: false,
        }
    }

    fn input_bits_slot(&mut self, report_id: u8) -> Option<usize> {
        if let Some(index) = self.input_bits[..self.input_bits_len]
            .iter()
            .position(|(id, _)| *id == report_id)
        {
            return Some(index);
        }
        if self.input_bits_len >= N {
            return None;
        }
        let index = self.input_bits_len;
        self.input_bits[index] = (report_id, 0);
        self.input_bits_len += 1;
        Some(index)
    }

    fn add_input(
        &mut self,
        global: GlobalState,
        input_flags: u32,
        local_items: &[u8],
        offset: &mut u32,
        strict: bool,
    ) -> Result<(), ParseError> {
        let bit_offset = *offset;
        let Some(count) = global.report_count else {
            *offset = u32::MAX;
            return Err(ParseError::InvalidItem);
        };
        let Some(end) = global
            .report_size
            .checked_mul(count)
            .and_then(|width| bit_offset.checked_add(width))
        else {
            // Later fields in this report can no longer have representable offsets.
            *offset = u32::MAX;
            return Err(ParseError::ReportLayoutOverflow);
        };
        *offset = end;
        let flags = input_flags as u8;
        if flags & flags::CONSTANT != 0 {
            return Ok(());
        }
        if global.report_size == 0 {
            return Err(ParseError::InvalidItem);
        }
        if global.report_size > 32 {
            return Err(ParseError::ReportLayoutOverflow);
        }
        const BUFFERED_BYTES: u32 = 1 << 8;
        if input_flags & BUFFERED_BYTES != 0 {
            return Err(ParseError::BufferedBytes);
        }
        let bit_size = global.report_size as u8;
        let count = u16::try_from(count).map_err(|_| ParseError::ReportLayoutOverflow)?;
        let mut field = ReportField {
            report_id: global.report_id,
            usage_page: global.usage_page,
            usage_min: 0,
            usage_max: 0,
            array_usage_index: None,
            bit_offset,
            bit_size,
            count,
            logical_min: global.logical_min,
            logical_max: global.logical_max(),
            flags,
        };
        // Local usages take the effective Usage Page at the Main item. Rescan
        // this item's descriptor bytes to avoid a separate usage-list capacity.
        let mut usages = UsageIter {
            items: ItemIter::new(local_items),
            page: global.usage_page,
        };
        let Some(mut range) = usages.next()? else {
            return self.push_field(field, strict);
        };
        if !field.is_variable() {
            return self.add_array(field, range, usages, strict);
        }

        let mut remaining = count;
        loop {
            let next = usages.next()?;
            let range_len = u32::from(range.max) - u32::from(range.min) + 1;
            let used = range_len.min(u32::from(remaining)) as u16;
            if used != 0 {
                field.usage_page = range.page;
                field.usage_min = range.min;
                field.usage_max = range.min + (used - 1);
                // The final usage repeats when it has more elements than usages.
                field.count = if next.is_none() && used == 1 {
                    remaining
                } else {
                    used
                };
                self.push_field(field.clone(), strict)?;
                // Each advance stays within the checked end offset above.
                field.bit_offset += u32::from(bit_size) * u32::from(field.count);
                remaining -= field.count;
            }
            let Some(next) = next else { break };
            range = next;
        }

        if remaining != 0 {
            field.usage_min = field.usage_max;
            field.count = remaining;
            self.push_field(field, strict)?;
        }
        Ok(())
    }

    fn add_array(
        &mut self,
        mut field: ReportField,
        mut range: UsageRange,
        mut usages: UsageIter<'_>,
        strict: bool,
    ) -> Result<(), ParseError> {
        let mut index = 1u32;
        loop {
            let next = usages.next()?;
            if let Some(next) = &next {
                if range.page == next.page && range.max.checked_add(1) == Some(next.min) {
                    range.max = next.max;
                    continue;
                }
            }
            field.usage_page = range.page;
            field.usage_min = range.min;
            field.usage_max = range.max;
            if index != 1 || next.is_some() {
                field.array_usage_index = NonZeroU32::new(index);
            }
            self.push_field(field.clone(), strict)?;
            let Some(next) = next else { return Ok(()) };
            index = index
                .checked_add(u32::from(range.max) - u32::from(range.min) + 1)
                .ok_or(ParseError::ReportLayoutOverflow)?;
            range = next;
        }
    }

    fn push_field(&mut self, field: ReportField, strict: bool) -> Result<(), ParseError> {
        if let Some(slot) = self.fields.get_mut(self.count) {
            *slot = Some(field);
            self.count += 1;
        } else if strict {
            return Err(ParseError::TooManyFields);
        }
        Ok(())
    }

    /// Iterate over all parsed Input fields (skips empty slots).
    pub fn fields(&self) -> impl Iterator<Item = &ReportField> {
        self.fields[..self.count].iter().filter_map(|f| f.as_ref())
    }

    /// Payload bit length, including padding, for a report ID with Input items.
    /// Returns `None` if there is no payload or the bit length could not be tracked.
    pub fn input_report_bits(&self, report_id: u8) -> Option<u32> {
        self.input_bits[..self.input_bits_len]
            .iter()
            .find_map(|&(id, bits)| (id == report_id).then_some(bits))
            .and_then(|bits| match bits {
                0 | u32::MAX => None,
                bits => Some(bits),
            })
    }

    /// Find the non-padding Input field whose usage range contains `usage` on the given
    /// `usage_page`, for the given `report_id`.
    ///
    /// Returns a reference to the field and the element index within it.
    pub fn find(&self, report_id: u8, page: u16, usage: u16) -> Option<(&ReportField, usize)> {
        self.fields().find_map(|f| {
            if !f.is_constant() && f.report_id == report_id && f.usage_page == page {
                f.index_of_usage(usage).map(|idx| (f, idx))
            } else {
                None
            }
        })
    }

    /// Extract a **signed** value for the given usage from a complete report packet.
    ///
    /// `report` is the full packet received from the interrupt IN endpoint,
    /// including the leading report-ID byte if [`has_report_ids`] is `true`.
    ///
    /// Returns `None` if the field is not found, the buffer is too short, or
    /// (when `has_report_ids`) `report[0]` does not match `report_id`.
    ///
    /// [`has_report_ids`]: ReportDescriptor::has_report_ids
    pub fn extract_i32(&self, report: &[u8], report_id: u8, page: u16, usage: u16) -> Option<i32> {
        let payload = self.payload(report, report_id)?;
        let (field, idx) = self.find(report_id, page, usage)?;
        field.extract_i32(payload, idx)
    }

    /// Extract an **unsigned** value for the given usage.  See [`extract_i32`] for details.
    ///
    /// [`extract_i32`]: ReportDescriptor::extract_i32
    pub fn extract_u32(&self, report: &[u8], report_id: u8, page: u16, usage: u16) -> Option<u32> {
        let payload = self.payload(report, report_id)?;
        let (field, idx) = self.find(report_id, page, usage)?;
        field.extract_u32(payload, idx)
    }

    /// Extract a **boolean** value for the given usage (non-zero ⇒ `true`).
    /// Convenient for button fields.
    pub fn extract_bool(
        &self,
        report: &[u8],
        report_id: u8,
        page: u16,
        usage: u16,
    ) -> Option<bool> {
        let payload = self.payload(report, report_id)?;
        let (field, idx) = self.find(report_id, page, usage)?;
        field.extract_bool(payload, idx)
    }

    /// Return the report payload slice, stripping the report-ID prefix when present.
    fn payload<'a>(&self, report: &'a [u8], report_id: u8) -> Option<&'a [u8]> {
        if self.has_report_ids {
            if report.first() != Some(&report_id) {
                return None;
            }
            Some(&report[1..])
        } else {
            Some(report)
        }
    }
}

// ── Internal parsing state ────────────────────────────────────────────────────

#[derive(Clone, Copy, Default)]
struct GlobalState {
    usage_page: u16,
    logical_min: i32,
    logical_max: ItemValue,
    report_size: u32,
    report_id: u8,
    report_count: Option<u32>,
}

impl GlobalState {
    fn logical_max(self) -> i32 {
        if self.logical_min < 0 {
            self.logical_max.signed()
        } else {
            self.logical_max.data as i32
        }
    }
}

struct Usage {
    page: u16,
    id: u16,
    extended: bool,
}

struct UsageRange {
    page: u16,
    min: u16,
    max: u16,
}

struct UsageIter<'a> {
    items: ItemIter<'a>,
    page: u16,
}

impl UsageIter<'_> {
    fn next(&mut self) -> Result<Option<UsageRange>, ParseError> {
        let mut minimum: Option<Usage> = None;
        while let Some(item) = self.items.next()? {
            if item.item_type != 2 {
                continue;
            }
            match item.tag {
                0 if minimum.is_none() => {
                    let usage = item.value.usage(self.page);
                    return Ok(Some(UsageRange {
                        page: usage.page,
                        min: usage.id,
                        max: usage.id,
                    }));
                }
                1 if minimum.is_none() => minimum = Some(item.value.usage(self.page)),
                2 => {
                    let min = minimum.ok_or(ParseError::InvalidItem)?;
                    let max = item.value.usage(self.page);
                    if min.page != max.page || min.id > max.id || min.extended != max.extended {
                        return Err(ParseError::InvalidItem);
                    }
                    return Ok(Some(UsageRange {
                        page: min.page,
                        min: min.id,
                        max: max.id,
                    }));
                }
                0 | 1 => return Err(ParseError::InvalidItem),
                10 => return Err(ParseError::UnsupportedUsages),
                _ => {}
            }
        }
        if minimum.is_some() {
            return Err(ParseError::InvalidItem);
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Default)]
struct ItemValue {
    data: u32,
    size: usize,
}

impl ItemValue {
    fn signed(self) -> i32 {
        match self.size {
            1 => self.data as i8 as i32,
            2 => self.data as i16 as i32,
            _ => self.data as i32,
        }
    }

    fn usage(self, default_page: u16) -> Usage {
        let extended = self.size == 4;
        Usage {
            page: if extended {
                (self.data >> 16) as u16
            } else {
                default_page
            },
            id: self.data as u16,
            extended,
        }
    }
}

struct Item {
    item_type: u8, // 0 = Main, 1 = Global, 2 = Local
    tag: u8,
    value: ItemValue,
}

struct ItemIter<'a> {
    remaining: &'a [u8],
}

impl<'a> ItemIter<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    fn next(&mut self) -> Result<Option<Item>, ParseError> {
        while let Some((&prefix, tail)) = self.remaining.split_first() {
            if prefix == 0xfe {
                let size = usize::from(*tail.first().ok_or(ParseError::TruncatedItem)?);
                self.remaining = tail.get(2 + size..).ok_or(ParseError::TruncatedItem)?;
                continue;
            }

            let size = [0, 1, 2, 4][usize::from(prefix & 3)];
            let (value, remaining) = tail
                .split_at_checked(size)
                .ok_or(ParseError::TruncatedItem)?;
            let mut bytes = [0; 4];
            bytes[..size].copy_from_slice(value);
            self.remaining = remaining;
            return Ok(Some(Item {
                item_type: (prefix >> 2) & 3,
                tag: prefix >> 4,
                value: ItemValue {
                    data: u32::from_le_bytes(bytes),
                    size,
                },
            }));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE_BYTE_FIELD: [u8; 10] = [0x05, 1, 0x75, 8, 0x95, 1, 0x09, 0x30, 0x81, 2];

    #[test]
    fn padding_and_unsupported_inputs_preserve_offsets_and_field_capacity() {
        let mut bytes = [0; 128];
        let prefix = [0x05, 1, 0x85, 1, 0x75, 1, 0x95, 1];
        bytes[..prefix.len()].copy_from_slice(&prefix);
        for padding in bytes[8..80].chunks_exact_mut(2) {
            padding.copy_from_slice(&[0x81, 1]);
        }
        let suffix = [
            0xa9, 1, 0x09, 0x32, 0xa9, 0, 0x81, 2, // Unsupported delimiter, one bit
            0x75, 33, 0x81, 2, // Unsupported width, 33 bits
            0x75, 1, 0x09, 0x30, 0x81, 2, // X starts at bit 70 of ID 1
            0x85, 2, 0x09, 0x31, 0x81, 2, // Y starts at bit 0 of ID 2
        ];
        bytes[80..80 + suffix.len()].copy_from_slice(&suffix);
        let bytes = &bytes[..80 + suffix.len()];
        assert_eq!(
            ReportDescriptor::<2>::try_parse(bytes).unwrap_err(),
            ParseError::UnsupportedUsages
        );
        let layout = ReportDescriptor::<2>::parse(bytes);
        assert_eq!(layout.fields().count(), 2);
        assert_eq!(layout.find(1, 1, 0x30).unwrap().0.bit_offset, 70);
        assert_eq!(layout.find(2, 1, 0x31).unwrap().0.bit_offset, 0);
        let bounded = ReportDescriptor::<1>::parse(bytes);
        assert!(bounded.find(1, 1, 0x30).is_some());
        assert_eq!(bounded.fields().count(), 1);
    }

    #[test]
    fn unrelated_output_and_feature_do_not_set_input_numbering() {
        let bytes = [
            0x05, 1, 0x75, 8, 0x95, 1, 0x91, 2, 0xb1, 2, // Unnumbered Output and Feature
            0x85, 3, 0x09, 0x30, 0x81, 2, // Numbered Input
        ];
        let layout = ReportDescriptor::<1>::parse(&bytes);
        assert!(layout.has_report_ids);
        assert_eq!(layout.extract_u32(&[3, 42], 3, 1, 0x30), Some(42));
    }

    #[test]
    fn sparse_arrays_keep_order_and_share_payload_bits() {
        let bytes = [
            0x05, 0x0c, 0x75, 2, 0x95, 2, 0x15, 0xff, 0x25, 1, // Signed selectors -1 to 1
            0x09, 0xcd, 0x19, 0xe9, 0x29, 0xea, 0x81, 0, // Play/Pause, Volume Up, Volume Down
            0x81, 1, // Trailing padding
        ];
        let layout = ReportDescriptor::<2>::try_parse(&bytes).unwrap();
        assert_eq!(layout.input_report_bits(0), Some(8));
        let mut fields = layout.fields();
        let first = fields.next().unwrap();
        let second = fields.next().unwrap();
        assert_eq!(
            (first.array_usage_index, first.usage_min, first.usage_max),
            (NonZeroU32::new(1), 0xcd, 0xcd)
        );
        assert_eq!(
            (second.array_usage_index, second.usage_min, second.usage_max),
            (NonZeroU32::new(2), 0xe9, 0xea)
        );
        assert_eq!((first.bit_offset, second.bit_offset), (0, 0));
        assert_eq!((first.count, second.count), (2, 2));
        assert!(fields.next().is_none());
        rejects::<1>(&bytes, ParseError::TooManyFields);
        assert_eq!(ReportDescriptor::<1>::parse(&bytes).fields().count(), 1);
    }

    fn rejects<const N: usize>(descriptor: &[u8], error: ParseError) {
        assert_eq!(
            ReportDescriptor::<N>::try_parse(descriptor).unwrap_err(),
            error
        );
    }

    #[test]
    fn field_capacity_is_checked_for_groups_and_explicit_usages() {
        rejects::<0>(&ONE_BYTE_FIELD, ParseError::TooManyFields);
        let bytes = [
            0x75, 8, 0x95, 2, 0x09, 1, 0x09, 3, 0x81, 2, // Two discrete variables
            0x81, 1, // Padding only advances the offset
        ];
        rejects::<1>(&bytes, ParseError::TooManyFields);
        assert_eq!(
            ReportDescriptor::<2>::try_parse(&bytes)
                .unwrap()
                .fields()
                .count(),
            2
        );
        assert_eq!(
            ReportDescriptor::<0>::try_parse(&[])
                .unwrap()
                .fields()
                .count(),
            0
        );
    }

    #[test]
    fn full_report_id_space_keeps_independent_offsets() {
        let mut bytes = [0; 4 + 8 * 255];
        bytes[..4].copy_from_slice(&[0x75, 8, 0x95, 1]);
        let (first, second) = bytes[4..].split_at_mut(4 * 255);
        for (index, (a, b)) in first
            .chunks_exact_mut(4)
            .zip(second.chunks_exact_mut(4))
            .enumerate()
        {
            let id = (index + 1) as u8;
            a.copy_from_slice(&[0x85, id, 0x81, 1]);
            b.copy_from_slice(&[0x85, id, 0x81, 2]);
        }

        let layout = ReportDescriptor::<255>::try_parse(&bytes).unwrap();
        assert!(layout.has_report_ids);
        for (index, field) in layout.fields().enumerate() {
            assert_eq!(field.report_id, (index + 1) as u8);
            assert_eq!(field.bit_offset, 8);
        }
        assert_eq!(layout.fields().count(), 255);
        assert_eq!(layout.extract_u32(&[255, 0, 42], 255, 0, 0), Some(42));
        assert_eq!(layout.extract_u32(&[254, 0, 42], 255, 0, 0), None);
        assert_eq!(layout.extract_u32(&[255, 0], 255, 0, 0), None);
        assert_eq!(layout.extract_u32(&[], 255, 0, 0), None);
    }

    #[test]
    fn invalid_or_mixed_report_ids_are_rejected() {
        for bytes in [
            &[0x85, 0][..],
            &[0x86, 1, 1], // Would have aliased ID 1
            &[0x87, 0xff, 0xff, 0xff, 0xff],
            &[0x75, 8, 0x95, 1, 0x81, 2, 0x85, 1, 0x81, 2],
            &[0x75, 8, 0x95, 1, 0xa4, 0x85, 1, 0x81, 2, 0xb4, 0x81, 2],
        ] {
            rejects::<4>(bytes, ParseError::InvalidReportId);
            assert_eq!(ReportDescriptor::<4>::parse(bytes).fields().count(), 0);
        }
    }

    #[test]
    fn push_pop_restores_globals_without_rewinding_offsets() {
        let bytes = [
            0x05, 1, 0x75, 8, 0x95, 1, 0x85, 1, 0x15, 0x80, 0x25, 0x7f, 0x09, 0x30, 0x81, 2, 0xa4,
            0xa4, 0xa4, 0xa4, // Fill the stack
            0x05, 9, 0x75, 1, 0x95, 2, 0x85, 2, 0x15, 0, 0x25, 1, 0x19, 1, 0x29, 2, 0x81,
            2, // Two numbered buttons
            0xb4, 0xb4, 0xb4, 0xb4, 0x09, 0x31, 0x81, 2, // Y follows X on report 1
        ];
        let layout = ReportDescriptor::<3>::try_parse(&bytes).unwrap();
        let (y, _) = layout.find(1, 1, 0x31).unwrap();
        assert_eq!((y.bit_offset, y.bit_size, y.count), (8, 8, 1));
        assert_eq!((y.logical_min, y.logical_max), (-128, 127));
        assert_eq!(layout.extract_i32(&[1, 0, 0x80], 1, 1, 0x31), Some(-128));
        assert_eq!(layout.extract_bool(&[2, 0b10], 2, 9, 2), Some(true));
        rejects::<3>(&[0xa4; 5], ParseError::GlobalStack);
        rejects::<3>(&[0xa4, 0xb4, 0xb4], ParseError::GlobalStack);
        rejects::<3>(&[0xa4], ParseError::GlobalStack);
        rejects::<3>(&[0xa5, 0], ParseError::InvalidItem);
        rejects::<3>(&[0xa4, 0xb5, 0], ParseError::InvalidItem);
    }

    #[test]
    fn truncation_is_an_error_even_after_a_complete_input() {
        for suffix in [
            &[0x75][..],
            &[0x76, 1],
            &[0x77, 1, 2, 3],
            &[0xfe],
            &[0xfe, 0],
            &[0xfe, 2, 0x22, 1],
            &[0xfe, 0xff, 0x22],
        ] {
            let mut bytes = [0; 14];
            bytes[..10].copy_from_slice(&ONE_BYTE_FIELD);
            bytes[10..10 + suffix.len()].copy_from_slice(suffix);
            rejects::<1>(&bytes[..10 + suffix.len()], ParseError::TruncatedItem);
            assert_eq!(
                ReportDescriptor::<1>::parse(&bytes[..10 + suffix.len()])
                    .fields()
                    .count(),
                0
            );
        }

        let bytes = [
            0x75, 8, 0x95, 1, 0xfe, 2, 0x22, 0x85, 0, 0xfe, 0, 0x22, 0x80,
        ];
        let layout = ReportDescriptor::<1>::try_parse(&bytes).unwrap();
        assert!(!layout.has_report_ids);
        assert_eq!(layout.fields().count(), 1); // Input with a zero-byte flag payload
    }

    #[test]
    fn collections_and_main_items_consume_local_usages() {
        let bytes = [
            0x05, 1, 0x75, 8, 0x95, 1, 0x09, 0x02, 0xa1, 1, // Collection
            0x09, 0x31, 0x91, 2, // Output
            0x09, 0x32, 0xb1, 2, // Feature
            0x09, 0x33, 0xd0, // Reserved Main tag
            0x09, 0x30, 0x81, 2, 0xc0,
        ];
        let layout = ReportDescriptor::<1>::try_parse(&bytes).unwrap();
        assert_eq!(layout.extract_u32(&[17], 0, 1, 0x30), Some(17));
        rejects::<1>(&bytes[..bytes.len() - 1], ParseError::InvalidItem);
        rejects::<1>(&[0xc0], ParseError::InvalidItem);
        rejects::<1>(&[0xa1, 1, 0xc1, 0], ParseError::InvalidItem);
    }

    #[test]
    fn report_dimensions_are_checked_before_narrowing() {
        for bytes in [
            &[0x76, 1, 1, 0x95, 1, 0x81, 2][..],
            &[0x75, 8, 0x97, 1, 0, 1, 0, 0x81, 2],
            &[
                0x77, 0xff, 0xff, 0xff, 0xff, 0x97, 0xff, 0xff, 0xff, 0xff, 0x81, 2,
            ],
        ] {
            rejects::<2>(bytes, ParseError::ReportLayoutOverflow);
        }
        rejects::<1>(&[0x75, 0, 0x95, 1, 0x81, 2], ParseError::InvalidItem);
        rejects::<1>(&[0x75, 8, 0x81, 2], ParseError::InvalidItem);
        rejects::<1>(&[0x07, 1, 0, 1, 0], ParseError::InvalidItem);
        let bytes = [
            0x75, 8, 0x95, 0, 0x09, 0x31, 0x81, 2, 0x95, 1, 0x09, 0x30, 0x81, 2,
        ];
        let layout = ReportDescriptor::<1>::try_parse(&bytes).unwrap();
        assert_eq!(layout.extract_u32(&[23], 0, 0, 0x30), Some(23));
    }

    #[test]
    fn accumulated_report_end_accepts_the_limit_and_rejects_overflow() {
        let padding = [0x75, 1, 0x97, 0xff, 0xff, 0xff, 0xff, 0x81, 1];
        let layout = ReportDescriptor::<1>::try_parse(&padding).unwrap();
        assert_eq!(layout.fields().count(), 0);
        let bytes = [
            0x05, 1, 0x85, 1, 0x75, 1, 0x95, 1, 0x09, 0x30, 0x81, 2, // X at bit 0
            0x97, 0xff, 0xff, 0xff, 0xff, 0x81, 1, // Padding makes ID 1 overflow
            0x95, 1, 0x09, 0x31, 0x81, 2, // An unrepresentable offset on ID 1
            0x85, 2, 0x09, 0x31, 0x81, 2, // ID 2 is unaffected
        ];
        rejects::<2>(&bytes, ParseError::ReportLayoutOverflow);
        let layout = ReportDescriptor::<2>::parse(&bytes);
        let last = layout.fields().last().unwrap();
        assert_eq!((last.report_id, last.bit_offset), (2, 0));
        assert!(layout.find(1, 1, 0x30).is_some());
        assert!(layout.find(1, 1, 0x31).is_none());
    }

    #[test]
    fn explicit_usages_beyond_sixteen_and_repeated_last_usage_keep_offsets() {
        let mut bytes = [0; 4 + 18 * 2 + 2];
        bytes[..4].copy_from_slice(&[0x75, 1, 0x95, 19]);
        for (index, usage) in bytes[4..40].chunks_exact_mut(2).enumerate() {
            usage.copy_from_slice(&[0x09, (index * 2 + 1) as u8]);
        }
        bytes[40..].copy_from_slice(&[0x81, 2]);
        let layout = ReportDescriptor::<18>::try_parse(&bytes).unwrap();
        for (index, field) in layout.fields().enumerate() {
            assert_eq!(field.bit_offset, index as u32);
            assert_eq!(field.usage_min, (index * 2 + 1) as u16);
        }
        assert_eq!(layout.fields().count(), 18);
        let last = layout.fields().last().unwrap();
        assert_eq!((last.usage_min, last.usage_max, last.count), (35, 35, 2));
        assert_eq!(last.extract_bool(&[0, 0, 4], 1), Some(true));
        rejects::<17>(&bytes, ParseError::TooManyFields);
    }

    #[test]
    fn final_range_usage_repeats_in_one_group() {
        let bytes = [0x75, 1, 0x95, 255, 0x19, 1, 0x29, 2, 0x81, 2];
        let layout = ReportDescriptor::<2>::try_parse(&bytes).unwrap();
        let repeated = layout.fields().last().unwrap();
        assert_eq!(
            (
                repeated.bit_offset,
                repeated.usage_min,
                repeated.usage_max,
                repeated.count
            ),
            (2, 2, 2, 253)
        );
    }

    #[test]
    fn range_usages_preserve_pages_and_stop_at_actual_element_count() {
        let bytes = [
            0x05, 1, 0x09, 4, 0x05,
            9, // The short usage above takes this page at the Main item.
            0x1b, 0xfe, 0xff, 0x0c, 0, 0x2b, 0xff, 0xff, 0x0c, 0, // Extended range
            0x0b, 0x05, 0, 0, 0, // Explicit page zero
            0x75, 1, 0x95, 4, 0x81, 2,
        ];
        let layout = ReportDescriptor::<3>::try_parse(&bytes).unwrap();
        assert_eq!(layout.find(0, 9, 4).unwrap().0.bit_offset, 0);
        let (consumer, index) = layout.find(0, 0x0c, 0xffff).unwrap();
        assert_eq!((consumer.bit_offset, consumer.count, index), (1, 2, 1));
        assert_eq!(layout.find(0, 0, 5).unwrap().0.bit_offset, 3);
        let full_range = [0x75, 1, 0x95, 1, 0x19, 0, 0x2a, 255, 255, 0x81, 2];
        let layout = ReportDescriptor::<1>::try_parse(&full_range).unwrap();
        assert_eq!(layout.find(0, 0, 0).unwrap().0.usage_max, 0);
        assert!(layout.find(0, 0, 1).is_none());
    }

    #[test]
    fn malformed_ranges_and_alternate_usage_sets_are_rejected() {
        let prefix = [0x75, 8, 0x95, 1];
        for (usages, error) in [
            (&[0x19, 1][..], ParseError::InvalidItem),
            (&[0x29, 1][..], ParseError::InvalidItem),
            (&[0x19, 3, 0x29, 2][..], ParseError::InvalidItem),
            (
                &[0x1b, 1, 0, 1, 0, 0x2b, 3, 0, 2, 0][..],
                ParseError::InvalidItem,
            ),
            (
                &[0xa9, 1, 0x09, 1, 0xa9, 0][..],
                ParseError::UnsupportedUsages,
            ),
        ] {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&prefix);
            bytes[4..4 + usages.len()].copy_from_slice(usages);
            bytes[4 + usages.len()] = 0x80; // Array
            rejects::<1>(&bytes[..5 + usages.len()], error);
        }
        let bytes = [0x75, 8, 0x95, 2, 0x09, 1, 0x19, 2, 0x29, 4, 0x80];
        let layout = ReportDescriptor::<1>::try_parse(&bytes).unwrap();
        let field = layout.fields().next().unwrap();
        assert_eq!((field.usage_min, field.usage_max, field.count), (1, 4, 2));
        assert_eq!(field.index_of_usage(2), Some(1));
        assert_eq!(field.index_of_usage(3), None);
    }

    #[test]
    fn unsigned_logical_maxima_and_signed_extraction_follow_the_minimum() {
        let bytes = [
            0x75, 8, 0x95, 1, 0x25, 0xff, 0x09, 1, 0x81, 2, // Unsigned 8-bit max
            0x15, 0x80, 0x09, 2, 0x81, 2, // Same maximum item now interpreted as signed
            0x15, 0, 0x26, 0xff, 0xff, 0x75, 16, 0x09, 3, 0x81, 2, 0x27, 0xff, 0xff, 0xff, 0xff,
            0x75, 32, 0x09, 4, 0x81, 2,
        ];
        let layout = ReportDescriptor::<4>::try_parse(&bytes).unwrap();
        for (field, expected) in layout.fields().zip([255, -1, 65535, u32::MAX as i32]) {
            assert_eq!(field.logical_max, expected);
        }
        let report = [255; 8];
        assert_eq!(layout.extract_i32(&report, 0, 0, 1), Some(255));
        assert_eq!(layout.extract_i32(&report, 0, 0, 2), Some(-1));
        assert_eq!(layout.extract_i32(&report, 0, 0, 3), Some(65535));
        assert_eq!(layout.extract_i32(&report, 0, 0, 4), None);
        assert_eq!(layout.extract_u32(&report, 0, 0, 4), Some(u32::MAX));
    }

    #[test]
    fn extraction_handles_unaligned_values_and_out_of_bounds_fields() {
        let mut field = ReportField {
            report_id: 0,
            usage_page: 0,
            usage_min: 0,
            usage_max: 1,
            array_usage_index: None,
            bit_offset: 7,
            bit_size: 32,
            count: 2,
            logical_min: i32::MIN,
            logical_max: i32::MAX,
            flags: flags::VARIABLE,
        };
        assert_eq!(field.extract_i32(&[0, 0, 0, 0, 0x40], 0), Some(i32::MIN));
        assert_eq!(field.extract_i32(&[0, 0, 0, 0], 0), None);
        assert_eq!(field.extract_u32(&[0; 10], usize::MAX), None);
        assert_eq!(extract_bits(&[0; 5], usize::MAX, 1), None);

        field.bit_offset = u32::MAX;
        assert_eq!(field.extract_u32(&[0; 10], 1), None);
        for width in [0, 33, 255] {
            field.bit_offset = 0;
            field.bit_size = width;
            assert_eq!(field.extract_i32(&[0; 40], 0), None);
        }
        field.bit_size = 1;
        assert_eq!(field.extract_i32(&[1], 0), Some(-1));
        assert_eq!(field.extract_i32(&[1], 1), Some(0));
    }
}
