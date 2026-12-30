use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub mod api_executor;
pub mod biquad;
pub mod builtins;
pub mod codec;
pub mod lifecycle_executor;
pub mod sync_dispatcher;
pub mod sync_reader;
pub mod transform_eval;

// ── Error ────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum LoadError {
    Io(std::io::Error),
    Parse {
        path: PathBuf,
        source: serde_yaml::Error,
    },
    BaseNotFound {
        name: String,
    },
    Cycle(PathBuf),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Parse { path, source } => {
                write!(f, "YAML parse error in {}: {source}", path.display())
            }
            Self::BaseNotFound { name } => write!(f, "base file not found: {name}"),
            Self::Cycle(path) => write!(f, "extends cycle at {}", path.display()),
        }
    }
}

impl std::error::Error for LoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Parse { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LoadError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

// ── Field / struct types ──────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    Uint8,
    Uint16,
    Uint32,
    /// Signed, two's-complement. Decodes/encodes with the same bit pattern
    /// as `Uint8`, just reinterpreted as negative above 0x7F — needed for
    /// wire fields the vendor spec declares as a plain signed byte (e.g. an
    /// EQ band's readback gain, ±0.1 dB units) rather than an offset/scaled
    /// unsigned value.
    Int8,
    /// See `Int8`; big-endian on the wire like `Uint16`.
    Int16,
    /// See `Int8`; big-endian on the wire like `Uint32`.
    Int32,
    Float32,
    ByteArray,
    /// Variable-length string. On decode it always consumes every remaining
    /// byte in the response and trims trailing NUL padding (matches the
    /// vendor spec's `varstring`, e.g. a free-text EQ preset name) — for
    /// that reason a `varstring` field must be last in the layout of any
    /// struct it's read from. On encode, when `size` is set it's a fixed
    /// wire width instead of just a cap: writing a longer value is a
    /// `ConstraintViolation`, and a shorter one is zero-padded up to `size`
    /// — which lets a sized `varstring` sit anywhere in a *write* struct's
    /// layout (e.g. Nova Elite's named-slot EQ writes, where fixed-width
    /// alias/name fields precede band data in the same message), not just
    /// at the end.
    VarString,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct FieldDef {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: FieldType,
    #[serde(default)]
    pub constant: Option<serde_yaml::Value>,
    /// Inclusive [min, max] range.
    #[serde(default)]
    pub range: Option<Vec<serde_yaml::Value>>,
    #[serde(default)]
    pub values: Option<Vec<serde_yaml::Value>>,
    /// Optional integer→label map for settings widgets (e.g. `{"0":"Off","1":"On","2":"Auto"}`).
    /// When present, `field_to_schema` emits a `discrete_map` schema instead of a slider.
    #[serde(default)]
    pub values_mapping: Option<std::collections::HashMap<String, String>>,
    #[serde(default)]
    pub repeat: Option<u32>,
    /// Required for `bytearray` fields (fixed size). Optional for
    /// `varstring` fields — fixed wire width on encode (shorter values are
    /// zero-padded, longer ones rejected); ignored on decode, which always
    /// consumes to the end of the buffer.
    #[serde(default)]
    pub size: Option<u32>,
    /// Setting key for a writable field whose wire name is not the name its
    /// value is published under (the `sync_events`/`sync_read` field name).
    /// Many write structs reuse generic wire names (`level`, `state`, `mode`,
    /// `minutes`) that are ambiguous across structs and never match the
    /// status field carrying the current value; naming the status field here
    /// makes it both the setting key exposed over D-Bus (`GetSettings`,
    /// `SetSetting`, persisted overrides) and the status entry read for the
    /// current value. Absent: the wire `name` is used for both.
    #[serde(default)]
    pub status_field: Option<String>,
}

impl FieldDef {
    /// The key this field is exposed under as a setting: `status_field` when
    /// set, otherwise the wire `name`.
    pub fn setting_key(&self) -> &str {
        self.status_field.as_deref().unwrap_or(&self.name)
    }
}

/// A struct field is either a concrete field definition or a `{struct: name}`
/// inline expansion (spec: `fields-from-struct`).
// Parsed once at load time and held in a handful of struct definitions, so the
// size gap between the variants is irrelevant; boxing `FieldDef` would only add
// indirection to every match site.
#[allow(clippy::large_enum_variant)]
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum FieldOrRef {
    Ref {
        #[serde(rename = "struct")]
        struct_ref: String,
    },
    Field(FieldDef),
}

/// A struct is either flat (single list of fields) or bidirectional with
/// separate `outgoing` / `incoming` layouts.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum StructDef {
    Bidir {
        outgoing: Vec<FieldOrRef>,
        incoming: Vec<FieldOrRef>,
    },
    Flat(Vec<FieldOrRef>),
}

// ── API types ─────────────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub enum Transport {
    #[serde(rename = "HID_IO")]
    HidIo,
    #[serde(rename = "HID_FEATURE")]
    HidFeature,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct ApiOp {
    pub transport: Transport,
    pub chunk_size: u32,
    #[serde(default)]
    pub payload_transform: Option<String>,
    /// Parameters passed to the named `payload_transform` builtin (e.g.
    /// `{header_len: 5, band_count: 10, gain_flavour: signed_tenths_db}`),
    /// so a single generic Rust function can serve every device sharing its
    /// logic — the per-device numbers live in YAML, not in a dedicated
    /// per-device Rust wrapper.
    #[serde(default)]
    pub payload_transform_args: Option<HashMap<String, serde_yaml::Value>>,
}

/// One step of a multi-message write (`WriteApi::Sequence`): either a
/// physical HID write, or a pause before the next step. Mirrors the vendor
/// spec's `(chunk HIDIO ...)` / `(chunk HIDSLEEP ...)` chunk list, and the
/// pattern of several independent `api-write` calls sharing one logical
/// setting (e.g. a parametric EQ band write: name, then band data, then a
/// commit trigger).
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum WriteStep {
    Op {
        transport: Transport,
        chunk_size: u32,
        #[serde(default)]
        payload_transform: Option<String>,
        #[serde(default)]
        payload_transform_args: Option<HashMap<String, serde_yaml::Value>>,
    },
    Sleep {
        sleep_ms: u64,
    },
}

/// A write API is either the common single-message shorthand, or an
/// explicit ordered sequence of steps for devices whose protocol needs more
/// than one physical HID transaction per logical setting change.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(untagged)]
pub enum WriteApi {
    Single(ApiOp),
    Sequence { steps: Vec<WriteStep> },
}

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct ApiDef {
    #[serde(default)]
    pub read: Option<ApiOp>,
    #[serde(default)]
    pub write: Option<WriteApi>,
    /// Marks this API as a one-shot fire-and-forget command (e.g. trigger
    /// RF/BT pairing, restore factory defaults) rather than a value-bearing
    /// setting. The engine itself dispatches an action's write exactly like
    /// any other `WriteApi` — this flag only matters to the D-Bus layer,
    /// which must never treat an action's non-constant fields (if any) as a
    /// persisted setting discoverable via `SetSetting`, and instead exposes
    /// actions through the dedicated `TriggerAction` method.
    #[serde(default)]
    pub action: bool,
}

// ── Transform types ───────────────────────────────────────────────────────────

/// Named value conversions. Keys and values in `CaseInt*::values` are stored as
/// raw YAML (`serde_yaml::Mapping`) so hex/integer keys are preserved faithfully
/// without requiring `Hash` on `serde_yaml::Value`.
#[derive(Deserialize, Serialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TransformDef {
    CaseIntToInt {
        #[serde(default)]
        default: Option<serde_yaml::Value>,
        values: serde_yaml::Mapping,
    },
    CaseIntToStr {
        #[serde(default)]
        default: Option<String>,
        values: serde_yaml::Mapping,
    },
    Linear {
        scale: f64,
        offset: f64,
    },
    /// Rescale a raw `min..=max` level to a 0–100 integer, clamping values
    /// outside the range. With `zero_is_full`, a raw 0 reads as 100.
    RangeToPercent {
        min: u8,
        max: u8,
        #[serde(default)]
        zero_is_full: bool,
    },
}

