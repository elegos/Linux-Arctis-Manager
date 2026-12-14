// EQ audio runtime state: tracks which LADSPA modules and loopbacks are active
// for each channel so the D-Bus interface can swap them when EQ is toggled.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};

use device_config::codec::FieldValue;
use device_config::DeviceConfig;

use crate::audio::AudioSetup;
use crate::eq::ladspa;
use crate::eq::preset::{load_preset, preset_path, BandMode, EqBand, EqPreset, FilterType};
use crate::eq::resample;
use crate::eq::settings::{Channel, ChannelEqSettings, EqBackend};
use crate::state::{AppState, DeviceCommand};

/// Sink names for the EQ virtual sinks.
pub const MEDIA_EQ_SINK: &str = "Arctis_Media_EQ_internal";
pub const CHAT_EQ_SINK: &str = "Arctis_Chat_EQ_internal";

// ── Hardware EQ context ───────────────────────────────────────────────────────

/// Everything `apply_channel_eq` needs to drive hardware EQ on a device.
/// Constructed by the caller from `AppState`; `apply_channel_eq` stays agnostic
/// of `AppState` itself.
pub struct HwEqContext {
    /// Channel to the active device session.
    pub cmd_tx: mpsc::Sender<DeviceCommand>,
    /// Band mode the device hardware natively supports.
    pub native_band_mode: BandMode,
    /// Number of gain bands (determines field names `gain1`..`gainN`).
    pub num_bands: u8,
    /// Preset slot number to activate after writing gains (NovaPro: 18 = custom).
    pub custom_slot: u8,
    /// Whether `selected_eq_preset` API is available to commit the custom slot.
    pub has_preset_select: bool,
    /// Set when the device's hardware EQ is parametric (apis flagged
    /// `hw_eq: true`) rather than the `custom_eq` graphic one; the graphic
    /// fields above are then unused.
    pub parametric: Option<ParametricHwEq>,
}

/// A device's parametric hardware EQ: the apis to write (each flagged
/// `hw_eq: true` in its config, e.g. one per radio domain) and how the
/// device encodes each preset filter shape.
#[derive(Debug, Clone, PartialEq)]
pub struct ParametricHwEq {
    pub apis: Vec<String>,
    /// Device code per filter shape, from the `band1_filter_type` field's
    /// `values_mapping` (label = the preset's snake_case `filter_type`).
    pub filter_codes: HashMap<FilterType, u8>,
    /// Wire size of the preset `name` field, when the struct declares one.
    pub name_size: Option<usize>,
}

/// Q factor written for every band: presets carry no Q of their own. 1.414
/// is what the Arctis Nova 5's factory flat curve uses on all ten bands.
pub const PARAMETRIC_DEFAULT_Q: f32 = 1.414;

/// The hardware frequency range a parametric band is clamped to (20001 Hz
/// would mean "band disabled" on the Nova 5).
const PARAMETRIC_FREQ_RANGE: (u16, u16) = (20, 20000);

/// `preset_type` value for a user curve (0 = factory preset, 1 = custom).
const PARAMETRIC_PRESET_TYPE_CUSTOM: u8 = 1;

/// One band as written to a parametric hardware EQ.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParametricBand {
    pub frequency: u16,
    pub filter_type: FilterType,
    pub gain: f32,
}

