use crate::api_executor::BuiltinArgs;

fn arg_f32(args: &BuiltinArgs, key: &str) -> Option<f32> {
    args.get(key).and_then(|v| v.as_f64()).map(|f| f as f32)
}

fn arg_u64(args: &BuiltinArgs, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| v.as_u64())
}

fn arg_usize(args: &BuiltinArgs, key: &str) -> Option<usize> {
    arg_u64(args, key).map(|v| v as usize)
}

fn arg_str<'a>(args: &'a BuiltinArgs, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// Converts N IEEE 754 big-endian float32 gain values (in dB) into N uint8
/// firmware values: `firmware_val = clamp(round(2 × (offset_db + gain_dB)), 0,
/// clamp_max) as u8`. Shared by every "fixed-frequency graphic EQ" device
/// family — only the offset/clamp/band-count differ per device.
///
/// Input: `4 × band_count` bytes (f32 BE per band — matching
/// `codec::write_fv`'s big-endian encoding of every multi-byte numeric
/// field). Output: one byte per band.
pub fn graphic_eq_gains(bytes: &[u8], offset_db: f32, clamp_max: u8) -> Vec<u8> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| {
            let db = f32::from_be_bytes(*c);
            ((2.0_f32 * (offset_db + db)).round() as i32).clamp(0, clamp_max as i32) as u8
        })
        .collect()
}

/// Full-payload transform for a "fixed-frequency graphic EQ" write: passes
/// `report_id` and `command` through unchanged, then converts the float32
/// gains (bytes 2..) to uint8 firmware values via [`graphic_eq_gains`].
/// `offset_db`/`clamp_max` come from `payload_transform_args` — every
/// graphic-EQ device (Nova Pro family, Arctis 7+, Nova 4/4x, Nova 3 wired)
/// shares this one function, only the two constants differ per device.
///
/// Input:  `[report_id, command, gain1_bytes[4], …, gainN_bytes[4]]`.
/// Output: one packet `[report_id, command, fw_val1, …, fw_valN]`.
/// Missing/unparsable `offset_db`/`clamp_max` args, or fewer than 2 input
/// bytes, pass the input through unchanged.
pub fn graphic_eq_gains_payload(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let (Some(offset_db), Some(clamp_max)) =
        (arg_f32(args, "offset_db"), arg_u64(args, "clamp_max"))
    else {
        return vec![bytes.to_vec()];
    };
    if bytes.len() < 2 {
        return vec![bytes.to_vec()];
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 + 2);
    out.push(bytes[0]);
    out.push(bytes[1]);
    out.extend_from_slice(&graphic_eq_gains(&bytes[2..], offset_db, clamp_max as u8));
    vec![out]
}

/// Full-payload transform for `high_gain` write.
/// Maps byte 2: 0 (disabled / low gain) → 1, 1 (enabled / high gain) → 2.
pub fn high_gain_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = bytes.to_vec();
    if out.len() >= 3 {
        out[2] = match out[2] {
            0 => 1,
            1 => 2,
            v => v,
        };
    }
    vec![out]
}

/// Full-payload transform for `dim_timer` write.
/// Converts byte 2 from user-facing minutes (0, 1, 5, 10, 15, 30, 60) to the
/// firmware enum value (0–6).  Unknown minute values map to 0 (never).
pub fn dim_timer_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = bytes.to_vec();
    if out.len() >= 3 {
        out[2] = minutes_to_timer_enum(out[2]);
    }
    vec![out]
}

/// Full-payload transform for `power_inactivity_timer` write.
/// Uses the same minute → enum mapping as [`dim_timer_write_payload`].
pub fn power_timer_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    dim_timer_write_payload(bytes)
}

/// Full-payload transform for `muted_mic_brightness` write (Arctis Nova 5 family).
/// Converts byte 2 from a user-facing level (0–3) to the firmware brightness
/// value (0, 1, 4, 10).  Unknown levels map to 4 (medium), matching firmware
/// behaviour on an unrecognised value.
pub fn muted_mic_brightness_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = bytes.to_vec();
    if out.len() >= 3 {
        out[2] = match out[2] {
            0 => 0,
            1 => 1,
            2 => 4,
            3 => 10,
            _ => 4,
        };
    }
    vec![out]
}

/// Full-payload transform for Nova Pro Omni's `mic_noise_reduction` write.
/// The struct exposes a single user-facing `level` field (0–3, 0 = off), but
/// the wire format is two bytes: an enabled flag derived from whether `level`
/// is 0, and the level itself clamped to at least 1 (the vendor spec always
/// sends a non-zero level byte even when disabling, per its own `api-let*`).
/// Input: `[report_id, command, level]`. Output: `[report_id, command,
/// enabled, level.max(1)]`.
pub fn nova_pro_omni_mic_noise_reduction_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    if bytes.len() < 3 {
        return vec![bytes.to_vec()];
    }
    let level = bytes[2];
    let enabled = if level == 0 { 0 } else { 1 };
    let clamped_level = level.max(1);
    vec![vec![bytes[0], bytes[1], enabled, clamped_level]]
}

/// How a parametric-EQ band's gain value is packed onto the wire. Every
/// known device shares the same frequency (u16 BE passthrough), filter_type
/// (u8 passthrough) and Q-factor (f32 -> u16 LE, ×1000) encoding — only the
/// gain byte's format differs per device family.
#[derive(Clone, Copy, Debug)]
pub enum GainEncoding {
    /// Nova 7 Gen2 family: signed byte in 0.1 dB units, `round(dB * 10)`
    /// clamped to `i8::MIN..=i8::MAX`.
    SignedTenthsDb,
    /// Nova 5 family: unsigned byte via `round(2 × (offset_db + dB))`
    /// clamped to `[0, clamp_max]` — the same formula as the graphic-EQ
    /// builtin [`graphic_eq_gains`], reused here per-band.
    UnsignedHalfDbOffset { offset_db: f32, clamp_max: u8 },
}

impl GainEncoding {
    fn encode(self, gain_db: f32) -> u8 {
        match self {
            GainEncoding::SignedTenthsDb => {
                (gain_db * 10.0).round().clamp(-128.0, 127.0) as i8 as u8
            }
            GainEncoding::UnsignedHalfDbOffset {
                offset_db,
                clamp_max,
            } => {
                ((2.0_f32 * (offset_db + gain_db)).round() as i32).clamp(0, clamp_max as i32) as u8
            }
        }
    }
}

/// Layout of a `parametric_eq`-shaped struct as serialised by the codec (see
/// `base_arctis_nova_7_gen2.yaml`/`base_arctis_nova_5.yaml`): `[report_id,
/// eq_name_command, connection_type, preset_type, eqband_command, {optional
/// commit byte(s)}, band_count × (frequency:u16, filter_type:u8, gain:f32,
/// q_factor:f32), name:varstring]`. `header_len` is the byte offset where
/// band data starts (6 when a commit/`update_complete` byte follows
/// `eqband_command`, 5 when it doesn't — see per-device registrations in
/// `device_session.rs`). The functions below each pick out a different
/// slice of this same serialisation and re-encode it into its own wire
/// message — mirroring the vendor spec's own `api-write` sequence
/// (name+header, band data, optional commit).
const PARAMETRIC_EQ_BAND_SRC_SIZE: usize = 11; // u16 + u8 + f32 + f32

