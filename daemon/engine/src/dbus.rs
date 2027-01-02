// D-Bus service: three interfaces matching the v2 bus API, all on bus name
// `name.giacomofurlan.ArctisManager.Next`.  State is shared with device tasks
// via `Arc<Mutex<AppState>>`.

use std::collections::HashMap;
use std::sync::Arc;

use crate::state::SignalEvent as SE;
use device_config::codec::FieldValue;
use device_config::{DeviceConfig, FieldDef, FieldOrRef, FieldType, StructDef};
use serde_json::{Map, Value as JsonValue};
use tokio::sync::{broadcast, Mutex};
use tracing::{error, info, warn};
use zbus::object_server::SignalEmitter;
use zbus::{connection, interface};

use crate::audio::AudioSetup;
use crate::device_persistence;
use crate::eq::preset::{list_presets, load_preset, preset_path, save_preset, EqPreset};
use crate::eq::settings::{load_eq_settings, save_eq_settings, Channel};
use crate::eq_manager::{self as eq_manager, EqRuntime};
use crate::general_settings::GeneralSettings;
use crate::state::{AppState, DeviceCommand, SignalEvent};
use crate::vc_calibration::CalibrationSession;
use crate::vc_ladspa_chain::VcLadspaRuntime;

// ── D-Bus constants ───────────────────────────────────────────────────────────

const BUS_NAME: &str = "name.giacomofurlan.ArctisManager.Next";
const STATUS_PATH: &str = "/name/giacomofurlan/ArctisManager/Next/Status";
const SETTINGS_PATH: &str = "/name/giacomofurlan/ArctisManager/Next/Settings";
const CONFIG_PATH: &str = "/name/giacomofurlan/ArctisManager/Next/Config";
const EQ_PATH: &str = "/name/giacomofurlan/ArctisManager/Next/EQ";
const NC_PATH: &str = "/name/giacomofurlan/ArctisManager/Next/NC";
const VC_PATH: &str = "/name/giacomofurlan/ArctisManager/Next/VC";

/// Serialises `value` to JSON, falling back to `fallback` (typically `"{}"` or
/// `"[]"`) on failure. D-Bus methods return plain strings, not `Result`, so
/// every JSON-returning method needs this fallback — serialisation of our own
/// types practically never fails, but a panic-free string is still required.
fn to_json_or<T: serde::Serialize>(value: &T, fallback: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| fallback.to_string())
}

/// Spawns a fire-and-forget background task following the shape shared by
/// `InstallExportDeps`, `DownloadBaseModels` and `InstallCudnn`: emit
/// `progress`, run `fut`, then emit `on_complete(json)` where `json` is
/// `{"success": true, "message": success_message}` or `{"success": false,
/// "message": "<error>"}`.
fn spawn_progress_task<Fut, E>(
    signal_tx: broadcast::Sender<SignalEvent>,
    progress: SignalEvent,
    fut: Fut,
    success_message: &'static str,
    on_complete: fn(String) -> SignalEvent,
) where
    Fut: std::future::Future<Output = Result<(), E>> + Send + 'static,
    E: std::fmt::Display,
{
    tokio::spawn(async move {
        let _ = signal_tx.send(progress);
        let json = match fut.await {
            Ok(()) => serde_json::json!({
                "success": true,
                "message": success_message,
            })
            .to_string(),
            Err(e) => serde_json::json!({
                "success": false,
                "message": e.to_string(),
            })
            .to_string(),
        };
        let _ = signal_tx.send(on_complete(json));
    });
}

// ── Status interface ──────────────────────────────────────────────────────────

struct StatusInterface {
    state: Arc<Mutex<AppState>>,
}

#[interface(name = "name.giacomofurlan.ArctisManager.Next.Status")]
impl StatusInterface {
    async fn get_status(&self) -> String {
        let state = self.state.lock().await;
        build_status_json(&state)
    }

    async fn get_current_device(&self) -> String {
        let state = self.state.lock().await;
        if let Some(entry) = state.primary_device() {
            serde_json::json!({
                "pid": entry.pid,
                "name": entry.name,
                "capabilities": entry.capabilities,
            })
            .to_string()
        } else {
            "null".to_string()
        }
    }

