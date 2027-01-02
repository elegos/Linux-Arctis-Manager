// Virtual PipeWire sink management via pactl.
//
// Creates Arctis_Media and Arctis_Chat null-sinks with loopbacks to the
// physical Arctis headset output.  All operations are async (tokio process).

use std::fmt;

use serde::Serialize;
use tokio::process::Command;
use tracing::{debug, info, warn};

pub const MEDIA_SINK: &str = "Arctis_Media";
pub(crate) const CHAT_SINK: &str = "Arctis_Chat";
const STEELSERIES_VID: &str = "0x1038";

// ── Error type ────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum AudioError {
    Pactl(String),
    PhysicalSinkNotFound,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::Pactl(msg) => write!(f, "pactl: {msg}"),
            AudioError::PhysicalSinkNotFound => write!(f, "physical Arctis sink not found"),
        }
    }
}

// ── Audio sink enumeration ────────────────────────────────────────────────────

/// A user-visible PipeWire/PulseAudio output sink.
#[derive(Debug, Clone, Serialize)]
pub struct AudioSink {
    /// `node.name` — stable ALSA path, rename-proof.
    pub id: String,
    /// `node.nick` — human-readable display label.
    pub name: String,
}

/// Parse `pactl -f json list sinks` output into `AudioSink` pairs.
/// Skips all daemon-managed virtual sinks (names starting with `"Arctis_"`).
/// This is a pure function so it can be unit-tested without a running PipeWire.
///
/// Uses `properties["node.name"]` as the stable id — this is the full ALSA
/// node path and is invariant across renames.  Some PipeWire/pipewire-pulse
/// configurations expose the user-visible nick as the top-level `"name"` field
/// instead, so we do not rely on it.
pub fn parse_audio_sinks(json: &str) -> Vec<AudioSink> {
    let Ok(sinks) = serde_json::from_str::<serde_json::Value>(json) else {
        return vec![];
    };
    let Some(arr) = sinks.as_array() else {
        return vec![];
    };
    arr.iter()
        .filter_map(|sink| {
            // node.name is always the stable ALSA path; fall back to top-level name.
            let id = sink["properties"]["node.name"]
                .as_str()
                .or_else(|| sink["name"].as_str())?;
            // Skip all daemon-managed virtual sinks.
            if id.starts_with("Arctis_") {
                return None;
            }
            let nick = sink["properties"]["node.nick"].as_str().unwrap_or(id);
            Some(AudioSink {
                id: id.to_owned(),
                name: nick.to_owned(),
            })
        })
        .collect()
}

/// Enumerate all non-virtual PipeWire output sinks.
/// Returns an empty list if `pactl` is unavailable or returns an error.
pub async fn list_audio_sinks() -> Vec<AudioSink> {
    match pactl(&["-f", "json", "list", "sinks"]).await {
        Ok(json) => parse_audio_sinks(&json),
        Err(e) => {
            warn!("audio: list sinks failed: {e}");
            vec![]
        }
    }
}

// ── Module tracking ───────────────────────────────────────────────────────────

/// PulseAudio module indices loaded for one device session.
/// Used to unload exactly what we created on device disconnect.
/// Fields are public so that the EQ manager can swap loopback targets.
#[derive(Debug, Clone)]
pub struct AudioSetup {
    /// Stable ALSA node name of the physical Arctis output sink.
    pub physical_sink: String,
    pub media_null: u32,
    pub chat_null: u32,
    /// Active loopback from `Arctis_Media.monitor` → current downstream.
    pub media_loopback: u32,
    /// Active loopback from `Arctis_Chat.monitor` → current downstream.
    pub chat_loopback: u32,
}

impl AudioSetup {
    pub fn loopback(&self, channel: crate::eq::settings::Channel) -> u32 {
        match channel {
            crate::eq::settings::Channel::Media => self.media_loopback,
            crate::eq::settings::Channel::Chat => self.chat_loopback,
        }
    }

    pub fn set_loopback(&mut self, channel: crate::eq::settings::Channel, id: u32) {
        match channel {
            crate::eq::settings::Channel::Media => self.media_loopback = id,
            crate::eq::settings::Channel::Chat => self.chat_loopback = id,
        }
    }
}

impl crate::eq::settings::Channel {
    /// The virtual sink this channel routes through (`Arctis_Media`/`Arctis_Chat`).
    pub fn sink_name(self) -> &'static str {
        match self {
            Self::Media => MEDIA_SINK,
            Self::Chat => CHAT_SINK,
        }
    }
}

// ── pactl helpers ─────────────────────────────────────────────────────────────