/// The device's parametric hardware EQ, if any of its apis is flagged
/// `hw_eq: true`. `None` when none is, or when the flagged struct maps no
/// filter shape the engine knows.
pub fn parametric_hw_eq(config: &DeviceConfig) -> Option<ParametricHwEq> {
    let apis = config.apis.as_ref()?;
    let structs = config.structs.as_ref()?;
    let mut names: Vec<String> = apis
        .iter()
        .filter(|(_, def)| def.hw_eq && def.write.is_some())
        .map(|(name, _)| name.clone())
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort();
    let fields = crate::dbus::outgoing_fields(structs.get(names[0].as_str())?, structs);
    let filter_codes: HashMap<FilterType, u8> = fields
        .iter()
        .find(|f| f.name == "band1_filter_type")
        .and_then(|f| f.values_mapping.as_ref())
        .map(|vm| {
            vm.iter()
                .filter_map(|(code, label)| {
                    let shape = serde_yaml::from_str::<FilterType>(label).ok()?;
                    Some((shape, code.parse::<u8>().ok()?))
                })
                .collect()
        })
        .unwrap_or_default();
    if filter_codes.is_empty() {
        warn!("eq: hw_eq apis {names:?} map no known filter type; hardware EQ disabled");
        return None;
    }
    let name_size = fields
        .iter()
        .find(|f| f.name == "name")
        .and_then(|f| f.size)
        .map(|s| s as usize);
    Some(ParametricHwEq {
        apis: names,
        filter_codes,
        name_size,
    })
}

/// The band mode of the device's hardware EQ, if it has one.
pub fn hw_eq_band_mode(config: &DeviceConfig) -> Option<BandMode> {
    if config.apis.as_ref()?.contains_key("custom_eq") {
        Some(BandMode::Fixed10)
    } else {
        parametric_hw_eq(config).map(|_| BandMode::Parametric10)
    }
}

/// `preset`'s bands as parametric hardware bands, without resampling:
/// `parametric_10` bands as stored, `fixed_10` gains as peaking bands at the
/// standard ten frequencies. `None` for `fixed_5`, whose bands don't line up.
pub fn parametric_bands(preset: &EqPreset) -> Option<Vec<ParametricBand>> {
    match preset.band_mode {
        BandMode::Parametric10 => preset
            .bands
            .iter()
            .map(|b| {
                Some(ParametricBand {
                    frequency: b.frequency?,
                    filter_type: b.filter_type?,
                    gain: b.gain,
                })
            })
            .collect(),
        BandMode::Fixed10 => Some(peaking_bands(preset.bands.iter().map(|b| b.gain).collect())),
        BandMode::Fixed5 => None,
    }
}

/// Like [`parametric_bands`], but any preset that doesn't map directly is
/// resampled onto peaking bands at the standard ten frequencies (what
/// `ApplyHwPreset` does for graphic hardware EQ too).
pub fn parametric_bands_resampled(preset: &EqPreset) -> Vec<ParametricBand> {
    parametric_bands(preset).unwrap_or_else(|| {
        peaking_bands(resample::resample(
            preset,
            &resample::FIXED_10_HZ,
            (-10.0, 10.0),
        ))
    })
}

fn peaking_bands(gains: Vec<f32>) -> Vec<ParametricBand> {
    resample::FIXED_10_HZ
        .iter()
        .zip(gains)
        .map(|(&f, gain)| ParametricBand {
            frequency: f as u16,
            filter_type: FilterType::Peaking,
            gain,
        })
        .collect()
}