// ── Sync event types ──────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SyncEventField {
    pub name: String,
    pub byte: u8,
    #[serde(default)]
    pub transform: Option<String>,
    /// D-Bus display hint: `percentage`, `on_off`, `label`.  Overrides the raw
    /// Rust type string in the emitted status JSON so the GUI renders correctly.
    #[serde(default)]
    pub display_type: Option<String>,
    /// Stable, device-agnostic field identity (e.g. `battery_headset`,
    /// `chatmix_game`) for clients that need to find "the battery" or "the
    /// chatmix balance" without knowing each device's own raw field name —
    /// those names vary a lot (`headset_batt_level`, `battery`,
    /// `battery_level`, `battery_status`, ... all mean the same thing on
    /// different devices). Optional: most fields have no well-known role.
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SyncEventSideEffect {
    pub call: String,
    #[serde(default)]
    pub arg_byte: Option<u8>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct SyncEventDef {
    #[serde(default)]
    pub emit: Option<String>,
    #[serde(default)]
    pub fields: Option<Vec<SyncEventField>>,
    #[serde(default)]
    pub side_effects: Option<Vec<SyncEventSideEffect>>,
}

// ── Sync read types ───────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SyncReadMap {
    pub emit: String,
    /// Single source field (use `field` or `fields`, not both).
    #[serde(default)]
    pub field: Option<String>,
    /// Multiple source fields emitted as one event.
    #[serde(default)]
    pub fields: Option<Vec<String>>,
    #[serde(default)]
    pub transform: Option<String>,
    /// D-Bus display hint applied to all fields in this map: `percentage`, `on_off`, `label`.
    #[serde(default)]
    pub display_type: Option<String>,
    /// Stable, device-agnostic identity for the single `field` (see
    /// `SyncEventField::role`).
    #[serde(default)]
    pub role: Option<String>,
    /// One role per entry of `fields`, positional (unlike `display_type`,
    /// role can't be shared across the list: e.g. `fields: [headset_batt_level,
    /// charger_batt_level]` needs `battery_headset` for the first and
    /// `battery_dock` for the second). Omit entries with no known role by
    /// leaving this shorter than `fields`, or `null`-padding — either way,
    /// only positions with a non-null string get tagged.
    #[serde(default)]
    pub roles: Option<Vec<Option<String>>>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SyncReadEntry {
    #[serde(rename = "struct")]
    pub struct_name: String,
    pub maps: Vec<SyncReadMap>,
}

// ── Lifecycle types ───────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct LifecycleCall {
    pub call: String,
    #[serde(default)]
    pub args: Option<serde_yaml::Value>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct Lifecycle {
    #[serde(default)]
    pub init: Option<Vec<LifecycleCall>>,
    #[serde(default)]
    pub post_init: Option<Vec<LifecycleCall>>,
    #[serde(default)]
    pub shutdown: Option<Vec<LifecycleCall>>,
}

// ── Device section types ──────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct DeviceVariant {
    #[serde(default)]
    pub name: Option<String>,
    pub product_id: u16,
    #[serde(default)]
    pub bootloader_pid: Option<u16>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct HidInterface {
    pub interface: u8,
    #[serde(default)]
    pub alternate: Option<u8>,
    #[serde(default)]
    pub usage_page: Option<u16>,
    #[serde(default)]
    pub usage: Option<u16>,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct HidConfig {
    #[serde(default)]
    pub usage_page: Option<u16>,
    #[serde(default)]
    pub usage: Option<u16>,
    #[serde(default)]
    pub command_interface: Option<HidInterface>,
    #[serde(default)]
    pub sync_interface: Option<HidInterface>,
    /// True when this device's HID interfaces have no Report ID in their
    /// descriptor (confirmed via a real `hid-recorder` capture, not
    /// guessed). Every struct in this DSL models `report_id` as its first
    /// field symmetrically for both directions, matching what writes always
    /// need on Linux (`hidraw_write` treats `buf[0]` as a report id to strip
    /// regardless) — but reads on an unnumbered-report interface never carry
    /// that byte back. Setting this tells the engine to synthesize it back
    /// onto every read, transparently, instead of every struct/byte-offset
    /// in this file needing to model the asymmetry directly. See
    /// [[project-v3-device-import]] (Nova 7 Gen2) for how this was found.
    #[serde(default)]
    pub unnumbered_reports: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct DeviceSection {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub vendor_id: Option<u16>,
    #[serde(default)]
    pub variants: Option<Vec<DeviceVariant>>,
    #[serde(default)]
    pub hid: Option<HidConfig>,
    /// Free-form firmware version map (e.g. tx_dsp, required_engine, …).
    #[serde(default)]
    pub firmware: Option<serde_yaml::Value>,
    #[serde(default)]
    pub capabilities: Option<Vec<String>>,
    /// Marks a device that only ever accompanies another one (the GameBuds
    /// charging case next to its dongle). When several devices are connected,
    /// the engine routes status, settings and EQ to a non-companion device
    /// first. The variants' PIDs are also compiled into `lam-hidraw-helper`'s
    /// allowlist of pure-HID accessories (see its `build.rs`).
    #[serde(default)]
    pub companion: bool,
    /// The HID control endpoint is a separate, HID-only USB device, with the
    /// audio on a sibling device behind the same hub (Arctis Pro Wireless).
    /// The variants' PIDs are compiled into `lam-hidraw-helper`'s allowlist of
    /// pure-HID devices (see its `build.rs`).
    #[serde(default)]
    pub split_control: bool,
}

// ── Top-level config ──────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug, Clone, Default)]
pub struct DeviceConfig {
    /// Name of the base file to extend (without `.yaml`). Absent after merging.
    #[serde(default)]
    pub extends: Option<String>,
    #[serde(default)]
    pub constants: Option<HashMap<String, serde_yaml::Value>>,
    #[serde(default)]
    pub structs: Option<HashMap<String, StructDef>>,
    #[serde(default)]
    pub apis: Option<HashMap<String, ApiDef>>,
    #[serde(default)]
    pub transforms: Option<HashMap<String, TransformDef>>,
    /// Key is the command byte (e.g. `0xB5` in YAML → key 181).
    #[serde(default)]
    pub sync_events: Option<HashMap<u8, SyncEventDef>>,
    #[serde(default)]
    pub sync_read: Option<Vec<SyncReadEntry>>,
    #[serde(default)]
    pub lifecycle: Option<Lifecycle>,
    #[serde(default)]
    pub device: Option<DeviceSection>,
    /// Maps category names to the ordered list of status field names to display.
    /// Absent on base configs that inherit the representation from a leaf config.
    #[serde(default)]
    pub representation: Option<HashMap<String, Vec<String>>>,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Load a device config file, recursively resolving `extends:` and merging.
///
/// `search_dirs` is the ordered list of directories searched when resolving
/// the base name from `extends:`.  Merge rules:
/// - Maps: overlay key wins on conflict.
/// - Lists (`sync_read`): overlay list replaces base list entirely.
/// - `lifecycle` hooks: each hook (`init`, `post_init`, `shutdown`) is
///   replaced independently — a missing overlay hook keeps the base hook.
/// - `device` section: overlay replaces base entirely.
pub fn load(path: &Path, search_dirs: &[&Path]) -> Result<DeviceConfig, LoadError> {
    let mut visited = std::collections::HashSet::new();
    load_inner(path, search_dirs, &mut visited)
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn load_inner(
    path: &Path,
    search_dirs: &[&Path],
    visited: &mut std::collections::HashSet<PathBuf>,
) -> Result<DeviceConfig, LoadError> {
    let canonical = path.canonicalize()?;
    if !visited.insert(canonical.clone()) {
        return Err(LoadError::Cycle(canonical));
    }

    let text = std::fs::read_to_string(path)?;
    let raw: DeviceConfig = serde_yaml::from_str(&text).map_err(|e| LoadError::Parse {
        path: path.to_owned(),
        source: e,
    })?;

    let result = if let Some(base_name) = raw.extends.clone() {
        let base_path = find_base(&base_name, search_dirs)
            .ok_or(LoadError::BaseNotFound { name: base_name })?;
        let base = load_inner(&base_path, search_dirs, visited)?;
        merge(base, raw)
    } else {
        raw
    };

    // Remove after successful load so a shared base (diamond) isn't flagged as a cycle.
    visited.remove(&canonical);
    Ok(result)
}

fn find_base(name: &str, search_dirs: &[&Path]) -> Option<PathBuf> {
    let filename = format!("{name}.yaml");
    for dir in search_dirs {
        let p = dir.join(&filename);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn merge(mut base: DeviceConfig, overlay: DeviceConfig) -> DeviceConfig {
    merge_map(&mut base.constants, overlay.constants);
    merge_map(&mut base.structs, overlay.structs);
    merge_map(&mut base.apis, overlay.apis);
    merge_map(&mut base.transforms, overlay.transforms);
    merge_map(&mut base.sync_events, overlay.sync_events);

    // Lists are replaced, not appended.
    if overlay.sync_read.is_some() {
        base.sync_read = overlay.sync_read;
    }

    // Each lifecycle hook is replaced independently.
    if let Some(o) = overlay.lifecycle {
        let b = base.lifecycle.get_or_insert_with(Lifecycle::default);
        if o.init.is_some() {
            b.init = o.init;
        }
        if o.post_init.is_some() {
            b.post_init = o.post_init;
        }
        if o.shutdown.is_some() {
            b.shutdown = o.shutdown;
        }
    }

    // Device section: overlay wins.
    if overlay.device.is_some() {
        base.device = overlay.device;
    }

    // Representation: overlay wins.
    if overlay.representation.is_some() {
        base.representation = overlay.representation;
    }

    base.extends = None;
    base
}

fn merge_map<K, V>(base: &mut Option<HashMap<K, V>>, overlay: Option<HashMap<K, V>>)
where
    K: Eq + std::hash::Hash,
{
    match overlay {
        None => {}
        Some(o) => match base {
            None => *base = Some(o),
            Some(b) => b.extend(o),
        },
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write as _;

    fn write_file(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    #[test]
    fn field_def_status_field_is_optional_and_drives_setting_key() {
        let plain: FieldDef =
            serde_yaml::from_str("{name: volume, type: uint8, range: [0, 10]}").unwrap();
        assert_eq!(plain.status_field, None);
        assert_eq!(plain.setting_key(), "volume");

        let bridged: FieldDef = serde_yaml::from_str(
            "{name: level, type: uint8, range: [1, 10], status_field: transparent_level}",
        )
        .unwrap();
        assert_eq!(bridged.status_field.as_deref(), Some("transparent_level"));
        assert_eq!(bridged.name, "level");
        assert_eq!(bridged.setting_key(), "transparent_level");
    }

    #[test]
    fn load_simple_config_no_extends() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "base.yaml",
            r#"
constants:
  report_id: 0x06
  timeout_ms: 50

structs:
  save_to_flash:
    - {name: report_id, type: uint8, constant: 0x06}
    - {name: command,   type: uint8, constant: 0x09}

lifecycle:
  init:
    - call: sync_all
"#,
        );

        let cfg = load(&path, &[dir.path()]).unwrap();
        assert_eq!(cfg.extends, None);

        let constants = cfg.constants.unwrap();
        assert_eq!(constants.len(), 2);
        assert_eq!(constants["report_id"].as_u64(), Some(6));
        assert_eq!(constants["timeout_ms"].as_u64(), Some(50));

        assert!(cfg.structs.unwrap().contains_key("save_to_flash"));

        let lc = cfg.lifecycle.unwrap();
        assert_eq!(lc.init.unwrap().len(), 1);
    }

    #[test]
    fn extends_merges_base_sections() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "base.yaml",
            r#"
constants:
  report_id: 0x06

transforms:
  translate_battery:
    type: case_int_to_int
    default: 0
    values: {0: 0, 1: 50, 2: 100}

lifecycle:
  init:
    - call: sync_all
  shutdown:
    - call: save_to_flash
"#,
        );
        let device_path = write_file(
            dir.path(),
            "device.yaml",
            r#"
extends: base

device:
  name: "Test Device"
  vendor_id: 0x1038
  variants:
    - product_id: 0x12E0
  capabilities:
    - battery
"#,
        );

        let cfg = load(&device_path, &[dir.path()]).unwrap();

        assert_eq!(cfg.extends, None);
        assert!(cfg.constants.unwrap().contains_key("report_id"));
        assert!(cfg.transforms.unwrap().contains_key("translate_battery"));

        let lc = cfg.lifecycle.unwrap();
        assert_eq!(lc.init.unwrap().len(), 1);
        assert_eq!(lc.shutdown.unwrap().len(), 1);

        let dev = cfg.device.unwrap();
        assert_eq!(dev.name.as_deref(), Some("Test Device"));
        assert_eq!(dev.vendor_id, Some(0x1038));
        assert_eq!(dev.capabilities.unwrap(), vec!["battery"]);
    }

    #[test]
    fn overlay_constant_wins_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "base.yaml",
            "constants:\n  shared: 10\n  base_only: 1\n",
        );
        let device_path = write_file(
            dir.path(),
            "device.yaml",
            "extends: base\nconstants:\n  shared: 99\n  extra: 2\n",
        );

        let cfg = load(&device_path, &[dir.path()]).unwrap();
        let c = cfg.constants.unwrap();
        assert_eq!(c["shared"].as_u64(), Some(99));
        assert!(c.contains_key("base_only"));
        assert!(c.contains_key("extra"));
    }

    #[test]
    fn sync_read_list_replaced_not_appended() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "base.yaml",
            r#"
sync_read:
  - struct: audio_settings
    maps:
      - {emit: volume, field: vol}
  - struct: ux_settings
    maps:
      - {emit: brightness, field: bright}
"#,
        );
        let device_path = write_file(
            dir.path(),
            "device.yaml",
            r#"
extends: base

sync_read:
  - struct: wireless_settings
    maps:
      - {emit: battery, field: batt}
"#,
        );

        let cfg = load(&device_path, &[dir.path()]).unwrap();
        let sr = cfg.sync_read.unwrap();
        assert_eq!(sr.len(), 1, "list must be replaced, not appended");
        assert_eq!(sr[0].struct_name, "wireless_settings");
    }

    #[test]
    fn lifecycle_hooks_replaced_independently() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "base.yaml",
            r#"
lifecycle:
  init:
    - call: sync_all
  post_init:
    - call: send_battery_status
  shutdown:
    - call: save_to_flash
"#,
        );
        let device_path = write_file(
            dir.path(),
            "device.yaml",
            r#"
extends: base

lifecycle:
  init:
    - call: enable_sonar
    - call: sync_all
"#,
        );

        let cfg = load(&device_path, &[dir.path()]).unwrap();
        let lc = cfg.lifecycle.unwrap();
        assert_eq!(lc.init.unwrap().len(), 2, "overlay init replaces base init");
        assert_eq!(lc.post_init.unwrap().len(), 1, "base post_init preserved");
        assert_eq!(lc.shutdown.unwrap().len(), 1, "base shutdown preserved");
    }

    #[test]
    fn sync_events_parse_hex_byte_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "base.yaml",
            r#"