async fn pactl(args: &[&str]) -> Result<String, AudioError> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .await
        .map_err(|e| AudioError::Pactl(e.to_string()))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(AudioError::Pactl(stderr.trim().to_string()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Find the first non-virtual Arctis sink (vendor 0x1038) and return its name.
/// Retries a few times because the audio device may appear slightly after the
/// HID interface.
pub async fn find_physical_sink() -> Option<String> {
    for attempt in 0..5u8 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        if let Some(name) = try_find_physical_sink().await {
            return Some(name);
        }
    }
    None
}

async fn try_find_physical_sink() -> Option<String> {
    let json = pactl(&["-f", "json", "list", "sinks"]).await.ok()?;
    let sinks: serde_json::Value = serde_json::from_str(&json).ok()?;
    pick_physical_sink(&sinks)
}

/// Pick the physical Arctis sink from `pactl -f json list sinks` output.
/// Some base stations (e.g. Arctis Pro Wireless) expose several outputs,
/// such as a mono "chat" and a stereo "game" sink: prefer the one with the
/// most channels, and on a tie keep the first, as before.
fn pick_physical_sink(sinks: &serde_json::Value) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for sink in sinks.as_array()? {
        let name = sink["name"].as_str().unwrap_or("");
        if name == MEDIA_SINK || name == CHAT_SINK {
            continue;
        }
        let vid = sink["properties"]["device.vendor.id"]
            .as_str()
            .unwrap_or("");
        if vid == STEELSERIES_VID {
            let channels = sink["channel_map"]
                .as_str()
                .map_or(0, |m| m.split(',').filter(|c| !c.is_empty()).count());
            if best.as_ref().is_none_or(|(c, _)| channels > *c) {
                best = Some((channels, name.to_owned()));
            }
        }
    }
    best.map(|(_, name)| name)
}

/// Load a PulseAudio module and return its index, or None on failure.
async fn load_module(module: &str, args: &str) -> Option<u32> {
    match pactl(&["load-module", module, args]).await {
        Ok(out) => out.parse::<u32>().ok(),
        Err(e) => {
            warn!("load-module {module} failed: {e}");
            None
        }
    }
}

/// Parse `pactl list short modules` into (index, module_name, args) tuples.
/// PipeWire omits the `index` field from JSON module output, so we use the
/// short tab-separated format which always carries the index as column 0.
async fn list_short_modules() -> Vec<(u32, String, String)> {
    let Ok(out) = pactl(&["list", "short", "modules"]).await else {
        return vec![];
    };
    out.lines()
        .filter_map(|line| {
            let mut cols = line.splitn(3, '\t');
            let idx: u32 = cols.next()?.trim().parse().ok()?;
            let name = cols.next()?.trim().to_string();
            let args = cols.next().unwrap_or("").trim().to_string();
            Some((idx, name, args))
        })
        .collect()
}

fn find_in_modules(mods: &[(u32, String, String)], module_name: &str, arg: &str) -> Option<u32> {
    mods.iter()
        .find(|(_, n, a)| n == module_name && a.contains(arg))
        .map(|(i, _, _)| *i)
}

/// Return true if a sink named `name` appears in the actual sink list.
/// More reliable than checking module args, which PipeWire may not preserve.
pub async fn virtual_sink_exists(name: &str) -> bool {
    let Ok(json) = pactl(&["-f", "json", "list", "sinks"]).await else {
        return false;
    };
    let Ok(sinks) = serde_json::from_str::<serde_json::Value>(&json) else {
        return false;
    };
    sinks
        .as_array()
        .map(|arr| {
            arr.iter().any(|s| {
                s["properties"]["node.name"].as_str() == Some(name)
                    || s["name"].as_str() == Some(name)
            })
        })
        .unwrap_or(false)
}