/// The field values of one parametric hardware EQ write: a custom curve
/// named `name` (truncated to the struct's `name` size on a character
/// boundary), every band's gain clamped to ±10 dB and frequency to the
/// hardware range, Q set to [`PARAMETRIC_DEFAULT_Q`]. `None` when a band
/// uses a filter shape the device doesn't map.
pub fn parametric_eq_values(
    hw: &ParametricHwEq,
    bands: &[ParametricBand],
    name: &str,
) -> Option<HashMap<String, FieldValue>> {
    let mut values = HashMap::new();
    values.insert(
        "preset_type".to_string(),
        FieldValue::U8(PARAMETRIC_PRESET_TYPE_CUSTOM),
    );
    let mut name = name.to_string();
    if let Some(max) = hw.name_size {
        while name.len() > max {
            name.pop();
        }
    }
    values.insert("name".to_string(), FieldValue::Str(name));
    for (i, band) in bands.iter().enumerate() {
        let n = i + 1;
        let Some(&code) = hw.filter_codes.get(&band.filter_type) else {
            warn!(
                "eq: band {n} filter type {:?} not supported by the hardware EQ",
                band.filter_type
            );
            return None;
        };
        let gain = band.gain.clamp(-10.0, 10.0);
        if (gain - band.gain).abs() > 1e-4 {
            warn!("eq: band {n} gain clamped: {:.2} → {gain:.2} dB", band.gain);
        }
        let frequency = band
            .frequency
            .clamp(PARAMETRIC_FREQ_RANGE.0, PARAMETRIC_FREQ_RANGE.1);
        values.insert(format!("band{n}_frequency"), FieldValue::U16(frequency));
        values.insert(format!("band{n}_filter_type"), FieldValue::U8(code));
        values.insert(format!("band{n}_gain"), FieldValue::F32(gain));
        values.insert(
            format!("band{n}_q_factor"),
            FieldValue::F32(PARAMETRIC_DEFAULT_Q),
        );
    }
    Some(values)
}

/// Write `bands` to every api of the device's parametric hardware EQ.
/// Returns `false` when the curve can't be encoded or a command can't be
/// queued.
pub async fn write_parametric_hw_eq(
    cmd_tx: &mpsc::Sender<DeviceCommand>,
    hw: &ParametricHwEq,
    bands: &[ParametricBand],
    name: &str,
) -> bool {
    let Some(values) = parametric_eq_values(hw, bands, name) else {
        return false;
    };
    for api_name in &hw.apis {
        if cmd_tx
            .send(DeviceCommand::WriteApi {
                api_name: api_name.clone(),
                values: values.clone(),
            })
            .await
            .is_err()
        {
            warn!("eq: HW parametric EQ write to {api_name} failed");
            return false;
        }
    }
    true
}

/// Synthesise a flat (all-zero) Fixed10 preset used when `preset_name` is empty or "Flat".
/// Fixed10 is chosen because it is compatible with the HW path on all current devices and
/// with the LADSPA mbeq_1197 pipeline; devices that use Parametric10 natively will
/// auto-fall-back to LADSPA via the existing band-mode mismatch check.
fn flat_preset() -> EqPreset {
    EqPreset {
        name: "Flat".to_string(),
        band_mode: BandMode::Fixed10,
        bands: vec![EqBand::gain_only(0.0); 10],
    }
}

/// Build a `HwEqContext` from the primary device, or `None` if the device
/// has no hardware EQ API.
pub fn build_hw_eq_context(state: &AppState) -> Option<HwEqContext> {
    let entry = state.primary_device()?;
    let apis = entry.config.apis.as_ref()?;
    if !apis.contains_key("custom_eq") {
        let parametric = parametric_hw_eq(&entry.config)?;
        return Some(HwEqContext {
            cmd_tx: entry.cmd_tx.clone(),
            native_band_mode: BandMode::Parametric10,
            num_bands: 10,
            custom_slot: 0,
            has_preset_select: false,
            parametric: Some(parametric),
        });
    }
    Some(HwEqContext {
        cmd_tx: entry.cmd_tx.clone(),
        native_band_mode: BandMode::Fixed10,
        num_bands: 10,
        custom_slot: 4,
        has_preset_select: apis.contains_key("selected_eq_preset"),
        parametric: None,
    })
}

// ── Per-channel runtime ───────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct ChannelEqState {
    /// LADSPA `module-ladspa-sink` module index (when loaded).
    ladspa_module_id: Option<u32>,
    /// Loopback module from `<Channel>.monitor → EQ sink` (when loaded).
    eq_loopback_id: Option<u32>,
    /// Whether the channel is currently routing through the EQ sink.
    active: bool,
}

// ── EQ runtime ────────────────────────────────────────────────────────────────