sync_events:
  0xB5:
    emit: radio_connection
    fields:
      - {name: status, byte: 4}
  0xB7:
    side_effects:
      - call: handle_battery
        arg_byte: 2
"#,
        );

        let cfg = load(&path, &[dir.path()]).unwrap();
        let se = cfg.sync_events.unwrap();
        assert!(se.contains_key(&0xB5u8));
        assert!(se.contains_key(&0xB7u8));
        assert_eq!(se[&0xB5u8].emit.as_deref(), Some("radio_connection"));
        assert_eq!(
            se[&0xB7u8].side_effects.as_ref().unwrap()[0].call,
            "handle_battery"
        );
    }

    #[test]
    fn bidir_struct_deserializes() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "base.yaml",
            r#"
structs:
  battery_status:
    outgoing:
      - {name: report_id, type: uint8, constant: 0x06}
      - {name: command,   type: uint8, constant: 0xB7}
    incoming:
      - {name: report_id, type: uint8, constant: 0x06}
      - {name: level,     type: uint8, range: [0, 8]}
"#,
        );

        let cfg = load(&path, &[dir.path()]).unwrap();
        let s = &cfg.structs.unwrap()["battery_status"];
        let StructDef::Bidir { outgoing, incoming } = s else {
            panic!("expected Bidir, got Flat");
        };
        assert_eq!(outgoing.len(), 2);
        assert_eq!(incoming.len(), 2);
    }

    #[test]
    fn struct_ref_deserializes() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(
            dir.path(),
            "base.yaml",
            r#"
structs:
  custom_eq:
    - {name: report_id, type: uint8, constant: 0x06}
    - {struct: custom_eq_setting}
"#,
        );

        let cfg = load(&path, &[dir.path()]).unwrap();
        let StructDef::Flat(fields) = &cfg.structs.unwrap()["custom_eq"] else {
            panic!("expected Flat");
        };
        assert!(
            matches!(&fields[1], FieldOrRef::Ref { struct_ref } if struct_ref == "custom_eq_setting")
        );
    }

    #[test]
    fn representation_section_parses_and_merges() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            dir.path(),
            "base.yaml",
            r#"
representation:
  headset:
    - headset_batt_level
    - charging_status
  wireless:
    - wireless_mode
"#,
        );
        let path = write_file(
            dir.path(),
            "device.yaml",
            r#"
extends: base

representation:
  headset:
    - headset_batt_level
  mic:
    - mic_volume
"#,
        );

        let cfg = load(&path, &[dir.path()]).unwrap();
        let rep = cfg.representation.expect("representation must be present");
        // overlay wins
        assert!(rep["headset"].contains(&"headset_batt_level".to_string()));
        assert!(!rep["headset"].contains(&"charging_status".to_string()));
        assert!(rep.contains_key("mic"));
        assert!(!rep.contains_key("wireless"));
    }

    #[test]
    fn cycle_detection_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.yaml", "extends: b\n");
        write_file(dir.path(), "b.yaml", "extends: a\n");

        let err = load(&dir.path().join("a.yaml"), &[dir.path()]).unwrap_err();
        assert!(matches!(err, LoadError::Cycle(_)));
    }

    #[test]
    fn base_not_found_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_file(dir.path(), "device.yaml", "extends: nonexistent\n");

        let err = load(&path, &[dir.path()]).unwrap_err();
        assert!(matches!(err, LoadError::BaseNotFound { .. }));
    }
}