/// Unload every module-loopback whose source is `{sink_name}.monitor`.
/// Called at the start of setup to prevent loopback duplication across
/// daemon restarts (PipeWire does not reliably preserve module args, which
/// breaks idempotency checks that rely on them).
async fn sweep_loopbacks_for_source(sink_name: &str) {
    let mods = list_short_modules().await;
    let marker = format!("source={sink_name}.monitor");
    for (idx, name, args) in &mods {
        if name == "module-loopback" && args.contains(marker.as_str()) {
            if let Err(e) = pactl(&["unload-module", &idx.to_string()]).await {
                warn!("audio: failed to sweep stale loopback {idx}: {e}");
            } else {
                info!("audio: swept stale loopback {idx} ({sink_name}.monitor)");
            }
        }
    }
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Create Arctis_Media and Arctis_Chat virtual sinks with loopbacks to the
/// physical Arctis headset output.
///
/// The null-sinks survive daemon restarts (PipeWire keeps them alive as long
/// as it is running), so they are reused when present.  Loopbacks are always
/// swept and recreated: PipeWire may not preserve module args across sessions,
/// which breaks any args-based idempotency check and leads to duplicate
/// loopbacks (the signal is summed N times → distortion / perceived bass boost).
pub async fn setup_sinks() -> Result<AudioSetup, AudioError> {
    let physical = find_physical_sink()
        .await
        .ok_or(AudioError::PhysicalSinkNotFound)?;
    info!("audio: physical Arctis sink = {physical}");

    let (media_null, media_loopback) = ensure_sink(MEDIA_SINK, "Arctis Media", &physical).await?;
    let (chat_null, chat_loopback) = ensure_sink(CHAT_SINK, "Arctis Chat", &physical).await?;

    Ok(AudioSetup {
        physical_sink: physical,
        media_null,
        chat_null,
        media_loopback,
        chat_loopback,
    })
}

async fn ensure_sink(
    name: &str,
    description: &str,
    physical: &str,
) -> Result<(u32, u32), AudioError> {
    // Always sweep stale loopbacks regardless of whether the null-sink exists.
    // This prevents accumulation when the daemon restarts without a clean exit.
    sweep_loopbacks_for_source(name).await;

    let null_idx = if virtual_sink_exists(name).await {
        info!("audio: {name} null-sink already present, reusing");
        // Older versions stored the ChatMix split in the sink volume; the split
        // now lives on the loopback, so reset it to avoid double attenuation.
        if let Err(e) = pactl(&["set-sink-volume", name, "100%"]).await {
            warn!("audio: reset volume of {name}: {e}");
        }
        // Best-effort: retrieve the module index for later unload; 0 if not found.
        let mods = list_short_modules().await;
        find_in_modules(&mods, "module-null-sink", &format!("sink_name={name}")).unwrap_or(0)
    } else {
        let null_args =
            format!("sink_name={name} sink_properties=\"node.description='{description}'\"");
        let idx = load_module("module-null-sink", &null_args)
            .await
            .ok_or_else(|| AudioError::Pactl(format!("module-null-sink for {name}")))?;
        info!("audio: created {name} null-sink (module {idx})");
        idx
    };

    let lb_args = format!("source={name}.monitor sink={physical}");
    let lb_idx = load_module("module-loopback", &lb_args)
        .await
        .ok_or_else(|| AudioError::Pactl(format!("module-loopback for {name}")))?;
    info!("audio: loopback {name}.monitor -> {physical} (module {lb_idx})");

    Ok((null_idx, lb_idx))
}

/// Set the PulseAudio/PipeWire default output sink by its stable node name.
pub async fn set_default_sink(node_name: &str) {
    if let Err(e) = pactl(&["set-default-sink", node_name]).await {
        warn!("audio: set-default-sink {node_name}: {e}");
    } else {
        info!("audio: default sink → {node_name}");
    }
}

/// Load a PulseAudio module by name with an arg string; public wrapper for the EQ manager.
pub async fn load_module_pub(module: &str, args: &str) -> Option<u32> {
    load_module(module, args).await
}

/// Unload a PulseAudio module by its numeric index.
pub async fn unload_module_by_id(id: u32) -> Result<(), AudioError> {
    pactl(&["unload-module", &id.to_string()]).await.map(|_| ())
}

/// Update the game/chat volume split.  Values are 0–100.
///
/// The split is applied to the loopback streams (`<sink>.monitor` → physical
/// sink), not to the virtual sinks themselves.  Arctis_Media is usually the
/// default sink, so changing its volume would overwrite the user's own volume
/// setting and make the desktop (e.g. Plasma) pop up a volume OSD on every
/// dial movement.  The loopbacks are identified by the module ids in `setup`
/// (module args are not reliably preserved by PipeWire).
pub async fn set_chatmix(setup: &AudioSetup, game: u8, chat: u8) {
    if !is_chatmix_reading(game, chat) {
        debug!("audio: ignoring an all-zero chatmix report");
        return;
    }
    let inputs = match pactl(&["--format=json", "list", "sink-inputs"]).await {
        Ok(out) => parse_sink_input_owners_json(&out),
        Err(e) => {
            warn!("audio: list sink-inputs: {e}");
            return;
        }
    };
    for (sink, module, value) in [
        (MEDIA_SINK, setup.media_loopback, game),
        (CHAT_SINK, setup.chat_loopback, chat),
    ] {
        let Some(idx) = loopback_sink_input(&inputs, module) else {
            warn!(
                "audio: no loopback sink-input for {sink} (module {module}), chatmix not applied"
            );
            continue;
        };
        let pct = format!("{value}%");
        if let Err(e) = pactl(&["set-sink-input-volume", &idx.to_string(), &pct]).await {
            warn!("audio: chatmix volume for {sink}: {e}");
        }
    }
}

/// A ChatMix balance never turns both sides off, so `0`/`0` means the headset
/// has no value to report (seen on an Arctis Nova 5). Applying it would mute
/// all the audio going to the headset.
fn is_chatmix_reading(game: u8, chat: u8) -> bool {
    game != 0 || chat != 0
}

/// Sink-input index owned by loopback module `module`.
fn loopback_sink_input(inputs: &[(u32, u32)], module: u32) -> Option<u32> {
    inputs
        .iter()
        .find(|(_, owner)| *owner == module)
        .map(|(idx, _)| *idx)
}

/// `(sink-input index, owner module)` from `pactl --format=json list sink-inputs`.
fn parse_sink_input_owners_json(json: &str) -> Vec<(u32, u32)> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(json) else {
        return vec![];
    };
    items
        .iter()
        .filter_map(|i| {
            let idx = u32::try_from(i["index"].as_u64()?).ok()?;
            let owner = i["owner_module"]
                .as_u64()
                .or_else(|| i["owner_module"].as_str()?.parse().ok())?;
            Some((idx, u32::try_from(owner).ok()?))
        })
        .collect()
}

/// Move all sink inputs attached to `source_sink` to `target_sink` (best-effort).
async fn move_sink_inputs_from(source_sink: &str, target_sink: &str) {
    let sink_idx = match pactl(&["list", "short", "sinks"]).await {
        Ok(out) => out.lines().find_map(|l| {
            let mut cols = l.split('\t');
            let idx = cols.next()?;
            let name = cols.next()?;
            if name == source_sink {
                idx.parse::<u32>().ok()
            } else {
                None
            }
        }),
        Err(e) => {
            warn!("audio: list sinks: {e}");
            return;
        }
    };
    let Some(sink_idx) = sink_idx else { return };

    let inputs: Vec<u32> = match pactl(&["list", "short", "sink-inputs"]).await {
        Ok(out) => out
            .lines()
            .filter_map(|l| {
                let mut cols = l.split('\t');
                let input_idx = cols.next()?.parse::<u32>().ok()?;
                let attached = cols.next()?.parse::<u32>().ok()?;
                if attached == sink_idx {
                    Some(input_idx)
                } else {
                    None
                }
            })
            .collect(),
        Err(e) => {
            warn!("audio: list sink-inputs: {e}");
            return;
        }
    };

    for input_idx in inputs {
        let idx_str = input_idx.to_string();
        if let Err(e) = pactl(&["move-sink-input", &idx_str, target_sink]).await {
            warn!("audio: move-sink-input {input_idx} → {target_sink}: {e}");
        } else {
            info!("audio: moved sink-input {input_idx} → {target_sink}");
        }
    }
}