/// The name-announcement message — `[report_id, eq_name_command,
/// connection_type, preset_type, name_bytes...]`.
pub fn parametric_eq_name_payload(
    bytes: &[u8],
    header_len: usize,
    band_count: usize,
) -> Vec<Vec<u8>> {
    if bytes.len() < 4 {
        return vec![bytes.to_vec()];
    }
    let name_offset = header_len + band_count * PARAMETRIC_EQ_BAND_SRC_SIZE;
    let mut out = Vec::with_capacity(4 + bytes.len().saturating_sub(name_offset));
    out.extend_from_slice(&bytes[0..4]);
    if bytes.len() > name_offset {
        out.extend_from_slice(&bytes[name_offset..]);
    }
    vec![out]
}

/// Encodes `band_count` parametric-EQ bands starting at `bands_offset` in the
/// raw codec-serialised `bytes`, appending each band's on-wire form —
/// `[frequency(2), filter_type(1), gain(1), q_factor_le(2)]` — to `out`.
/// The frequency keeps the codec's big-endian order unless
/// `frequency_little_endian` is set. Shared by every parametric-EQ payload
/// transform; they differ only in how they build the header that precedes
/// the band data.
fn encode_parametric_bands(
    out: &mut Vec<u8>,
    bytes: &[u8],
    bands_offset: usize,
    band_count: usize,
    gain_encoding: GainEncoding,
    frequency_little_endian: bool,
) {
    for band in 0..band_count {
        let base = bands_offset + band * PARAMETRIC_EQ_BAND_SRC_SIZE;
        // frequency: 2 bytes, BE as serialised by the codec, or swapped to LE
        if frequency_little_endian {
            out.extend_from_slice(&[bytes[base + 1], bytes[base]]);
        } else {
            out.extend_from_slice(&bytes[base..base + 2]);
        }
        // filter_type: passthrough
        out.push(bytes[base + 2]);
        // gain: f32 dB -> device-specific byte encoding
        let gain_db = f32::from_be_bytes(bytes[base + 3..base + 7].try_into().unwrap());
        out.push(gain_encoding.encode(gain_db));
        // q_factor: f32 -> uint16 in thousandths, little-endian on the wire
        let q = f32::from_be_bytes(bytes[base + 7..base + 11].try_into().unwrap());
        let q_u16 = (q * 1000.0).round().clamp(0.0, u16::MAX as f32) as u16;
        out.extend_from_slice(&q_u16.to_le_bytes());
    }
}

/// How the band-data message is framed on the wire, beyond the gain byte
/// (see [`GainEncoding`]). The default — a `connection_type` byte after
/// `eqband_command` and big-endian band frequencies — is the layout the
/// Nova 7 Gen2 and Nova 3 Wireless configs were written against.
#[derive(Clone, Copy, Debug)]
pub struct BandsLayout {
    /// Whether `connection_type` follows `eqband_command`. The Arctis Nova 5
    /// takes the band data directly after its `0x33`/`0x34` command byte
    /// (verified on hardware: a curve written that way reads back
    /// bit-exact through `0x20`/`0x22`).
    pub connection_type_byte: bool,
    /// Whether each band's frequency is little-endian on the wire (Arctis
    /// Nova 5, verified on hardware) instead of the codec's big-endian.
    pub frequency_little_endian: bool,
}

impl Default for BandsLayout {
    fn default() -> Self {
        Self {
            connection_type_byte: true,
            frequency_little_endian: false,
        }
    }
}

/// The band-data message — `[report_id, eqband_command, {connection_type},
/// band_count × (frequency:u16, filter_type:u8, gain, q_factor:u16 LE)]`.
/// Re-encodes each band from the engine's wire shape (BE u16 frequency, u8
/// filter type, BE f32 gain in dB, BE f32 Q factor) into the firmware's
/// compact shape via `gain_encoding`; Q factor becomes a little-endian
/// uint16 in thousandths on every known device (the vendor spec stores Q
/// factor little-endian specifically). Whether the `connection_type` byte is
/// present and the frequency's byte order come from `layout`.
pub fn parametric_eq_bands_payload(
    bytes: &[u8],
    bands_offset: usize,
    band_count: usize,
    gain_encoding: GainEncoding,
    layout: BandsLayout,
) -> Vec<Vec<u8>> {
    let name_offset = bands_offset + band_count * PARAMETRIC_EQ_BAND_SRC_SIZE;
    if bytes.len() < name_offset {
        return vec![bytes.to_vec()];
    }
    let mut out = Vec::with_capacity(3 + band_count * 6);
    out.push(bytes[0]);
    out.push(bytes[4]);
    if layout.connection_type_byte {
        out.push(bytes[2]);
    }
    encode_parametric_bands(
        &mut out,
        bytes,
        bands_offset,
        band_count,
        gain_encoding,
        layout.frequency_little_endian,
    );
    vec![out]
}

/// The commit message — `[report_id, commit_byte]`, telling the firmware
/// the previous messages form a complete update. Not every device has one
/// (e.g. Nova 5 doesn't) — only register this builtin for devices whose
/// struct actually declares a commit/`update_complete` field.
pub fn parametric_eq_commit_payload(bytes: &[u8], commit_byte_offset: usize) -> Vec<Vec<u8>> {
    if bytes.len() <= commit_byte_offset {
        return vec![bytes.to_vec()];
    }
    vec![vec![bytes[0], bytes[commit_byte_offset]]]
}

/// GameBuds' band-data message — `[report_id, eqband_command, band_count ×
/// (frequency:u16 BE, filter_type:u8, gain, q_factor:u16 LE)]`. Unlike
/// [`parametric_eq_bands_payload`], the raw spec's `parametric_eq`/
/// `parametric_eq_bt` band-data `api-write` (`arctis_gamebuds_dongle`'s
/// base file, `create_parametric_eq_payload`) only ever extracts byte 0
/// (report_id) and byte 4 (eqband_command) ahead of the band data — no
/// `connection_type` byte, unlike the header this device's own *name*
/// message carries (`builtin:parametric_eq_name` is reused unchanged for
/// that half, since its `[report_id, eq_name_command, connection_type,
/// preset_type, name]` shape matches exactly).
pub fn gamebuds_eq_bands_payload(
    bytes: &[u8],
    bands_offset: usize,
    band_count: usize,
) -> Vec<Vec<u8>> {
    let name_offset = bands_offset + band_count * PARAMETRIC_EQ_BAND_SRC_SIZE;
    if bytes.len() < name_offset {
        return vec![bytes.to_vec()];
    }
    let mut out = Vec::with_capacity(2 + band_count * 6);
    out.push(bytes[0]);
    out.push(bytes[4]);
    encode_parametric_bands(
        &mut out,
        bytes,
        bands_offset,
        band_count,
        GainEncoding::SignedTenthsDb,
        false,
    );
    vec![out]
}