    #[zbus(signal)]
    async fn status_changed(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_connected(
        emitter: &SignalEmitter<'_>,
        product_id: u16,
        name: &str,
        capabilities: Vec<String>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_disconnected(emitter: &SignalEmitter<'_>, product_id: u16) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn device_firmware_update_mode(
        emitter: &SignalEmitter<'_>,
        product_id: u16,
        name: &str,
    ) -> zbus::Result<()>;
}

// ── Settings interface ────────────────────────────────────────────────────────

struct SettingsInterface {
    state: Arc<Mutex<AppState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
    settings_base_dir: std::path::PathBuf,
    audio_shared: Arc<Mutex<Option<AudioSetup>>>,
    visibility_shared: Arc<Mutex<Option<crate::sink_visibility::LeaseGuard>>>,
}

#[interface(name = "name.giacomofurlan.ArctisManager.Next.Settings")]
impl SettingsInterface {
    async fn get_settings(&self) -> String {
        let state = self.state.lock().await;
        build_settings_json(&state)
    }

    async fn set_setting(&self, setting: &str, value: &str) -> bool {
        // General settings are persisted to disk and do not require a connected device.
        if GeneralSettings::is_general_field(setting) {
            let (ok, path) = {
                let mut state = self.state.lock().await;
                let ok = state.general_settings.set_field(setting, value);
                (ok, state.general_settings_path.clone())
            };
            if !ok {
                warn!("SetSetting: could not apply general field '{setting}' = '{value}'");
                return false;
            }
            if let Err(e) = {
                let state = self.state.lock().await;
                state.general_settings.save_to_file(&path)
            } {
                warn!("SetSetting: failed to persist general settings: {e}");
            }
            let json = {
                let s = self.state.lock().await;
                build_settings_json(&s)
            };
            let _ = self.signal_tx.send(SE::SettingsChanged { json });

            // React immediately rather than waiting for the next connect/
            // disconnect event, so toggling this while a device is already
            // connected takes effect right away.
            if setting == "hide_physical_sink" {
                if value == "true" {
                    if let Some(sink) = self.audio_shared.lock().await.as_ref() {
                        crate::maybe_start_hiding(
                            &self.state,
                            &self.visibility_shared,
                            sink.physical_sink.clone(),
                        )
                        .await;
                    }
                } else if let Some(refresher) = self.visibility_shared.lock().await.take() {
                    refresher.stop().await;
                }
            }

            return true;
        }

        // Device settings require a connected device and a matching API.
        let (api_name, field_value) = {
            let state = self.state.lock().await;
            let Some(entry) = state.primary_device().filter(|e| !e.status.is_empty()) else {
                return false;
            };
            let Some(api) = find_api_for_field(&entry.config, setting) else {
                warn!("SetSetting: no API writes field '{setting}'");
                return false;
            };
            let fv = match parse_setting_value(&entry.config, &api, setting, value) {
                Some(fv) => fv,
                None => {
                    warn!("SetSetting: could not parse value '{value}' for '{setting}'");
                    return false;
                }
            };
            (api, fv)
        };

        let sent = {
            let state = self.state.lock().await;
            let Some(entry) = state.primary_device().filter(|e| !e.status.is_empty()) else {
                return false;
            };
            // For multi-field structs, populate sibling fields from current status.
            let values = build_write_values(
                &entry.config,
                &api_name,
                setting,
                field_value,
                &entry.status,
            );
            entry
                .cmd_tx
                .send(DeviceCommand::WriteApi { api_name, values })
                .await
                .is_ok()
        };

        if sent {
            let json_val: serde_json::Value =
                serde_json::from_str(value).unwrap_or(serde_json::Value::Null);

            // Persist the written value: load existing overrides, update, save.
            let (vid, pid) = {
                let s = self.state.lock().await;
                if let Some(entry) = s.primary_device().filter(|e| !e.status.is_empty()) {
                    (entry.vid, entry.pid)
                } else {
                    (0, 0)
                }
            };
            if vid != 0 || pid != 0 {
                let file_path =
                    device_persistence::settings_file_path(&self.settings_base_dir, vid, pid);
                let mut overrides = device_persistence::load_device_settings(&file_path);
                overrides.insert(setting.to_string(), json_val.clone());
                if let Err(e) = device_persistence::save_device_settings(&file_path, &overrides) {
                    warn!("SetSetting: failed to persist device settings: {e}");
                }
            }

            // Optimistic update: reflect the new value in the status map so that
            // the SettingsChanged signal carries the new value rather than the
            // stale one from the last sync read.  This prevents the GUI from
            // reverting the widget to the old value on receipt of SettingsChanged.
            {
                let mut s = self.state.lock().await;
                if let Some(entry) = s.primary_device_mut() {
                    let slot = entry
                        .status
                        .entry(setting.to_string())
                        .or_insert_with(|| serde_json::json!({"value": null, "type": null}));
                    if let Some(v) = slot.get_mut("value") {
                        *v = json_val;
                    }
                }
            }

            let json = {
                let s = self.state.lock().await;
                build_settings_json(&s)
            };
            let _ = self.signal_tx.send(SE::SettingsChanged { json });
        }

        sent
    }

    /// Fires a one-shot command api (`action: true` in the device YAML,
    /// e.g. Arctis 7+'s `pairing_mode`, Nova Elite/Nova Pro Omni/Nova 7
    /// Gen2's `restore_factory_default`) — unlike `SetSetting`, nothing is
    /// persisted to disk or reflected back into `status`/`SettingsChanged`,
    /// since an action has no state to remember or restore on the next
    /// connect. `args_json` is a JSON object of non-constant field
    /// overrides (`{}`/empty string for an action that takes none, e.g.
    /// `{"mode": 1}` for `pairing_mode`). Returns `false` if no device is
    /// connected, `action_name` isn't a known action, or `args_json` is
    /// malformed.
    async fn trigger_action(&self, action_name: &str, args_json: &str) -> bool {
        let (cmd_tx, values) = {
            let state = self.state.lock().await;
            let Some(entry) = state.primary_device().filter(|e| !e.status.is_empty()) else {
                return false;
            };
            let Some(values) = resolve_action_write(&entry.config, action_name, args_json) else {
                warn!("TriggerAction: '{action_name}' is not a known action, or args_json is malformed");
                return false;
            };
            (entry.cmd_tx.clone(), values)
        };
        cmd_tx
            .send(DeviceCommand::WriteApi {
                api_name: action_name.to_string(),
                values,
            })
            .await
            .is_ok()
    }

    async fn get_version(&self) -> String {
        env!("LAM_VERSION").to_string()
    }

    async fn get_list_options(&self, list_name: &str) -> String {
        match list_name {
            "pulse_audio_devices" => {
                let sinks = crate::audio::list_audio_sinks().await;
                to_json_or(&sinks, "[]")
            }
            "pulse_audio_sources" => {
                let sources = crate::audio::list_audio_sources().await;
                to_json_or(&sources, "[]")
            }
            _ => "[]".to_string(),
        }
    }

    #[zbus(signal)]
    async fn settings_changed(emitter: &SignalEmitter<'_>, settings_json: &str)
        -> zbus::Result<()>;
}

// ── EQ interface ──────────────────────────────────────────────────────────────

struct EqInterface {
    state: Arc<Mutex<AppState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
    settings_base_dir: std::path::PathBuf,
    eq_runtime: Arc<Mutex<EqRuntime>>,
    audio_shared: Arc<Mutex<Option<AudioSetup>>>,
    focus_backend: crate::focus_monitor::FocusBackend,
}

#[interface(name = "name.giacomofurlan.ArctisManager.Next.EQ")]
impl EqInterface {
    /// Returns EQ capabilities of the connected device.
    /// JSON: `{"has_hw_eq": bool, "hw_band_mode": "fixed_10"|"parametric_10"|"fixed_5"|null}`.
    async fn get_eq_capabilities(&self) -> String {
        use crate::eq::preset::BandMode;
        use crate::eq::resample;
        let ladspa_available = crate::eq::ladspa::check_plugin_available().await;
        let state = self.state.lock().await;
        let (has_hw_eq, hw_band_mode): (bool, Option<&str>) = state
            .devices
            .values()
            .find_map(|entry| {
                let apis = entry.config.apis.as_ref()?;
                if apis.contains_key("custom_eq") {
                    Some((true, Some("fixed_10")))
                } else {
                    None
                }
            })
            .unwrap_or((false, None));
        let hw_freqs: Vec<f32> = if has_hw_eq {
            resample::hw_freqs_for_mode(BandMode::Fixed10).to_vec()
        } else {
            vec![]
        };
        let fb = &self.focus_backend;
        serde_json::to_string(&serde_json::json!({
            "ladspa_available": ladspa_available,
            "has_hw_eq": has_hw_eq,
            "hw_band_mode": hw_band_mode,
            "hw_freqs": hw_freqs,
            "hw_override_backend": crate::focus_monitor::backend_id(fb),
            "hw_override_unsupported_reason": crate::focus_monitor::unsupported_reason(fb),
        }))
        .unwrap_or_else(|_| r#"{"ladspa_available":false,"has_hw_eq":false,"hw_band_mode":null,"hw_freqs":[],"hw_override_backend":"unsupported","hw_override_unsupported_reason":null}"#.to_string())
    }

    /// Resample a named software EQ preset to the hardware custom EQ slot and activate it.
    /// Returns an empty string on success, or an error message on failure.
    async fn apply_hw_preset(&self, preset_name: String) -> zbus::fdo::Result<String> {
        use crate::eq::resample;
        use crate::state::DeviceCommand;

        let preset = load_preset(&preset_path(&self.settings_base_dir, &preset_name))
            .map_err(zbus::fdo::Error::Failed)?;

        let cmd_tx = {
            let state = self.state.lock().await;
            let entry = state
                .devices
                .values()
                .find(|e| {
                    e.config
                        .apis
                        .as_ref()
                        .map(|a| a.contains_key("custom_eq"))
                        .unwrap_or(false)
                })
                .ok_or_else(|| {
                    zbus::fdo::Error::Failed("no device with hardware EQ connected".into())
                })?;
            entry.cmd_tx.clone()
        };

        let gains = resample::resample(&preset, &resample::FIXED_10_HZ, (-10.0, 10.0));

        let eq_values: HashMap<String, FieldValue> = (1..=10)
            .map(|i| (format!("gain{i}"), FieldValue::F32(gains[i - 1])))
            .collect();
        cmd_tx
            .send(DeviceCommand::WriteApi {
                api_name: "custom_eq".into(),
                values: eq_values,
            })
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        let mut preset_values = HashMap::new();
        preset_values.insert("eq_preset".to_string(), FieldValue::U8(4));
        cmd_tx
            .send(DeviceCommand::WriteApi {
                api_name: "selected_eq_preset".into(),
                values: preset_values,
            })
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;

        // Persist eq_preset=4 (custom slot) and emit SettingsChanged so the Device
        // tab QComboBox reflects the custom slot without requiring a tab re-visit.
        let (vid, pid) = {
            let s = self.state.lock().await;
            s.primary_device().map(|e| (e.vid, e.pid)).unwrap_or((0, 0))
        };
        if vid != 0 || pid != 0 {
            let file_path =
                device_persistence::settings_file_path(&self.settings_base_dir, vid, pid);
            let mut overrides = device_persistence::load_device_settings(&file_path);
            overrides.insert("eq_preset".to_string(), serde_json::json!(4u8));
            if let Err(e) = device_persistence::save_device_settings(&file_path, &overrides) {
                warn!("apply_hw_preset: failed to persist eq_preset: {e}");
            }
        }
        {
            let mut s = self.state.lock().await;
            if let Some(entry) = s.primary_device_mut() {
                let slot = entry
                    .status
                    .entry("eq_preset".to_string())
                    .or_insert_with(|| serde_json::json!({"value": null, "type": null}));
                if let Some(v) = slot.get_mut("value") {
                    *v = serde_json::json!(4u8);
                }
            }
        }
        let json = {
            let s = self.state.lock().await;
            build_settings_json(&s)
        };
        let _ = self.signal_tx.send(SE::SettingsChanged { json });

        Ok(String::new())
    }

    /// Persists `eq_preset = slot` to device settings on disk, updates in-memory
    /// status, and emits `SettingsChanged` so the GUI updates the active-preset label.
    async fn persist_eq_preset_slot(&self, slot: u8) {
        let (vid, pid) = {
            let s = self.state.lock().await;
            s.primary_device().map(|e| (e.vid, e.pid)).unwrap_or((0, 0))
        };
        if vid != 0 || pid != 0 {
            let file_path =
                device_persistence::settings_file_path(&self.settings_base_dir, vid, pid);
            let mut overrides = device_persistence::load_device_settings(&file_path);
            overrides.insert("eq_preset".to_string(), serde_json::json!(slot));
            if let Err(e) = device_persistence::save_device_settings(&file_path, &overrides) {
                warn!("eq: failed to persist eq_preset slot {slot}: {e}");
            }
        }
        {
            let mut s = self.state.lock().await;
            if let Some(entry) = s.primary_device_mut() {
                let field = entry
                    .status
                    .entry("eq_preset".to_string())
                    .or_insert_with(|| serde_json::json!({"value": null, "type": null}));
                if let Some(v) = field.get_mut("value") {
                    *v = serde_json::json!(slot);
                }
            }
        }
        let json = {
            let s = self.state.lock().await;
            build_settings_json(&s)
        };
        let _ = self.signal_tx.send(SE::SettingsChanged { json });
    }

    /// Returns the full EQ settings JSON (both channels).
    async fn get_eq_settings(&self) -> String {
        let settings = load_eq_settings(&self.settings_base_dir);
        to_json_or(&settings, "{}")
    }

    /// Set a single EQ field on a channel.
    ///
    /// `channel`: `"media"` or `"chat"`.
    /// `key`: `"enabled"`, `"backend"`, `"band_mode"`, or `"preset"`.
    /// `value`: JSON-encoded value.
    async fn set_eq_setting(&self, channel: &str, key: &str, value: &str) -> bool {
        let Some(channel) = Channel::parse(channel) else {
            return false;
        };
        let mut settings = load_eq_settings(&self.settings_base_dir);
        let ch = channel.settings_mut(&mut settings);

        let ok = match key {
            "enabled" => serde_json::from_str(value).map(|v| ch.enabled = v).is_ok(),
            "backend" => serde_json::from_str(value).map(|v| ch.backend = v).is_ok(),
            "band_mode" => serde_json::from_str(value)
                .map(|v| ch.band_mode = v)
                .is_ok(),
            "preset" => serde_json::from_str(value).map(|v| ch.preset = v).is_ok(),
            "app_overrides" => {
                use crate::eq::settings::AppOverride;
                match serde_json::from_str::<Vec<AppOverride>>(value) {
                    Ok(overrides) => {
                        ch.app_overrides = overrides;
                        true
                    }
                    Err(_) => {
                        warn!("SetEQSetting: invalid app_overrides JSON");
                        false
                    }
                }
            }
            _ => false,
        };

        if !ok {
            return false;
        }

        if let Err(e) = save_eq_settings(&self.settings_base_dir, &settings) {
            warn!("SetEQSetting: failed to persist: {e}");
        }

        self.apply_or_disable_channel(channel, &settings).await;

        let json = serde_json::to_string(&settings).unwrap_or_default();
        let _ = self.signal_tx.send(SignalEvent::EQChanged { json });
        true
    }

    /// Atomically replace all settings for one channel and apply once.
    ///
    /// `channel`: `"media"` or `"chat"`.
    /// `json`: full `ChannelEqSettings` object (enabled, backend, band_mode, preset, app_overrides).
    async fn set_eq_channel_settings(&self, channel: &str, json: &str) -> bool {
        let Some(channel) = Channel::parse(channel) else {
            return false;
        };
        let ch_settings: crate::eq::settings::ChannelEqSettings = match serde_json::from_str(json) {
            Ok(s) => s,
            Err(e) => {
                warn!("SetEqChannelSettings: invalid JSON: {e}");
                return false;
            }
        };

        let mut settings = load_eq_settings(&self.settings_base_dir);
        *channel.settings_mut(&mut settings) = ch_settings;

        if let Err(e) = save_eq_settings(&self.settings_base_dir, &settings) {
            warn!("SetEqChannelSettings: failed to persist: {e}");
        }

        self.apply_or_disable_channel(channel, &settings).await;

        let json = serde_json::to_string(&settings).unwrap_or_default();
        let _ = self.signal_tx.send(SignalEvent::EQChanged { json });
        true
    }

    /// Returns a JSON array of preset summaries: `[{"name": "...", "band_mode": "..."}]`.
    async fn list_presets(&self) -> String {
        let presets = list_presets(&self.settings_base_dir);
        let summaries: Vec<serde_json::Value> = presets
            .iter()
            .map(|p| serde_json::json!({"name": p.name, "band_mode": p.band_mode}))
            .collect();
        to_json_or(&summaries, "[]")
    }

    /// Returns the full preset JSON for `name`, or `{}` if not found.
    async fn get_preset(&self, name: &str) -> String {
        let path = preset_path(&self.settings_base_dir, name);
        match load_preset(&path) {
            Ok(p) => to_json_or(&p, "{}"),
            Err(_) => "{}".to_string(),
        }
    }

    /// Save (or overwrite) a preset from JSON.  Returns `true` on success.
    async fn save_preset(&self, preset_json: &str) -> bool {
        let preset: EqPreset = match serde_json::from_str(preset_json) {
            Ok(p) => p,
            Err(e) => {
                warn!("SavePreset: invalid JSON: {e}");
                return false;
            }
        };
        if let Err(e) = preset.validate() {
            warn!("SavePreset: invalid preset: {e}");
            return false;
        }
        match save_preset(&self.settings_base_dir, &preset) {
            Ok(()) => true,
            Err(e) => {
                warn!("SavePreset: save failed: {e}");
                false
            }
        }
    }

    /// Delete a preset by name.  Returns `true` if the file was removed.
    async fn delete_preset(&self, name: &str) -> bool {
        let path = preset_path(&self.settings_base_dir, name);
        match std::fs::remove_file(&path) {
            Ok(()) => true,
            Err(e) => {
                warn!("DeletePreset: {e}");
                false
            }
        }
    }

    /// Returns JSON array of currently active PulseAudio clients.
    /// Each entry: `{"name": "...", "pid": <u32>}`.
    async fn get_running_streams(&self) -> String {
        running_streams_json().await
    }

    /// Returns JSON array of installed Steam games.
    /// Each entry: `{"app_id": <u32>, "name": "..."}`.
    async fn get_steam_games(&self) -> String {
        steam_games_json()
    }

    #[zbus(signal)]
    async fn eq_changed(emitter: &SignalEmitter<'_>, settings_json: &str) -> zbus::Result<()>;
}

// ── EQ helpers ────────────────────────────────────────────────────────────────

impl EqInterface {
    /// Applies `channel`'s current settings (or tears the EQ pipeline down when
    /// disabled), persisting the hardware preset slot on a successful HW apply.
    ///
    /// Not part of the `#[interface]` block above: `zbus`'s macro turns every
    /// method there into a D-Bus method and requires `zvariant::Type` on all
    /// parameters, which the internal `Channel` enum does not implement.
    async fn apply_or_disable_channel(
        &self,
        channel: Channel,
        settings: &crate::eq::settings::EqSettings,
    ) {
        let ch_settings = channel.settings(settings).clone();
        let hw_ctx = {
            let st = self.state.lock().await;
            eq_manager::build_hw_eq_context(&st)
        };
        if ch_settings.enabled {
            let outcome = eq_manager::apply_channel_eq(
                &ch_settings,
                channel,
                &self.settings_base_dir,
                &self.audio_shared,
                &self.eq_runtime,
                hw_ctx.as_ref(),
            )
            .await;
            if let eq_manager::EqApplyOutcome::HwSlot(slot) = outcome {
                self.persist_eq_preset_slot(slot).await;
            }
        } else {
            eq_manager::disable_channel_eq(
                channel,
                &self.audio_shared,
                &self.eq_runtime,
                hw_ctx.as_ref(),
            )
            .await;
        }
    }
}

fn is_system_stream(name: &str) -> bool {
    name.starts_with("pipewire")
        || name.starts_with("PulseAudio")
        || name.starts_with("WirePlumber")
        || matches!(
            name,
            "uresourced"
                | "kwin_wayland"
                | "KWin"
                | "libcanberra"
                | "xdg-desktop-portal"
                | "pactl"
                | "pulseaudio"
        )
}

async fn running_streams_json() -> String {
    let out = tokio::process::Command::new("pactl")
        .args(["-f", "json", "list", "clients"])
        .output()
        .await;
    let Ok(out) = out else {
        return "[]".to_string();
    };
    if !out.status.success() {
        return "[]".to_string();
    }
    let Ok(clients) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return "[]".to_string();
    };
    let Some(arr) = clients.as_array() else {
        return "[]".to_string();
    };
    let result: Vec<serde_json::Value> = arr
        .iter()
        .filter_map(|c| {
            let name = c["properties"]["application.name"].as_str()?.to_owned();
            if is_system_stream(&name) {
                return None;
            }
            let pid = c["properties"]["application.process.id"]
                .as_str()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            Some(serde_json::json!({"name": name, "pid": pid}))
        })
        .collect();
    to_json_or(&result, "[]")
}

fn steam_games_json() -> String {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let Some(home) = home else {
        return "[]".to_string();
    };
    let steamapps = home.join(".steam/steam/steamapps");
    let Ok(entries) = std::fs::read_dir(&steamapps) else {
        return "[]".to_string();
    };
    let mut games: Vec<serde_json::Value> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "acf") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        // Parse minimal VDF: look for "appid" and "name" lines.
        let app_id: Option<u32> = content
            .lines()
            .find(|l| l.trim_start().starts_with(r#""appid""#))
            .and_then(|l| l.split('"').nth(3))
            .and_then(|s| s.parse().ok());
        let name: Option<&str> = content
            .lines()
            .find(|l| l.trim_start().starts_with(r#""name""#))
            .and_then(|l| l.split('"').nth(3));
        if let (Some(id), Some(n)) = (app_id, name) {
            games.push(serde_json::json!({"app_id": id, "name": n}));
        }
    }
    games.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    to_json_or(&games, "[]")
}

// ── Config interface ──────────────────────────────────────────────────────────

struct ConfigInterface {
    state: Arc<Mutex<AppState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
}

#[interface(name = "name.giacomofurlan.ArctisManager.Next.Config")]
impl ConfigInterface {
    async fn reload_configs(&self) -> bool {
        let dirs = {
            let state = self.state.lock().await;
            state.config_dirs.clone()
        };
        let dir_refs: Vec<&std::path::Path> =
            dirs.iter().map(std::path::PathBuf::as_path).collect();
        let new_configs = crate::load_configs_from_dirs(&dir_refs);
        let json = {
            let mut state = self.state.lock().await;
            state.configs = new_configs;
            build_settings_json(&state)
        };
        let _ = self.signal_tx.send(SE::SettingsChanged { json });
        true
    }

    /// JSON report of the SteelSeries hidraw nodes and whether each is
    /// supported (see `diagnostics::build_report`). Read-only.
    async fn get_diagnostics(&self) -> String {
        let configs = self.state.lock().await.configs.clone();
        let nodes = tokio::task::spawn_blocking(|| {
            lam_hidraw_helper::scan::scan(std::path::Path::new("/sys"))
        })
        .await
        .unwrap_or_default();
        to_json_or(&crate::diagnostics::build_report(&nodes, &configs), "{}")
    }
}

// ── NC interface ──────────────────────────────────────────────────────────────

use crate::mic_router::MicRouterState;
use crate::nc_config::NcConfig;
use crate::nc_manager::NcRuntime;

fn nc_config_path(base: &std::path::Path) -> std::path::PathBuf {
    base.join("nc_config.json")
}

fn load_nc_config(base: &std::path::Path) -> NcConfig {
    std::fs::read_to_string(nc_config_path(base))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_nc_config(base: &std::path::Path, cfg: &NcConfig) -> bool {
    let path = nc_config_path(base);
    let Ok(json) = serde_json::to_string_pretty(cfg) else {
        return false;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, json).is_ok()
}

/// Apply `cfg` to the LADSPA/RNNoise chain and route `mic_router`
/// accordingly — the part of `SetNCSettings` that isn't JSON
/// parsing/persistence/signaling, so it's also callable from
/// [`autostart_nc_and_vc`] at daemon startup.
async fn apply_and_route_nc(
    cfg: &NcConfig,
    nc_runtime: &Arc<Mutex<NcRuntime>>,
    mic_router: &Arc<Mutex<MicRouterState>>,
) {
    let output_source = {
        let mut rt = nc_runtime.lock().await;
        crate::nc_manager::apply_nc(cfg, &mut rt).await
    };
    let mut mr = mic_router.lock().await;
    let source = output_source.map(str::to_owned);
    crate::mic_router::set_nc_source(&mut mr, source).await;
}

struct NcInterface {
    settings_base_dir: std::path::PathBuf,
    signal_tx: broadcast::Sender<SignalEvent>,
    nc_runtime: Arc<Mutex<NcRuntime>>,
    mic_router: Arc<Mutex<MicRouterState>>,
}

#[interface(name = "name.giacomofurlan.ArctisManager.Next.NC")]
impl NcInterface {
    #[zbus(name = "GetNCCapabilities")]
    async fn get_nc_capabilities(&self) -> String {
        let rnnoise = crate::nc_manager::rnnoise_plugin().is_some();
        let swh = crate::nc_manager::swh_available();
        serde_json::json!({
            "rnnoise_available": rnnoise,
            "swh_available": swh,
        })
        .to_string()
    }

    #[zbus(name = "GetNCSettings")]
    async fn get_nc_settings(&self) -> String {
        let cfg = load_nc_config(&self.settings_base_dir);
        to_json_or(&cfg, "{}")
    }

    #[zbus(name = "SetNCSettings")]
    async fn set_nc_settings(&self, json: &str) -> bool {
        let cfg: NcConfig = match serde_json::from_str(json) {
            Ok(c) => c,
            Err(e) => {
                warn!("SetNcSettings: invalid JSON: {e}");
                return false;
            }
        };

        // Unlike VC, NC has no autostart/session-only tri-state: any preset
        // other than "off" is always active, so it's persisted as-is and
        // always re-applied on daemon startup (see `autostart_nc_and_vc`).
        if !save_nc_config(&self.settings_base_dir, &cfg) {
            warn!("SetNcSettings: failed to persist config");
        }

        apply_and_route_nc(&cfg, &self.nc_runtime, &self.mic_router).await;

        let out_json = to_json_or(&cfg, "{}");
        let _ = self.signal_tx.send(SE::NCChanged { json: out_json });
        true
    }

    #[zbus(signal)]
    async fn nc_changed(emitter: &SignalEmitter<'_>, config_json: &str) -> zbus::Result<()>;
}

// ── VC interface ──────────────────────────────────────────────────────────────
//
// Covers everything server-side: the LADSPA effect chain, local model
// management, HuggingFace search/download, base model download, calibration
// (recording + rendering, [E10-S6b]), and — since [E10-S8] — the live RVC
// chain (`GetRVCMetrics`/`SetRVCLiveParams`, real mic-in/speaker-out audio
// via `rvc_live_chain.rs`). GPU detection/dependency install
// (`DetectGPU`/`InstallAIDeps`) are still not exposed here — see
// `vc_onnxruntime_detect.rs`/`vc_export.rs`'s own detection-only methods
// below instead.

use crate::rvc_live_chain::RvcLiveRuntime;
use crate::vc_config::{VcLadspaConfig, VcSettings};

fn vc_config_path(base: &std::path::Path) -> std::path::PathBuf {
    base.join("vc_config.json")
}

fn load_vc_config(base: &std::path::Path) -> VcSettings {
    std::fs::read_to_string(vc_config_path(base))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// `CalibrationStartRender`'s request body — see that method's doc comment.
#[derive(serde::Deserialize)]
#[serde(tag = "round", rename_all = "lowercase")]
enum CalibrationRenderRequest {
    Pitch {
        #[serde(default)]
        anchor: f32,
        #[serde(default)]
        refine: bool,
    },
    Dynamics {
        #[serde(default)]
        pitch_offset: Option<f32>,
        #[serde(default)]
        refine_params: Option<crate::vc_rvc_config::RvcParams>,
    },
}

impl Default for CalibrationRenderRequest {
    fn default() -> Self {
        Self::Dynamics {
            pitch_offset: None,
            refine_params: None,
        }
    }
}

/// Spawns the background task that runs `export_onnx.py` on `pth_path` and
/// reports `ExportProgress`/`ExportComplete` — shared by `EnsureModelExported`
/// and `DownloadHFModel`'s post-download auto-export. Callers are
/// responsible for having already confirmed the export dependencies are
/// available (`vc_export::detect_export_deps`) — this function itself never
/// prompts for or performs a dependency install, so it can be called
/// silently right after a download completes without surprising the user
/// with an install prompt they didn't ask for; `EnsureModelExported` is the
/// one place that *does* surface `needs_deps` for the GUI to act on.
fn spawn_export_task(
    signal_tx: broadcast::Sender<SignalEvent>,
    pth_path: std::path::PathBuf,
    name: String,
) {
    tokio::spawn(async move {
        let _ = signal_tx.send(SE::VCExportProgress {
            message: format!("Exporting {name} to ONNX..."),
        });
        let json = match crate::vc_export::run_export(&pth_path).await {
            Ok(onnx_path) => serde_json::json!({
                "success": true,
                "name": name,
                "message": format!("Exported {}.", onnx_path.display()),
            })
            .to_string(),
            Err(e) => serde_json::json!({
                "success": false,
                "name": name,
                "message": format!("Export of {name} failed: {e}"),
            })
            .to_string(),
        };
        let _ = signal_tx.send(SE::VCExportComplete { json });
    });
}

fn save_vc_config(base: &std::path::Path, cfg: &VcSettings) -> bool {
    let path = vc_config_path(base);
    let Ok(json) = serde_json::to_string_pretty(cfg) else {
        return false;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, json).is_ok()
}

struct VcInterface {
    settings_base_dir: std::path::PathBuf,
    signal_tx: broadcast::Sender<SignalEvent>,
    vc_runtime: Arc<Mutex<VcLadspaRuntime>>,
    rvc_live: Arc<Mutex<RvcLiveRuntime>>,
    mic_router: Arc<Mutex<MicRouterState>>,
    calibration: Arc<Mutex<CalibrationSession>>,
}

#[interface(name = "name.giacomofurlan.ArctisManager.Next.VC")]
impl VcInterface {
    /// Shape matches the legacy Python service's `GetVCCapabilities` (minus
    /// `sources`, which the GUI already populates itself via `pulsectl` —
    /// same as it does for NC — independently of this call) so
    /// `vc_widget.py`'s existing `.get(key, default)`-defended handler needs
    /// no changes: the model dropdown is populated from `rvc.models` here,
    /// not from a separate `GetRVCModels` call, on the widget's initial show.
    #[zbus(name = "GetVCCapabilities")]
    async fn get_vc_capabilities(&self) -> String {
        let ladspa = crate::vc_ladspa_chain::capabilities();
        let base_models_dir = crate::vc_base_models::base_models_dir(&self.settings_base_dir);
        let (rmvpe, contentvec) = crate::vc_base_models::base_models_status(&base_models_dir);
        let models = crate::vc_models::list_models(&self.settings_base_dir);
        let models_folder = crate::vc_models::models_dir(&self.settings_base_dir);

        // `available` gates whether the RVC panel shows as usable at all —
        // tied specifically to a working `libonnxruntime.so` being found
        // (what actually lets the [E10-S6a] engine run), not to base model
        // downloads (tracked separately via `base_models` below) or a
        // GPU-accelerated one being found specifically: a CPU-only install
        // is still a real, usable backend, just a slower one — this was
        // hardcoded `false` before [E10-S7] gave the daemon a real way to
        // check, which silently made the panel always claim "no compatible
        // AI backend found" even when a perfectly usable CPU backend was
        // already installed.
        let vendor = crate::vc_onnxruntime_detect::detect_gpu_vendor();
        let onnxruntime = crate::vc_onnxruntime_detect::find_onnxruntime_dylib(vendor);
        let available = onnxruntime.is_some();
        let backends: Vec<&str> = onnxruntime
            .as_ref()
            .map(|(_, cap)| vec![cap.display_name()])
            .unwrap_or_default();
        // Surfaced here too (not just `DetectOnnxRuntime`'s manually-opened
        // install dialog) so a CUDA-capable-but-cuDNN-less system doesn't
        // silently report `available: true` and then hard-fail at the
        // first real live/calibration session — see `rvc_live_chain.rs`'s
        // module doc and `cudnn_missing`'s own doc comment.
        let cudnn_missing = crate::vc_onnxruntime_detect::cudnn_missing(onnxruntime.as_ref());

        serde_json::json!({
            "ladspa": ladspa,
            "rvc": {
                "available": available,
                "backends": backends,
                "gpu_vendor": vendor.display_name(),
                "base_models": { "rmvpe": rmvpe, "contentvec": contentvec },
                "models": models,
                "models_folder": models_folder.display().to_string(),
                "cudnn_missing": cudnn_missing,
                "cudnn_hint": crate::vc_onnxruntime_detect::cudnn_install_command().await,
            },
        })
        .to_string()
    }

    #[zbus(name = "GetVCSettings")]
    async fn get_vc_settings(&self) -> String {
        let cfg = load_vc_config(&self.settings_base_dir);
        to_json_or(&cfg, "{}")
    }

    /// `VcSettings::mode` (`"ladspa"` | `"rvc"`) and `enabled` are
    /// independent: a client that lets a user pick "AI Voice Changer" and
    /// enable it would otherwise silently run the unrelated LADSPA chain
    /// instead. Never actually activate LADSPA unless `mode` is `"ladspa"`
    /// — the server is the source of truth on what can run, not whatever a
    /// client happens to send. Symmetrically, the live RVC chain
    /// ([E10-S8]) only ever runs when `mode == "rvc"` — switching mode (or
    /// disabling) tears down whichever of the two was previously active.
    #[zbus(name = "SetVCSettings")]
    async fn set_vc_settings(&self, json: &str) -> bool {
        let cfg: VcSettings = match serde_json::from_str(json) {
            Ok(c) => c,
            Err(e) => {
                warn!("SetVCSettings: invalid JSON: {e}");
                return false;
            }
        };

        // Persist `enabled: false` whenever `autostart` is off — "on for
        // this session only" must not survive as "on" in the file a future
        // restart reads, or the GUI would keep showing it checked even
        // though nothing actually restarted it (this exact confusion is
        // why the tri-state control exists at all). The *live* apply below
        // still uses the real `cfg.ladspa.enabled` the client sent, and the
        // `VCChanged` signal below still echoes the real `cfg`, so this
        // session's own GUI reflects reality immediately — only what's
        // written to disk is sanitized.
        let mut persisted_cfg = cfg.clone();
        if !persisted_cfg.ladspa.autostart {
            persisted_cfg.ladspa.enabled = false;
        }
        if !save_vc_config(&self.settings_base_dir, &persisted_cfg) {
            warn!("SetVCSettings: failed to persist config");
        }

        apply_and_route_vc(
            &cfg,
            &self.settings_base_dir,
            &self.vc_runtime,
            &self.rvc_live,
            &self.mic_router,
            &self.signal_tx,
        )
        .await;

        let out_json = to_json_or(&cfg, "{}");
        let _ = self.signal_tx.send(SE::VCChanged { json: out_json });
        true
    }

    #[zbus(name = "GetRVCMetrics")]
    async fn get_rvc_metrics(&self) -> String {
        let rt = self.rvc_live.lock().await;
        to_json_or(&rt.metrics_snapshot(), "{}")
    }

    /// Live tuning update on the running RVC chain — no rebuild. Does NOT
    /// persist (matches the legacy Python `SetRVCLiveParams`'s own doc
    /// comment); the GUI persists converged values via `SetVCSettings` once
    /// an auto-tune session ends. `false` when no live chain is running.
    #[zbus(name = "SetRVCLiveParams")]
    async fn set_rvc_live_params(&self, params_json: &str) -> bool {
        let params: crate::vc_rvc_config::RvcParams = match serde_json::from_str(params_json) {
            Ok(p) => p,
            Err(e) => {
                warn!("SetRVCLiveParams: invalid JSON: {e}");
                return false;
            }
        };
        let rt = self.rvc_live.lock().await;
        rt.set_live_params(params)
    }

    #[zbus(signal)]
    async fn vc_changed(emitter: &SignalEmitter<'_>, settings_json: &str) -> zbus::Result<()>;

    // ── Local model management ──────────────────────────────────────────

    #[zbus(name = "GetRVCModels")]
    async fn get_rvc_models(&self) -> String {
        let models = crate::vc_models::list_models(&self.settings_base_dir);
        to_json_or(&models, "[]")
    }

    #[zbus(name = "DeleteRVCModel")]
    async fn delete_rvc_model(&self, name: &str) -> bool {
        crate::vc_models::delete_model(&self.settings_base_dir, name)
    }

    // ── Model export (.pth -> .onnx) ─────────────────────────────────────

    /// `{"available": bool, "install_command": "..."}` — the GUI shows
    /// `install_command` in a consent dialog before ever calling
    /// `InstallExportDeps`; see `vc_export.rs`'s module doc for why the
    /// daemon never installs this itself without being asked.
    #[zbus(name = "GetExportDepsStatus")]
    async fn get_export_deps_status(&self) -> String {
        let status = crate::vc_export::detect_export_deps().await;
        serde_json::json!({
            "available": status.available,
            "install_command": status.install_command,
        })
        .to_string()
    }

    /// Fire-and-forget: creates the slim per-user `ai_env` venv and installs
    /// `torch`/`numpy`/`onnx` (CPU wheels) into it — only ever called after
    /// the GUI has shown `GetExportDepsStatus`'s `install_command` and the
    /// user agreed to run it. Reports via `ExportDepsProgress`/
    /// `ExportDepsComplete`.
    #[zbus(name = "InstallExportDeps")]
    async fn install_export_deps(&self) {
        spawn_progress_task(
            self.signal_tx.clone(),
            SE::VCExportDepsProgress {
                message: "Installing export dependencies (torch, numpy, onnx)...".to_owned(),
            },
            crate::vc_export::install_export_deps(),
            "Export dependencies installed.",
            |json| SE::VCExportDepsComplete { json },
        );
    }

    #[zbus(signal)]
    async fn export_deps_progress(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn export_deps_complete(
        emitter: &SignalEmitter<'_>,
        result_json: &str,
    ) -> zbus::Result<()>;

    /// Ensures `name`'s local model has an exported `.onnx`, starting a
    /// background export if not — the GUI calls this right after a model
    /// download completes and whenever the model dropdown selection
    /// changes, so a user never has to run `export_onnx.py` by hand.
    /// Returns immediately with one of:
    /// `{"status":"exported"}` (nothing to do),
    /// `{"status":"exporting"}` (background task started — watch
    /// `ExportProgress`/`ExportComplete`),
    /// `{"status":"needs_deps","install_command":"..."}` (GUI should show
    /// the consent dialog, call `InstallExportDeps`, then retry this call
    /// after `ExportDepsComplete`), or
    /// `{"status":"error","message":"..."}` (model not found).
    #[zbus(name = "EnsureModelExported")]
    async fn ensure_model_exported(&self, name: &str) -> String {
        let Some(model) = crate::vc_models::find_model(&self.settings_base_dir, name) else {
            return serde_json::json!({"status": "error", "message": "model not found"})
                .to_string();
        };
        if model.onnx_path.is_some() {
            return serde_json::json!({"status": "exported"}).to_string();
        }

        let deps = crate::vc_export::detect_export_deps().await;
        if !deps.available {
            return serde_json::json!({
                "status": "needs_deps",
                "install_command": deps.install_command,
            })
            .to_string();
        }

        spawn_export_task(self.signal_tx.clone(), model.path, model.name);
        serde_json::json!({"status": "exporting"}).to_string()
    }

    #[zbus(signal)]
    async fn export_progress(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn export_complete(emitter: &SignalEmitter<'_>, result_json: &str) -> zbus::Result<()>;

    // ── HuggingFace ──────────────────────────────────────────────────────

    #[zbus(name = "GetHFToken")]
    async fn get_hf_token(&self) -> String {
        crate::vc_hf_client::get_token(&self.settings_base_dir).unwrap_or_default()
    }

    #[zbus(name = "SetHFToken")]
    async fn set_hf_token(&self, token: &str) -> bool {
        crate::vc_hf_client::set_token(&self.settings_base_dir, token).is_ok()
    }

    #[zbus(name = "SearchHFModels")]
    async fn search_hf_models(&self, query: &str, sort_by: &str) -> String {
        let token = crate::vc_hf_client::get_token(&self.settings_base_dir);
        match crate::vc_hf_client::search_models(query, sort_by, 20, token.as_deref()).await {
            Ok(models) => to_json_or(&models, "[]"),
            Err(e) => {
                warn!("SearchHFModels: {e}");
                "[]".to_string()
            }
        }
    }

    #[zbus(name = "ListRepoFiles")]
    async fn list_repo_files(&self, repo_id: &str) -> String {
        let token = crate::vc_hf_client::get_token(&self.settings_base_dir);
        match crate::vc_hf_client::list_repo_model_files(repo_id, token.as_deref()).await {
            Ok(files) => to_json_or(&files, "[]"),
            Err(e) => {
                warn!("ListRepoFiles({repo_id}): {e}");
                "[]".to_string()
            }
        }
    }

    /// Fire-and-forget: downloads in a background task, reporting via
    /// `DownloadProgress`/`DownloadComplete` signals (no byte-level progress
    /// yet — `vc_hf_client::download_model` does not stream progress today).
    /// A freshly-downloaded model is exported to `.onnx` automatically
    /// afterwards, *if* the export dependencies already happen to be
    /// available — see `spawn_export_task`'s doc comment for why this
    /// doesn't itself prompt for a dependency install (that only happens
    /// from `EnsureModelExported`, when the GUI actually needs the model).
    #[zbus(name = "DownloadHFModel")]
    async fn download_hf_model(&self, repo_id: &str, filename: &str) {
        let base = self.settings_base_dir.clone();
        let signal_tx = self.signal_tx.clone();
        let repo_id = repo_id.to_owned();
        let filename = filename.to_owned();
        tokio::spawn(async move {
            let _ = signal_tx.send(SE::VCDownloadProgress {
                message: format!("Downloading {filename}..."),
            });
            let token = crate::vc_hf_client::get_token(&base);
            let dest = crate::vc_models::models_dir(&base);
            let result =
                crate::vc_hf_client::download_model(&repo_id, &filename, &dest, token.as_deref())
                    .await;
            // Field names/shape match the legacy Python service's
            // DownloadComplete payload (`dbus_service.py::_run_download`) so
            // the existing GUI handler needs no changes: {success, message, name}.
            let json = match &result {
                Ok(outcome) => {
                    let joined = outcome.model_names.join(", ");
                    let message = if joined.is_empty() {
                        "Done.".to_string()
                    } else {
                        format!("Downloaded {joined}.")
                    };
                    serde_json::json!({
                        "success": true,
                        "message": message,
                        "name": outcome.model_names.first().cloned().unwrap_or_default(),
                    })
                    .to_string()
                }
                Err(e) => serde_json::json!({
                    "success": false,
                    "message": format!("Download of {filename} failed: {e}"),
                    "name": "",
                })
                .to_string(),
            };
            let _ = signal_tx.send(SE::VCDownloadComplete { json });

            if let Ok(outcome) = result {
                if crate::vc_export::detect_export_deps().await.available {
                    for name in outcome.model_names {
                        if let Some(model) = crate::vc_models::find_model(&base, &name) {
                            spawn_export_task(signal_tx.clone(), model.path, model.name);
                        }
                    }
                }
            }
        });
    }

    #[zbus(signal)]
    async fn download_progress(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn download_complete(emitter: &SignalEmitter<'_>, result_json: &str) -> zbus::Result<()>;

    // ── Base models (RMVPE / ContentVec) ────────────────────────────────

    #[zbus(name = "DownloadBaseModels")]
    async fn download_base_models(&self) {
        let models_dir = crate::vc_base_models::base_models_dir(&self.settings_base_dir);
        // Same {success, message} shape as the legacy service's `_run_base_download`.
        spawn_progress_task(
            self.signal_tx.clone(),
            SE::VCBaseModelProgress {
                message: "Downloading base models...".to_string(),
            },
            async move { crate::vc_base_models::download_base_models(&models_dir).await },
            "Base models downloaded successfully.",
            |json| SE::VCBaseModelComplete { json },
        );
    }

    #[zbus(signal)]
    async fn base_model_progress(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn base_model_complete(
        emitter: &SignalEmitter<'_>,
        result_json: &str,
    ) -> zbus::Result<()>;

    // ── Calibration ([E10-S6b]) ──────────────────────────────────────────

    /// Records from the same source the live VC chain would consume: NC's
    /// output when noise cancellation is active, else the configured VC
    /// source — the settings `source_id` alone can be stale (the live
    /// chain ignores it whenever the NC override is in effect). Matches the
    /// legacy Python service's `CalibrationStartRecording` exactly, down to
    /// the zero-argument signature (the GUI never had a source to pass —
    /// `vc_calibration_wizard.py` calls this with no parameters).
    #[zbus(name = "CalibrationStartRecording")]
    async fn calibration_start_recording(&self) -> bool {
        let nc_source = {
            let mr = self.mic_router.lock().await;
            mr.nc_source().map(str::to_owned)
        };
        let source = match nc_source {
            Some(s) if !s.is_empty() => s,
            _ => load_vc_config(&self.settings_base_dir).ladspa.source_id,
        };
        if source.is_empty() {
            warn!("CalibrationStartRecording: no source configured");
            return false;
        }
        let cache_base = crate::vc_calibration::user_cache_base_dir();
        let mut session = self.calibration.lock().await;
        session.record_start(&cache_base, &source).await
    }

    #[zbus(name = "CalibrationStopRecording")]
    async fn calibration_stop_recording(&self) -> String {
        let cache_base = crate::vc_calibration::user_cache_base_dir();
        let mut session = self.calibration.lock().await;
        session
            .record_stop(&cache_base)
            .await
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }

    /// Render a pitch pre-scan round or a dynamics round through the last
    /// recording, using the currently persisted RVC model + tuning
    /// (`RvcConfig`) as the base to vary from. `request_json` (empty string
    /// defaults to a first-pass dynamics round):
    /// `{"round":"pitch","anchor":0.0,"refine":false}` —
    /// `propose_pitch_variants`, dynamics held fixed at the persisted
    /// tuning; or `{"round":"dynamics","pitch_offset":12.0,"refine_params":null}`
    /// — `propose_variants`, pitch held fixed at `pitch_offset` (defaults to
    /// the persisted `rvc.pitch_offset`, e.g. the pitch round's pick).
    /// `refine_params` is the previously-chosen variant's params for a
    /// narrower refine pass, `null`/omitted for a first-pass.
    ///
    /// Each round renders into its own subdirectory (`calibration/pitch/`,
    /// `calibration/dynamics/`) rather than sharing one, since both rounds
    /// reuse the same `A`/`B`/`C`... labels for their `variant_<label>.wav`
    /// filenames — sharing a directory would let a dynamics-round render
    /// silently overwrite a pitch-round result the user might still go
    /// "back" to and re-listen to.
    #[zbus(name = "CalibrationStartRender")]
    async fn calibration_start_render(&self, request_json: &str) -> bool {
        let request: CalibrationRenderRequest = if request_json.is_empty() {
            CalibrationRenderRequest::default()
        } else {
            match serde_json::from_str(request_json) {
                Ok(r) => r,
                Err(e) => {
                    warn!("CalibrationStartRender: invalid JSON: {e}");
                    return false;
                }
            }
        };

        let cfg = load_vc_config(&self.settings_base_dir);
        if cfg.rvc.model.is_empty() {
            warn!("CalibrationStartRender: no RVC model selected");
            return false;
        }
        let Some(model) = crate::vc_models::find_model(&self.settings_base_dir, &cfg.rvc.model)
        else {
            warn!(
                "CalibrationStartRender: model {:?} not found",
                cfg.rvc.model
            );
            return false;
        };
        let Some(onnx_path) = model.onnx_path.clone() else {
            warn!(
                "CalibrationStartRender: model {:?} has no exported .onnx \
                 (run export_onnx.py on its .pth first)",
                model.name
            );
            return false;
        };
        let vendor = crate::vc_onnxruntime_detect::detect_gpu_vendor();
        let Some((dylib_path, _)) = crate::vc_onnxruntime_detect::find_onnxruntime_dylib(vendor)
        else {
            warn!("CalibrationStartRender: no onnxruntime library found");
            return false;
        };

        let snapshot = cfg.rvc.model_params.get(&model.name);
        let index_path = if cfg.rvc.params.index_rate > 0.0 {
            crate::vc_models::find_index_path(&model.path)
        } else {
            None
        };
        let base_models_dir = crate::vc_base_models::base_models_dir(&self.settings_base_dir);
        let cache_base = crate::vc_calibration::user_cache_base_dir();
        let calib_dir = crate::vc_calibration::calibration_dir(&cache_base);

        let (out_dir, variants): (
            std::path::PathBuf,
            Vec<crate::vc_calibration::RenderVariant>,
        ) = match request {
            CalibrationRenderRequest::Pitch { anchor, refine } => (
                calib_dir.join("pitch"),
                crate::vc_calibration::propose_pitch_variants(anchor, refine)
                    .into_iter()
                    .map(|(label, offset)| (label, cfg.rvc.params.clone(), offset))
                    .collect(),
            ),
            CalibrationRenderRequest::Dynamics {
                pitch_offset,
                refine_params,
            } => {
                let pitch = pitch_offset.unwrap_or(cfg.rvc.pitch_offset);
                (
                    calib_dir.join("dynamics"),
                    crate::vc_calibration::propose_variants(
                        &cfg.rvc.params,
                        refine_params.as_ref(),
                    )
                    .into_iter()
                    .map(|(label, params)| (label, params, pitch))
                    .collect(),
                )
            }
        };

        crate::vc_calibration::CalibrationSession::render_start(
            Arc::clone(&self.calibration),
            crate::vc_calibration::RenderModel {
                path: onnx_path,
                sample_rate_hint: snapshot.and_then(|s| s.sample_rate_override),
                index_path,
            },
            base_models_dir,
            dylib_path,
            out_dir,
            variants,
        )
        .await
    }

    #[zbus(name = "CalibrationGetStatus")]
    async fn calibration_get_status(&self) -> String {
        let session = self.calibration.lock().await;
        to_json_or(&session.status(), "{}")
    }

    // ── libonnxruntime install helper ([E10-S7]) ────────────────────────

    /// The GUI's "Install AI Dependencies" dialog calls this to render an
    /// incipit ("You need to install libonnxruntime for your graphics
    /// card: NVIDIA") plus the matching mini-tutorial. Detection only —
    /// never installs anything itself; see `vc_onnxruntime_detect.rs`'s
    /// module doc for the trust model.
    #[zbus(name = "GetOnnxRuntimeInstallInstructions")]
    async fn get_onnxruntime_install_instructions(&self) -> String {
        let vendor = crate::vc_onnxruntime_detect::detect_gpu_vendor();
        let distro = crate::vc_onnxruntime_detect::detect_distro_id();
        let pkg_mgr = crate::vc_onnxruntime_detect::detect_package_manager();
        let instructions =
            crate::vc_onnxruntime_detect::pick_tutorial(vendor, distro.as_deref(), pkg_mgr);
        serde_json::json!({
            "vendor": vendor.display_name(),
            "distro": distro,
            "instructions": instructions,
        })
        .to_string()
    }

    /// The "Verify" button: re-probes known install locations for a real
    /// `libonnxruntime.so` after the user has (supposedly) followed the
    /// tutorial. Only checks files exist and their provider siblings — it
    /// does not attempt to load anything (that needs an `ort` environment,
    /// which can only ever be initialised once per process, so trying
    /// multiple candidates that way from inside a live daemon isn't safe —
    /// see `vc_onnxruntime_detect::find_onnxruntime_dylib`'s doc comment).
    ///
    /// When the found library is CUDA-capable, also reports whether cuDNN
    /// is findable — `engine::init_runtime` self-heals the common "pip
    /// installed but not on the loader's search path" case, but a genuinely
    /// missing cuDNN still needs the same guided-install treatment
    /// `libonnxruntime` itself gets (see `cudnn_install_command`'s doc
    /// comment for why that's a single, CUDA-version-detected `pip`
    /// command rather than a per-distro tutorial set).
    #[zbus(name = "DetectOnnxRuntime")]
    async fn detect_onnxruntime(&self) -> String {
        let vendor = crate::vc_onnxruntime_detect::detect_gpu_vendor();
        let found = crate::vc_onnxruntime_detect::find_onnxruntime_dylib(vendor);
        serde_json::json!({
            "found": found.is_some(),
            "path": found.as_ref().map(|(p, _)| p.display().to_string()),
            "capability": found.as_ref().map(|(_, c)| c.display_name()),
            "accelerated": found.as_ref().is_some_and(|(_, c)| c.matches(vendor)),
            "cudnn_missing": crate::vc_onnxruntime_detect::cudnn_missing(found.as_ref()),
            "cudnn_hint": crate::vc_onnxruntime_detect::cudnn_install_command().await,
        })
        .to_string()
    }

    /// Fire-and-forget: re-detects the CUDA major version and runs `pip
    /// install --user nvidia-cudnn-cuXX` accordingly — only ever called
    /// after the GUI has shown that exact command (`cudnn_hint` from
    /// `GetVCCapabilities`/`DetectOnnxRuntime`) and the user agreed to run
    /// it. Reports via `CudnnInstallProgress`/`CudnnInstallComplete`.
    #[zbus(name = "InstallCudnn")]
    async fn install_cudnn(&self) {
        spawn_progress_task(
            self.signal_tx.clone(),
            SE::VCCudnnInstallProgress {
                message: "Installing cuDNN...".to_owned(),
            },
            crate::vc_onnxruntime_detect::install_cudnn(),
            "cuDNN installed.",
            |json| SE::VCCudnnInstallComplete { json },
        );
    }

    #[zbus(signal)]
    async fn cudnn_install_progress(emitter: &SignalEmitter<'_>, message: &str)
        -> zbus::Result<()>;

    #[zbus(signal)]
    async fn cudnn_install_complete(
        emitter: &SignalEmitter<'_>,
        result_json: &str,
    ) -> zbus::Result<()>;

    /// The live RVC chain failed — see `rvc_live_chain.rs`'s module doc and
    /// `apply_rvc`'s doc comment for what's covered (validation failures in
    /// `try_apply_rvc_live` and background setup failures in
    /// `run_live_loop` alike).
    #[zbus(signal)]
    async fn live_chain_error(emitter: &SignalEmitter<'_>, message: &str) -> zbus::Result<()>;
}

/// The VC settings last applied this session, including a session-only
/// "enabled" that was never persisted; re-applied if the audio server restarts.
static LAST_APPLIED_VC: std::sync::Mutex<Option<VcSettings>> = std::sync::Mutex::new(None);

/// Rebuilds the NC and VC chains and the `Arctis_Manager_Mic` source after the
/// audio server restarted: the filter-chain processes lost their server, and
/// the module ids this daemon holds are gone (and possibly reused), so they are
/// forgotten rather than unloaded.
pub async fn reapply_mic_chains_after_audio_restart(
    settings_base_dir: std::path::PathBuf,
    nc_runtime: Arc<Mutex<NcRuntime>>,
    vc_runtime: Arc<Mutex<VcLadspaRuntime>>,
    rvc_live: Arc<Mutex<RvcLiveRuntime>>,
    mic_router: Arc<Mutex<MicRouterState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
) {
    mic_router.lock().await.forget_server_modules();

    let nc_cfg = load_nc_config(&settings_base_dir);
    if nc_cfg.active() {
        info!("audio server restarted: rebuilding NC ({})", nc_cfg.preset);
        crate::nc_manager::teardown_nc(&mut *nc_runtime.lock().await).await;
        apply_and_route_nc(&nc_cfg, &nc_runtime, &mic_router).await;
    }

    let was_active = vc_runtime.lock().await.is_active() || rvc_live.lock().await.is_active();
    let last = LAST_APPLIED_VC.lock().unwrap().clone();
    if let (true, Some(vc_cfg)) = (was_active, last) {
        info!(
            "audio server restarted: rebuilding VC (mode={})",
            vc_cfg.mode
        );
        crate::vc_ladspa_chain::teardown_vc_ladspa(&mut *vc_runtime.lock().await).await;
        {
            let mut rt = rvc_live.lock().await;
            rt.forget_server_modules();
            crate::rvc_live_chain::teardown_rvc(&mut rt).await;
        }
        apply_and_route_vc(
            &vc_cfg,
            &settings_base_dir,
            &vc_runtime,
            &rvc_live,
            &mic_router,
            &signal_tx,
        )
        .await;
    }
}

/// Apply `cfg` (LADSPA and/or the live RVC chain, whichever `cfg.mode`
/// selects) and route `mic_router` accordingly — the part of
/// `SetVCSettings` that isn't JSON parsing/persistence/signaling, so it's
/// also callable from [`autostart_nc_and_vc`] at daemon startup.
#[allow(clippy::too_many_arguments)]
async fn apply_and_route_vc(
    cfg: &VcSettings,
    settings_base_dir: &std::path::Path,
    vc_runtime: &Arc<Mutex<VcLadspaRuntime>>,
    rvc_live: &Arc<Mutex<RvcLiveRuntime>>,
    mic_router: &Arc<Mutex<MicRouterState>>,
    signal_tx: &broadcast::Sender<SignalEvent>,
) {
    *LAST_APPLIED_VC.lock().unwrap() = Some(cfg.clone());
    let effective_ladspa = if cfg.mode == "ladspa" {
        cfg.ladspa.clone()
    } else {
        VcLadspaConfig {
            enabled: false,
            ..cfg.ladspa.clone()
        }
    };
    let ladspa_output_source = {
        let mut rt = vc_runtime.lock().await;
        crate::vc_ladspa_chain::apply_vc_ladspa(&effective_ladspa, &mut rt).await
    };

    let rvc_active = cfg.mode == "rvc" && cfg.ladspa.enabled;
    let rvc_output_source = if rvc_active {
        apply_rvc_live(cfg, settings_base_dir, mic_router, rvc_live, signal_tx).await
    } else {
        let mut rt = rvc_live.lock().await;
        crate::rvc_live_chain::teardown_rvc(&mut rt).await;
        None
    };

    let mut mr = mic_router.lock().await;
    let source = ladspa_output_source
        .or(rvc_output_source)
        .map(str::to_owned);
    crate::mic_router::set_vc_source(&mut mr, source).await;
}

/// Resolve `cfg.rvc.model` and (re)apply the live chain. Returns
/// [`crate::rvc_live_chain::RVC_MIC_SOURCE`] on success; on any resolution
/// failure (no model selected, model not found, not exported, no
/// onnxruntime), logs why and tears down whatever was previously running
/// rather than leaving a stale chain active under now-invalid settings.
async fn apply_rvc_live(
    cfg: &VcSettings,
    settings_base_dir: &std::path::Path,
    mic_router: &Arc<Mutex<MicRouterState>>,
    rvc_live: &Arc<Mutex<RvcLiveRuntime>>,
    signal_tx: &broadcast::Sender<SignalEvent>,
) -> Option<&'static str> {
    let result = try_apply_rvc_live(cfg, settings_base_dir, mic_router, rvc_live, signal_tx).await;
    if result.is_none() {
        let mut rt = rvc_live.lock().await;
        crate::rvc_live_chain::teardown_rvc(&mut rt).await;
    }
    result
}

/// Logs and sends `VCLiveChainError` — used for every `try_apply_rvc_live`
/// validation failure below, so a client sees *why* RVC didn't start even
/// when the cause is resolved before the background chain (and its own
/// error signal) ever gets a chance to run.
fn warn_live_error(signal_tx: &broadcast::Sender<SignalEvent>, message: String) {
    warn!("SetVCSettings: {message}");
    let _ = signal_tx.send(SE::VCLiveChainError { message });
}

async fn try_apply_rvc_live(
    cfg: &VcSettings,
    settings_base_dir: &std::path::Path,
    mic_router: &Arc<Mutex<MicRouterState>>,
    rvc_live: &Arc<Mutex<RvcLiveRuntime>>,
    signal_tx: &broadcast::Sender<SignalEvent>,
) -> Option<&'static str> {
    if cfg.rvc.model.is_empty() {
        warn_live_error(
            signal_tx,
            "RVC mode enabled but no model selected".to_owned(),
        );
        return None;
    }
    let model = crate::vc_models::find_model(settings_base_dir, &cfg.rvc.model).or_else(|| {
        warn_live_error(
            signal_tx,
            format!("RVC model {:?} not found", cfg.rvc.model),
        );
        None
    })?;
    let onnx_path = model.onnx_path.clone().or_else(|| {
        warn_live_error(
            signal_tx,
            format!(
                "RVC model {:?} has no exported .onnx (run export_onnx.py on its .pth first)",
                model.name
            ),
        );
        None
    })?;
    let vendor = crate::vc_onnxruntime_detect::detect_gpu_vendor();
    let (dylib_path, _) =
        crate::vc_onnxruntime_detect::find_onnxruntime_dylib(vendor).or_else(|| {
            warn_live_error(signal_tx, "no onnxruntime library found".to_owned());
            None
        })?;

    let snapshot = cfg.rvc.model_params.get(&model.name);
    let index_path = if cfg.rvc.params.index_rate > 0.0 {
        crate::vc_models::find_index_path(&model.path)
    } else {
        None
    };
    let base_models_dir = crate::vc_base_models::base_models_dir(settings_base_dir);

    let source_id = {
        let mr = mic_router.lock().await;
        mr.nc_source().map(str::to_owned)
    }
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| cfg.ladspa.source_id.clone());
    let source_id = if source_id.is_empty() {
        match crate::audio::find_physical_source().await {
            Some(s) => s,
            None => {
                warn_live_error(
                    signal_tx,
                    "no source_id configured and physical source not found".to_owned(),
                );
                return None;
            }
        }
    } else {
        source_id
    };

    let mut rt = rvc_live.lock().await;
    crate::rvc_live_chain::apply_rvc(
        &cfg.rvc,
        crate::rvc_live_chain::LiveModel {
            onnx_path,
            sample_rate_hint: snapshot.and_then(|s| s.sample_rate_override),
            index_path,
        },
        source_id,
        base_models_dir,
        dylib_path,
        &mut rt,
        signal_tx.clone(),
    )
    .await
}

/// Called once at daemon startup and on device (re)connect — re-applies
/// NC whenever its persisted preset is active, and VC if its persisted
/// config has `autostart: true`, mirroring the treatment device-hardware
/// settings already get (see the "re-applying N persisted setting(s)" log
/// line in `main.rs`) but that PipeWire-side NC/VC chains never had:
/// previously, a persisted `enabled: true` was only ever *acted on* by an
/// explicit `SetNCSettings`/`SetVCSettings` call, so it silently stopped
/// being true (in effect, if not in the GUI's checkbox) across every
/// daemon restart.
#[allow(clippy::too_many_arguments)]
/// Takes ownership of every argument (rather than the `&`-reference shape
/// the rest of this module uses) so it can be handed to `tokio::spawn`
/// directly from `main.rs` without an extra wrapping `async move` block.
pub async fn autostart_nc_and_vc(
    settings_base_dir: std::path::PathBuf,
    nc_runtime: Arc<Mutex<NcRuntime>>,
    vc_runtime: Arc<Mutex<VcLadspaRuntime>>,
    rvc_live: Arc<Mutex<RvcLiveRuntime>>,
    mic_router: Arc<Mutex<MicRouterState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
) {
    let nc_cfg = load_nc_config(&settings_base_dir);
    if nc_cfg.active() {
        info!(
            "autostart: re-applying persisted NC config ({})",
            nc_cfg.preset
        );
        apply_and_route_nc(&nc_cfg, &nc_runtime, &mic_router).await;
    }

    let vc_cfg = load_vc_config(&settings_base_dir);
    if vc_cfg.ladspa.autostart && vc_cfg.ladspa.enabled {
        info!(
            "autostart: re-applying persisted VC config (mode={})",
            vc_cfg.mode
        );
        apply_and_route_vc(
            &vc_cfg,
            &settings_base_dir,
            &vc_runtime,
            &rvc_live,
            &mic_router,
            &signal_tx,
        )
        .await;
    }
}

// ── Service startup ───────────────────────────────────────────────────────────

/// Register all interfaces on the session bus and spawn a background task that
/// forwards `SignalEvent`s from device tasks to D-Bus signals.
///
/// Returns the `Connection` so the caller can keep it alive.
// One parameter per piece of shared feature state passed in from `main`,
// same shape as the other per-feature runtimes already here (nc_runtime,
// mic_router) — a wrapper struct would just move the same list elsewhere.
#[allow(clippy::too_many_arguments)]
pub async fn start_dbus_service(
    state: Arc<Mutex<AppState>>,
    mut signal_rx: broadcast::Receiver<SignalEvent>,
    signal_tx: broadcast::Sender<SignalEvent>,
    settings_base_dir: std::path::PathBuf,
    audio_shared: Arc<Mutex<Option<AudioSetup>>>,
    visibility_shared: Arc<Mutex<Option<crate::sink_visibility::LeaseGuard>>>,
    nc_runtime: Arc<Mutex<NcRuntime>>,
    mic_router: Arc<Mutex<MicRouterState>>,
    vc_runtime: Arc<Mutex<VcLadspaRuntime>>,
    rvc_live: Arc<Mutex<RvcLiveRuntime>>,
    calibration: Arc<Mutex<CalibrationSession>>,
) -> zbus::Result<zbus::Connection> {
    let eq_runtime = EqRuntime::new();
    // Handles for the audio watchdog; the originals move into the interfaces.
    let (wd_nc, wd_vc, wd_rvc, wd_mic) = (
        Arc::clone(&nc_runtime),
        Arc::clone(&vc_runtime),
        Arc::clone(&rvc_live),
        Arc::clone(&mic_router),
    );
    let focus_backend = crate::focus_monitor::detect();

    // Clones for background monitors (spawned after conn is built).
    let monitor_audio = Arc::clone(&audio_shared);
    let monitor_eq_rt = Arc::clone(&eq_runtime);
    let monitor_base = settings_base_dir.clone();
    let monitor_state = Arc::clone(&state);
    let monitor_rx = signal_tx.subscribe();
    let focus_audio = Arc::clone(&audio_shared);
    let focus_eq_rt = Arc::clone(&eq_runtime);
    let focus_base = settings_base_dir.clone();
    let focus_state = Arc::clone(&state);
    let focus_rx = signal_tx.subscribe();

    let conn = connection::Builder::session()
        .name(BUS_NAME)
        .serve_at(
            STATUS_PATH,
            StatusInterface {
                state: Arc::clone(&state),
            },
        )
        .serve_at(
            SETTINGS_PATH,
            SettingsInterface {
                state: Arc::clone(&state),
                signal_tx: signal_tx.clone(),
                settings_base_dir: settings_base_dir.clone(),
                audio_shared: Arc::clone(&audio_shared),
                visibility_shared: Arc::clone(&visibility_shared),
            },
        )
        .serve_at(
            CONFIG_PATH,
            ConfigInterface {
                state: Arc::clone(&state),
                signal_tx: signal_tx.clone(),
            },
        )
        .serve_at(
            EQ_PATH,
            EqInterface {
                state: Arc::clone(&state),
                signal_tx: signal_tx.clone(),
                settings_base_dir: settings_base_dir.clone(),
                eq_runtime: Arc::clone(&eq_runtime),
                audio_shared,
                focus_backend: focus_backend.clone(),
            },
        )
        .serve_at(
            NC_PATH,
            NcInterface {
                settings_base_dir: settings_base_dir.clone(),
                signal_tx: signal_tx.clone(),
                nc_runtime,
                mic_router: Arc::clone(&mic_router),
            },
        )
        .serve_at(
            VC_PATH,
            VcInterface {
                settings_base_dir,
                signal_tx: signal_tx.clone(),
                vc_runtime,
                rvc_live,
                mic_router,
                calibration,
            },
        )
        .build()
        .await?;

    let status_emitter = SignalEmitter::new(&conn, STATUS_PATH)?.into_owned();
    let settings_emitter = SignalEmitter::new(&conn, SETTINGS_PATH)?.into_owned();
    let eq_emitter = SignalEmitter::new(&conn, EQ_PATH)?.into_owned();
    let vc_emitter = SignalEmitter::new(&conn, VC_PATH)?.into_owned();
    let nc_emitter = SignalEmitter::new(&conn, NC_PATH)?.into_owned();

    tokio::spawn(crate::audio_watchdog::run(crate::audio_watchdog::Shared {
        base_dir: monitor_base.clone(),
        audio: Arc::clone(&monitor_audio),
        eq_rt: Arc::clone(&monitor_eq_rt),
        app_state: Arc::clone(&monitor_state),
        nc_runtime: wd_nc,
        vc_runtime: wd_vc,
        rvc_live: wd_rvc,
        mic_router: wd_mic,
        signal_tx: signal_tx.clone(),
    }));
    tokio::spawn(crate::stream_monitor::run(
        monitor_base,
        monitor_audio,
        monitor_eq_rt,
        monitor_state,
        monitor_rx,
    ));
    tokio::spawn(crate::focus_monitor::run(
        focus_base,
        focus_audio,
        focus_eq_rt,
        focus_state,
        focus_rx,
    ));

    tokio::spawn(async move {
        loop {
            let event = match signal_rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("D-Bus signal emitter lagged, dropped {n} events");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };

            match event {
                SignalEvent::StatusChanged => {
                    let json = {
                        let s = state.lock().await;
                        build_status_json(&s)
                    };
                    if let Err(e) = StatusInterface::status_changed(&status_emitter, &json).await {
                        error!("StatusChanged signal failed: {e}");
                    }
                }
                SignalEvent::SettingsChanged { json } => {
                    if let Err(e) =
                        SettingsInterface::settings_changed(&settings_emitter, &json).await
                    {
                        error!("SettingsChanged signal failed: {e}");
                    }
                }
                SignalEvent::EQChanged { json } => {
                    if let Err(e) = EqInterface::eq_changed(&eq_emitter, &json).await {
                        error!("EQChanged signal failed: {e}");
                    }
                }
                SignalEvent::NCChanged { json } => {
                    if let Err(e) = NcInterface::nc_changed(&nc_emitter, &json).await {
                        error!("NCChanged signal failed: {e}");
                    }
                }
                SignalEvent::VCChanged { json } => {
                    if let Err(e) = VcInterface::vc_changed(&vc_emitter, &json).await {
                        error!("VCChanged signal failed: {e}");
                    }
                }
                SignalEvent::VCDownloadProgress { message } => {
                    if let Err(e) = VcInterface::download_progress(&vc_emitter, &message).await {
                        error!("VCDownloadProgress signal failed: {e}");
                    }
                }
                SignalEvent::VCDownloadComplete { json } => {
                    if let Err(e) = VcInterface::download_complete(&vc_emitter, &json).await {
                        error!("VCDownloadComplete signal failed: {e}");
                    }
                }
                SignalEvent::VCBaseModelProgress { message } => {
                    if let Err(e) = VcInterface::base_model_progress(&vc_emitter, &message).await {
                        error!("VCBaseModelProgress signal failed: {e}");
                    }
                }
                SignalEvent::VCBaseModelComplete { json } => {
                    if let Err(e) = VcInterface::base_model_complete(&vc_emitter, &json).await {
                        error!("VCBaseModelComplete signal failed: {e}");
                    }
                }
                SignalEvent::VCExportDepsProgress { message } => {
                    if let Err(e) = VcInterface::export_deps_progress(&vc_emitter, &message).await {
                        error!("VCExportDepsProgress signal failed: {e}");
                    }
                }
                SignalEvent::VCExportDepsComplete { json } => {
                    if let Err(e) = VcInterface::export_deps_complete(&vc_emitter, &json).await {
                        error!("VCExportDepsComplete signal failed: {e}");
                    }
                }
                SignalEvent::VCExportProgress { message } => {
                    if let Err(e) = VcInterface::export_progress(&vc_emitter, &message).await {
                        error!("VCExportProgress signal failed: {e}");
                    }
                }
                SignalEvent::VCExportComplete { json } => {
                    if let Err(e) = VcInterface::export_complete(&vc_emitter, &json).await {
                        error!("VCExportComplete signal failed: {e}");
                    }
                }
                SignalEvent::VCCudnnInstallProgress { message } => {
                    if let Err(e) = VcInterface::cudnn_install_progress(&vc_emitter, &message).await
                    {
                        error!("VCCudnnInstallProgress signal failed: {e}");
                    }
                }
                SignalEvent::VCCudnnInstallComplete { json } => {
                    if let Err(e) = VcInterface::cudnn_install_complete(&vc_emitter, &json).await {
                        error!("VCCudnnInstallComplete signal failed: {e}");
                    }
                }
                SignalEvent::VCLiveChainError { message } => {
                    if let Err(e) = VcInterface::live_chain_error(&vc_emitter, &message).await {
                        error!("VCLiveChainError signal failed: {e}");
                    }
                }
                SignalEvent::DeviceConnected {
                    pid,
                    name,
                    capabilities,
                } => {
                    // Push a SettingsChanged so the Device settings panel populates
                    // (device entry is already in state; status may be empty yet,
                    //  but the schema is available from config.apis).
                    let settings_json = {
                        let s = state.lock().await;
                        build_settings_json(&s)
                    };
                    if let Err(e) =
                        SettingsInterface::settings_changed(&settings_emitter, &settings_json).await
                    {
                        error!("SettingsChanged (on connect) signal failed: {e}");
                    }
                    if let Err(e) =
                        StatusInterface::device_connected(&status_emitter, pid, &name, capabilities)
                            .await
                    {
                        error!("DeviceConnected signal failed: {e}");
                    }
                }
                SignalEvent::DeviceDisconnected { pid } => {
                    // Device was removed from state before this event was sent, so
                    // build_status_json returns "{}" and build_settings_json returns
                    // general-only settings — both clear the GUI automatically.
                    let status_json = {
                        let s = state.lock().await;
                        build_status_json(&s)
                    };
                    if let Err(e) =
                        StatusInterface::status_changed(&status_emitter, &status_json).await
                    {
                        error!("StatusChanged (on disconnect) signal failed: {e}");
                    }
                    let settings_json = {
                        let s = state.lock().await;
                        build_settings_json(&s)
                    };
                    if let Err(e) =
                        SettingsInterface::settings_changed(&settings_emitter, &settings_json).await
                    {
                        error!("SettingsChanged (on disconnect) signal failed: {e}");
                    }
                    if let Err(e) = StatusInterface::device_disconnected(&status_emitter, pid).await
                    {
                        error!("DeviceDisconnected signal failed: {e}");
                    }
                }
                SignalEvent::DeviceFirmwareUpdateMode { pid, name } => {
                    if let Err(e) =
                        StatusInterface::device_firmware_update_mode(&status_emitter, pid, &name)
                            .await
                    {
                        error!("DeviceFirmwareUpdateMode signal failed: {e}");
                    }
                }
            }
        }
    });

    Ok(conn)
}

// ── JSON helpers ──────────────────────────────────────────────────────────────

fn build_status_json(state: &AppState) -> String {
    // Skip entries whose status map is empty: they are placeholder DeviceEntries
    // registered by a task that was aborted before device_init completed.
    let Some(primary) = state.primary_device().filter(|e| !e.status.is_empty()) else {
        return "{}".to_string();
    };

    let mut result = status_categories(primary);
    // Every other initialised device (in practice the GameBuds charging case
    // next to its dongle) adds its own categories, in path order. The primary
    // device wins a category name both define.
    let mut others: Vec<_> = state
        .devices
        .iter()
        .filter(|(_, e)| !std::ptr::eq(*e, primary) && !e.status.is_empty())
        .collect();
    others.sort_by_key(|(path, _)| *path);
    for (_, entry) in others {
        for (category, fields) in status_categories(entry) {
            result.entry(category).or_insert(fields);
        }
    }
    if result.is_empty() {
        return "{}".to_string();
    }
    to_json_or(&result, "{}")
}

/// One device's status fields grouped by its config's `representation`, or
/// all under "headset" when it defines none.
fn status_categories(entry: &crate::state::DeviceEntry) -> Map<String, JsonValue> {
    let mut result: Map<String, JsonValue> = Map::new();
    let Some(representation) = &entry.config.representation else {
        let fields: Map<String, JsonValue> = entry
            .status
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        result.insert("headset".to_string(), JsonValue::Object(fields));
        return result;
    };
    for (category, field_names) in representation {
        let mut cat_map: Map<String, JsonValue> = Map::new();
        for field_name in field_names {
            if let Some(val) = entry.status.get(field_name) {
                cat_map.insert(field_name.clone(), val.clone());
            }
        }
        if !cat_map.is_empty() {
            result.insert(category.clone(), JsonValue::Object(cat_map));
        }
    }
    result
}

/// Whether a writable api is an ordinary user-facing setting. Internal flags,
/// init commands and EQ presets/bands have their own handling (EQ has a
/// dedicated pipeline), so they are never surfaced from a schema default —
/// only when a real status value exists for them.
fn is_user_setting_api(api_name: &str) -> bool {
    const INTERNAL: &[&str] = &[
        "set_sonar_present",
        "software_chatmix_status",
        "av6x02_init",
    ];
    !(INTERNAL.contains(&api_name)
        || api_name.starts_with("eq")
        || api_name.contains("_eq")
        || api_name == "equalizer")
}

pub(crate) fn build_settings_json(state: &AppState) -> String {
    // Start with the general section, always present regardless of device connection.
    let general_json = state.general_settings.to_json();
    let general_config = GeneralSettings::settings_config_json();

    let mut result = serde_json::json!({
        "general": general_json,
        "device": {},
        "settings_config": general_config
    });

    let Some(entry) = state.primary_device() else {
        return serde_json::to_string(&result).unwrap_or_else(|_| result.to_string());
    };

    let (Some(apis), Some(structs)) = (&entry.config.apis, &entry.config.structs) else {
        return serde_json::to_string(&result).unwrap_or_else(|_| result.to_string());
    };

    let mut device_map = Map::new();
    let config_map = result["settings_config"].as_object_mut().unwrap();

    for (api_name, api_def) in apis {
        // Action apis are one-shot commands, not persisted settings — they
        // must not gain a schema entry here (that would render them as an
        // ordinary settings-widget field in the GUI).
        if api_def.write.is_none() || api_def.action {
            continue;
        }
        let Some(struct_def) = structs.get(api_name.as_str()) else {
            continue;
        };
        for fdef in outgoing_fields(struct_def, structs) {
            if fdef.constant.is_some() {
                continue;
            }
            // Settings are keyed by `setting_key()` (the field's
            // `status_field`, else its wire name): that is both where the
            // current value lives in `status` and the key the GUI sends back.
            let key = fdef.setting_key();
            let current = entry.status.get(key).and_then(|v| v.get("value")).cloned();

            let schema = field_to_schema(fdef, current.as_ref());

            // device section: plain current value (no {value, type} wrapper).
            // Write-only settings have no status source, so the GUI would hide
            // them; fall back to the schema default so the control still shows.
            let shown = current.clone().or_else(|| {
                is_user_setting_api(api_name)
                    .then(|| schema.get("default_value").cloned())
                    .flatten()
            });
            if let Some(val) = shown {
                device_map.entry(key.to_string()).or_insert(val);
            }

            config_map.entry(key.to_string()).or_insert(schema);
        }
    }

    result["device"] = JsonValue::Object(device_map);

    serde_json::to_string(&result).unwrap_or_else(|_| result.to_string())
}

fn yaml_to_json(y: &serde_yaml::Value) -> JsonValue {
    if let Some(i) = y.as_i64() {
        JsonValue::from(i)
    } else if let Some(f) = y.as_f64() {
        JsonValue::from(f)
    } else if let Some(s) = y.as_str() {
        JsonValue::from(s)
    } else if let Some(b) = y.as_bool() {
        JsonValue::from(b)
    } else {
        JsonValue::Null
    }
}

/// Build a `ConfigSetting`-compatible schema for one writable field.
///
/// The GUI constructs `ConfigSetting(name=..., **schema)`, so every key here
/// becomes an attribute.  Required keys: `type` (SettingType value string) and
/// `default_value`.
fn field_to_schema(fdef: &FieldDef, current_val: Option<&JsonValue>) -> JsonValue {
    // default_value: prefer the live current value, fall back to range minimum.
    let default_val = current_val.cloned().unwrap_or_else(|| {
        fdef.range
            .as_ref()
            .and_then(|r| r.first())
            .map(yaml_to_json)
            .unwrap_or(JsonValue::from(0i64))
    });

    // Explicit values_mapping → discrete_map regardless of range.
    if let Some(vm) = &fdef.values_mapping {
        let mapping: Map<String, JsonValue> = vm
            .iter()
            .map(|(k, v)| (k.clone(), JsonValue::from(v.as_str())))
            .collect();
        return serde_json::json!({
            "type": "discrete_map",
            "default_value": default_val,
            "values_mapping": JsonValue::Object(mapping)
        });
    }

    if let Some(range) = &fdef.range {
        if range.len() == 2 {
            let min_f = range[0].as_f64().unwrap_or(0.0);
            let max_f = range[1].as_f64().unwrap_or(1.0);
            if (max_f - min_f) <= 1.0 {
                // Boolean [0, 1] range → toggle
                return serde_json::json!({
                    "type": "toggle",
                    "default_value": default_val,
                    "values": {
                        "on": yaml_to_json(&range[1]),
                        "off": yaml_to_json(&range[0]),
                        "on_label": "on",
                        "off_label": "off"
                    }
                });
            } else {
                // Wider numeric range → slider
                return serde_json::json!({
                    "type": "slider",
                    "default_value": default_val,
                    "min": yaml_to_json(&range[0]),
                    "max": yaml_to_json(&range[1]),
                    "step": 1
                });
            }
        }
    }

    if let Some(values) = &fdef.values {
        let mapping: Map<String, JsonValue> = values
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_str().map(|s| (i.to_string(), JsonValue::from(s))))
            .collect();
        return serde_json::json!({
            "type": "discrete_map",
            "default_value": default_val,
            "values_mapping": JsonValue::Object(mapping)
        });
    }

    // Fallback: treat as an unconstrained slider
    serde_json::json!({
        "type": "slider",
        "default_value": default_val,
        "min": 0,
        "max": 255,
        "step": 1
    })
}

/// Return the "outgoing" (write-side) flat list of concrete `FieldDef`s for
/// a struct, resolving one level of `{struct: name}` references.
fn outgoing_fields<'a>(
    struct_def: &'a StructDef,
    all_structs: &'a HashMap<String, StructDef>,
) -> Vec<&'a FieldDef> {
    let field_list: &[FieldOrRef] = match struct_def {
        StructDef::Bidir { outgoing, .. } => outgoing,
        StructDef::Flat(f) => f,
    };
    resolve_fields(field_list, all_structs)
}

fn resolve_fields<'a>(
    fields: &'a [FieldOrRef],
    all_structs: &'a HashMap<String, StructDef>,
) -> Vec<&'a FieldDef> {
    let mut result = Vec::new();
    for fof in fields {
        match fof {
            FieldOrRef::Field(fd) => result.push(fd),
            FieldOrRef::Ref { struct_ref } => {
                if let Some(inner) = all_structs.get(struct_ref.as_str()) {
                    // Resolve one level; avoid infinite recursion by not calling recursively.
                    let inner_fields = match inner {
                        StructDef::Bidir { outgoing, .. } => outgoing.as_slice(),
                        StructDef::Flat(f) => f.as_slice(),
                    };
                    for fof2 in inner_fields {
                        if let FieldOrRef::Field(fd) = fof2 {
                            result.push(fd);
                        }
                    }
                }
            }
        }
    }
    result
}

// ── SetSetting helpers ────────────────────────────────────────────────────────

/// Find the name of the first API whose write struct contains a non-constant
/// field whose setting key (`status_field`, else wire name) is `field_name`.
pub(crate) fn find_api_for_field(config: &DeviceConfig, field_name: &str) -> Option<String> {
    let apis = config.apis.as_ref()?;
    let structs = config.structs.as_ref()?;

    for (api_name, api_def) in apis {
        // Action apis (`action: true`) are one-shot commands, not persisted
        // settings — dispatched only via `TriggerAction`, never discoverable
        // through `SetSetting` even if they happen to have a non-constant
        // field (e.g. `pairing_mode`'s `mode`).
        if api_def.write.is_none() || api_def.action {
            continue;
        }
        let Some(struct_def) = structs.get(api_name.as_str()) else {
            continue;
        };
        let fields = outgoing_fields(struct_def, structs);
        for fdef in fields {
            if fdef.constant.is_none() && fdef.setting_key() == field_name {
                return Some(api_name.clone());
            }
        }
    }
    None
}

/// Resolve a setting key to the wire name of the field it addresses in
/// `api_name`'s write struct (the name the codec expects its values under).
pub(crate) fn wire_field_name(
    config: &DeviceConfig,
    api_name: &str,
    setting_key: &str,
) -> Option<String> {
    let structs = config.structs.as_ref()?;
    let struct_def = structs.get(api_name)?;
    outgoing_fields(struct_def, structs)
        .into_iter()
        .find(|f| f.constant.is_none() && f.setting_key() == setting_key)
        .map(|f| f.name.clone())
}

/// Parse a JSON-encoded string value into a `FieldValue` matching the type
/// expected by the field with setting key `field_name` in `api_name`'s write
/// struct.
pub(crate) fn parse_setting_value(
    config: &DeviceConfig,
    api_name: &str,
    field_name: &str,
    raw: &str,
) -> Option<FieldValue> {
    let structs = config.structs.as_ref()?;
    let struct_def = structs.get(api_name)?;
    let fields = outgoing_fields(struct_def, structs);
    let fdef = fields
        .into_iter()
        .find(|f| f.constant.is_none() && f.setting_key() == field_name)?;

    let json_val: serde_json::Value = serde_json::from_str(raw).ok()?;

    match fdef.field_type {
        FieldType::Uint8 => Some(FieldValue::U8(json_val.as_u64()? as u8)),
        FieldType::Uint16 => Some(FieldValue::U16(json_val.as_u64()? as u16)),
        FieldType::Uint32 => Some(FieldValue::U32(json_val.as_u64()? as u32)),
        FieldType::Int8 => Some(FieldValue::I8(json_val.as_i64()? as i8)),
        FieldType::Int16 => Some(FieldValue::I16(json_val.as_i64()? as i16)),
        FieldType::Int32 => Some(FieldValue::I32(json_val.as_i64()? as i32)),
        FieldType::Float32 => Some(FieldValue::F32(json_val.as_f64()? as f32)),
        FieldType::ByteArray => None, // byte-array fields are not settable via D-Bus
        FieldType::VarString => Some(FieldValue::Str(json_val.as_str()?.to_string())),
    }
}

/// Build the full `values` map for a `WriteApi` command.
///
/// The codec requires every non-constant field in the struct. For the field
/// being set (`changed_field`, a setting key) we use `new_value`; for all other
/// non-constant fields we read the current value from `status` (flat map of
/// `setting_key → {"value": ..., "type": ...}`). The returned map is keyed by
/// wire field name, as the codec expects.
pub(crate) fn build_write_values(
    config: &DeviceConfig,
    api_name: &str,
    changed_field: &str,
    new_value: FieldValue,
    status: &HashMap<String, serde_json::Value>,
) -> HashMap<String, FieldValue> {
    let mut values = HashMap::new();
    values.insert(
        wire_field_name(config, api_name, changed_field)
            .unwrap_or_else(|| changed_field.to_string()),
        new_value,
    );

    let Some(structs) = config.structs.as_ref() else {
        return values;
    };
    let Some(struct_def) = structs.get(api_name) else {
        return values;
    };

    for fdef in outgoing_fields(struct_def, structs) {
        if fdef.constant.is_some() || fdef.setting_key() == changed_field {
            continue;
        }
        // Look up the current value from status and parse it into a FieldValue.
        let raw_val = status
            .get(fdef.setting_key())
            .and_then(|obj| obj.get("value"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let raw_str = raw_val.to_string();
        if let Some(fv) = parse_setting_value(config, api_name, fdef.setting_key(), &raw_str) {
            values.insert(fdef.name.clone(), fv);
        } else {
            warn!(
                "build_write_values: cannot resolve sibling field '{}' for api '{}' — struct write may fail",
                fdef.name, api_name
            );
        }
    }
    values
}

/// Build the full `values` map for a `WriteApi` command from a partial set of
/// already-parsed field values (used during persisted-settings re-apply).
///
/// Unlike `build_write_values`, there is no "changed field" — the caller
/// supplies whatever subset it has, keyed by wire field name.  Any non-constant
/// field absent from `partial` is filled, in order, from the device's current
/// value in `status` (what the startup sync read just reported, so a partial
/// replay doesn't clobber siblings the user never touched), then from its
/// range minimum (or 0 for fields without a range), so the codec always
/// receives a complete struct.
pub(crate) fn build_write_values_with_defaults(
    config: &DeviceConfig,
    api_name: &str,
    mut partial: HashMap<String, FieldValue>,
    status: &HashMap<String, serde_json::Value>,
) -> HashMap<String, FieldValue> {
    let Some(structs) = config.structs.as_ref() else {
        return partial;
    };
    let Some(struct_def) = structs.get(api_name) else {
        return partial;
    };

    for fdef in outgoing_fields(struct_def, structs) {
        if fdef.constant.is_some() || partial.contains_key(&fdef.name) {
            continue;
        }
        let from_status = status
            .get(fdef.setting_key())
            .and_then(|obj| obj.get("value"))
            .and_then(|v| {
                parse_setting_value(config, api_name, fdef.setting_key(), &v.to_string())
            });
        if let Some(fv) = from_status {
            partial.insert(fdef.name.clone(), fv);
            continue;
        }
        let range_min_u64 = fdef
            .range
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let range_min_i64 = fdef
            .range
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let range_min_f64 = fdef
            .range
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let default_fv = match fdef.field_type {
            FieldType::Uint8 => FieldValue::U8(range_min_u64 as u8),
            FieldType::Uint16 => FieldValue::U16(range_min_u64 as u16),
            FieldType::Uint32 => FieldValue::U32(range_min_u64 as u32),
            FieldType::Int8 => FieldValue::I8(range_min_i64 as i8),
            FieldType::Int16 => FieldValue::I16(range_min_i64 as i16),
            FieldType::Int32 => FieldValue::I32(range_min_i64 as i32),
            FieldType::Float32 => FieldValue::F32(range_min_f64 as f32),
            FieldType::ByteArray => continue,
            // No sensible numeric default for a free-text field; the caller
            // is expected to always supply varstring values explicitly.
            FieldType::VarString => continue,
        };
        warn!(
            "build_write_values_with_defaults: field '{}' for api '{}' not in persisted map, using default {:?}",
            fdef.name, api_name, default_fv
        );
        partial.insert(fdef.name.clone(), default_fv);
    }
    partial
}

/// Resolve a `TriggerAction` D-Bus call into the `values` map to send as a
/// `DeviceCommand::WriteApi{api_name: action_name, ..}`, or `None` if
/// `action_name` doesn't name a real fire-and-forget action (unknown api, no
/// write side, or an ordinary value-bearing setting not marked
/// `action: true` — `TriggerAction` must never become a second, unchecked
/// path to write any struct).
///
/// `args_json` is a JSON object of non-constant field overrides (e.g.
/// `{"mode": 1}` for Arctis 7+'s `pairing_mode`); an empty string is treated
/// as `{}` — most actions (e.g. `restore_factory_default`) take none at all.
/// Fields absent from `args_json` default to their range minimum, same as
/// `build_write_values_with_defaults`.
pub(crate) fn resolve_action_write(
    config: &DeviceConfig,
    action_name: &str,
    args_json: &str,
) -> Option<HashMap<String, FieldValue>> {
    let apis = config.apis.as_ref()?;
    let api_def = apis.get(action_name)?;
    if !api_def.action || api_def.write.is_none() {
        return None;
    }

    let args: Map<String, JsonValue> = if args_json.is_empty() {
        Map::new()
    } else {
        serde_json::from_str(args_json).ok()?
    };

    let mut partial = HashMap::new();
    for (field, value) in &args {
        let fv = parse_setting_value(config, action_name, field, &value.to_string())?;
        partial.insert(field.clone(), fv);
    }

    Some(build_write_values_with_defaults(
        config,
        action_name,
        partial,
        &HashMap::new(),
    ))
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_version_is_semver_like() {
        let v = env!("LAM_VERSION");
        assert!(!v.is_empty());
        assert!(
            v.split('.').count() >= 2,
            "'{v}' has fewer than 2 version components"
        );
    }

    #[test]
    fn settings_changed_event_carries_json() {
        use tokio::sync::broadcast;
        let (tx, mut rx) = broadcast::channel::<SignalEvent>(4);
        let payload = r#"{"general":{},"device":{"volume":50},"settings_config":{}}"#;
        tx.send(SignalEvent::SettingsChanged {
            json: payload.to_string(),
        })
        .unwrap();
        match rx.try_recv().unwrap() {
            SignalEvent::SettingsChanged { json } => {
                let v: serde_json::Value = serde_json::from_str(&json).unwrap();
                assert_eq!(v["device"]["volume"], 50);
            }
            _ => panic!("wrong variant"),
        }
    }
    use device_config::{ApiDef, ApiOp, FieldType, Transport, WriteApi};
    use std::path::PathBuf;
    use tokio::sync::mpsc;

    fn dummy_entry_with_status(
        status: HashMap<String, JsonValue>,
        cmd_tx: mpsc::Sender<DeviceCommand>,
    ) -> crate::state::DeviceEntry {
        let config = DeviceConfig::default();
        crate::state::DeviceEntry {
            config: Arc::new(config),
            vid: 0,
            pid: 0,
            name: String::new(),
            capabilities: vec![],
            status,
            cmd_tx,
        }
    }

    #[test]
    fn build_status_json_empty() {
        let state = AppState {
            configs: vec![],
            devices: HashMap::new(),
            config_dirs: vec![PathBuf::from("/tmp")],
            general_settings: crate::general_settings::GeneralSettings::default(),
            general_settings_path: PathBuf::from("/tmp/gs.yaml"),
        };
        assert_eq!(build_status_json(&state), "{}");
    }

    #[test]
    fn build_status_json_with_field() {
        let (tx, _rx) = mpsc::channel(1);
        let mut status = HashMap::new();
        status.insert(
            "battery".to_string(),
            serde_json::json!({"value": 80, "type": "uint8"}),
        );
        let mut devices = HashMap::new();
        devices.insert(
            PathBuf::from("/dev/hidraw0"),
            dummy_entry_with_status(status, tx),
        );
        let state = AppState {
            configs: vec![],
            devices,
            config_dirs: vec![PathBuf::from("/tmp")],
            general_settings: crate::general_settings::GeneralSettings::default(),
            general_settings_path: PathBuf::from("/tmp/gs.yaml"),
        };
        let json: JsonValue = serde_json::from_str(&build_status_json(&state)).unwrap();
        // Fields are nested under the "headset" category for GUI compatibility.
        assert_eq!(json["headset"]["battery"]["value"], 80);
        assert_eq!(json["headset"]["battery"]["type"], "uint8");
    }

    /// Config of a device that only accompanies another one (the GameBuds
    /// charging case), optionally with a `representation`.
    fn companion_config(representation: Option<HashMap<String, Vec<String>>>) -> Arc<DeviceConfig> {
        Arc::new(DeviceConfig {
            device: Some(device_config::DeviceSection {
                companion: true,
                ..Default::default()
            }),
            representation,
            ..DeviceConfig::default()
        })
    }

    #[test]
    fn build_status_json_prefers_headset_over_companion() {
        // GameBuds: the dongle and the battery-only case are both connected.
        // Whatever order the map yields, the headset category comes from the
        // dongle and the case's own category is merged in beside it, each
        // keeping its own roles.
        for case_first in [true, false] {
            let (tx, _rx) = mpsc::channel(1);
            let (case_path, dongle_path) = if case_first {
                ("/dev/hidraw0", "/dev/hidraw1")
            } else {
                ("/dev/hidraw1", "/dev/hidraw0")
            };

            let mut dongle_status = HashMap::new();
            dongle_status.insert(
                "left_battery_level".to_string(),
                serde_json::json!({"value": 90, "type": "percentage", "role": "battery_left"}),
            );
            let dongle = dummy_entry_with_status(dongle_status, tx.clone());

            let mut case_status = HashMap::new();
            case_status.insert(
                "left_battery_percent".to_string(),
                serde_json::json!({"value": 40, "type": "percentage", "role": "battery_case_left"}),
            );
            case_status.insert(
                "case_battery_percent".to_string(),
                serde_json::json!({"value": 70, "type": "percentage", "role": "battery_case"}),
            );
            let mut case = dummy_entry_with_status(case_status, tx.clone());
            let mut rep = HashMap::new();
            rep.insert(
                "case".to_string(),
                vec![
                    "left_battery_percent".to_string(),
                    "case_battery_percent".to_string(),
                ],
            );
            case.config = companion_config(Some(rep));

            let mut devices = HashMap::new();
            devices.insert(PathBuf::from(case_path), case);
            devices.insert(PathBuf::from(dongle_path), dongle);
            let state = AppState {
                configs: vec![],
                devices,
                config_dirs: vec![PathBuf::from("/tmp")],
                general_settings: crate::general_settings::GeneralSettings::default(),
                general_settings_path: PathBuf::from("/tmp/gs.yaml"),
            };
            let json: JsonValue = serde_json::from_str(&build_status_json(&state)).unwrap();
            assert_eq!(json["headset"]["left_battery_level"]["value"], 90);
            assert_eq!(
                json["headset"]["left_battery_level"]["role"],
                "battery_left"
            );
            assert_eq!(json["case"]["left_battery_percent"]["value"], 40);
            assert_eq!(
                json["case"]["left_battery_percent"]["role"],
                "battery_case_left"
            );
            assert_eq!(json["case"]["case_battery_percent"]["role"], "battery_case");
        }
    }

    #[test]
    fn primary_device_prefers_non_companion() {
        // The companion has more capabilities and the lower path: neither may
        // make it primary.
        let (tx, _rx) = mpsc::channel(1);
        let mut status = HashMap::new();
        status.insert(
            "battery".to_string(),
            serde_json::json!({"value": 50, "type": "uint8"}),
        );
        let mut companion = dummy_entry_with_status(status.clone(), tx.clone());
        companion.name = "case".into();
        companion.config = companion_config(None);
        companion.capabilities = vec!["battery".into(), "wireless".into()];
        let mut headset = dummy_entry_with_status(status, tx.clone());
        headset.name = "dongle".into();
        headset.capabilities = vec!["battery".into()];
        let mut devices = HashMap::new();
        devices.insert(PathBuf::from("/dev/hidraw0"), companion);
        devices.insert(PathBuf::from("/dev/hidraw1"), headset);
        let mut state = AppState {
            configs: vec![],
            devices,
            config_dirs: vec![PathBuf::from("/tmp")],
            general_settings: crate::general_settings::GeneralSettings::default(),
            general_settings_path: PathBuf::from("/tmp/gs.yaml"),
        };
        assert_eq!(state.primary_device().unwrap().name, "dongle");
        assert_eq!(state.primary_device_mut().unwrap().name, "dongle");
    }

    #[test]
    fn primary_device_breaks_ties_by_path() {
        // Two identical headsets: the same one wins for reads and writes
        // alike, whatever order the map yields.
        let (tx, _rx) = mpsc::channel(1);
        let mut devices = HashMap::new();
        for n in [3, 1, 2] {
            let mut status = HashMap::new();
            status.insert(
                "battery".to_string(),
                serde_json::json!({"value": 50, "type": "uint8"}),
            );
            let mut e = dummy_entry_with_status(status, tx.clone());
            e.name = format!("hidraw{n}");
            e.capabilities = vec!["battery".into()];
            devices.insert(PathBuf::from(format!("/dev/hidraw{n}")), e);
        }
        let mut state = AppState {
            configs: vec![],
            devices,
            config_dirs: vec![PathBuf::from("/tmp")],
            general_settings: crate::general_settings::GeneralSettings::default(),
            general_settings_path: PathBuf::from("/tmp/gs.yaml"),
        };
        assert_eq!(state.primary_device().unwrap().name, "hidraw1");
        assert_eq!(state.primary_device_mut().unwrap().name, "hidraw1");
    }

    #[tokio::test]
    async fn set_setting_updates_headset_not_accessory() {
        // GameBuds again: the optimistic status update after SetSetting must
        // land on the dongle that was written to, never on the case.
        for case_first in [true, false] {
            let (tx, _rx) = mpsc::channel(1);
            let mut dongle_config = pairing_mode_config();
            if let Some(api) = dongle_config
                .apis
                .as_mut()
                .and_then(|a| a.get_mut("pairing_mode"))
            {
                api.action = false;
            }
            let mut dongle_status = HashMap::new();
            dongle_status.insert(
                "mode".to_string(),
                serde_json::json!({"value": 0, "type": "uint8"}),
            );
            let mut dongle = dummy_entry_with_status(dongle_status, tx.clone());
            dongle.config = Arc::new(dongle_config);

            let mut case_status = HashMap::new();
            case_status.insert(
                "battery".to_string(),
                serde_json::json!({"value": 40, "type": "uint8"}),
            );
            let mut case = dummy_entry_with_status(case_status, tx.clone());
            case.config = companion_config(None);

            let (case_path, dongle_path) = if case_first {
                ("/dev/hidraw0", "/dev/hidraw1")
            } else {
                ("/dev/hidraw1", "/dev/hidraw0")
            };
            let mut devices = HashMap::new();
            devices.insert(PathBuf::from(case_path), case);
            devices.insert(PathBuf::from(dongle_path), dongle);
            let dir = tempfile::tempdir().unwrap();
            let state = Arc::new(Mutex::new(AppState {
                configs: vec![],
                devices,
                config_dirs: vec![dir.path().to_path_buf()],
                general_settings: crate::general_settings::GeneralSettings::default(),
                general_settings_path: dir.path().join("gs.yaml"),
            }));
            let iface = SettingsInterface {
                state: state.clone(),
                signal_tx: broadcast::channel(4).0,
                settings_base_dir: dir.path().to_path_buf(),
                audio_shared: Arc::new(Mutex::new(None)),
                visibility_shared: Arc::new(Mutex::new(None)),
            };

            assert!(iface.set_setting("mode", "1").await);
            let s = state.lock().await;
            let dongle = &s.devices[&PathBuf::from(dongle_path)];
            let case = &s.devices[&PathBuf::from(case_path)];
            assert_eq!(dongle.status["mode"]["value"], 1);
            assert!(!case.status.contains_key("mode"));
        }
    }

    #[test]
    fn build_status_json_uses_representation() {
        let (tx, _rx) = mpsc::channel(1);
        let mut status = HashMap::new();
        status.insert(
            "battery".to_string(),
            serde_json::json!({"value": 80, "type": "uint8"}),
        );
        status.insert(
            "wireless_mode".to_string(),
            serde_json::json!({"value": "speed", "type": "label"}),
        );
        let mut rep = HashMap::new();
        rep.insert("headset".to_string(), vec!["battery".to_string()]);
        rep.insert("wireless".to_string(), vec!["wireless_mode".to_string()]);
        let config = DeviceConfig {
            representation: Some(rep),
            ..DeviceConfig::default()
        };
        let mut devices = HashMap::new();
        devices.insert(
            std::path::PathBuf::from("/dev/hidraw0"),
            crate::state::DeviceEntry {
                config: Arc::new(config),
                vid: 0,
                pid: 0,
                name: String::new(),
                capabilities: vec![],
                status,
                cmd_tx: tx,
            },
        );
        let state = AppState {
            configs: vec![],
            devices,
            config_dirs: vec![std::path::PathBuf::from("/tmp")],
            general_settings: crate::general_settings::GeneralSettings::default(),
            general_settings_path: std::path::PathBuf::from("/tmp/gs.yaml"),
        };
        let json: JsonValue = serde_json::from_str(&build_status_json(&state)).unwrap();
        assert_eq!(json["headset"]["battery"]["value"], 80);
        assert_eq!(json["wireless"]["wireless_mode"]["value"], "speed");
        // mic category was not in representation, so must be absent
        assert!(json.get("mic").is_none());
    }

    #[test]
    fn build_settings_json_general_section_populated() {
        use crate::general_settings::GeneralSettings;
        let state = AppState {
            configs: vec![],
            devices: HashMap::new(),
            config_dirs: vec![PathBuf::from("/tmp")],
            general_settings: GeneralSettings {
                redirect_audio_on_connect: true,
                redirect_audio_on_disconnect: false,
                redirect_audio_on_disconnect_device: Some("alsa_output.test".to_owned()),
                hide_physical_sink: false,
                ..Default::default()
            },
            general_settings_path: PathBuf::from("/tmp/gs.yaml"),
        };
        let json: JsonValue = serde_json::from_str(&build_settings_json(&state)).unwrap();
        assert_eq!(json["general"]["redirect_audio_on_connect"], true);
        assert_eq!(json["general"]["redirect_audio_on_disconnect"], false);
        assert_eq!(
            json["general"]["redirect_audio_on_disconnect_device"],
            "alsa_output.test"
        );
        // settings_config must include the 4 general fields
        assert_eq!(
            json["settings_config"]["redirect_audio_on_connect"]["type"],
            "toggle"
        );
        assert_eq!(
            json["settings_config"]["redirect_audio_on_disconnect_device"]["type"],
            "select"
        );
        assert_eq!(
            json["settings_config"]["hide_physical_sink"]["type"],
            "toggle"
        );
    }

    #[test]
    fn find_api_for_field_found() {
        use std::collections::HashMap as Map;

        let mut structs = Map::new();
        structs.insert(
            "set_vol".to_string(),
            StructDef::Flat(vec![FieldOrRef::Field(FieldDef {
                name: "volume".to_string(),
                field_type: FieldType::Uint8,
                constant: None,
                range: None,
                values: None,
                values_mapping: None,
                repeat: None,
                size: None,
                status_field: None,
            })]),
        );
        let mut apis = Map::new();
        apis.insert(
            "set_vol".to_string(),
            ApiDef {
                read: None,
                write: Some(WriteApi::Single(ApiOp {
                    transport: Transport::HidIo,
                    chunk_size: 64,
                    payload_transform: None,
                    payload_transform_args: None,
                })),
                action: false,
            },
        );
        let config = DeviceConfig {
            structs: Some(structs),
            apis: Some(apis),
            ..DeviceConfig::default()
        };

        assert_eq!(
            find_api_for_field(&config, "volume"),
            Some("set_vol".to_string())
        );
        assert_eq!(find_api_for_field(&config, "nonexistent"), None);
    }

    /// Nova Elite/Omni-shaped config: several write structs reuse the generic
    /// wire field name `level`/`state`, while the sync events publish the
    /// value under a distinct, unique status name. `status_field` bridges the
    /// two and doubles as the unique setting key.
    fn status_field_config() -> DeviceConfig {
        serde_yaml::from_str(
            r#"
structs:
  active_noise_cancellation:
    - {name: report_id, type: uint8, constant: 0x01}
    - {name: command,   type: uint8, constant: 0xB8}
    - {name: level,     type: uint8, range: [1, 3], status_field: active_noise_cancellation}
  transparent:
    - {name: report_id, type: uint8, constant: 0x01}
    - {name: command,   type: uint8, constant: 0xB9}
    - {name: level,     type: uint8, range: [1, 10], status_field: transparent_level}
  boom_mic_sidetone:
    - {name: report_id, type: uint8, constant: 0x01}
    - {name: command,   type: uint8, constant: 0x38}
    - {name: state,     type: uint8, range: [0, 1], status_field: boom_sidetone_state}
    - {name: level,     type: uint8, range: [1, 10], status_field: boom_sidetone_level}
apis:
  active_noise_cancellation: {write: {transport: HID_IO, chunk_size: 64}}
  transparent:               {write: {transport: HID_IO, chunk_size: 64}}
  boom_mic_sidetone:         {write: {transport: HID_IO, chunk_size: 64}}
"#,
        )
        .unwrap()
    }

    fn status_field_state(config: DeviceConfig, status: &[(&str, u64)]) -> AppState {
        let (tx, _rx) = mpsc::channel(1);
        let status = status
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    serde_json::json!({"value": v, "type": "uint8"}),
                )
            })
            .collect();
        let mut devices = HashMap::new();
        devices.insert(
            PathBuf::from("/dev/hidraw0"),
            crate::state::DeviceEntry {
                config: Arc::new(config),
                vid: 0,
                pid: 0,
                name: String::new(),
                capabilities: vec![],
                status,
                cmd_tx: tx,
            },
        );
        AppState {
            configs: vec![],
            devices,
            config_dirs: vec![PathBuf::from("/tmp")],
            general_settings: crate::general_settings::GeneralSettings::default(),
            general_settings_path: PathBuf::from("/tmp/gs.yaml"),
        }
    }

    #[test]
    fn build_settings_json_reads_current_value_from_status_field() {
        let state = status_field_state(
            status_field_config(),
            &[
                ("active_noise_cancellation", 2),
                ("transparent_level", 5),
                ("boom_sidetone_state", 1),
                ("boom_sidetone_level", 7),
            ],
        );
        let json: JsonValue = serde_json::from_str(&build_settings_json(&state)).unwrap();
        assert_eq!(json["device"]["active_noise_cancellation"], 2);
        assert_eq!(json["device"]["transparent_level"], 5);
        assert_eq!(json["device"]["boom_sidetone_state"], 1);
        assert_eq!(json["device"]["boom_sidetone_level"], 7);
        // The ambiguous wire names must not leak out as setting keys.
        assert!(json["device"].get("level").is_none());
        assert!(json["device"].get("state").is_none());
        assert!(json["settings_config"].get("level").is_none());
        // Each setting gets its own schema entry, with the right range.
        assert_eq!(json["settings_config"]["transparent_level"]["max"], 10);
        assert_eq!(
            json["settings_config"]["active_noise_cancellation"]["max"],
            3
        );
    }

    /// Arctis Nova 5, shipped config: a `36 01` readback (speed mode, as
    /// reported by a real Nova 5, dongle firmware 0.1.22.0, headset 1.7)
    /// must reach the settings as `wireless_mode = 1`, the key the GUI's
    /// combo box looks up in `values_mapping`, not as a label under the
    /// generic wire name `mode`.
    #[test]
    fn build_settings_json_nova_5_wireless_mode_follows_readback() {
        use device_config::api_executor::ApiExecutor;
        use device_config::sync_reader::SyncReader;

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let config = device_config::load(&dir.join("nova_5.yaml"), &[dir.as_path()]).unwrap();
        // Synthetic report id 0x00 (unnumbered interface), then `36 01`.
        let fields = ApiExecutor::new(&config)
            .parse_response("wireless_mode_status", &[0x00, 0x36, 0x01])
            .unwrap();
        let reader = SyncReader::new(&config);
        let entry = reader
            .entries()
            .iter()
            .find(|e| e.struct_name == "wireless_mode_status")
            .unwrap();
        let events = reader.map_entry(entry, &fields).unwrap();
        let mut state = status_field_state(config.clone(), &[]);
        let status = &mut state.devices.values_mut().next().unwrap().status;
        for ev in &events {
            for (name, val) in &ev.fields {
                status.insert(
                    name.clone(),
                    crate::state::event_value_to_json(val, None, None),
                );
            }
        }

        let json: JsonValue = serde_json::from_str(&build_settings_json(&state)).unwrap();
        assert_eq!(json["device"]["wireless_mode"], 1);
        assert_eq!(
            json["settings_config"]["wireless_mode"]["values_mapping"]["1"],
            "speed"
        );
        assert!(json["device"].get("mode").is_none());
    }

    #[test]
    fn build_settings_json_exposes_write_only_settings_with_default_value() {
        // Only ANC has a status value; `transparent_level` is write-only so far.
        // The GUI renders a control only for keys present in `device`, so the
        // control must still appear, seeded with the schema default.
        let state = status_field_state(status_field_config(), &[("active_noise_cancellation", 2)]);
        let json: JsonValue = serde_json::from_str(&build_settings_json(&state)).unwrap();
        assert_eq!(json["device"]["active_noise_cancellation"], 2);
        assert_eq!(json["device"]["transparent_level"], 1);
        assert_eq!(json["device"]["boom_sidetone_level"], 1);
        assert_eq!(json["device"]["boom_sidetone_state"], 0);
    }

    #[test]
    fn is_user_setting_api_excludes_internal_and_eq() {
        for n in [
            "set_sonar_present",
            "software_chatmix_status",
            "av6x02_init",
            "parametric_eq_bt",
            "ten_band_eq_mic",
            "custom_eq",
            "selected_eq_preset",
            "select_eq_preset",
            "eq",
            "equalizer",
        ] {
            assert!(!is_user_setting_api(n), "{n}");
        }
        for n in ["mic_volume", "stream_mix", "sidetone", "line_out_mode"] {
            assert!(is_user_setting_api(n), "{n}");
        }
    }

    #[test]
    fn find_api_for_field_matches_status_field_not_wire_name() {
        let config = status_field_config();
        assert_eq!(
            find_api_for_field(&config, "transparent_level"),
            Some("transparent".to_string())
        );
        assert_eq!(
            find_api_for_field(&config, "active_noise_cancellation"),
            Some("active_noise_cancellation".to_string())
        );
        assert_eq!(
            find_api_for_field(&config, "boom_sidetone_level"),
            Some("boom_mic_sidetone".to_string())
        );
        // `level` is shared by three structs: it is no longer a setting key.
        assert_eq!(find_api_for_field(&config, "level"), None);
    }

    #[test]
    fn parse_setting_value_resolves_status_field() {
        let config = status_field_config();
        assert!(matches!(
            parse_setting_value(&config, "transparent", "transparent_level", "7"),
            Some(FieldValue::U8(7))
        ));
        assert!(parse_setting_value(&config, "transparent", "level", "7").is_none());
    }

    #[test]
    fn build_write_values_keys_changed_field_by_wire_name() {
        let config = status_field_config();
        let values = build_write_values(
            &config,
            "transparent",
            "transparent_level",
            FieldValue::U8(7),
            &HashMap::new(),
        );
        assert!(matches!(values.get("level"), Some(FieldValue::U8(7))));
        assert!(!values.contains_key("transparent_level"));
    }

    #[test]
    fn build_write_values_fills_siblings_from_their_status_field() {
        let config = status_field_config();
        let mut status = HashMap::new();
        status.insert(
            "boom_sidetone_state".to_string(),
            serde_json::json!({"value": 1, "type": "uint8"}),
        );
        let values = build_write_values(
            &config,
            "boom_mic_sidetone",
            "boom_sidetone_level",
            FieldValue::U8(9),
            &status,
        );
        assert!(matches!(values.get("level"), Some(FieldValue::U8(9))));
        assert!(matches!(values.get("state"), Some(FieldValue::U8(1))));
    }

    #[test]
    fn replay_fills_unpersisted_siblings_from_the_device_status() {
        // Only `level` was persisted; `state` must come from what the device
        // just reported, not from the range minimum (an equalizer replayed
        // with one saved field would otherwise zero every other band).
        let config = status_field_config();
        let mut status = HashMap::new();
        status.insert(
            "boom_sidetone_state".to_string(),
            serde_json::json!({"value": 1, "type": "uint8"}),
        );
        let mut partial = HashMap::new();
        partial.insert("level".to_string(), FieldValue::U8(9));
        let values =
            build_write_values_with_defaults(&config, "boom_mic_sidetone", partial, &status);
        assert!(matches!(values.get("level"), Some(FieldValue::U8(9))));
        assert!(matches!(values.get("state"), Some(FieldValue::U8(1))));
    }

    #[test]
    fn replay_persisted_value_wins_over_device_status() {
        let config = status_field_config();
        let mut status = HashMap::new();
        status.insert(
            "boom_sidetone_level".to_string(),
            serde_json::json!({"value": 2, "type": "uint8"}),
        );
        let mut partial = HashMap::new();
        partial.insert("level".to_string(), FieldValue::U8(9));
        let values =
            build_write_values_with_defaults(&config, "boom_mic_sidetone", partial, &status);
        assert!(matches!(values.get("level"), Some(FieldValue::U8(9))));
    }

    #[test]
    fn replay_falls_back_to_range_minimum_without_device_status() {
        let config = status_field_config();
        let mut partial = HashMap::new();
        partial.insert("level".to_string(), FieldValue::U8(9));
        let values = build_write_values_with_defaults(
            &config,
            "boom_mic_sidetone",
            partial,
            &HashMap::new(),
        );
        assert!(matches!(values.get("state"), Some(FieldValue::U8(0))));
    }

    #[test]
    fn wire_field_name_maps_setting_key_back_to_struct_field() {
        let config = status_field_config();
        assert_eq!(
            wire_field_name(&config, "boom_mic_sidetone", "boom_sidetone_state"),
            Some("state".to_string())
        );
        assert_eq!(wire_field_name(&config, "boom_mic_sidetone", "state"), None);
    }

    /// Builds a `DeviceConfig` shaped like Arctis 7+'s `pairing_mode`: a
    /// one-shot action with two constant fields and one non-constant
    /// `mode` field (`[0, 1]`), registered under an api of the same name
    /// with `action: true`. Shared by the `find_api_for_field`/
    /// `resolve_action_write` tests below.
    fn pairing_mode_config() -> DeviceConfig {
        let make_field =
            |name: &str,
             constant: Option<serde_yaml::Value>,
             range: Option<Vec<serde_yaml::Value>>| FieldDef {
                name: name.to_string(),
                field_type: FieldType::Uint8,
                constant,
                range,
                values: None,
                values_mapping: None,
                repeat: None,
                size: None,
                status_field: None,
            };

        let mut structs = HashMap::new();
        structs.insert(
            "pairing_mode".to_string(),
            StructDef::Flat(vec![
                FieldOrRef::Field(make_field("report_id", Some(0.into()), None)),
                FieldOrRef::Field(make_field("command", Some(3.into()), None)),
                FieldOrRef::Field(make_field("mode", None, Some(vec![0.into(), 1.into()]))),
            ]),
        );

        let mut apis = HashMap::new();
        apis.insert(
            "pairing_mode".to_string(),
            ApiDef {
                read: None,
                write: Some(WriteApi::Single(ApiOp {
                    transport: Transport::HidIo,
                    chunk_size: 65,
                    payload_transform: None,
                    payload_transform_args: None,
                })),
                action: true,
            },
        );

        DeviceConfig {
            structs: Some(structs),
            apis: Some(apis),
            ..DeviceConfig::default()
        }
    }

    /// Builds a `DeviceConfig` shaped like Nova Elite's
    /// `restore_factory_default`: a one-shot action with only constant
    /// fields, no arguments at all.
    fn restore_factory_default_config() -> DeviceConfig {
        let make_field = |name: &str, constant: serde_yaml::Value| FieldDef {
            name: name.to_string(),
            field_type: FieldType::Uint8,
            constant: Some(constant),
            range: None,
            values: None,
            values_mapping: None,
            repeat: None,
            size: None,
            status_field: None,
        };

        let mut structs = HashMap::new();
        structs.insert(
            "restore_factory_default".to_string(),
            StructDef::Flat(vec![
                FieldOrRef::Field(make_field("report_id", 1.into())),
                FieldOrRef::Field(make_field("command", 0xFD.into())),
            ]),
        );

        let mut apis = HashMap::new();
        apis.insert(
            "restore_factory_default".to_string(),
            ApiDef {
                read: None,
                write: Some(WriteApi::Single(ApiOp {
                    transport: Transport::HidIo,
                    chunk_size: 64,
                    payload_transform: None,
                    payload_transform_args: None,
                })),
                action: true,
            },
        );

        DeviceConfig {
            structs: Some(structs),
            apis: Some(apis),
            ..DeviceConfig::default()
        }
    }

    #[test]
    fn find_api_for_field_skips_action_apis() {
        let config = pairing_mode_config();
        // `mode` is a real non-constant field, but its api is marked
        // `action: true` — must never be reachable via the ordinary
        // SetSetting field-lookup path, only via TriggerAction.
        assert_eq!(find_api_for_field(&config, "mode"), None);
    }

    #[test]
    fn resolve_action_write_no_args_action() {
        let config = restore_factory_default_config();
        let values = resolve_action_write(&config, "restore_factory_default", "").unwrap();
        // Both fields are constants — nothing to send in the values map.
        assert!(values.is_empty());
    }

    #[test]
    fn resolve_action_write_with_arg() {
        let config = pairing_mode_config();
        let values = resolve_action_write(&config, "pairing_mode", r#"{"mode": 1}"#).unwrap();
        assert_eq!(values.get("mode"), Some(&FieldValue::U8(1)));
    }

    #[test]
    fn resolve_action_write_defaults_missing_arg() {
        let config = pairing_mode_config();
        let values = resolve_action_write(&config, "pairing_mode", "").unwrap();
        // `mode` defaults to its range minimum (0) when not supplied.
        assert_eq!(values.get("mode"), Some(&FieldValue::U8(0)));
    }

    #[test]
    fn resolve_action_write_rejects_non_action_api() {
        let mut config = pairing_mode_config();
        // Same api, but not marked as an action: TriggerAction must refuse
        // it rather than becoming a second, unchecked write path.
        config
            .apis
            .as_mut()
            .unwrap()
            .get_mut("pairing_mode")
            .unwrap()
            .action = false;
        assert_eq!(resolve_action_write(&config, "pairing_mode", ""), None);
    }

    #[test]
    fn resolve_action_write_rejects_unknown_action() {
        let config = pairing_mode_config();
        assert_eq!(resolve_action_write(&config, "nonexistent", ""), None);
    }

    #[test]
    fn resolve_action_write_rejects_malformed_args() {
        let config = pairing_mode_config();
        assert_eq!(
            resolve_action_write(&config, "pairing_mode", "not json"),
            None
        );
    }

    #[test]
    fn build_write_values_fills_sibling_fields_from_status() {
        use std::collections::HashMap as Map;

        let make_field = |name: &str| FieldDef {
            name: name.to_string(),
            field_type: FieldType::Uint8,
            constant: None,
            range: None,
            values: None,
            values_mapping: None,
            repeat: None,
            size: None,
            status_field: None,
        };

        let mut structs = Map::new();
        structs.insert(
            "stream_mix".to_string(),
            StructDef::Flat(vec![
                FieldOrRef::Field(make_field("stream_main")),
                FieldOrRef::Field(make_field("stream_aux")),
                FieldOrRef::Field(make_field("stream_mic")),
            ]),
        );
        let config = DeviceConfig {
            structs: Some(structs),
            ..DeviceConfig::default()
        };

        let mut status = Map::new();
        status.insert(
            "stream_aux".to_string(),
            serde_json::json!({"value": 50, "type": "uint8"}),
        );
        status.insert(
            "stream_mic".to_string(),
            serde_json::json!({"value": 80, "type": "uint8"}),
        );

        let values = build_write_values(
            &config,
            "stream_mix",
            "stream_main",
            FieldValue::U8(70),
            &status,
        );

        assert_eq!(values.get("stream_main"), Some(&FieldValue::U8(70)));
        assert_eq!(values.get("stream_aux"), Some(&FieldValue::U8(50)));
        assert_eq!(values.get("stream_mic"), Some(&FieldValue::U8(80)));
    }
}