/// Shared state managed by the EQ D-Bus interface.
/// Wrapped in `Arc<Mutex<_>>` and passed to `EqInterface`.
#[derive(Debug, Default)]
pub struct EqRuntime {
    media: ChannelEqState,
    chat: ChannelEqState,
}

impl EqRuntime {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::default()))
    }

    fn channel(&self, channel: Channel) -> &ChannelEqState {
        match channel {
            Channel::Media => &self.media,
            Channel::Chat => &self.chat,
        }
    }

    fn channel_mut(&mut self, channel: Channel) -> &mut ChannelEqState {
        match channel {
            Channel::Media => &mut self.media,
            Channel::Chat => &mut self.chat,
        }
    }
}

impl Channel {
    /// The internal LADSPA EQ sink this channel loops through when active.
    fn eq_sink(self) -> &'static str {
        match self {
            Channel::Media => MEDIA_EQ_SINK,
            Channel::Chat => CHAT_EQ_SINK,
        }
    }
}

// ── Apply / tear-down ─────────────────────────────────────────────────────────

/// Outcome of [`apply_channel_eq`]: distinguishes the path taken so callers can
/// react differently (e.g. persist the hardware preset slot on success).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EqApplyOutcome {
    /// EQ was applied via device hardware; the value is the custom preset slot.
    HwSlot(u8),
    /// EQ was applied via a parametric device hardware EQ (no preset slot).
    HwParametric,
    /// EQ was applied via LADSPA software pipeline.
    Ladspa,
    /// Apply failed.
    Failed,
}