// ── Chat stream restore ───────────────────────────────────────────────────────

/// A stream that was playing on Arctis_Chat.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatApp {
    name: String,
    binary: Option<String>,
}

/// A sink-input as listed by `pactl --format=json list sink-inputs`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SinkInput {
    index: u32,
    sink: u32,
    app: Option<ChatApp>,
}

/// Streams that were playing on Arctis_Chat when the virtual sinks were last
/// torn down.  When the sinks disappear, PipeWire moves those streams
/// elsewhere, and WirePlumber does not move an already running stream back
/// once Arctis_Chat reappears, so chat apps (Discord, …) would stay on
/// Arctis_Media and the ChatMix dial would seem to do nothing.
static CHAT_APPS: std::sync::Mutex<Vec<ChatApp>> = std::sync::Mutex::new(Vec::new());

/// Set by `move_virtual_sink_inputs_to` once it has saved the chat streams:
/// by the time `teardown_sinks` runs, Arctis_Chat is empty and must not
/// overwrite that snapshot.
static CHAT_APPS_SAVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn parse_sink_inputs_json(json: &str) -> Vec<SinkInput> {
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str(json) else {
        return vec![];
    };
    items
        .iter()
        .filter_map(|i| {
            let index = u32::try_from(i["index"].as_u64()?).ok()?;
            let sink = u32::try_from(i["sink"].as_u64()?).ok()?;
            let props = &i["properties"];
            let app = props["application.name"].as_str().map(|name| ChatApp {
                name: name.to_owned(),
                binary: props["application.process.binary"]
                    .as_str()
                    .map(str::to_owned),
            });
            Some(SinkInput { index, sink, app })
        })
        .collect()
}

/// Same application: names equal, and binaries equal when both are known.
fn same_app(a: &ChatApp, b: &ChatApp) -> bool {
    a.name == b.name
        && match (&a.binary, &b.binary) {
            (Some(x), Some(y)) => x == y,
            _ => true,
        }
}

/// Indices of the sink-inputs outside `chat_idx` that belong to `apps`.
fn streams_to_restore(inputs: &[SinkInput], chat_idx: u32, apps: &[ChatApp]) -> Vec<u32> {
    inputs
        .iter()
        .filter(|i| i.sink != chat_idx)
        .filter(|i| {
            i.app
                .as_ref()
                .is_some_and(|a| apps.iter().any(|k| same_app(k, a)))
        })
        .map(|i| i.index)
        .collect()
}

async fn sink_index(name: &str) -> Option<u32> {
    let out = pactl(&["list", "short", "sinks"]).await.ok()?;
    out.lines().find_map(|l| {
        let mut cols = l.split('\t');
        let idx = cols.next()?;
        (cols.next()? == name).then(|| idx.parse().ok()).flatten()
    })
}

async fn list_sink_inputs() -> Vec<SinkInput> {
    match pactl(&["--format=json", "list", "sink-inputs"]).await {
        Ok(out) => parse_sink_inputs_json(&out),
        Err(e) => {
            warn!("audio: list sink-inputs: {e}");
            vec![]
        }
    }
}

/// Remember which applications currently play on Arctis_Chat.  The list is
/// replaced whenever Arctis_Chat exists (even if empty), so an app the user
/// moved away on purpose is not pushed back later.
async fn remember_chat_streams() {
    let Some(chat_idx) = sink_index(CHAT_SINK).await else {
        return;
    };
    let mut apps: Vec<ChatApp> = Vec::new();
    for app in list_sink_inputs()
        .await
        .into_iter()
        .filter(|i| i.sink == chat_idx)
        .filter_map(|i| i.app)
    {
        if !apps.contains(&app) {
            apps.push(app);
        }
    }
    info!("audio: remembering chat streams {apps:?}");
    *CHAT_APPS.lock().unwrap_or_else(|e| e.into_inner()) = apps;
}

/// Move the streams remembered by `remember_chat_streams` back to Arctis_Chat.
/// Call this after `setup_sinks`.
pub async fn restore_chat_streams() {
    CHAT_APPS_SAVED.store(false, std::sync::atomic::Ordering::SeqCst);
    let apps = CHAT_APPS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if apps.is_empty() {
        return;
    }
    let Some(chat_idx) = sink_index(CHAT_SINK).await else {
        return;
    };
    for idx in streams_to_restore(&list_sink_inputs().await, chat_idx, &apps) {
        if let Err(e) = pactl(&["move-sink-input", &idx.to_string(), CHAT_SINK]).await {
            warn!("audio: move-sink-input {idx} → {CHAT_SINK}: {e}");
        } else {
            info!("audio: restored sink-input {idx} → {CHAT_SINK}");
        }
    }
}