/// The band-data message, generic over `payload_transform_args'`
/// `header_len`/`band_count`. Missing/unparsable args pass `bytes` through
/// unchanged. See [`gamebuds_eq_bands_payload`].
pub fn gamebuds_eq_bands_payload_args(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let (Some(header_len), Some(band_count)) =
        (arg_usize(args, "header_len"), arg_usize(args, "band_count"))
    else {
        return vec![bytes.to_vec()];
    };
    gamebuds_eq_bands_payload(bytes, header_len, band_count)
}

/// Full-payload transform for GameBuds' `sidetone` write. Converts a
/// user-facing level (0–3) to the firmware's quantized byte (0, 3, 6, 10)
/// — `transform_sidetone_ui_to_fw` in the raw spec. Unknown levels map to 0
/// (off), matching the firmware's own `else` branch on the read-back path.
pub fn gamebuds_sidetone_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = bytes.to_vec();
    if out.len() >= 3 {
        out[2] = match out[2] {
            0 => 0,
            1 => 3,
            2 => 6,
            3 => 10,
            _ => 0,
        };
    }
    vec![out]
}

/// Full-payload transform for GameBuds' `transparency` write. Converts a
/// user-facing level (1–3) to the firmware's quantized byte (3, 6, 10) —
/// `transform_transparency_ui_to_fw` in the raw spec. Unknown levels map to
/// 10 (max), matching the firmware's own `else` branch.
pub fn gamebuds_transparency_write_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut out = bytes.to_vec();
    if out.len() >= 3 {
        out[2] = match out[2] {
            1 => 3,
            2 => 6,
            3 => 10,
            _ => 10,
        };
    }
    vec![out]
}

/// Selects a [`GainEncoding`] from `payload_transform_args`' `gain_flavour`
/// key. Named by what the math does — `signed_tenths_db` alone spans Nova 7
/// Gen2, Nova Elite/Nova Pro Omni, and Nova 3/3X Wireless — not by device,
/// since the whole point is one flavour serving every device that shares
/// it. `unsigned_half_db_offset` additionally needs `offset_db`/`clamp_max`
/// args (its formula has two free constants; `signed_tenths_db` has none).
fn gain_encoding_from_args(args: &BuiltinArgs) -> Option<GainEncoding> {
    match arg_str(args, "gain_flavour")? {
        "signed_tenths_db" => Some(GainEncoding::SignedTenthsDb),
        "unsigned_half_db_offset" => Some(GainEncoding::UnsignedHalfDbOffset {
            offset_db: arg_f32(args, "offset_db")?,
            clamp_max: arg_u64(args, "clamp_max")? as u8,
        }),
        _ => None,
    }
}

/// The name-announcement message, generic over `payload_transform_args'`
/// `header_len`/`band_count`. Missing/unparsable args pass `bytes` through
/// unchanged.
pub fn parametric_eq_name_payload_args(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let (Some(header_len), Some(band_count)) =
        (arg_usize(args, "header_len"), arg_usize(args, "band_count"))
    else {
        return vec![bytes.to_vec()];
    };
    parametric_eq_name_payload(bytes, header_len, band_count)
}

/// Selects a [`BandsLayout`] from `payload_transform_args`' optional
/// `connection_type_byte` (bool, default `true`) and `frequency_byte_order`
/// (`big`, the default, or `little`) keys. `None` when either is present but
/// unparsable.
fn bands_layout_from_args(args: &BuiltinArgs) -> Option<BandsLayout> {
    let default = BandsLayout::default();
    let connection_type_byte = match args.get("connection_type_byte") {
        None => default.connection_type_byte,
        Some(v) => v.as_bool()?,
    };
    let frequency_little_endian = match args.get("frequency_byte_order") {
        None => default.frequency_little_endian,
        Some(v) => match v.as_str()? {
            "big" => false,
            "little" => true,
            _ => return None,
        },
    };
    Some(BandsLayout {
        connection_type_byte,
        frequency_little_endian,
    })
}

/// The band-data message, generic over `payload_transform_args'`
/// `header_len`/`band_count`/`gain_flavour` (+ the flavour's own args, see
/// [`gain_encoding_from_args`]) and the optional layout args (see
/// [`bands_layout_from_args`]). Missing/unparsable args pass `bytes`
/// through unchanged.
pub fn parametric_eq_bands_payload_args(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let (Some(header_len), Some(band_count), Some(gain_encoding), Some(layout)) = (
        arg_usize(args, "header_len"),
        arg_usize(args, "band_count"),
        gain_encoding_from_args(args),
        bands_layout_from_args(args),
    ) else {
        return vec![bytes.to_vec()];
    };
    parametric_eq_bands_payload(bytes, header_len, band_count, gain_encoding, layout)
}

/// The commit message, generic over `payload_transform_args'`
/// `commit_byte_offset`. Missing/unparsable arg passes `bytes` through
/// unchanged.
pub fn parametric_eq_commit_payload_args(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let Some(commit_byte_offset) = arg_usize(args, "commit_byte_offset") else {
        return vec![bytes.to_vec()];
    };
    parametric_eq_commit_payload(bytes, commit_byte_offset)
}

/// Nova Elite/Nova Pro Omni's "named-slot" EQ preset writes are a single
/// HID_FEATURE message — unlike Gen2/Nova 5's multi-step parametric EQ,
/// there's no separate name-announce message: `[report_id, command,
/// onboard_preset_index, alias_name(6, zero-padded), name(61, zero-padded),
/// band/gain data…]` all travel in one write. `header_len` (70 for every
/// known device in this family, passed via `payload_transform_args`) is the
/// byte offset where band/gain data starts; the header itself
/// (`bytes[0..header_len]`) needs no re-encoding, since `codec::encode_field`
/// zero-pads a sized `varstring` on write.
///
/// The parametric variant (per-band frequency/filter-type/gain/Q-factor) —
/// re-encodes each band exactly like [`parametric_eq_bands_payload`], but
/// keeps the whole header (through `name`) verbatim instead of rebuilding a
/// short one, since this device has no separate name-announce message.
pub fn parametric_eq_named_slot_payload(
    bytes: &[u8],
    header_len: usize,
    band_count: usize,
    gain_encoding: GainEncoding,
) -> Vec<Vec<u8>> {
    let bands_end = header_len + band_count * PARAMETRIC_EQ_BAND_SRC_SIZE;
    if bytes.len() < bands_end {
        return vec![bytes.to_vec()];
    }
    let mut out = bytes[0..header_len].to_vec();
    encode_parametric_bands(
        &mut out,
        bytes,
        header_len,
        band_count,
        gain_encoding,
        false,
    );
    vec![out]
}