/// Apply (or update) the EQ on a single channel.
///
/// If LADSPA is not yet loaded for this channel:
///   1. Load a `module-ladspa-sink` (channel_eq_sink → physical).
///   2. Unload the direct channel loopback.
///   3. Load a new loopback: channel.monitor → channel_eq_sink.
///   4. Update `AudioSetup` loopback ID and `EqRuntime` state.
///
/// If LADSPA is already loaded, push new gains live (no reload).
pub async fn apply_channel_eq(
    ch_settings: &ChannelEqSettings,
    channel: Channel,
    base_dir: &std::path::Path,
    audio_shared: &Arc<Mutex<Option<AudioSetup>>>,
    eq_rt: &Arc<Mutex<EqRuntime>>,
    hw_ctx: Option<&HwEqContext>,
) -> EqApplyOutcome {
    let preset_name = &ch_settings.preset;

    // Empty string or the special name "Flat" means no-effect EQ: synthesise flat gains
    // rather than trying to load a file (which would fail with a misleading error).
    let preset = if preset_name.is_empty() || preset_name.eq_ignore_ascii_case("flat") {
        flat_preset()
    } else {
        let preset_file = preset_path(base_dir, preset_name);
        match load_preset(&preset_file) {
            Ok(p) => p,
            Err(e) => {
                warn!("eq: cannot load preset '{preset_name}': {e}");
                return EqApplyOutcome::Failed;
            }
        }
    };

    // Hardware path: Auto resolves to hardware when a context is available;
    // explicit Hardware requires it.  Ladspa always bypasses hardware.
    let want_hw = !matches!(ch_settings.backend, EqBackend::Ladspa);
    if want_hw {
        if let Some((ctx, parametric)) =
            hw_ctx.and_then(|ctx| ctx.parametric.as_ref().map(|p| (ctx, p)))
        {
            match parametric_bands(&preset) {
                Some(bands) => {
                    info!(
                        "eq: HW parametric EQ applying for {channel} (preset='{preset_name}', \
                         backend={:?}, apis={:?})",
                        ch_settings.backend, parametric.apis
                    );
                    if write_parametric_hw_eq(&ctx.cmd_tx, parametric, &bands, &preset.name).await {
                        return EqApplyOutcome::HwParametric;
                    }
                    if matches!(ch_settings.backend, EqBackend::Hardware) {
                        return EqApplyOutcome::Failed;
                    }
                    info!("eq: {channel} auto-fallback to LADSPA (HW parametric EQ write failed)");
                }
                None => {
                    warn!(
                        "eq: preset band_mode {:?} has no direct mapping onto the device's \
                         parametric EQ for {channel}; cannot use HW path",
                        preset.band_mode
                    );
                    if matches!(ch_settings.backend, EqBackend::Hardware) {
                        return EqApplyOutcome::Failed;
                    }
                    info!("eq: {channel} auto-fallback to LADSPA (band_mode mismatch)");
                }
            }
        } else if let Some(ctx) = hw_ctx {
            // Flat/empty preset in HW mode: select factory slot 0 (same as disable_channel_eq),
            // no custom slot write needed.
            if (preset_name.is_empty() || preset_name.eq_ignore_ascii_case("flat"))
                && ctx.has_preset_select
            {
                info!("eq: {channel} flat preset → selecting factory slot 0");
                let slot = HashMap::from([("eq_preset".to_string(), FieldValue::U8(0))]);
                let _ = ctx
                    .cmd_tx
                    .send(DeviceCommand::WriteApi {
                        api_name: "selected_eq_preset".to_string(),
                        values: slot,
                    })
                    .await;
                return EqApplyOutcome::HwSlot(0);
            }

            if preset.band_mode != ctx.native_band_mode {
                warn!(
                    "eq: preset band_mode {:?} != device native {:?} for {channel}; \
                     cannot use HW path",
                    preset.band_mode, ctx.native_band_mode
                );
                if matches!(ch_settings.backend, EqBackend::Hardware) {
                    return EqApplyOutcome::Failed; // hard failure for explicit hardware request
                }
                info!("eq: {channel} auto-fallback to LADSPA (band_mode mismatch)");
            } else {
                // Build gain fields: gain1..gainN clamped to device range ±10 dB.
                let n = ctx.num_bands as usize;
                let raw_gains: Vec<f32> = preset.bands.iter().take(n).map(|b| b.gain).collect();
                let clamped_gains: Vec<f32> =
                    raw_gains.iter().map(|&g| g.clamp(-10.0, 10.0)).collect();

                // Warn about any band that needed clamping.
                for (i, (&raw, &clamped)) in raw_gains.iter().zip(clamped_gains.iter()).enumerate()
                {
                    if (raw - clamped).abs() > 1e-4 {
                        warn!(
                            "eq: {channel} band {} gain clamped: {raw:.2} → {clamped:.2} dB",
                            i + 1
                        );
                    }
                }

                // Log the full gain vector being sent to the device.
                let gains_str: Vec<String> =
                    clamped_gains.iter().map(|g| format!("{g:.2}")).collect();
                info!(
                    "eq: HW EQ applying for {channel} (preset='{preset_name}', \
                     backend={:?}, bands=[{}])",
                    ch_settings.backend,
                    gains_str.join(", ")
                );

                let gains: HashMap<String, FieldValue> = clamped_gains
                    .iter()
                    .enumerate()
                    .map(|(i, &g)| (format!("gain{}", i + 1), FieldValue::F32(g)))
                    .collect();

                // Select the custom slot BEFORE writing gains: switching presets
                // reloads from flash, which would overwrite our gains if written first.
                // With the slot pre-selected, the 0x33 gain write lands in RAM and
                // takes effect immediately.
                if ctx.has_preset_select {
                    info!(
                        "eq: {channel} selecting custom slot {} on device",
                        ctx.custom_slot
                    );
                    let slot =
                        HashMap::from([("eq_preset".to_string(), FieldValue::U8(ctx.custom_slot))]);
                    if ctx
                        .cmd_tx
                        .send(DeviceCommand::WriteApi {
                            api_name: "selected_eq_preset".to_string(),
                            values: slot,
                        })
                        .await
                        .is_err()
                    {
                        warn!("eq: HW preset select failed for {channel}");
                        return EqApplyOutcome::Failed;
                    }
                }
                if ctx
                    .cmd_tx
                    .send(DeviceCommand::WriteApi {
                        api_name: "custom_eq".to_string(),
                        values: gains,
                    })
                    .await
                    .is_err()
                {
                    warn!("eq: HW EQ write failed for {channel}");
                    return EqApplyOutcome::Failed;
                }
                info!("eq: HW EQ applied for {channel} (preset='{preset_name}')");
                return EqApplyOutcome::HwSlot(ctx.custom_slot);
            }
        } else if matches!(ch_settings.backend, EqBackend::Hardware) {
            warn!("eq: hardware backend requested but no HW EQ context for {channel}");
            return EqApplyOutcome::Failed;
        }
    }

    let gains = ladspa::gains_for_preset(&preset);
    {
        let gains_str: Vec<String> = gains
            .iter()
            .enumerate()
            .map(|(i, g)| format!("band{}={g:.2}", i + 1))
            .collect();
        info!(
            "eq: LADSPA applying for {channel} (preset='{preset_name}', \
             backend={:?}, bands=[{}])",
            ch_settings.backend,
            gains_str.join(", ")
        );
    }
    let eq_sink = channel.eq_sink();
    let source_sink = channel.sink_name();

    // Get the physical sink name and current loopback ID.
    let (physical, direct_lb_id) = {
        let guard = audio_shared.lock().await;
        match guard.as_ref() {
            None => {
                warn!("eq: no audio setup; cannot apply EQ for {channel}");
                return EqApplyOutcome::Failed;
            }
            Some(s) => (s.physical_sink.clone(), s.loopback(channel)),
        }
    };

    // Check whether the LADSPA module is already live.
    let existing_ladspa_id = { eq_rt.lock().await.channel(channel).ladspa_module_id };

    // pw-cli set-param returns Ok but gains don't update in practice; always
    // tear down and reload to guarantee the new values take effect.
    if let Some(id) = existing_ladspa_id {
        let _ = ladspa::unload_eq_module(id).await;
    }

    // Load LADSPA sink.
    let ladspa_id = match ladspa::load_eq_module(eq_sink, &physical, &gains).await {
        Ok(id) => id,
        Err(e) => {
            warn!("eq: failed to load LADSPA sink for {channel}: {e}");
            return EqApplyOutcome::Failed;
        }
    };

    // Remove the direct loopback (channel → physical) to avoid double playback.
    if let Err(e) = crate::audio::unload_module_by_id(direct_lb_id).await {
        warn!("eq: failed to unload direct loopback {direct_lb_id}: {e}");
    }

    // Create new loopback: channel.monitor → eq_sink.
    let source = format!("{source_sink}.monitor");
    let lb_args = format!("source={source} sink={eq_sink} latency_msec=0");
    let new_lb_id = match crate::audio::load_module_pub("module-loopback", &lb_args).await {
        Some(id) => id,
        None => {
            warn!("eq: failed to create EQ loopback for {channel}");
            // Attempt to restore the original loopback.
            let restore_args = format!("source={source} sink={physical} latency_msec=0");
            if let Some(id) = crate::audio::load_module_pub("module-loopback", &restore_args).await
            {
                let mut guard = audio_shared.lock().await;
                if let Some(s) = guard.as_mut() {
                    s.set_loopback(channel, id);
                }
            }
            return EqApplyOutcome::Failed;
        }
    };

    // Store new IDs.
    {
        let mut guard = audio_shared.lock().await;
        if let Some(s) = guard.as_mut() {
            s.set_loopback(channel, new_lb_id);
        }
    }
    {
        let mut rt = eq_rt.lock().await;
        let ch = rt.channel_mut(channel);
        ch.ladspa_module_id = Some(ladspa_id);
        ch.eq_loopback_id = Some(new_lb_id);
        ch.active = true;
    }

    info!("eq: LADSPA EQ enabled for {channel} (ladspa={ladspa_id}, loopback={new_lb_id})");
    EqApplyOutcome::Ladspa
}