/// Move all sink inputs from both Arctis virtual sinks to `target_sink`.
/// Call this before `teardown_sinks` so active streams survive wireless disconnect.
pub async fn move_virtual_sink_inputs_to(target_sink: &str) {
    remember_chat_streams().await;
    CHAT_APPS_SAVED.store(true, std::sync::atomic::Ordering::SeqCst);
    for source in [MEDIA_SINK, CHAT_SINK] {
        move_sink_inputs_from(source, target_sink).await;
    }
}

/// Unload all modules created by `setup_sinks`.
pub async fn teardown_sinks(setup: AudioSetup) {
    // Skip if the streams were already saved (and moved away) by
    // `move_virtual_sink_inputs_to`; Arctis_Chat is empty by now.
    if !CHAT_APPS_SAVED.load(std::sync::atomic::Ordering::SeqCst) {
        remember_chat_streams().await;
    }
    for id in [
        setup.media_loopback,
        setup.chat_loopback,
        setup.media_null,
        setup.chat_null,
    ] {
        let id_str = id.to_string();
        if let Err(e) = pactl(&["unload-module", &id_str]).await {
            warn!("audio: unload-module {id}: {e}");
        }
    }
    info!("audio: virtual sinks removed");
}

// ── Audio source enumeration ──────────────────────────────────────────────────

/// A user-visible PipeWire/PulseAudio input source (microphone).
#[derive(Debug, Clone, Serialize)]
pub struct AudioSource {
    /// `name` — stable id, used as `source_id` in NC/VC/sidetone settings.
    pub id: String,
    /// `description` — human-readable label.
    pub name: String,
    /// True when this is the current PipeWire/PulseAudio default source.
    pub is_default: bool,
}

/// Parse `pactl -f json list sources` output into `AudioSource`s.
/// Skips monitor sources (`*.monitor`) and daemon-managed virtual sources
/// (`Arctis_*`) — clients pick a *physical* mic to feed NC/VC, not our own
/// output. Pure function so it can be unit-tested without a running PipeWire.
pub fn parse_audio_sources(json: &str, default_id: &str) -> Vec<AudioSource> {
    let Ok(sources) = serde_json::from_str::<serde_json::Value>(json) else {
        return vec![];
    };
    let Some(arr) = sources.as_array() else {
        return vec![];
    };
    arr.iter()
        .filter_map(|src| {
            let id = src["name"].as_str()?;
            if id.ends_with(".monitor") || id.starts_with("Arctis_") {
                return None;
            }
            let name = src["description"].as_str().unwrap_or(id);
            Some(AudioSource {
                id: id.to_owned(),
                name: name.to_owned(),
                is_default: id == default_id,
            })
        })
        .collect()
}

/// Verifies (and, if needed, forcibly corrects via `pactl move-source-output`)
/// that the most recent capture stream tagged `media.role == role` is
/// actually linked to `expected_target` (a numeric object index, from
/// [`resolve_source_numeric_id`]). Found live: WirePlumber's own
/// link-resolution can still land a stream on the wrong node — reproduced
/// with `rvc_live_chain.rs`'s `pw-record`, correct numeric `--target`,
/// dedicated `--media-role`, and no stale `module-stream-restore` entry —
/// even though `pactl move-source-output` right after setup reliably
/// corrects it and the correction *stays put* (confirmed live: still
/// correct, and real inference running, seconds later). The exact
/// WirePlumber-internal cause wasn't pinned down (the leading suspicion is
/// a race with other graph changes happening at the same time, e.g.
/// `mic_router` also touching a node moments later — hence the delay
/// before checking), so this is a pragmatic direct correction rather than
/// a fix at the protocol level. Best-effort: does nothing if no matching
/// stream is found or `pactl` itself fails.
// Takes ownership (`String` rather than `&str`) so it can be handed to
// `tokio::spawn` directly, running independently of (and outliving) its
// caller's own stack frame — see `rvc_live_chain.rs`'s call site.
pub async fn ensure_source_output_linked(role: &'static str, expected_target: String) {
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let Some((index, actual_source)) = find_source_output_by_role(role).await else {
        return;
    };
    if actual_source == expected_target {
        return;
    }
    warn!(
        "audio: source-output {index} (role={role}) linked to {actual_source}, \
         expected {expected_target} — correcting"
    );
    let _ = pactl(&["move-source-output", &index.to_string(), &expected_target]).await;
}

async fn find_source_output_by_role(role: &str) -> Option<(u32, String)> {
    let json = pactl(&["-f", "json", "list", "source-outputs"])
        .await
        .ok()?;
    parse_source_output_by_role(&json, role)
}

/// Pure parse half of [`find_source_output_by_role`], so it's testable
/// without a running PipeWire.
fn parse_source_output_by_role(json: &str, role: &str) -> Option<(u32, String)> {
    let entries: serde_json::Value = serde_json::from_str(json).ok()?;
    for entry in entries.as_array()? {
        if entry["properties"]["media.role"].as_str() != Some(role) {
            continue;
        }
        let index = entry["index"].as_u64()? as u32;
        let source = entry["source"].as_u64()?.to_string();
        return Some((index, source));
    }
    None
}