/// The gain-only ("ten band") variant (mic/BT domains) — the raw spec's own
/// `transform_gain_fw_to_ui` comment (`0x88 = -12dB … 0x00 = 0.0dB … 0x78 =
/// 12dB`) confirms this is the *same* signed-tenths-dB encoding as the
/// parametric variant's gain byte, not the unsigned half-dB-offset formula
/// used by the Nova Pro/Arctis 7+ families' own fixed-frequency graphic EQ.
pub fn named_slot_signed_gains_payload(bytes: &[u8], header_len: usize) -> Vec<Vec<u8>> {
    if bytes.len() < header_len {
        return vec![bytes.to_vec()];
    }
    let mut out = bytes[0..header_len].to_vec();
    out.extend(
        bytes[header_len..]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| GainEncoding::SignedTenthsDb.encode(f32::from_be_bytes(*c))),
    );
    vec![out]
}

/// Generic over `payload_transform_args'` `header_len`/`band_count`/
/// `gain_flavour` (+ the flavour's own args). Missing/unparsable args pass
/// `bytes` through unchanged.
pub fn parametric_eq_named_slot_payload_args(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let (Some(header_len), Some(band_count), Some(gain_encoding)) = (
        arg_usize(args, "header_len"),
        arg_usize(args, "band_count"),
        gain_encoding_from_args(args),
    ) else {
        return vec![bytes.to_vec()];
    };
    parametric_eq_named_slot_payload(bytes, header_len, band_count, gain_encoding)
}

/// Generic over `payload_transform_args'` `header_len`. Missing/unparsable
/// arg passes `bytes` through unchanged.
pub fn named_slot_signed_gains_payload_args(bytes: &[u8], args: &BuiltinArgs) -> Vec<Vec<u8>> {
    let Some(header_len) = arg_usize(args, "header_len") else {
        return vec![bytes.to_vec()];
    };
    named_slot_signed_gains_payload(bytes, header_len)
}

fn minutes_to_timer_enum(minutes: u8) -> u8 {
    match minutes {
        0 => 0,
        1 => 1,
        5 => 2,
        10 => 3,
        15 => 4,
        30 => 5,
        60 => 6,
        _ => 0,
    }
}

/// Converts a row-major 1-bit packed bitmap (MSB-first, `ceil(width/8) × height`
/// bytes) into column-packed LSB-y-flipped format (`width × ceil(height/8)` bytes).
///
/// "Column-packed" = data is organised column-by-column (x outer, y inner).
/// "LSB-y-flipped" = bit 7 of each byte represents the TOP pixel of its 8-row
/// group (y = 8p), bit 0 represents the BOTTOM pixel (y = 8p + 7).  This is the
/// byte order expected by the OLED controller.
pub fn image_to_column_packed(width: usize, height: usize, bytes: &[u8]) -> Vec<u8> {
    let row_stride = width.div_ceil(8);
    let hp = height.div_ceil(8) * 8; // height padded to multiple of 8
    let col_stride = hp / 8; // bytes per output column
    let mut out = vec![0u8; width * col_stride];

    for y in 0..height {
        for x in 0..width {
            let src_byte = y * row_stride + x / 8;
            let src_bit = 7 - (x % 8); // MSB-first in row-major
            let pixel = (bytes[src_byte] >> src_bit) & 1;
            if pixel != 0 {
                let dst_byte = x * col_stride + y / 8;
                let dst_bit = 7 - (y % 8); // bit 7 = top of 8-row group (y-flipped)
                out[dst_byte] |= 1 << dst_bit;
            }
        }
    }
    out
}

/// Splits the serialised `draw_bitmap` payload into one or two HID FEATURE
/// sub-payloads as required by the Arctis Nova Pro protocol.
///
/// Input layout (from codec): `[report_id, command, x, y, width, height, bitmap…]`.
/// If `width × align(height, 8) / 8 ≤ 512` bytes: returns 1 payload covering the
/// whole bitmap.  Otherwise splits at the midpoint column (`w/2`) and returns 2
/// payloads, each with its own x/width header fields updated accordingly.
pub fn bitmap_sub_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    if bytes.len() < 6 {
        return vec![bytes.to_vec()];
    }
    let report_id = bytes[0];
    let command = bytes[1];
    let x = bytes[2];
    let y = bytes[3];
    let w = bytes[4] as usize;
    let h = bytes[5] as usize;
    let hp = h.div_ceil(8) * 8; // height padded to multiple of 8
    let total_size = w * hp / 8;

    if total_size <= 512 {
        let mut p = Vec::with_capacity(6 + total_size);
        p.extend_from_slice(&[report_id, command, x, y, w as u8, hp as u8]);
        p.extend_from_slice(&bytes[6..6 + total_size]);
        vec![p]
    } else {
        let w1 = w / 2;
        let w2 = w - w1;
        let s1 = w1 * hp / 8;
        let s2 = w2 * hp / 8;

        let mut p0 = Vec::with_capacity(6 + s1);
        p0.extend_from_slice(&[report_id, command, x, y, w1 as u8, hp as u8]);
        p0.extend_from_slice(&bytes[6..6 + s1]);

        let mut p1 = Vec::with_capacity(6 + s2);
        p1.extend_from_slice(&[report_id, command, x + w1 as u8, y, w2 as u8, hp as u8]);
        p1.extend_from_slice(&bytes[6 + s1..6 + s1 + s2]);

        vec![p0, p1]
    }
}

/// Arctis Pro Wireless's `equalizer` API bundles a 5-band graphic-EQ write
/// (plain 0-12 integer levels — this chip does its own onboard filtering,
/// no biquad math like the AV6X02/CX20892 families) with an EQ-preset
/// selection in one logical setting, but the firmware wants two physically
/// separate HID_IO messages — see `arctis-pro-wireless.device`'s `(api
/// equalizer ...)`, which literally slices its own combined payload the
/// same way (`extract-bytes payload 0 25` / `extract-byte payload 25`).
///
/// Input (from codec): `[report_id, command, error_check, eq_index,
/// band_100, band_300, band_900, band_2500, band_8000, preset]` (10 bytes).
///
/// The band-write message: the first 9 bytes verbatim, then 16 zero bytes
/// for the vendor struct's per-slot "name" field — always blank for the
/// live/custom slot this device always writes to, never read back, so it
/// isn't modeled as a struct field at all.
pub fn arctis_pro_wireless_eq_bands_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    if bytes.len() < 9 {
        return vec![bytes.to_vec()];
    }
    let mut out = bytes[..9].to_vec();
    out.extend(std::iter::repeat_n(0u8, 16));
    vec![out]
}