#[cfg(test)]
mod nova_yaml_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn nova_pro_wireless_yaml_parses() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let nova = dir.join("nova_pro_wireless.yaml");
        if !nova.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let cfg = load(&nova, &[dir.as_path()]).expect("nova_pro_wireless.yaml must parse");
        let structs = cfg.structs.as_ref().expect("structs");
        let apis = cfg.apis.as_ref().expect("apis");
        let transforms = cfg.transforms.as_ref().expect("transforms");
        let sync_events = cfg.sync_events.as_ref().expect("sync_events");
        let sync_read = cfg.sync_read.as_ref().expect("sync_read");
        let device = cfg.device.as_ref().expect("device");

        // base structs
        assert!(structs.contains_key("save_to_flash"));
        assert!(structs.contains_key("audio_settings"));
        assert!(structs.contains_key("wireless_settings"));
        assert!(structs.contains_key("custom_eq"));

        // write APIs present
        assert!(apis.contains_key("high_gain"));
        assert!(apis.contains_key("custom_eq"));
        assert!(apis.contains_key("dim_timer"));

        // read APIs present
        assert!(apis.contains_key("audio_settings"));
        assert!(apis.contains_key("wireless_settings"));

        // transforms
        assert!(transforms.contains_key("gain_from_device"));
        assert!(transforms.contains_key("timer_enum_to_minutes"));
        assert!(transforms.contains_key("battery_level_to_percent"));

        // sync events
        assert!(sync_events.contains_key(&0x27));
        assert!(sync_events.contains_key(&0xB5));
        assert!(sync_events.contains_key(&0xB7));

        // sync_read entries
        let structs_read: Vec<&str> = sync_read.iter().map(|e| e.struct_name.as_str()).collect();
        assert!(structs_read.contains(&"audio_settings"));
        assert!(structs_read.contains(&"wireless_settings"));

        // device section
        let variants = device.variants.as_ref().expect("variants");
        assert!(variants.iter().any(|v| v.product_id == 0x12E0));
        assert_eq!(device.vendor_id, Some(0x1038));
    }

    /// End-to-end proof that Nova 7 Gen2's `get_eq_preset_data` readback —
    /// the whole point of [E7-S12]'s `int8` field type — decodes a real
    /// device response correctly through the actual loaded YAML (byte
    /// offsets, band stride, signed gain included), not just a synthetic
    /// struct built by hand in `codec.rs`'s own unit tests.
    /// Nova 7 Gen 2 firmware sends battery as a direct 1–100 percentage (see
    /// elegos/Linux-Arctis-Manager#105); the v3 daemon must not rescale it.
    #[test]
    fn nova7gen2_battery_field_is_direct_percentage() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let nova = dir.join("nova_7_gen2.yaml");
        if !nova.exists() {
            return;
        }
        let cfg = load(&nova, &[dir.as_path()]).expect("nova_7_gen2.yaml must parse");
        let StructDef::Bidir { incoming, .. } = &cfg.structs.as_ref().unwrap()["headset_status"]
        else {
            panic!("headset_status should be bidirectional");
        };
        let battery = incoming
            .iter()
            .find_map(|f| match f {
                FieldOrRef::Field(fd) if fd.name == "battery_status" => Some(fd),
                _ => None,
            })
            .expect("headset_status.battery_status");
        assert_eq!(
            battery.range.as_deref(),
            Some([serde_yaml::Value::Number(1.into()), serde_yaml::Value::Number(100.into())]
                .as_slice())
        );
    }

    #[test]
    fn nova7gen2_get_eq_preset_data_decodes_negative_gain() {
        use crate::api_executor::ApiExecutor;
        use crate::codec::FieldValue;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let nova = dir.join("nova_7_gen2.yaml");
        if !nova.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let cfg = load(&nova, &[dir.as_path()]).expect("nova_7_gen2.yaml must parse");
        let api = ApiExecutor::new(&cfg);

        // Read request: report_id/command/connection_type, all constant,
        // padded to the 65-byte chunk.
        let read_op = api.prepare_read("get_eq_preset_data").unwrap();
        assert_eq!(&read_op.request_bytes[..3], [0x00, 0x32, 0x00]);
        assert_eq!(read_op.request_bytes.len(), 65);

        // Synthetic response: header (report_id, command, connection_type)
        // then 10 bands x 6 bytes (freq u16 BE, filter_type u8, gain i8,
        // q_factor u16 BE). Only band 1 carries interesting values; bands
        // 2-10 use a minimal in-range "no filter" band (frequency/q_factor
        // range minimums, filter_type/gain 0) — an all-zero band would
        // violate band*_frequency's [20, 20001] and band*_q_factor's
        // [200, 10000] range constraints.
        let mut resp = vec![0x00, 0x32, 0x00];
        resp.extend_from_slice(&[0x00, 0x64]); // band1_frequency = 100
        resp.push(0x01); // band1_filter_type = 1 (peak)
        resp.push(0xF4); // band1_gain = -12 (i8 two's complement) = -1.2 dB
        resp.extend_from_slice(&[0x09, 0xC4]); // band1_q_factor = 2500 (2.5 x1000)

        let empty_band = [0x00, 0x14, 0x00, 0x00, 0x00, 0xC8];
        for _ in 0..9 {
            resp.extend_from_slice(&empty_band);
        }

        let decoded = api.parse_response("get_eq_preset_data", &resp).unwrap();
        assert_eq!(decoded["band1_frequency"], FieldValue::U16(100));
        assert_eq!(decoded["band1_filter_type"], FieldValue::U8(1));
        assert_eq!(decoded["band1_gain"], FieldValue::I8(-12));
        assert_eq!(decoded["band1_q_factor"], FieldValue::U16(2500));
        assert_eq!(decoded["band10_gain"], FieldValue::I8(0));
    }

    #[test]
    fn nova_elite_parametric_eq_write_encodes_real_yaml() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::builtins::parametric_eq_named_slot_payload_args;
        use crate::codec::FieldValue;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let nova = dir.join("nova_elite.yaml");
        if !nova.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let cfg = load(&nova, &[dir.as_path()]).expect("nova_elite.yaml must parse");
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin(
            "builtin:parametric_eq_named_slot",
            parametric_eq_named_slot_payload_args,
        );

        let mut values = HashMap::new();
        values.insert(
            "onboard_preset_index".to_string(),
            FieldValue::U8(4), // "Custom"
        );
        values.insert(
            "alias_name".to_string(),
            FieldValue::Str("MyEQ".to_string()),
        );
        values.insert(
            "name".to_string(),
            FieldValue::Str("My Custom EQ".to_string()),
        );
        for i in 1..=10 {
            values.insert(format!("band{i}_frequency"), FieldValue::U16(1000));
            values.insert(format!("band{i}_filter_type"), FieldValue::U8(1));
            values.insert(format!("band{i}_gain"), FieldValue::F32(0.0));
            values.insert(format!("band{i}_q_factor"), FieldValue::F32(1.0));
        }
        // -1.2 dB, 1.414 Q -> gain byte -12 (0xF4), q 1414 LE [0x86, 0x05]
        values.insert("band1_gain".to_string(), FieldValue::F32(-1.2));
        values.insert("band1_q_factor".to_string(), FieldValue::F32(1.414));

        let op = api.prepare_write("parametric_eq", &values).unwrap();
        assert_eq!(op.actions.len(), 1, "single HID_FEATURE message, no steps");
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(payload.len(), 1036, "padded to chunk_size");
        assert_eq!(
            &payload[0..3],
            [0x01, 0x1B, 0x04],
            "report_id, command, onboard_preset_index"
        );
        assert_eq!(&payload[3..9], b"MyEQ\0\0", "alias_name, zero-padded to 6");
        let mut expected_name = b"My Custom EQ".to_vec();
        expected_name.resize(61, 0);
        assert_eq!(&payload[9..70], expected_name.as_slice());
        assert_eq!(
            &payload[70..76],
            [0x03, 0xE8, 0x01, 0xF4, 0x86, 0x05],
            "band 1: freq 1000, filter 1, gain -1.2dB, q 1.414"
        );
        assert_eq!(
            &payload[130..1036],
            vec![0u8; 906].as_slice(),
            "chunk padding"
        );
    }

    /// End-to-end proof that Nova 3 Wireless's parametric EQ write — same
    /// struct shape as Nova 5's (2-message write, `header_len: 5`, no
    /// commit step) but a *different* gain flavour (signed-tenths-dB, like
    /// Gen2/Nova Elite, not Nova 5's unsigned half-dB-offset one) — goes
    /// through the real YAML's `payload_transform_args` correctly, not just
    /// a hand-built struct in builtins.rs's own unit tests.
    #[test]
    fn nova3_wireless_parametric_eq_write_encodes_real_yaml() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::builtins::{parametric_eq_bands_payload_args, parametric_eq_name_payload_args};
        use crate::codec::FieldValue;
        use std::time::Duration;

        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let nova = dir.join("arctis_nova_3_wireless.yaml");
        if !nova.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let cfg = load(&nova, &[dir.as_path()]).expect("arctis_nova_3_wireless.yaml must parse");
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin(
            "builtin:parametric_eq_name",
            parametric_eq_name_payload_args,
        );
        api.register_builtin(
            "builtin:parametric_eq_bands",
            parametric_eq_bands_payload_args,
        );

        let mut values = HashMap::new();
        values.insert("preset_type".to_string(), FieldValue::U8(1));
        values.insert(
            "name".to_string(),
            FieldValue::Str("Bass Boost".to_string()),
        );
        for band in 1..=10u8 {
            let (freq, filter_type, gain, q) = if band == 1 {
                (1000u16, 1u8, -1.2f32, 1.414f32)
            } else {
                (20u16, 1u8, 0.0f32, 0.2f32)
            };
            values.insert(format!("band{band}_frequency"), FieldValue::U16(freq));
            values.insert(
                format!("band{band}_filter_type"),
                FieldValue::U8(filter_type),
            );
            values.insert(format!("band{band}_gain"), FieldValue::F32(gain));
            values.insert(format!("band{band}_q_factor"), FieldValue::F32(q));
        }

        let op = api.prepare_write("parametric_eq", &values).unwrap();
        assert_eq!(op.actions.len(), 3, "name message, sleep, band message");
        assert_eq!(
            op.actions[1],
            WriteAction::Sleep(Duration::from_millis(600))
        );

        let WriteAction::Send {
            payload: name_payload,
            ..
        } = &op.actions[0]
        else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &name_payload[0..4],
            [0x00, 0xA5, 0x00, 0x01],
            "report_id, eq_name_command, connection_type, preset_type"
        );
        assert!(name_payload.starts_with(b"\x00\xA5\x00\x01Bass Boost"));
        assert_eq!(name_payload.len(), 65, "padded to chunk_size");

        let WriteAction::Send {
            payload: bands_payload,
            ..
        } = &op.actions[2]
        else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &bands_payload[0..3],
            [0x00, 0x33, 0x00],
            "report_id, eqband_command, connection_type"
        );
        assert_eq!(
            &bands_payload[3..9],
            [0x03, 0xE8, 0x01, 0xF4, 0x86, 0x05],
            "band 1: freq 1000, filter 1, gain -1.2dB -> signed-tenths-dB 0xF4 \
             (NOT Nova 5's unsigned half-dB-offset encoding), q 1.414"
        );
        assert_eq!(bands_payload.len(), 65, "padded to chunk_size");
    }

    /// Regression for a real bug report: turning the Nova 7 family's hardware
    /// chatmix dial produced correct `0x45` events on the wire (confirmed via
    /// a real device's `hid-recorder` capture) but never rebalanced audio,
    /// because `main.rs`'s `forward_events` matches the literal field names
    /// `chatmix_game`/`chatmix_chat`/`radio_connection_status` to drive live
    /// rebalancing and the virtual-sink wireless lifecycle — a convention
    /// already used by nova_pro_wireless/nova_pro_omni/nova_elite, but this
    /// family's `headset_status` struct instead called them
    /// `game_chatmix_level`/`chat_chatmix_level`/`connection_status`, so the
    /// values landed in `AppState` under keys `forward_events` never looks
    /// for. A grep-driven audit found the identical mismatch, same field
    /// names, on Nova 4/5 and Arctis Nova 3 Wireless too (no bug report
    /// against those, but the same string-match logic applies identically),
    /// fixed the same way in the same pass. Asserts the real (non-inline)
    /// YAML now dispatches under the engine's expected names, for every
    /// device file across all these families that redefines/inherits this
    /// struct.
    #[test]
    fn nova_7_family_chatmix_and_connection_events_use_engine_field_names() {
        use crate::codec::FieldValue;
        use crate::sync_dispatcher::{EventValue, SyncDispatcher};

        for name in [
            "nova_7_gen2.yaml",
            "nova_7.yaml",
            "nova_7p.yaml",
            "nova_4.yaml",
            "nova_5.yaml",
            "arctis_nova_3_wireless.yaml",
        ] {
            let Some(cfg) = load_tier2_device(name) else {
                continue;
            };
            let dispatcher = SyncDispatcher::new(&cfg);

            // 0x45 chatmix_changed: report_id, command, game=0x63, chat=0x64.
            let chatmix_report = [0x00u8, 0x45, 0x63, 0x64];
            let result = dispatcher
                .dispatch(&chatmix_report)
                .unwrap_or_else(|e| panic!("{name}: dispatch 0x45 failed: {e:?}"))
                .unwrap_or_else(|| panic!("{name}: 0x45 must be a known sync event"));
            let emit = result
                .emit
                .unwrap_or_else(|| panic!("{name}: 0x45 must emit"));
            assert_eq!(
                emit.fields.get("chatmix_game"),
                Some(&EventValue::Field(FieldValue::U8(0x63))),
                "{name}: chatmix_game must be present under the engine's expected key"
            );
            assert_eq!(
                emit.fields.get("chatmix_chat"),
                Some(&EventValue::Field(FieldValue::U8(0x64))),
                "{name}: chatmix_chat must be present under the engine's expected key"
            );

            // 0xB9 connection_changed: report_id, command, connection_status=3 (PAIRED_CONNECTED).
            let connection_report = [0x00u8, 0xB9, 0x03, 0x00];
            let result = dispatcher
                .dispatch(&connection_report)
                .unwrap_or_else(|e| panic!("{name}: dispatch 0xB9 failed: {e:?}"))
                .unwrap_or_else(|| panic!("{name}: 0xB9 must be a known sync event"));
            let emit = result
                .emit
                .unwrap_or_else(|| panic!("{name}: 0xB9 must emit"));
            assert_eq!(
                emit.fields.get("radio_connection_status"),
                Some(&EventValue::Str("PAIRED_CONNECTED".to_string())),
                "{name}: radio_connection_status must be present under the engine's expected key"
            );
        }
    }

    fn load_tier2_device(name: &str) -> Option<crate::DeviceConfig> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let path = dir.join(name);
        if !path.exists() {
            return None; // skip when not present (CI without device-configs)
        }
        Some(load(&path, &[dir.as_path()]).unwrap_or_else(|e| panic!("{name} must parse: {e}")))
    }

    #[test]
    fn arctis_7_chatmix_wire_values_map_to_percentages() {
        use crate::api_executor::ApiExecutor;
        use crate::codec::FieldValue;
        use crate::sync_dispatcher::EventValue;
        use crate::sync_reader::SyncReader;

        let Some(cfg) = load_tier2_device("arctis_7.yaml") else {
            return;
        };
        let reader = SyncReader::new(&cfg);
        let entry = reader
            .entries()
            .iter()
            .find(|e| e.struct_name == "game_chat_status")
            .expect("game_chat_status sync_read entry");

        // Dial values run from 191 (muted) to 255 (full); 0 also means full.
        for (wire, percent) in [(0u8, 100u8), (191, 0), (220, 45), (255, 100)] {
            let fields = ApiExecutor::new(&cfg)
                .parse_response("game_chat_status", &[0x06, 0x24, wire, wire])
                .unwrap_or_else(|e| panic!("{wire}: {e}"));
            let events = reader.map_entry(entry, &fields).unwrap();
            for name in ["game", "chat"] {
                assert_eq!(
                    events[0].fields.get(name),
                    Some(&EventValue::Field(FieldValue::U8(percent))),
                    "{name} wire value {wire}"
                );
            }
        }
    }

    #[test]
    fn arctis_7_talks_on_interface_5() {
        let Some(cfg) = load_tier2_device("arctis_7.yaml") else {
            return;
        };
        let hid = cfg.device.unwrap().hid.unwrap();
        assert_eq!(hid.command_interface.unwrap().interface, 5);
        assert_eq!(hid.sync_interface.unwrap().interface, 5);
    }

    #[test]
    fn arctis_7_custom_eq_write_drives_av6x02_biquad() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::biquad::av6x02_eq_gains_payload;
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_7.yaml") else {
            return;
        };
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin("builtin:av6x02_eq_gains", av6x02_eq_gains_payload);

        let mut values = HashMap::new();
        for band in 1..=6u8 {
            let gain = if band == 1 { 3.0 } else { 0.0 };
            values.insert(format!("gain{band}"), FieldValue::F32(gain));
        }
        let op = api.prepare_write("custom_eq", &values).unwrap();
        // band 1 non-flat -> 14 messages, bands 2-6 flat -> 2 each = 10.
        assert_eq!(op.actions.len(), 14 + 10);
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[0..2], [0x06, 0x28], "eq_filter report_id/command");
        assert_eq!(payload.len(), 31, "padded to chunk_size");
    }

    #[test]
    fn arctis_1_wireless_custom_eq_write_drives_av6x02_biquad() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::biquad::av6x02_eq_gains_payload;
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_1_wireless.yaml") else {
            return;
        };
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin("builtin:av6x02_eq_gains", av6x02_eq_gains_payload);

        let mut values = HashMap::new();
        for band in 1..=6u8 {
            values.insert(format!("gain{band}"), FieldValue::F32(0.0));
        }
        let op = api.prepare_write("custom_eq", &values).unwrap();
        // Every band flat -> 2 disable messages/band x 6 bands.
        assert_eq!(op.actions.len(), 12);
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[0..2], [0x06, 0x28]);
    }

    #[test]
    fn arctis_5_custom_eq_write_drives_cx20892_biquad_then_commits() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::biquad::{arctis5_commit_settings_payload, arctis5_eq_gains_payload};
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_5.yaml") else {
            return;
        };
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin("builtin:arctis5_eq_gains", arctis5_eq_gains_payload);
        api.register_builtin(
            "builtin:arctis5_commit_settings",
            arctis5_commit_settings_payload,
        );

        let mut values = HashMap::new();
        for band in 1..=5u8 {
            values.insert(format!("gain{band}"), FieldValue::F32(0.0));
        }
        let op = api.prepare_write("custom_eq", &values).unwrap();
        // 5 band messages + 1 commit_settings message.
        assert_eq!(op.actions.len(), 6);
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &payload[0..5],
            [0x04, 0x40, 0x0B, 0x10, 0x20],
            "band 1 register write"
        );
        let WriteAction::Send {
            payload: commit_payload,
            ..
        } = &op.actions[5]
        else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &commit_payload[0..6],
            [0x04, 0x40, 0x01, 0x11, 0x54, 0x9B],
            "commit_settings follows every EQ write"
        );
    }

    #[test]
    fn arctis_9_inactivity_timer_encodes_big_endian_with_no_special_handling() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_9.yaml") else {
            return;
        };
        let api = ApiExecutor::new(&cfg);
        let mut values = HashMap::new();
        // 300s = 0x012C -> big-endian wire bytes [0x01, 0x2C], matching the
        // raw spec's own manual byte-swap wrapper (see base_arctis_9.yaml's
        // comment) — this project's codec already defaults to big-endian.
        values.insert("time".to_string(), FieldValue::U16(300));
        let op = api.prepare_write("inactivity_timer", &values).unwrap();
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[0..5], [0x00, 0x04, 0x00, 0x01, 0x2C]);
    }

    #[test]
    fn arctis_pro_wireless_equalizer_write_splits_bands_and_preset() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::builtins::{
            arctis_pro_wireless_eq_bands_payload, arctis_pro_wireless_eq_preset_payload,
        };
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_pro_wireless.yaml") else {
            return;
        };
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin("builtin:arctis_pro_wireless_eq_bands", |b, _args| {
            arctis_pro_wireless_eq_bands_payload(b)
        });
        api.register_builtin("builtin:arctis_pro_wireless_eq_preset", |b, _args| {
            arctis_pro_wireless_eq_preset_payload(b)
        });

        let mut values = HashMap::new();
        values.insert("band_100".to_string(), FieldValue::U8(6));
        values.insert("band_300".to_string(), FieldValue::U8(7));
        values.insert("band_900".to_string(), FieldValue::U8(8));
        values.insert("band_2500".to_string(), FieldValue::U8(9));
        values.insert("band_8000".to_string(), FieldValue::U8(10));
        values.insert("preset".to_string(), FieldValue::U8(2));
        let op = api.prepare_write("equalizer", &values).unwrap();
        assert_eq!(op.actions.len(), 2, "band-write message + preset message");

        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &payload[0..9],
            [0x00, 0x83, 0xAA, 0x06, 6, 7, 8, 9, 10],
            "report_id, command, error_check, eq_index, bands"
        );
        assert!(payload[9..25].iter().all(|&b| b == 0), "blank slot name");
        assert_eq!(payload.len(), 33, "padded to chunk_size");

        let WriteAction::Send {
            payload: preset_payload,
            ..
        } = &op.actions[1]
        else {
            panic!("expected a Send action");
        };
        assert_eq!(&preset_payload[0..4], [0x00, 0x2E, 0xAA, 2]);
        assert_eq!(preset_payload.len(), 33, "padded to chunk_size");
    }

    #[test]
    fn gamedac_select_eq_preset_and_custom_eq_all_write_then_sleep() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::codec::FieldValue;
        use std::time::Duration;

        let Some(cfg) = load_tier2_device("arctis_pro_gamedac.yaml") else {
            return;
        };
        let api = ApiExecutor::new(&cfg);

        let mut preset_values = HashMap::new();
        preset_values.insert("eq_preset".to_string(), FieldValue::U8(3));
        let op = api
            .prepare_write("select_eq_preset", &preset_values)
            .unwrap();
        assert_eq!(op.actions.len(), 2, "write message + sleep");
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[0..3], [0x00, 0x2E, 3]);
        assert_eq!(payload.len(), 65, "padded to chunk_size");
        assert_eq!(op.actions[1], WriteAction::Sleep(Duration::from_millis(70)));

        let mut eq_values = HashMap::new();
        for i in 1..=10 {
            eq_values.insert(format!("custom_eq{i}"), FieldValue::I32(i * 100));
        }
        let op = api.prepare_write("custom_eq_all", &eq_values).unwrap();
        assert_eq!(op.actions.len(), 2, "write message + sleep");
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[0..2], [0x00, 0x33]);
        assert_eq!(
            &payload[2..6],
            100_i32.to_be_bytes(),
            "gain1 serialised big-endian, matching the raw spec's bytes->int32"
        );
        assert_eq!(op.actions[1], WriteAction::Sleep(Duration::from_millis(70)));

        let op = api
            .prepare_write("host_mode", &{
                let mut v = HashMap::new();
                v.insert("host_mode".to_string(), FieldValue::U8(2));
                v
            })
            .unwrap();
        assert_eq!(op.actions.len(), 2, "write message + sleep");
        assert_eq!(
            op.actions[1],
            WriteAction::Sleep(Duration::from_millis(2000))
        );
    }

    #[test]
    fn gamebuds_parametric_eq_writes_name_then_bands_with_no_connection_type_byte() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::builtins::{gamebuds_eq_bands_payload_args, parametric_eq_name_payload_args};
        use crate::codec::FieldValue;
        use std::time::Duration;

        let Some(cfg) = load_tier2_device("arctis_gamebuds_dongle.yaml") else {
            return;
        };
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin(
            "builtin:parametric_eq_name",
            parametric_eq_name_payload_args,
        );
        api.register_builtin("builtin:gamebuds_eq_bands", gamebuds_eq_bands_payload_args);

        let mut values = HashMap::new();
        values.insert("preset_type".to_string(), FieldValue::U8(0));
        values.insert("name".to_string(), FieldValue::Str("My EQ".to_string()));
        for i in 1..=10 {
            values.insert(format!("band{i}_frequency"), FieldValue::U16(1000));
            values.insert(format!("band{i}_filter_type"), FieldValue::U8(1));
            values.insert(format!("band{i}_gain"), FieldValue::F32(0.0));
            values.insert(format!("band{i}_q_factor"), FieldValue::F32(1.0));
        }
        // -1.2 dB -> round(-1.2 * 10) = -12 = 0xF4; 1.414 Q -> 1414 = 0x0586 LE.
        values.insert("band1_gain".to_string(), FieldValue::F32(-1.2));
        values.insert("band1_q_factor".to_string(), FieldValue::F32(1.414));

        let op = api.prepare_write("parametric_eq", &values).unwrap();
        assert_eq!(op.actions.len(), 3, "name message, sleep, band message");

        let WriteAction::Send {
            payload: name_payload,
            ..
        } = &op.actions[0]
        else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &name_payload[0..4],
            [0x00, 0x19, 0x00, 0x00],
            "report_id, eq_name_command, connection_type, preset_type"
        );
        assert_eq!(&name_payload[4..9], b"My EQ");
        assert_eq!(name_payload.len(), 65, "padded to chunk_size");

        assert_eq!(
            op.actions[1],
            WriteAction::Sleep(Duration::from_millis(600))
        );

        let WriteAction::Send {
            payload: bands_payload,
            ..
        } = &op.actions[2]
        else {
            panic!("expected a Send action");
        };
        assert_eq!(
            &bands_payload[0..2],
            [0x00, 0x33],
            "report_id, eqband_command — NO connection_type byte in between, \
             unlike the generic parametric_eq_bands builtin"
        );
        assert_eq!(
            &bands_payload[2..8],
            [0x03, 0xE8, 0x01, 0xF4, 0x86, 0x05],
            "band 1: freq 1000 BE, filter 1, gain -1.2dB -> 0xF4, q 1.414 -> 1414 LE"
        );
        assert_eq!(bands_payload.len(), 65, "padded to chunk_size");
    }

    #[test]
    fn gamebuds_sidetone_and_transparency_quantize_ui_level_to_firmware_byte() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::builtins::{
            gamebuds_sidetone_write_payload, gamebuds_transparency_write_payload,
        };
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_gamebuds_dongle.yaml") else {
            return;
        };
        let mut api = ApiExecutor::new(&cfg);
        api.register_builtin("builtin:gamebuds_sidetone_write", |b, _args| {
            gamebuds_sidetone_write_payload(b)
        });
        api.register_builtin("builtin:gamebuds_transparency_write", |b, _args| {
            gamebuds_transparency_write_payload(b)
        });

        let mut sidetone_values = HashMap::new();
        sidetone_values.insert("sidetone".to_string(), FieldValue::U8(2));
        let op = api.prepare_write("sidetone", &sidetone_values).unwrap();
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(
            payload[0..3],
            [0x00, 0x39, 6],
            "UI level 2 -> firmware byte 6"
        );

        let mut transparency_values = HashMap::new();
        transparency_values.insert("transparency_level".to_string(), FieldValue::U8(1));
        let op = api
            .prepare_write("transparency", &transparency_values)
            .unwrap();
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(
            payload[0..3],
            [0x00, 0xB9, 3],
            "UI level 1 -> firmware byte 3"
        );
    }

    /// Regression guard: every device file (anything not starting with
    /// `base_`) in `device-configs/` must parse without error. Catches DSL
    /// typos/schema mistakes in new device conversions without needing a
    /// dedicated test per device.
    #[test]
    fn every_device_config_parses() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        if !dir.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("read device-configs dir") {
            let path = entry.expect("dir entry").path();
            let is_base = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("base_"));
            if is_base || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            load(&path, &[dir.as_path()])
                .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));
            checked += 1;
        }
        assert!(checked > 0, "expected at least one device config to check");
    }

    /// Regression guard: for every `emit:` name that appears in both
    /// `sync_events:` and `sync_read:`, the sync_read field names must be a
    /// subset of the live sync_event's field names. Both describe the same
    /// logical event and are read by name (`sync_dispatcher`/`sync_reader`
    /// both use the field's declared name — not its struct position — as the
    /// emitted JSON key), so a name that exists under one but not the other
    /// silently produces two differently-shaped events for what a D-Bus
    /// client expects to be the same signal. sync_read is allowed to cover
    /// fewer fields than the live event (e.g. a startup snapshot omitting a
    /// detail only worth pushing live), just never a *different* name for
    /// the same field.
    #[test]
    fn sync_event_and_sync_read_field_names_agree() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        if !dir.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("read device-configs dir") {
            let path = entry.expect("dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let is_base = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("base_"));
            if is_base {
                continue; // only fully-merged device files carry both sections
            }
            let cfg = load(&path, &[dir.as_path()])
                .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));
            checked += 1;

            let Some(sync_events) = cfg.sync_events.as_ref() else {
                continue;
            };
            let Some(sync_read) = cfg.sync_read.as_ref() else {
                continue;
            };

            // emit name -> set of field names, from the live sync_events table.
            let mut live_fields: HashMap<&str, std::collections::HashSet<&str>> = HashMap::new();
            for def in sync_events.values() {
                let (Some(emit), Some(fields)) = (def.emit.as_deref(), def.fields.as_ref()) else {
                    continue;
                };
                let names = live_fields.entry(emit).or_default();
                for f in fields {
                    names.insert(f.name.as_str());
                }
            }

            for entry in sync_read {
                for map in &entry.maps {
                    let Some(live) = live_fields.get(map.emit.as_str()) else {
                        continue; // no live counterpart for this emit; nothing to compare
                    };
                    let read_names: Vec<&str> = match (&map.field, &map.fields) {
                        (Some(f), _) => vec![f.as_str()],
                        (None, Some(fs)) => fs.iter().map(String::as_str).collect(),
                        (None, None) => vec![],
                    };
                    for name in read_names {
                        assert!(
                            live.contains(name),
                            "{}: sync_read emit '{}' references field '{}', but the live \
                             sync_events entry for '{}' has no field of that name (has: {:?}) \
                             — the two will emit differently-shaped events for the same signal",
                            path.display(),
                            map.emit,
                            name,
                            map.emit,
                            live
                        );
                    }
                }
            }
        }
        assert!(checked > 0, "expected at least one device config to check");
    }

    /// Regression guard: a device that declares `battery`/`chatmix` in
    /// `capabilities:` must actually tag the corresponding field(s) with
    /// `role:` somewhere in `sync_events`/`sync_read` — the whole point of
    /// `role` is that clients (tray tooltip, Plasma widget, GNOME
    /// extension) find "the battery"/"the chatmix balance" this way instead
    /// of hardcoding one device family's raw field name (which vary a lot:
    /// `headset_batt_level` vs. `battery` vs. `battery_level` vs.
    /// `battery_status`, ...). A capability declared without its role would
    /// silently make that device invisible to those glance views. `chatmix`
    /// needs both `chatmix_game` AND `chatmix_chat` — devices never expose
    /// chatmix as a single balance field, always two independent levels.
    #[test]
    fn declared_capabilities_have_matching_roles() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        if !dir.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("read device-configs dir") {
            let path = entry.expect("dir entry").path();
            let is_base = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("base_"));
            if is_base || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let cfg = load(&path, &[dir.as_path()])
                .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));
            checked += 1;

            let caps = cfg
                .device
                .as_ref()
                .and_then(|d| d.capabilities.clone())
                .unwrap_or_default();
            if !caps.iter().any(|c| c == "battery" || c == "chatmix") {
                continue;
            }

            let by_name = collect_field_roles(&cfg);
            let roles: std::collections::HashSet<&str> =
                by_name.values().map(String::as_str).collect();

            if caps.iter().any(|c| c == "battery") {
                assert!(
                    roles.iter().any(|r| r.starts_with("battery_")),
                    "{}: declares 'battery' capability but no field carries a battery_* role",
                    path.display()
                );
            }
            if caps.iter().any(|c| c == "chatmix") {
                assert!(
                    roles.contains("chatmix_game") && roles.contains("chatmix_chat"),
                    "{}: declares 'chatmix' capability but is missing chatmix_game/chatmix_chat roles \
                     (found: {:?})",
                    path.display(),
                    roles
                );
            }
        }
        assert!(checked > 0, "expected at least one device config to check");
    }

    /// Regression guard (#84): the hardware ChatMix dial only emits `0x45`
    /// events once software ChatMix is switched on (`0x49` = 1), and the
    /// shutdown hook switches it off again. A device that declares the
    /// `chatmix` capability and models `software_chatmix_status` must
    /// therefore call `enable_chatmix` in `lifecycle.init`; otherwise the
    /// dial does nothing and no ChatMix ever shows up (Nova Pro Omni).
    #[test]
    fn chatmix_capable_devices_enable_chatmix_on_init() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        if !dir.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("read device-configs dir") {
            let path = entry.expect("dir entry").path();
            let is_base = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("base_"));
            if is_base || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let cfg = load(&path, &[dir.as_path()])
                .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));

            let has_chatmix_cap = cfg
                .device
                .as_ref()
                .and_then(|d| d.capabilities.as_ref())
                .is_some_and(|c| c.iter().any(|c| c == "chatmix"));
            let has_toggle_struct = cfg
                .structs
                .as_ref()
                .is_some_and(|s| s.contains_key("software_chatmix_status"));
            if !has_chatmix_cap || !has_toggle_struct {
                continue;
            }
            checked += 1;

            let enables = cfg
                .lifecycle
                .as_ref()
                .and_then(|l| l.init.as_ref())
                .is_some_and(|init| init.iter().any(|c| c.call == "enable_chatmix"));
            assert!(
                enables,
                "{}: declares 'chatmix' and models software_chatmix_status but lifecycle.init \
                 never calls enable_chatmix, so the hardware dial stays silent",
                path.display()
            );
        }
        assert!(checked > 0, "expected at least one chatmix device to check");
    }

    /// `field_name -> role` for every field in `sync_events`/`sync_read`
    /// that declares one. Shared by the two role-related regression guards
    /// below.
    fn collect_field_roles(cfg: &crate::DeviceConfig) -> HashMap<String, String> {
        let mut roles = HashMap::new();
        if let Some(sync_events) = &cfg.sync_events {
            for def in sync_events.values() {
                for f in def.fields.iter().flatten() {
                    if let Some(r) = &f.role {
                        roles.insert(f.name.clone(), r.clone());
                    }
                }
            }
        }
        if let Some(sync_read) = &cfg.sync_read {
            for entry in sync_read {
                for map in &entry.maps {
                    if let (Some(name), Some(r)) = (&map.field, &map.role) {
                        roles.insert(name.clone(), r.clone());
                    }
                    if let Some(names) = &map.fields {
                        for (name, r) in names.iter().zip(map.roles.iter().flatten()) {
                            if let Some(r) = r {
                                roles.insert(name.clone(), r.clone());
                            }
                        }
                    }
                }
            }
        }
        roles
    }

    /// Regression guard: a field tagged with `role:` must actually be
    /// reachable through `GetStatus` — i.e. either the device declares no
    /// `representation:` at all (in which case `build_status_json`'s
    /// fallback dumps every field, nothing hidden) or the field's name is
    /// listed somewhere in `representation:`. `build_status_json`
    /// (`engine/src/dbus.rs`) copies only fields that appear there; a role
    /// tag on a field `representation:` omits is silently invisible to
    /// every client that reads `GetStatus` by role, defeating the whole
    /// point of tagging it. Caught for real on `nova_pro_wireless.yaml`:
    /// `chatmix_game`/`chatmix_chat` were role-tagged and decoded correctly
    /// but never listed in that device's explicit `representation:` block.
    #[test]
    fn role_tagged_fields_are_visible_through_representation() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        if !dir.exists() {
            return; // skip when not present (CI without device-configs)
        }
        let mut checked = 0;
        for entry in std::fs::read_dir(&dir).expect("read device-configs dir") {
            let path = entry.expect("dir entry").path();
            let is_base = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("base_"));
            if is_base || path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let cfg = load(&path, &[dir.as_path()])
                .unwrap_or_else(|e| panic!("{} failed to parse: {e}", path.display()));
            checked += 1;

            let Some(representation) = &cfg.representation else {
                continue; // no filter: every field reaches GetStatus, nothing to check
            };
            let visible: std::collections::HashSet<&str> = representation
                .values()
                .flatten()
                .map(String::as_str)
                .collect();

            for (field_name, role) in collect_field_roles(&cfg) {
                assert!(
                    visible.contains(field_name.as_str()),
                    "{}: field '{}' has role '{}' but isn't listed in any `representation:` \
                     category, so GetStatus never exposes it — add it to `representation:`",
                    path.display(),
                    field_name,
                    role
                );
            }
        }
        assert!(checked > 0, "expected at least one device config to check");
    }

    /// Every status name a device publishes: `sync_events`/`sync_read` field
    /// names (what `forward_events` stores into `status`).
    fn collect_status_names(cfg: &crate::DeviceConfig) -> std::collections::HashSet<String> {
        let mut names = std::collections::HashSet::new();
        for def in cfg.sync_events.iter().flat_map(|m| m.values()) {
            for f in def.fields.iter().flatten() {
                names.insert(f.name.clone());
            }
        }
        for entry in cfg.sync_read.iter().flatten() {
            for map in &entry.maps {
                names.extend(map.field.iter().cloned());
                names.extend(map.fields.iter().flatten().cloned());
            }
        }
        names
    }

    /// Apis that are not user-facing settings: EQ has its own pipeline and
    /// the two flags are internal.
    const NOT_SETTINGS: &[&str] = &[
        "set_sonar_present",
        "software_chatmix_status",
        "parametric_eq",
        "parametric_eq_bt",
        "parametric_eq_mic",
        "ten_band_eq_mic",
        "ten_band_eq_bt",
    ];

    /// `(api name, setting key)` for every writable, non-constant field of a
    /// device that `build_settings_json` exposes as a setting.
    fn writable_setting_keys(cfg: &crate::DeviceConfig) -> Vec<(String, String)> {
        let (Some(apis), Some(structs)) = (&cfg.apis, &cfg.structs) else {
            return Vec::new();
        };
        let mut api_names: Vec<_> = apis.keys().collect();
        api_names.sort();
        let mut out = Vec::new();
        for api_name in api_names {
            let api = &apis[api_name];
            if api.write.is_none() || api.action || NOT_SETTINGS.contains(&api_name.as_str()) {
                continue;
            }
            let Some(sd) = structs.get(api_name.as_str()) else {
                continue;
            };
            let fields = match sd {
                StructDef::Bidir { outgoing, .. } => outgoing,
                StructDef::Flat(f) => f,
            };
            for fof in fields {
                let FieldOrRef::Field(fd) = fof else { continue };
                if fd.constant.is_none() {
                    out.push((api_name.clone(), fd.setting_key().to_string()));
                }
            }
        }
        out
    }

    fn merged_device_configs() -> Vec<(String, crate::DeviceConfig)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&dir).expect("read device-configs dir") {
            let path = entry.expect("dir entry").path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml")
                || name.starts_with("base_")
            {
                continue;
            }
            let cfg = load(&path, &[dir.as_path()])
                .unwrap_or_else(|e| panic!("{name} failed to parse: {e}"));
            out.push((name, cfg));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Every device: a setting key must identify exactly one write struct
    /// (`SetSetting` addresses a field by key alone, and `GetSettings` holds
    /// one schema entry per key), and an api that shares its name with a
    /// published status field must expose that status name as a setting key,
    /// otherwise its current value is never found and the control is hidden.
    /// Fix a violation by naming the status field with `status_field`.
    #[test]
    fn setting_keys_are_unique_and_reach_their_status_field() {
        let mut problems = Vec::new();
        for (name, cfg) in merged_device_configs() {
            let status = collect_status_names(&cfg);
            let keys = writable_setting_keys(&cfg);
            let mut seen: HashMap<&str, &str> = HashMap::new();
            for (api, key) in &keys {
                if let Some(other) = seen.insert(key, api) {
                    if other != api {
                        problems.push(format!(
                            "{name}: setting key '{key}' is used by both '{other}' and '{api}'"
                        ));
                    }
                }
            }
            for api in keys
                .iter()
                .map(|(a, _)| a)
                .collect::<std::collections::BTreeSet<_>>()
            {
                if status.contains(api.as_str())
                    && !keys
                        .iter()
                        .any(|(a, k)| a == api && status.contains(k.as_str()))
                {
                    problems.push(format!(
                        "{name}: api '{api}' matches a status field of the same name, but none \
                         of its setting keys does — add `status_field: {api}`"
                    ));
                }
            }
        }
        problems.sort();
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    /// Regression guard for the "Device tab shows only OLED Brightness" bug
    /// (Nova Pro Omni): `build_settings_json` looks a writable field's
    /// current value up in `status` by its *setting key* (`status_field`,
    /// else its wire name). A write struct reusing a generic wire name
    /// (`level`, `mode`, `minutes`) with no matching status entry never gets
    /// a value, so the GUI hides the control — and `SetSetting` can't tell
    /// two structs sharing a name apart. For the device families migrated to
    /// `status_field` (below) every writable setting key must therefore be
    /// unique across the device's write structs and published by
    /// `sync_events`/`sync_read`.
    ///
    /// Not yet migrated (same latent defect, tracked separately): the other
    /// device configs. EQ apis have their own settings pipeline, and the two
    /// internal flags are not user-facing settings.
    #[test]
    fn writable_setting_keys_are_unique_and_have_a_status_source() {
        const MIGRATED: &[&str] = &["nova_elite.yaml", "nova_pro_omni.yaml"];
        let mut problems = Vec::new();
        for (name, cfg) in merged_device_configs() {
            if !MIGRATED.contains(&name.as_str()) {
                continue;
            }
            let status = collect_status_names(&cfg);
            for (api, key) in writable_setting_keys(&cfg) {
                if !status.contains(&key) {
                    problems.push(format!("{name}: '{api}.{key}' has no status source"));
                }
            }
        }
        problems.sort();
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    /// The engine tells a read reply apart from unsolicited reports by the
    /// leading `incoming` constants. For every shipped config that must be the
    /// echoed report id + command, except for the devices listed here, whose
    /// replies don't echo the command.
    #[test]
    fn hid_io_reads_expect_the_echoed_command_unless_listed() {
        use crate::api_executor::ApiExecutor;

        const NO_ECHO: &[(&str, &str, &[u8])] = &[
            ("arctis_9.yaml", "info_table", &[0x00]),
            ("arctis_pro_wireless.yaml", "battery_status", &[]),
            ("arctis_pro_wireless.yaml", "get_settings", &[0x00]),
        ];

        let mut checked = 0;
        let mut problems = Vec::new();
        for (name, cfg) in merged_device_configs() {
            let exec = ApiExecutor::new(&cfg);
            for (api, def) in cfg.apis.iter().flatten() {
                if !def
                    .read
                    .as_ref()
                    .is_some_and(|r| r.transport == Transport::HidIo)
                {
                    continue;
                }
                let op = exec.prepare_read(api).unwrap();
                let header = op.response_header.as_slice();
                let ok = match NO_ECHO.iter().find(|(n, a, _)| *n == name && a == api) {
                    Some((_, _, expected)) => header == *expected,
                    // Longer than two bytes when the reply also echoes a
                    // selector, such as the Nova 7 Gen2 EQ preset slot.
                    None => header.len() >= 2 && op.request_bytes.starts_with(header),
                };
                if !ok {
                    problems.push(format!("{name}: {api}: header {header:02x?}"));
                }
                checked += 1;
            }
        }
        problems.sort();
        assert!(checked > NO_ECHO.len(), "no read APIs found");
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    /// Every command byte sequence of the Arctis Pro Wireless, as declared by
    /// the vendor spec (`arctis-pro-wireless.device` and the `siberia-840`
    /// file it includes, whose definitions it may override).
    #[test]
    fn arctis_pro_wireless_commands_match_the_vendor_spec() {
        use crate::api_executor::{ApiExecutor, WriteAction};
        use crate::codec::FieldValue;

        let Some(cfg) = load_tier2_device("arctis_pro_wireless.yaml") else {
            return;
        };
        let api = ApiExecutor::new(&cfg);

        for (name, command) in [
            ("sidetone", 0x39),
            ("oled_brightness", 0x85),
            ("volume_limiter", 0x27),
            ("off_time", 0x3C),
            ("mute_mic_brightness", 0x3E),
            ("bt_startup_mode", 0x62),
            ("bt_gamemute_pref", 0x63),
            ("screensaver_mode", 0x89),
            ("display_timeout", 0x60),
        ] {
            let values = HashMap::from([("value".to_string(), FieldValue::U8(3))]);
            let op = api.prepare_write(name, &values);
            let Ok(op) = op else {
                // Two-state settings reject 3.
                let values = HashMap::from([("value".to_string(), FieldValue::U8(1))]);
                let op = api.prepare_write(name, &values).unwrap();
                let WriteAction::Send { payload, .. } = &op.actions[0] else {
                    panic!("{name}: expected a Send action");
                };
                assert_eq!(&payload[..4], [0x00, command, 0xAA, 1], "{name}");
                continue;
            };
            let WriteAction::Send { payload, .. } = &op.actions[0] else {
                panic!("{name}: expected a Send action");
            };
            assert_eq!(&payload[..4], [0x00, command, 0xAA, 3], "{name}");
        }

        let values = HashMap::from([("state".to_string(), FieldValue::U8(1))]);
        let op = api.prepare_write("surround", &values).unwrap();
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[..4], [0x00, 0x55, 0xAA, 1]);

        for (name, command) in [("get_settings", 0x12), ("battery_status", 0x40)] {
            let op = api.prepare_read(name).unwrap();
            assert_eq!(&op.request_bytes[..3], [0x00, command, 0xAA], "{name}");
        }
    }

    /// The device file overrides siberia-840's `save_to_flash` (`0x05`).
    #[test]
    fn arctis_pro_wireless_save_to_flash_uses_the_overridden_command() {
        use crate::api_executor::{ApiExecutor, WriteAction};

        let Some(cfg) = load_tier2_device("arctis_pro_wireless.yaml") else {
            return;
        };
        let op = ApiExecutor::new(&cfg)
            .prepare_write("save_to_flash", &HashMap::new())
            .unwrap();
        let WriteAction::Send { payload, .. } = &op.actions[0] else {
            panic!("expected a Send action");
        };
        assert_eq!(&payload[..3], [0x00, 0x09, 0xAA]);
        assert!(payload[3..].iter().all(|&b| b == 0));
        assert_eq!(payload.len(), 33);
    }

    #[test]
    fn arctis_pro_wireless_control_device_is_split_control() {
        let Some(cfg) = load_tier2_device("arctis_pro_wireless.yaml") else {
            return;
        };
        let device = cfg.device.expect("device section");
        assert!(device.split_control);
        assert!(!device.companion, "it is the primary device");
    }

    #[test]
    fn arctis_pro_gamedac_control_device_is_split_control() {
        let Some(cfg) = load_tier2_device("arctis_pro_gamedac.yaml") else {
            return;
        };
        let device = cfg.device.expect("device section");
        assert!(device.split_control);
        assert!(!device.companion, "it is the primary device");
    }
}