/// Enumerate all physical PipeWire input sources, flagging the current default.
/// Returns an empty list if `pactl` is unavailable or returns an error.
pub async fn list_audio_sources() -> Vec<AudioSource> {
    let default_id = pactl(&["get-default-source"]).await.unwrap_or_default();
    match pactl(&["-f", "json", "list", "sources"]).await {
        Ok(json) => parse_audio_sources(&json, &default_id),
        Err(e) => {
            warn!("audio: list sources failed: {e}");
            vec![]
        }
    }
}

/// Resolves a source's stable `node.name` to its *current* numeric object
/// index/serial. `pw-record --target <name>` was found live to sometimes
/// mis-resolve to an entirely different node — reproduced consistently on
/// the real dev machine: `--target
/// alsa_input.usb-SteelSeries_Arctis_Nova_Pro_Wireless-00.mono-fallback`
/// (the real physical mic, correctly set as the stream's own
/// `target.object` property) actually linked to `Arctis_Manager_Mic`
/// instead — silently, no error, capturing that node's own real output
/// instead of the physical mic (which, once `Arctis_Manager_Mic` was
/// re-pointed at the RVC chain's own output by `mic_router`, meant the
/// live chain was reading back its own — silent — output: a second,
/// differently-shaped feedback loop from the one already fixed via the
/// GUI source-picker, this one at the PipeWire link-resolution level
/// rather than the source-selection level). Passing the numeric index via
/// `--target` instead was confirmed to resolve reliably. `None` if `name`
/// isn't currently found — callers fall back to the name (today's
/// behavior) rather than failing outright.
pub async fn resolve_source_numeric_id(name: &str) -> Option<u32> {
    let json = pactl(&["-f", "json", "list", "sources"]).await.ok()?;
    parse_source_numeric_id(&json, name)
}

/// Pure parse half of [`resolve_source_numeric_id`], so it's testable
/// without a running PipeWire — same node-name lookup convention as
/// `mic_router.rs::parse_existing_module` (`properties.node.name`, falling
/// back to the top-level `name` field for older `pactl` JSON shapes).
fn parse_source_numeric_id(json: &str, name: &str) -> Option<u32> {
    let sources: serde_json::Value = serde_json::from_str(json).ok()?;
    for source in sources.as_array()? {
        let node_name = source["properties"]["node.name"]
            .as_str()
            .or_else(|| source["name"].as_str());
        if node_name != Some(name) {
            continue;
        }
        return source["index"].as_u64().map(|i| i as u32);
    }
    None
}

/// Find the physical Arctis microphone source (not a virtual/monitor source).
/// Retries a few times because the audio device may appear slightly after HID.
pub async fn find_physical_source() -> Option<String> {
    for attempt in 0..5u8 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        if let Some(name) = try_find_physical_source().await {
            return Some(name);
        }
    }
    None
}