/// Disable EQ on a channel: reset hardware EQ to flat (preset 0) if active,
/// remove the LADSPA sink and EQ loopback, restore the direct loopback.
pub async fn disable_channel_eq(
    channel: Channel,
    audio_shared: &Arc<Mutex<Option<AudioSetup>>>,
    eq_rt: &Arc<Mutex<EqRuntime>>,
    hw_ctx: Option<&HwEqContext>,
) {
    // Reset device EQ to the neutral preset slot (0 = flat/off), or write a
    // flat curve to a parametric hardware EQ (it has no preset slots).
    if let Some(ctx) = hw_ctx {
        if let Some(parametric) = &ctx.parametric {
            let flat = parametric_bands(&flat_preset()).unwrap_or_default();
            write_parametric_hw_eq(&ctx.cmd_tx, parametric, &flat, "Flat").await;
        } else if ctx.has_preset_select {
            let slot = HashMap::from([("eq_preset".to_string(), FieldValue::U8(0))]);
            let _ = ctx
                .cmd_tx
                .send(DeviceCommand::WriteApi {
                    api_name: "selected_eq_preset".to_string(),
                    values: slot,
                })
                .await;
        }
    }
    let (ladspa_id, eq_lb_id) = {
        let rt = eq_rt.lock().await;
        let ch = rt.channel(channel);
        (ch.ladspa_module_id, ch.eq_loopback_id)
    };

    let physical = {
        let guard = audio_shared.lock().await;
        match guard.as_ref() {
            None => return,
            Some(s) => s.physical_sink.clone(),
        }
    };
    let source_sink = channel.sink_name();

    // Remove EQ loopback.
    if let Some(id) = eq_lb_id {
        if let Err(e) = crate::audio::unload_module_by_id(id).await {
            warn!("eq: failed to unload EQ loopback {id}: {e}");
        }
    }

    // Remove LADSPA sink.
    if let Some(id) = ladspa_id {
        let _ = ladspa::unload_eq_module(id).await;
    }

    // Only restore direct loopback when EQ was actually active. If neither
    // ladspa_id nor eq_lb_id was set the direct loopback is already in place;
    // creating another one would accumulate duplicate loopbacks.
    if ladspa_id.is_some() || eq_lb_id.is_some() {
        let source = format!("{source_sink}.monitor");
        let args = format!("source={source} sink={physical} latency_msec=0");
        let restored_lb_id = crate::audio::load_module_pub("module-loopback", &args).await;

        let mut guard = audio_shared.lock().await;
        if let Some(s) = guard.as_mut() {
            if let Some(id) = restored_lb_id {
                s.set_loopback(channel, id);
            }
        }
    }
    {
        let mut rt = eq_rt.lock().await;
        let ch = rt.channel_mut(channel);
        ch.ladspa_module_id = None;
        ch.eq_loopback_id = None;
        ch.active = false;
    }

    info!("eq: EQ disabled for {channel}");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shipped(file: &str) -> DeviceConfig {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        device_config::load(&dir.join(file), &[dir.as_path()]).unwrap()
    }

    #[test]
    fn nova5_exposes_both_radio_domains_as_parametric_hw_eq() {
        let hw = parametric_hw_eq(&shipped("nova_5.yaml")).expect("Nova 5 has hw_eq apis");
        assert_eq!(hw.apis, ["parametric_eq", "parametric_eq_bt"]);
        assert_eq!(hw.filter_codes[&FilterType::Peaking], 1);
        assert_eq!(hw.filter_codes[&FilterType::LowShelf], 4);
        assert_eq!(hw.filter_codes[&FilterType::HighShelf], 5);
        assert_eq!(hw.name_size, Some(60));
        assert_eq!(
            hw_eq_band_mode(&shipped("nova_5.yaml")),
            Some(BandMode::Parametric10)
        );
    }

    /// Only devices whose parametric EQ write was checked on real hardware
    /// opt in with `hw_eq: true`; every other shipped config keeps its
    /// previous hardware EQ capability (graphic `custom_eq` or none).
    #[test]
    fn only_nova5_opts_into_parametric_hw_eq() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let mut leaves: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".yaml") && !n.starts_with("base_"))
            .collect();
        leaves.sort();
        assert!(leaves.len() > 10);
        for leaf in leaves {
            let config = shipped(&leaf);
            let parametric = parametric_hw_eq(&config).is_some();
            assert_eq!(parametric, leaf == "nova_5.yaml", "{leaf}");
            let has_custom_eq = config
                .apis
                .as_ref()
                .is_some_and(|a| a.contains_key("custom_eq"));
            let expected = if has_custom_eq {
                Some(BandMode::Fixed10)
            } else if parametric {
                Some(BandMode::Parametric10)
            } else {
                None
            };
            assert_eq!(hw_eq_band_mode(&config), expected, "{leaf}");
        }
    }

    #[test]
    fn parametric_bands_maps_fixed10_onto_peaking_bands() {
        let bands = parametric_bands(&flat_preset()).unwrap();
        let freqs: Vec<u16> = bands.iter().map(|b| b.frequency).collect();
        assert_eq!(
            freqs,
            [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
        );
        assert!(bands
            .iter()
            .all(|b| b.filter_type == FilterType::Peaking && b.gain == 0.0));
    }

    #[test]
    fn parametric_bands_keeps_parametric_presets_and_rejects_fixed5() {
        let mut preset = crate::eq::preset::flat_preset(BandMode::Parametric10);
        preset.bands[0] = EqBand::parametric(80, FilterType::LowShelf, 4.5);
        let bands = parametric_bands(&preset).unwrap();
        assert_eq!(
            bands[0],
            ParametricBand {
                frequency: 80,
                filter_type: FilterType::LowShelf,
                gain: 4.5
            }
        );
        let fixed5 = crate::eq::preset::flat_preset(BandMode::Fixed5);
        assert!(parametric_bands(&fixed5).is_none());
        // ApplyHwPreset still accepts it, resampled onto the ten bands.
        assert_eq!(parametric_bands_resampled(&fixed5).len(), 10);
    }

    #[test]
    fn parametric_eq_values_clamps_and_truncates() {
        let hw = parametric_hw_eq(&shipped("nova_5.yaml")).unwrap();
        let mut bands = parametric_bands(&flat_preset()).unwrap();
        bands[0].gain = 15.0;
        bands[1].gain = -11.0;
        bands[2].frequency = 25000;
        bands[3].filter_type = FilterType::HighShelf;
        let long_name = "é".repeat(40); // 80 bytes
        let v = parametric_eq_values(&hw, &bands, &long_name).unwrap();
        assert_eq!(v["preset_type"], FieldValue::U8(1));
        assert_eq!(v["band1_gain"], FieldValue::F32(10.0));
        assert_eq!(v["band2_gain"], FieldValue::F32(-10.0));
        assert_eq!(v["band3_frequency"], FieldValue::U16(20000));
        assert_eq!(v["band4_filter_type"], FieldValue::U8(5));
        assert_eq!(v["band10_q_factor"], FieldValue::F32(PARAMETRIC_DEFAULT_Q));
        assert_eq!(v["name"], FieldValue::Str("é".repeat(30)));
    }

    #[test]
    fn parametric_eq_values_rejects_unmapped_filter_type() {
        let mut hw = parametric_hw_eq(&shipped("nova_5.yaml")).unwrap();
        hw.filter_codes.remove(&FilterType::LowShelf);
        let mut bands = parametric_bands(&flat_preset()).unwrap();
        bands[0].filter_type = FilterType::LowShelf;
        assert!(parametric_eq_values(&hw, &bands, "x").is_none());
    }
}