/// The preset-selection message: `[0x00, 0x2E, 0xAA, preset]` — fixed
/// command/error-check bytes per the vendor spec, `preset` is the input's
/// last byte.
pub fn arctis_pro_wireless_eq_preset_payload(bytes: &[u8]) -> Vec<Vec<u8>> {
    let Some(&preset) = bytes.last() else {
        return vec![bytes.to_vec()];
    };
    vec![vec![0x00, 0x2E, 0xAA, preset]]
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a `BuiltinArgs` map from `(key, value)` pairs for testing the
    /// `_args`-taking generic builtins, e.g.
    /// `args(&[("header_len", 5.into()), ("gain_flavour", "nova5".into())])`.
    fn args(pairs: &[(&str, serde_yaml::Value)]) -> BuiltinArgs {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    // ── graphic_eq_gains (generic, offset/clamp as plain params) ────────────

    #[test]
    fn graphic_eq_gains_clamps_negative() {
        // -100 dB → 2*(10-100) = -180 → clamped to 0
        let db: [f32; 10] = [-100.0; 10];
        let mut input = Vec::with_capacity(40);
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        assert!(graphic_eq_gains(&input, 10.0, 255).iter().all(|&b| b == 0));
    }

    #[test]
    fn graphic_eq_gains_rounding() {
        // -5.5 dB → 2*(10 - 5.5) = 9.0 → 9
        // -4.75 dB → 2*(10 - 4.75) = 10.5 → 11 (.round() rounds away from 0)
        let db: [f32; 2] = [-5.5, -4.75];
        let mut input = Vec::new();
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        let out = graphic_eq_gains(&input, 10.0, 255);
        assert_eq!(out[0], 9);
        assert_eq!(out[1], 11);
    }

    #[test]
    fn graphic_eq_gains_7plus_offset_and_clamp() {
        // 0 dB → 24, -12 dB → 0, +12 dB → 48 (Arctis 7+/Nova 4 constants)
        let db: [f32; 3] = [0.0, -12.0, 12.0];
        let mut input = Vec::new();
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(graphic_eq_gains(&input, 12.0, 48), vec![24, 0, 48]);
    }

    #[test]
    fn graphic_eq_gains_7plus_clamps_out_of_range() {
        let db: [f32; 2] = [-100.0, 100.0];
        let mut input = Vec::new();
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(graphic_eq_gains(&input, 12.0, 48), vec![0, 48]);
    }

    // ── graphic_eq_gains_payload (args-driven) ───────────────────────────────

    #[test]
    fn graphic_eq_gains_payload_preserves_header_and_converts_gains() {
        let db = [0.0_f32; 10];
        let mut input = vec![0x06u8, 0x33];
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        let a = args(&[("offset_db", 10.0.into()), ("clamp_max", 255.into())]);
        let result = graphic_eq_gains_payload(&input, &a);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0][0], 0x06);
        assert_eq!(result[0][1], 0x33);
        assert_eq!(&result[0][2..], &[20u8; 10]);
    }

    #[test]
    fn graphic_eq_gains_payload_converts_known_mix() {
        let db: [f32; 10] = [-10.0, 10.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let mut input = vec![0x06u8, 0x33];
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        let a = args(&[("offset_db", 10.0.into()), ("clamp_max", 255.into())]);
        let result = graphic_eq_gains_payload(&input, &a);
        assert_eq!(result[0][2], 0); // -10 dB
        assert_eq!(result[0][3], 40); // +10 dB
        assert_eq!(&result[0][4..12], &[20u8; 8]); // 0 dB × 8
    }

    #[test]
    fn graphic_eq_gains_payload_7plus_flavour_preserves_header() {
        let db = [0.0_f32; 10];
        let mut input = vec![0x00u8, 0x33];
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        let a = args(&[("offset_db", 12.0.into()), ("clamp_max", 48.into())]);
        let result = graphic_eq_gains_payload(&input, &a);
        assert_eq!(result[0][0], 0x00);
        assert_eq!(result[0][1], 0x33);
        assert_eq!(&result[0][2..], &[24u8; 10]);
    }

    #[test]
    fn graphic_eq_gains_payload_too_short_passthrough() {
        let input = vec![0x06u8];
        let a = args(&[("offset_db", 10.0.into()), ("clamp_max", 255.into())]);
        let result = graphic_eq_gains_payload(&input, &a);
        assert_eq!(result, vec![vec![0x06u8]]);
    }

    #[test]
    fn graphic_eq_gains_payload_missing_args_passthrough() {
        let input = vec![0x06u8, 0x33, 0, 0, 0, 0];
        let result = graphic_eq_gains_payload(&input, &BuiltinArgs::new());
        assert_eq!(result, vec![input]);
    }

    // ── image_to_column_packed ────────────────────────────────────────────────

    #[test]
    fn column_packed_single_pixel_top_left() {
        // 8×8 image, only pixel (0,0) set
        // Input: row 0 = 0x80 (MSB = x=0), rows 1-7 = 0x00
        let mut input = vec![0u8; 8];
        input[0] = 0x80;
        let out = image_to_column_packed(8, 8, &input);
        // Column 0 (x=0): y=0 → bit 7 → 0x80
        assert_eq!(out[0], 0x80, "column 0 should have bit 7 set");
        assert!(out[1..].iter().all(|&b| b == 0), "all other columns zero");
    }

    #[test]
    fn column_packed_single_pixel_bottom_right() {
        // 8×8 image, only pixel (7,7) set
        // Input: rows 0-6 = 0x00, row 7 = 0x01 (LSB = x=7)
        let mut input = vec![0u8; 8];
        input[7] = 0x01;
        let out = image_to_column_packed(8, 8, &input);
        // Column 7 (x=7): y=7 → bit (7-7%8) = 0 → 0x01
        assert_eq!(out[7], 0x01, "column 7 should have bit 0 set");
        assert!(out[..7].iter().all(|&b| b == 0), "columns 0-6 zero");
    }

    #[test]
    fn column_packed_output_size_with_height_padding() {
        // 128×52 image: hp = 56 (next multiple of 8), col_stride = 7
        // Output size: 128 * 7 = 896 bytes
        // actual input: ceil(128/8)*52 = 16*52 = 832 bytes
        let input = vec![0u8; 16 * 52];
        let out = image_to_column_packed(128, 52, &input);
        assert_eq!(out.len(), 128 * 7, "128 columns × 7 bytes each");
    }

    #[test]
    fn column_packed_all_pixels_set_8x8() {
        // Every pixel set → every output byte should be 0xFF
        let input = vec![0xFF_u8; 8];
        let out = image_to_column_packed(8, 8, &input);
        assert!(out.iter().all(|&b| b == 0xFF));
    }

    // ── bitmap_sub_payload ────────────────────────────────────────────────────

    #[test]
    fn bitmap_sub_payload_single_packet_for_small_image() {
        // 128×8 → hp=8, total = 128*8/8 = 128 bytes ≤ 512 → 1 sub-payload
        let mut input = vec![0u8; 6 + 128];
        input[0] = 0x06;
        input[1] = 0x93;
        input[2] = 0; // x
        input[3] = 0; // y
        input[4] = 128; // width
        input[5] = 8; // height (hp=8)
        for i in 0..128usize {
            input[6 + i] = i as u8;
        }
        let result = bitmap_sub_payload(&input);
        assert_eq!(result.len(), 1);
        assert_eq!(&result[0][0..6], &[0x06, 0x93, 0, 0, 128, 8]);
        assert_eq!(&result[0][6..], &input[6..6 + 128]);
    }

    #[test]
    fn bitmap_sub_payload_two_packets_for_large_image() {
        // 128×52 → hp=56, total = 128*56/8 = 896 > 512 → 2 sub-payloads
        // w1=64, s1=448; w2=64, s2=448
        let total = 896usize;
        let mut input = vec![0u8; 6 + total];
        input[0] = 0x06;
        input[1] = 0x93;
        input[2] = 0; // x
        input[3] = 12; // y
        input[4] = 128; // width
        input[5] = 52; // height
        for i in 0..total {
            input[6 + i] = (i % 251) as u8;
        }
        let result = bitmap_sub_payload(&input);
        assert_eq!(result.len(), 2);
        // First sub-payload: x=0, w=64, data[0..448]
        assert_eq!(&result[0][0..6], &[0x06, 0x93, 0, 12, 64, 56]);
        assert_eq!(&result[0][6..], &input[6..6 + 448]);
        // Second sub-payload: x=64, w=64, data[448..896]
        assert_eq!(&result[1][0..6], &[0x06, 0x93, 64, 12, 64, 56]);
        assert_eq!(&result[1][6..], &input[6 + 448..6 + 896]);
    }

    #[test]
    fn bitmap_sub_payload_exactly_512_bytes_is_single() {
        // 128×32 → hp=32, total = 128*32/8 = 512 → exactly at boundary → 1 packet
        let total = 512usize;
        let mut input = vec![0u8; 6 + total];
        input[4] = 128; // width
        input[5] = 32; // height (hp=32)
        let result = bitmap_sub_payload(&input);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0][5], 32); // hp unchanged (32 is already multiple of 8)
    }

    // ── high_gain_write_payload ───────────────────────────────────────────────

    #[test]
    fn high_gain_write_payload_maps_disabled_to_low_gain() {
        let input = vec![0x06u8, 0x27, 0]; // enabled=0
        let result = high_gain_write_payload(&input);
        assert_eq!(result[0][2], 1); // device low_gain
    }

    #[test]
    fn high_gain_write_payload_maps_enabled_to_high_gain() {
        let input = vec![0x06u8, 0x27, 1]; // enabled=1
        let result = high_gain_write_payload(&input);
        assert_eq!(result[0][2], 2); // device high_gain
    }

    #[test]
    fn high_gain_write_payload_preserves_header() {
        let input = vec![0x06u8, 0x27, 0, 0xFF];
        let result = high_gain_write_payload(&input);
        assert_eq!(result[0][0], 0x06);
        assert_eq!(result[0][1], 0x27);
        assert_eq!(result[0][3], 0xFF); // trailing bytes preserved
    }

    // ── dim_timer_write_payload / power_timer_write_payload ───────────────────

    #[test]
    fn dim_timer_write_payload_all_minute_values() {
        let cases = [(0, 0), (1, 1), (5, 2), (10, 3), (15, 4), (30, 5), (60, 6)];
        for (minutes, expected_enum) in cases {
            let input = vec![0x06u8, 0x83, minutes];
            let result = dim_timer_write_payload(&input);
            assert_eq!(
                result[0][2], expected_enum,
                "{minutes} minutes should map to enum {expected_enum}"
            );
        }
    }

    #[test]
    fn dim_timer_write_payload_unknown_minutes_maps_to_never() {
        let input = vec![0x06u8, 0x83, 45]; // not a valid minute value
        let result = dim_timer_write_payload(&input);
        assert_eq!(result[0][2], 0); // fallback to never
    }

    #[test]
    fn power_timer_write_payload_same_as_dim_timer() {
        let cases = [(0, 0), (30, 5), (60, 6)];
        for (minutes, expected_enum) in cases {
            let input = vec![0x06u8, 0xC1, minutes];
            let result = power_timer_write_payload(&input);
            assert_eq!(result[0][2], expected_enum);
        }
    }

    // ── muted_mic_brightness_write_payload ─────────────────────────────────────

    #[test]
    fn muted_mic_brightness_write_payload_all_levels() {
        let cases = [(0, 0), (1, 1), (2, 4), (3, 10)];
        for (level, expected_fw) in cases {
            let input = vec![0x00u8, 0xAE, level];
            let result = muted_mic_brightness_write_payload(&input);
            assert_eq!(
                result[0][2], expected_fw,
                "level {level} should map to firmware value {expected_fw}"
            );
        }
    }

    #[test]
    fn muted_mic_brightness_write_payload_unknown_level_maps_to_medium() {
        let input = vec![0x00u8, 0xAE, 9];
        let result = muted_mic_brightness_write_payload(&input);
        assert_eq!(result[0][2], 4);
    }

    #[test]
    fn muted_mic_brightness_write_payload_preserves_header() {
        let input = vec![0x00u8, 0xAE, 3];
        let result = muted_mic_brightness_write_payload(&input);
        assert_eq!(result[0][0], 0x00);
        assert_eq!(result[0][1], 0xAE);
    }

    // ── nova_pro_omni_mic_noise_reduction_write_payload ─────────────────────────

    #[test]
    fn mic_noise_reduction_write_payload_off_forces_level_1() {
        let input = vec![0x01u8, 0x3C, 0];
        let result = nova_pro_omni_mic_noise_reduction_write_payload(&input);
        assert_eq!(result[0], vec![0x01, 0x3C, 0, 1]);
    }

    #[test]
    fn mic_noise_reduction_write_payload_nonzero_levels_enable() {
        for level in 1..=3u8 {
            let input = vec![0x01u8, 0x3C, level];
            let result = nova_pro_omni_mic_noise_reduction_write_payload(&input);
            assert_eq!(result[0], vec![0x01, 0x3C, 1, level]);
        }
    }

    // ── nova7gen2 parametric EQ (name / bands / commit) ─────────────────────────

    /// Builds a fake `parametric_eq` codec serialisation: 6-byte header, 10
    /// bands of `(freq: u16 BE, filter_type: u8, gain_db: f32 BE, q: f32 BE)`,
    /// then the raw name bytes.
    fn eq_input(
        connection_type: u8,
        preset_type: u8,
        bands: &[(u16, u8, f32, f32); 10],
        name: &str,
    ) -> Vec<u8> {
        let mut b = vec![0x00u8, 0xA7, connection_type, preset_type, 0x33, 0x27];
        for &(freq, filter_type, gain, q) in bands {
            b.extend_from_slice(&freq.to_be_bytes());
            b.push(filter_type);
            b.extend_from_slice(&gain.to_be_bytes());
            b.extend_from_slice(&q.to_be_bytes());
        }
        b.extend_from_slice(name.as_bytes());
        b
    }

    const FLAT_BAND: (u16, u8, f32, f32) = (0, 0, 0.0, 0.0);

    fn gen2_name_args() -> BuiltinArgs {
        args(&[("header_len", 6.into()), ("band_count", 10.into())])
    }
    fn gen2_bands_args() -> BuiltinArgs {
        args(&[
            ("header_len", 6.into()),
            ("band_count", 10.into()),
            ("gain_flavour", "signed_tenths_db".into()),
        ])
    }

    #[test]
    fn nova7gen2_eq_name_payload_includes_header_and_name() {
        let bands = [FLAT_BAND; 10];
        let input = eq_input(0x01, 1, &bands, "EQ1");
        let result = parametric_eq_name_payload_args(&input, &gen2_name_args());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], [0x00, 0xA7, 0x01, 0x01, b'E', b'Q', b'1']);
    }

    #[test]
    fn nova7gen2_eq_name_payload_empty_name() {
        let bands = [FLAT_BAND; 10];
        let input = eq_input(0x00, 0, &bands, "");
        let result = parametric_eq_name_payload_args(&input, &gen2_name_args());
        assert_eq!(result[0], [0x00, 0xA7, 0x00, 0x00]);
    }

    #[test]
    fn nova7gen2_eq_bands_payload_converts_gain_and_q_factor() {
        let mut bands = [FLAT_BAND; 10];
        // -1.2 dB, 1.414 Q -> gain byte -12 (0xF4), q 1414 LE [0x86, 0x05]
        bands[0] = (1000, 1, -1.2, 1.414);
        // +12.0 dB, 10.0 Q -> gain byte 120 (0x78), q 10000 LE [0x10, 0x27]
        bands[1] = (20000, 6, 12.0, 10.0);
        let input = eq_input(0x02, 1, &bands, "");
        let result = parametric_eq_bands_payload_args(&input, &gen2_bands_args());
        assert_eq!(result.len(), 1);
        let p = &result[0];
        assert_eq!(
            &p[0..3],
            [0x00, 0x33, 0x02],
            "report_id, 0x33, connection_type"
        );
        // band 1: freq(2) + filter_type(1) + gain(1) + q(2) = 6 bytes, starting at offset 3
        assert_eq!(&p[3..9], [0x03, 0xE8, 0x01, 0xF4, 0x86, 0x05]);
        // band 2, offset 3 + 6 = 9
        assert_eq!(&p[9..15], [0x4E, 0x20, 0x06, 0x78, 0x10, 0x27]);
        // band 3 (flat/default), offset 15
        assert_eq!(&p[15..21], [0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(p.len(), 3 + 10 * 6);
    }

    #[test]
    fn nova7gen2_eq_bands_payload_clamps_out_of_range_gain() {
        let mut bands = [FLAT_BAND; 10];
        bands[0] = (100, 1, 100.0, 0.2); // way past ±12dB — must not panic or wrap silently
        let input = eq_input(0x00, 0, &bands, "");
        let result = parametric_eq_bands_payload_args(&input, &gen2_bands_args());
        assert_eq!(result[0][6], 127, "gain byte clamped to i8::MAX");
    }

    #[test]
    fn nova7gen2_eq_commit_payload_is_report_id_and_update_complete() {
        let bands = [FLAT_BAND; 10];
        let input = eq_input(0x00, 0, &bands, "ignored");
        let a = args(&[("commit_byte_offset", 5.into())]);
        let result = parametric_eq_commit_payload_args(&input, &a);
        assert_eq!(result, vec![vec![0x00, 0x27]]);
    }

    #[test]
    fn parametric_eq_bands_payload_args_missing_flavour_passthrough() {
        let input = vec![0x00u8, 0x33, 0x02];
        let a = args(&[("header_len", 6.into()), ("band_count", 10.into())]);
        assert_eq!(
            parametric_eq_bands_payload_args(&input, &a),
            vec![input.clone()]
        );
    }

    // ── graphic_eq_gains (generic) ───────────────────────────────────────────

    #[test]
    fn graphic_eq_gains_matches_nova_pro_offset_and_clamp() {
        let db: [f32; 10] = [0.0, -10.0, 10.0, -5.0, 5.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let mut input = Vec::with_capacity(40);
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(
            graphic_eq_gains(&input, 10.0, 255),
            vec![20, 0, 40, 10, 30, 20, 20, 20, 20, 20]
        );
    }

    #[test]
    fn graphic_eq_gains_respects_custom_offset_and_clamp() {
        // Arctis Nova 3 (wired)-shaped constants: offset 10 dB, clamp [8,32] range
        // via clamp_max=32 (clamp_min is always 0 for every known device).
        let db: [f32; 2] = [-100.0, 100.0];
        let mut input = Vec::new();
        for &v in &db {
            input.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(graphic_eq_gains(&input, 10.0, 32), vec![0, 32]);
    }

    // ── nova5 parametric EQ (name / bands, no commit step) ───────────────────

    /// Builds a fake Nova 5 `parametric_eq` codec serialisation: 5-byte
    /// header (no `update_complete` byte, unlike Nova 7 Gen2's 6-byte
    /// header), 10 bands, then the raw name bytes.
    fn nova5_eq_input(
        connection_type: u8,
        preset_type: u8,
        bands: &[(u16, u8, f32, f32); 10],
        name: &str,
    ) -> Vec<u8> {
        let mut b = vec![0x00u8, 0xA5, connection_type, preset_type, 0x33];
        for &(freq, filter_type, gain, q) in bands {
            b.extend_from_slice(&freq.to_be_bytes());
            b.push(filter_type);
            b.extend_from_slice(&gain.to_be_bytes());
            b.extend_from_slice(&q.to_be_bytes());
        }
        b.extend_from_slice(name.as_bytes());
        b
    }

    fn nova5_name_args() -> BuiltinArgs {
        args(&[("header_len", 5.into()), ("band_count", 10.into())])
    }
    fn nova5_bands_args() -> BuiltinArgs {
        args(&[
            ("header_len", 5.into()),
            ("band_count", 10.into()),
            ("gain_flavour", "unsigned_half_db_offset".into()),
            ("offset_db", 10.0.into()),
            ("clamp_max", 40.into()),
            ("connection_type_byte", false.into()),
            ("frequency_byte_order", "little".into()),
        ])
    }

    #[test]
    fn nova5_eq_name_payload_includes_header_and_name() {
        let bands = [FLAT_BAND; 10];
        let input = nova5_eq_input(0x01, 1, &bands, "EQ1");
        let result = parametric_eq_name_payload_args(&input, &nova5_name_args());
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], [0x00, 0xA5, 0x01, 0x01, b'E', b'Q', b'1']);
    }

    #[test]
    fn nova5_eq_bands_payload_converts_gain_and_q_factor() {
        let mut bands = [FLAT_BAND; 10];
        // -1.2 dB -> round(2*(10-1.2)) = round(17.6) = 18 (0x12); 1.414 Q -> 1414 LE
        bands[0] = (1000, 1, -1.2, 1.414);
        // 12.0 dB -> round(2*(10+12)) = 44, clamped to 40 (0x28); 10.0 Q -> 10000 LE
        bands[1] = (20000, 5, 12.0, 10.0);
        let input = nova5_eq_input(0x01, 1, &bands, "");
        let result = parametric_eq_bands_payload_args(&input, &nova5_bands_args());
        assert_eq!(result.len(), 1);
        let p = &result[0];
        assert_eq!(
            &p[0..2],
            [0x00, 0x33],
            "report_id, 0x33, no connection_type"
        );
        // frequency little-endian: 1000 = [0xE8, 0x03], 20000 = [0x20, 0x4E]
        assert_eq!(&p[2..8], [0xE8, 0x03, 0x01, 0x12, 0x86, 0x05]);
        assert_eq!(&p[8..14], [0x20, 0x4E, 0x05, 0x28, 0x10, 0x27]);
        assert_eq!(p.len(), 2 + 10 * 6);
    }

    /// The flat curve as read back from a real Arctis Nova 5 (dongle firmware
    /// 0.1.22.0, headset 1.7) through `0x20`: bytes 1..=60 of the reply.
    /// Writing `0x33` followed by exactly these 60 bytes reads back
    /// bit-exact, so the band message must reproduce them byte for byte.
    const NOVA5_FLAT_BANDS: [u8; 60] = [
        0x20, 0x00, 0x01, 0x14, 0x86, 0x05, // 32 Hz
        0x40, 0x00, 0x01, 0x14, 0x86, 0x05, // 64 Hz
        0x7d, 0x00, 0x01, 0x14, 0x86, 0x05, // 125 Hz
        0xfa, 0x00, 0x01, 0x14, 0x86, 0x05, // 250 Hz
        0xf4, 0x01, 0x01, 0x14, 0x86, 0x05, // 500 Hz
        0xe8, 0x03, 0x01, 0x14, 0x86, 0x05, // 1 kHz
        0xd0, 0x07, 0x01, 0x14, 0x86, 0x05, // 2 kHz
        0xa0, 0x0f, 0x01, 0x14, 0x86, 0x05, // 4 kHz
        0x40, 0x1f, 0x01, 0x14, 0x86, 0x05, // 8 kHz
        0x80, 0x3e, 0x01, 0x14, 0x86, 0x05, // 16 kHz
    ];

    #[test]
    fn nova5_eq_bands_payload_matches_hardware_flat_curve() {
        let freqs: [u16; 10] = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
        let bands = freqs.map(|f| (f, 1u8, 0.0f32, 1.414f32));
        for (connection_type, command) in [(0x00, 0x33), (0x01, 0x34)] {
            let mut input = nova5_eq_input(connection_type, 1, &bands, "Flat");
            input[4] = command;
            let result = parametric_eq_bands_payload_args(&input, &nova5_bands_args());
            assert_eq!(result.len(), 1);
            let p = &result[0];
            assert_eq!(&p[0..2], [0x00, command]);
            assert_eq!(&p[2..], NOVA5_FLAT_BANDS);
        }
    }

    #[test]
    fn parametric_eq_bands_payload_args_unknown_byte_order_passthrough() {
        let input = nova5_eq_input(0x00, 0, &[FLAT_BAND; 10], "");
        let mut a = nova5_bands_args();
        a.insert("frequency_byte_order".to_string(), "middle".into());
        assert_eq!(
            parametric_eq_bands_payload_args(&input, &a),
            vec![input.clone()]
        );
    }

    #[test]
    fn nova5_eq_bands_payload_clamps_negative_gain_to_zero() {
        let mut bands = [FLAT_BAND; 10];
        bands[0] = (100, 1, -100.0, 0.2); // way below -10dB — must clamp, not wrap
        let input = nova5_eq_input(0x00, 0, &bands, "");
        let result = parametric_eq_bands_payload_args(&input, &nova5_bands_args());
        assert_eq!(result[0][5], 0, "gain byte clamped to 0");
    }

    // ── nova_elite named-slot EQ (single-message write) ──────────────────────

    /// Builds a fake Nova Elite named-slot codec serialisation: `[report_id,
    /// command, onboard_preset_index, alias_name(6, zero-padded),
    /// name(61, zero-padded)]` (70 bytes, the `header_len` every device in
    /// this family passes via `payload_transform_args`) followed by 10 raw
    /// band/gain groups.
    fn nova_elite_header(command: u8, onboard_preset_index: u8) -> Vec<u8> {
        let mut b = vec![0x01u8, command, onboard_preset_index];
        b.extend(std::iter::repeat_n(0u8, 6)); // alias_name, already zero-padded by the codec
        b.extend(std::iter::repeat_n(0u8, 61)); // name, already zero-padded by the codec
        b
    }

    fn nova_elite_named_slot_args() -> BuiltinArgs {
        args(&[
            ("header_len", 70.into()),
            ("band_count", 10.into()),
            ("gain_flavour", "signed_tenths_db".into()),
        ])
    }

    #[test]
    fn nova_elite_parametric_eq_payload_preserves_header_and_converts_bands() {
        let mut bands = [FLAT_BAND; 10];
        // -1.2 dB, 1.414 Q -> gain byte -12 (0xF4), q 1414 LE [0x86, 0x05]
        bands[0] = (1000, 1, -1.2, 1.414);
        let mut input = nova_elite_header(0x1B, 4);
        for &(freq, filter_type, gain, q) in &bands {
            input.extend_from_slice(&freq.to_be_bytes());
            input.push(filter_type);
            input.extend_from_slice(&gain.to_be_bytes());
            input.extend_from_slice(&q.to_be_bytes());
        }
        let result = parametric_eq_named_slot_payload_args(&input, &nova_elite_named_slot_args());
        assert_eq!(result.len(), 1);
        let p = &result[0];
        assert_eq!(&p[0..70], &input[0..70], "header (through name) unchanged");
        assert_eq!(&p[70..76], [0x03, 0xE8, 0x01, 0xF4, 0x86, 0x05], "band 1");
        assert_eq!(&p[76..82], [0, 0, 0, 0, 0, 0], "band 2 (flat/default)");
        assert_eq!(p.len(), 70 + 10 * 6);
    }

    #[test]
    fn nova_elite_ten_band_eq_payload_preserves_header_and_converts_gains() {
        let mut input = nova_elite_header(0x1D, 8);
        let gains: [f32; 10] = [-1.2, 12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        for g in gains {
            input.extend_from_slice(&g.to_be_bytes());
        }
        let a = args(&[("header_len", 70.into())]);
        let result = named_slot_signed_gains_payload_args(&input, &a);
        assert_eq!(result.len(), 1);
        let p = &result[0];
        assert_eq!(&p[0..70], &input[0..70], "header (through name) unchanged");
        // -1.2dB -> round(-12) = -12 (0xF4); 12.0dB -> 120 (0x78)
        assert_eq!(&p[70..80], [0xF4, 0x78, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(p.len(), 70 + 10);
    }

    // ── Arctis Pro Wireless equalizer split ──────────────────────────────────

    #[test]
    fn arctis_pro_wireless_eq_bands_appends_blank_name() {
        let input = [
            0x00u8, 0x83, 0xAA, 0x06, 3, 4, 5, 6, 7, 2, /* preset, dropped */
        ];
        let result = arctis_pro_wireless_eq_bands_payload(&input);
        assert_eq!(result.len(), 1);
        assert_eq!(&result[0][0..9], &input[0..9]);
        assert_eq!(result[0].len(), 9 + 16);
        assert!(result[0][9..].iter().all(|&b| b == 0));
    }

    #[test]
    fn arctis_pro_wireless_eq_preset_builds_fixed_header() {
        let input = [0x00u8, 0x83, 0xAA, 0x06, 3, 4, 5, 6, 7, 2];
        let result = arctis_pro_wireless_eq_preset_payload(&input);
        assert_eq!(result, vec![vec![0x00, 0x2E, 0xAA, 2]]);
    }
}