async fn try_find_physical_source() -> Option<String> {
    let json = pactl(&["-f", "json", "list", "sources"]).await.ok()?;
    let sources: serde_json::Value = serde_json::from_str(&json).ok()?;
    for src in sources.as_array()? {
        let name = src["name"].as_str().unwrap_or("");
        // Skip monitor sources (they end in .monitor) and our virtual sources.
        if name.ends_with(".monitor") || name.starts_with("Arctis_") {
            continue;
        }
        let vid = src["properties"]["device.vendor.id"].as_str().unwrap_or("");
        if vid == STEELSERIES_VID {
            return Some(name.to_owned());
        }
    }
    None
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_all_zero_chatmix_report_is_ignored() {
        assert!(!is_chatmix_reading(0, 0));
        assert!(is_chatmix_reading(100, 0));
        assert!(is_chatmix_reading(0, 100));
        assert!(is_chatmix_reading(100, 100));
    }

    fn app(name: &str, bin: Option<&str>) -> ChatApp {
        ChatApp {
            name: name.into(),
            binary: bin.map(Into::into),
        }
    }

    fn sink(name: &str, vid: &str, channel_map: &str) -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "channel_map": channel_map,
            "properties": {"device.vendor.id": vid},
        })
    }

    #[test]
    fn pick_physical_sink_prefers_stereo_over_mono_chat() {
        let sinks = serde_json::json!([
            sink(
                "alsa_output.pci.hdmi-stereo",
                "0x10de",
                "front-left,front-right"
            ),
            sink(MEDIA_SINK, "", "front-left,front-right"),
            sink(
                "alsa_output.usb-SteelSeries_Arctis_Pro_Wireless-00.mono-chat",
                STEELSERIES_VID,
                "mono"
            ),
            sink(
                "alsa_output.usb-SteelSeries_Arctis_Pro_Wireless-00.stereo-game",
                STEELSERIES_VID,
                "front-left,front-right"
            ),
        ]);
        assert_eq!(
            pick_physical_sink(&sinks).as_deref(),
            Some("alsa_output.usb-SteelSeries_Arctis_Pro_Wireless-00.stereo-game")
        );
    }

    #[test]
    fn pick_physical_sink_keeps_first_on_tie_and_ignores_others() {
        let sinks = serde_json::json!([
            sink(
                "alsa_output.pci.analog-stereo",
                "0x8086",
                "front-left,front-right"
            ),
            sink("arctis_a", STEELSERIES_VID, "front-left,front-right"),
            sink("arctis_b", STEELSERIES_VID, "front-left,front-right"),
        ]);
        assert_eq!(pick_physical_sink(&sinks).as_deref(), Some("arctis_a"));
        assert_eq!(pick_physical_sink(&serde_json::json!([])), None);
    }

    #[test]
    fn pick_physical_sink_accepts_a_single_sink_without_channel_map() {
        let sinks = serde_json::json!([{
            "name": "arctis_a",
            "properties": {"device.vendor.id": STEELSERIES_VID},
        }]);
        assert_eq!(pick_physical_sink(&sinks).as_deref(), Some("arctis_a"));
    }

    #[test]
    fn parse_sink_input_owners_json_skips_streams_without_module() {
        let json = r#"[
            {"index": 7, "owner_module": 536870917},
            {"index": 8, "owner_module": "536870919"},
            {"index": 9}
        ]"#;
        assert_eq!(
            parse_sink_input_owners_json(json),
            vec![(7, 536870917), (8, 536870919)]
        );
    }

    #[test]
    fn parse_sink_inputs_json_reads_index_sink_and_app() {
        let json = r#"[
            {"index": 12, "sink": 3, "properties": {"application.name": "vesktop", "application.process.binary": "vesktop"}},
            {"index": 13, "sink": 4, "properties": {}},
            {"index": "bad", "sink": 4, "properties": {}}
        ]"#;
        assert_eq!(
            parse_sink_inputs_json(json),
            vec![
                SinkInput {
                    index: 12,
                    sink: 3,
                    app: Some(app("vesktop", Some("vesktop")))
                },
                SinkInput {
                    index: 13,
                    sink: 4,
                    app: None
                },
            ]
        );
    }

    #[test]
    fn parse_sink_inputs_json_tolerates_garbage() {
        assert!(parse_sink_inputs_json("not json").is_empty());
    }

    #[test]
    fn loopback_sink_input_matches_owner_module() {
        let inputs = [(7, 100), (8, 200)];
        assert_eq!(loopback_sink_input(&inputs, 200), Some(8));
        assert_eq!(loopback_sink_input(&inputs, 300), None);
    }

    #[test]
    fn same_app_requires_matching_binary_when_known() {
        assert!(same_app(
            &app("Chromium", Some("chrome")),
            &app("Chromium", Some("chrome"))
        ));
        assert!(!same_app(
            &app("Chromium", Some("chrome")),
            &app("Chromium", Some("other"))
        ));
        assert!(same_app(
            &app("Chromium", None),
            &app("Chromium", Some("chrome"))
        ));
        assert!(!same_app(&app("a", None), &app("b", None)));
    }

    #[test]
    fn streams_to_restore_skips_chat_sink_and_other_apps() {
        let inputs = vec![
            SinkInput {
                index: 1,
                sink: 5,
                app: Some(app("vesktop", None)),
            },
            SinkInput {
                index: 2,
                sink: 9,
                app: Some(app("vesktop", None)),
            },
            SinkInput {
                index: 3,
                sink: 9,
                app: Some(app("spotify", None)),
            },
            SinkInput {
                index: 4,
                sink: 9,
                app: None,
            },
        ];
        assert_eq!(
            streams_to_restore(&inputs, 5, &[app("vesktop", None)]),
            vec![2]
        );
        assert!(streams_to_restore(&inputs, 5, &[]).is_empty());
    }

    #[test]
    fn audio_error_display() {
        assert!(!AudioError::PhysicalSinkNotFound.to_string().is_empty());
        assert!(!AudioError::Pactl("oops".into()).to_string().is_empty());
    }

    #[test]
    fn parse_audio_sinks_skips_virtual_and_extracts_fields() {
        // Simulates a PipeWire env where top-level "name" is the nick (not the ALSA path).
        let json = r#"[
            {"name": "Arctis Media",  "properties": {"node.name": "Arctis_Media",  "node.nick": "Arctis Media"}},
            {"name": "Arctis Chat",   "properties": {"node.name": "Arctis_Chat",   "node.nick": "Arctis Chat"}},
            {"name": "Arctis Nova Pro Wireless", "properties": {
                "node.name": "alsa_output.usb-SteelSeries-00",
                "node.nick": "Arctis Nova"
            }}
        ]"#;
        let sinks = parse_audio_sinks(json);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].id, "alsa_output.usb-SteelSeries-00");
        assert_eq!(sinks[0].name, "Arctis Nova");
    }

    #[test]
    fn parse_audio_sinks_skips_all_arctis_prefix_virtual_sinks() {
        let json = r#"[
            {"name": "Arctis_Media",            "properties": {"node.name": "Arctis_Media"}},
            {"name": "Arctis_Chat",             "properties": {"node.name": "Arctis_Chat"}},
            {"name": "Arctis_Media_EQ_internal","properties": {"node.name": "Arctis_Media_EQ_internal"}},
            {"name": "good",                    "properties": {"node.name": "alsa_output.pci-0000_0d_00.4", "node.nick": "HD Audio"}}
        ]"#;
        let sinks = parse_audio_sinks(json);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].id, "alsa_output.pci-0000_0d_00.4");
        assert_eq!(sinks[0].name, "HD Audio");
    }

    #[test]
    fn parse_audio_sinks_uses_node_name_property_as_stable_id() {
        // When top-level "name" is the nick (some PipeWire configs), node.name must be used.
        let json = r#"[{"name": "ALC1220 Digital", "properties": {
            "node.name": "alsa_output.pci-0000_0d_00.4.iec958-stereo",
            "node.nick": "ALC1220 Digital"
        }}]"#;
        let sinks = parse_audio_sinks(json);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].id, "alsa_output.pci-0000_0d_00.4.iec958-stereo");
        assert_eq!(sinks[0].name, "ALC1220 Digital");
    }

    #[test]
    fn parse_audio_sinks_falls_back_to_top_name_when_node_name_absent() {
        let json = r#"[{"name": "alsa_output.usb-foo", "properties": {}}]"#;
        let sinks = parse_audio_sinks(json);
        assert_eq!(sinks.len(), 1);
        assert_eq!(sinks[0].id, "alsa_output.usb-foo");
        assert_eq!(sinks[0].name, "alsa_output.usb-foo");
    }

    #[test]
    fn parse_audio_sinks_returns_empty_on_bad_json() {
        assert!(parse_audio_sinks("not json").is_empty());
        assert!(parse_audio_sinks("null").is_empty());
    }

    // ── Audio source enumeration ────────────────────────────────────────────

    const SOURCES_JSON: &str = r#"[
        {"name": "alsa_input.usb-SteelSeries_Arctis_Nova_Pro_Wireless-00.mono-fallback", "description": "Arctis Nova Pro Wireless Mono"},
        {"name": "alsa_output.pci-0000_0d_00.4.iec958-stereo.monitor", "description": "Monitor of Starship/Matisse HD Audio Controller"},
        {"name": "Arctis_NC_Mic", "description": "Arctis Manager NC Mic (internal)"},
        {"name": "alsa_input.pci-0000_0d_00.4.analog-stereo", "description": "Starship/Matisse HD Audio Controller Stereo analogico"}
    ]"#;

    #[test]
    fn parse_audio_sources_skips_monitor_and_virtual_sources() {
        let sources = parse_audio_sources(SOURCES_JSON, "");
        assert_eq!(sources.len(), 2);
        assert!(sources.iter().all(|s| !s.id.ends_with(".monitor")));
        assert!(sources.iter().all(|s| !s.id.starts_with("Arctis_")));
    }

    #[test]
    fn parse_audio_sources_uses_top_level_name_and_description() {
        let sources = parse_audio_sources(SOURCES_JSON, "");
        let steelseries = sources
            .iter()
            .find(|s| {
                s.id == "alsa_input.usb-SteelSeries_Arctis_Nova_Pro_Wireless-00.mono-fallback"
            })
            .expect("SteelSeries source must survive filtering");
        assert_eq!(steelseries.name, "Arctis Nova Pro Wireless Mono");
    }

    #[test]
    fn parse_audio_sources_flags_the_default_source() {
        let sources = parse_audio_sources(
            SOURCES_JSON,
            "alsa_input.usb-SteelSeries_Arctis_Nova_Pro_Wireless-00.mono-fallback",
        );
        let steelseries = sources
            .iter()
            .find(|s| {
                s.id == "alsa_input.usb-SteelSeries_Arctis_Nova_Pro_Wireless-00.mono-fallback"
            })
            .unwrap();
        let other = sources
            .iter()
            .find(|s| s.id == "alsa_input.pci-0000_0d_00.4.analog-stereo")
            .unwrap();
        assert!(steelseries.is_default);
        assert!(!other.is_default);
    }

    #[test]
    fn parse_audio_sources_returns_empty_on_bad_json() {
        assert!(parse_audio_sources("not json", "").is_empty());
        assert!(parse_audio_sources("null", "").is_empty());
    }

    // ── parse_source_numeric_id ─────────────────────────────────────────

    #[test]
    fn parse_source_numeric_id_matches_top_level_name() {
        let json = r#"[{"index": 63188186, "name": "alsa_input.usb-foo.mono-fallback"}]"#;
        assert_eq!(
            parse_source_numeric_id(json, "alsa_input.usb-foo.mono-fallback"),
            Some(63188186)
        );
    }

    #[test]
    fn parse_source_numeric_id_matches_properties_node_name() {
        let json = r#"[{"index": 42, "properties": {"node.name": "alsa_input.usb-foo"}}]"#;
        assert_eq!(
            parse_source_numeric_id(json, "alsa_input.usb-foo"),
            Some(42)
        );
    }

    #[test]
    fn parse_source_numeric_id_none_when_absent() {
        let json = r#"[{"index": 1, "name": "something_else"}]"#;
        assert_eq!(parse_source_numeric_id(json, "not_there"), None);
    }

    #[test]
    fn parse_source_numeric_id_none_on_bad_json() {
        assert_eq!(parse_source_numeric_id("not json", "x"), None);
    }

    // ── parse_source_output_by_role ─────────────────────────────────────

    #[test]
    fn parse_source_output_by_role_matches_and_reads_source() {
        let json = r#"[{"index": 42, "source": 63188186,
            "properties": {"media.role": "production"}}]"#;
        assert_eq!(
            parse_source_output_by_role(json, "production"),
            Some((42, "63188186".to_owned()))
        );
    }

    #[test]
    fn parse_source_output_by_role_none_when_role_absent() {
        let json = r#"[{"index": 1, "source": 2,
            "properties": {"media.role": "music"}}]"#;
        assert_eq!(parse_source_output_by_role(json, "production"), None);
    }

    #[test]
    fn parse_source_output_by_role_none_on_bad_json() {
        assert_eq!(parse_source_output_by_role("not json", "production"), None);
    }
}
