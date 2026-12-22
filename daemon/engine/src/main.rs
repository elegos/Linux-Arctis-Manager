mod audio;
mod audio_watchdog;
mod dbus;
mod deferred;
mod device_persistence;
mod device_session;
mod diagnostics;
mod engine_error;
mod eq;
mod eq_manager;
mod focus_monitor;
mod general_settings;
mod hidraw_client;
mod hotplug;
mod ladspa_util;
mod mic_router;
mod nc_config;
mod nc_manager;
mod rvc_live_chain;
mod sink_visibility;
mod state;
mod stream_monitor;
mod vc;
mod vc_base_models;
mod vc_calibration;
mod vc_config;
mod vc_dsp;
mod vc_export;
mod vc_hf_client;
mod vc_ladspa_chain;
mod vc_models;
mod vc_onnxruntime_detect;
mod vc_rvc_config;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use std::time::Duration;

use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use device_config::codec::FieldValue;
use device_config::sync_dispatcher::{EmitEvent, EventValue, SyncDispatcher};
use device_config::DeviceConfig;
use device_session::DeviceSession;
use engine_error::EngineError;
use hid_transport::{HidTransport, ReadError};
use hotplug::DeviceInfo;
use state::{AppState, DeviceCommand, DeviceEntry, SignalEvent};

// ── Config loading ────────────────────────────────────────────────────────────

/// System-level data directory baked in at compile time via `LAM_DATADIR`.
/// `None` when building without `make install` (dev builds, unit tests).
/// The `LAM_DATADIR` environment variable, when set at run time, takes
/// precedence (see `resolve_system_datadir`) so a relocatable, prebuilt
/// binary can be pointed at wherever it was unpacked.
const SYSTEM_DATADIR: Option<&str> = option_env!("LAM_DATADIR");

/// Load `*.yaml` files from every directory in `dirs`.
/// All dirs are passed as search paths to the DSL loader so that `extends:`
/// references can cross directory boundaries (e.g. a user override that extends
/// a system base file).  Earlier entries in `dirs` have higher priority: when
/// `find_config` stops at the first PID (and interface, when available) match.
pub fn load_configs_from_dirs(dirs: &[&Path]) -> Vec<Arc<DeviceConfig>> {
    let mut configs = Vec::new();
    for &dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            match device_config::load(&path, dirs) {
                Ok(cfg) => configs.push(Arc::new(cfg)),
                Err(e) => warn!("skipping {}: {e}", path.display()),
            }
        }
    }
    configs
}

/// Normalise a device name for comparison: lowercase, without the vendor prefix.
fn normalize_name(s: &str) -> String {
    let l = s.trim().to_lowercase();
    l.strip_prefix("steelseries ").unwrap_or(&l).to_string()
}

/// Whether `name` equals the config's device name or one of its variant names.
fn name_matches(cfg: &DeviceConfig, name: &str) -> bool {
    let want = normalize_name(name);
    let Some(d) = cfg.device.as_ref() else {
        return false;
    };
    d.name.as_deref().is_some_and(|n| normalize_name(n) == want)
        || d.variants
            .iter()
            .flatten()
            .any(|v| v.name.as_deref().is_some_and(|n| normalize_name(n) == want))
}

/// Return the first config whose PID matches `pid`.
///
/// When `interface_num` is provided, a config that specifies a matching
/// `command_interface` is preferred.  If no exact match exists (e.g. when the
/// headset is off and only a non-command interface is enumerated by udev), the
/// check falls back to PID-only so that the reconnect loop can still start and
/// will succeed once the headset powers on.
fn find_config<'a>(
    configs: &'a [Arc<DeviceConfig>],
    pid: u16,
    interface_num: Option<u8>,
    product_name: Option<&str>,
) -> Option<&'a Arc<DeviceConfig>> {
    let pid_matches = |c: &&Arc<DeviceConfig>| {
        c.device
            .as_ref()
            .and_then(|d| d.variants.as_ref())
            .map(|vs| vs.iter().any(|v| v.product_id == pid))
            .unwrap_or(false)
    };

    // Preferred: PID match AND command-interface match (or no interface info).
    let preferred = configs.iter().find(|c| {
        if !pid_matches(c) {
            return false;
        }
        if let (Some(iface), Some(hid)) = (
            interface_num,
            c.device.as_ref().and_then(|d| d.hid.as_ref()),
        ) {
            if let Some(cmd) = &hid.command_interface {
                return cmd.interface == iface;
            }
        }
        true
    });

    if preferred.is_some() {
        return preferred;
    }

    // No config knows this PID (e.g. a new hardware revision of a known
    // product): fall back to the USB product string, which SteelSeries keeps
    // identical across revisions. Only accepted on the command interface so a
    // sibling interface does not start a task of its own.
    if !configs.iter().any(|c| pid_matches(&c)) {
        if let Some(name) = product_name {
            let by_name = configs.iter().find(|c| {
                name_matches(c, name)
                    && match (
                        interface_num,
                        c.device
                            .as_ref()
                            .and_then(|d| d.hid.as_ref())
                            .and_then(|h| h.command_interface.as_ref()),
                    ) {
                        (Some(iface), Some(cmd)) => cmd.interface == iface,
                        _ => true,
                    }
            });
            if by_name.is_some() {
                warn!(
                    "PID {pid:#06x} is unknown; matched config by product name \"{name}\" — \
                     add the PID to the config's variants for full support"
                );
                return by_name;
            }
        }
    }

    // Fallback: PID match only — wrong interface, but better than skipping
    // the device entirely (reconnect loop handles device_init failures).
    if interface_num.is_some() {
        if let Some(cfg) = configs.iter().find(|c| pid_matches(c)) {
            let iface_s = interface_num.map_or_else(|| "?".to_string(), |i| i.to_string());
            warn!(
                "PID {:#06x} on interface {iface_s} matched by PID only \
                 (expected command interface); starting task anyway — \
                 device_init will retry when headset is ready",
                pid
            );
            return Some(cfg);
        }
    }

    None
}

/// Return the friendly name of the variant whose `bootloader_pid` matches
/// `pid`, if any device config declares one.
///
/// A device re-enumerates on this PID (instead of its normal `product_id`)
/// while it is in firmware update mode. Such a PID is deliberately absent
/// from every config's `variants[].product_id`, so `find_config` never
/// matches it — callers use this to recognise the case distinctly instead of
/// treating it as a plain unknown device.
fn find_bootloader_variant(configs: &[Arc<DeviceConfig>], pid: u16) -> Option<String> {
    configs.iter().find_map(|c| {
        let device = c.device.as_ref()?;
        let variant = device
            .variants
            .as_ref()?
            .iter()
            .find(|v| v.bootloader_pid == Some(pid))?;
        Some(
            variant
                .name
                .clone()
                .or_else(|| device.name.clone())
                .unwrap_or_else(|| format!("{pid:#06x}")),
        )
    })
}

/// Return the path to the hidraw-helper socket.
pub fn helper_sock_path() -> PathBuf {
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| "/tmp".to_string());
    PathBuf::from(runtime_dir).join("lam-hidraw-helper.sock")
}

/// Return the user-level directory where device YAML configs are stored.
pub fn user_config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("arctis_manager/devices")
}

/// Pick the system data directory: a non-empty run-time `LAM_DATADIR` wins
/// over the compile-time value.
fn resolve_system_datadir(
    runtime: Option<std::ffi::OsString>,
    baked: Option<&str>,
) -> Option<PathBuf> {
    runtime
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .or_else(|| baked.map(PathBuf::from))
}

/// Return the system-level config directory (run-time `LAM_DATADIR`, else
/// the one compiled in at build time), if any.
pub fn system_config_dir() -> Option<PathBuf> {
    resolve_system_datadir(std::env::var_os("LAM_DATADIR"), SYSTEM_DATADIR)
        .map(|d| d.join("devices"))
}

/// Build the ordered list of config search directories.
/// User dir is first (highest priority); system dir is appended when compiled in.
pub fn config_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![user_config_dir()];
    if let Some(sys) = system_config_dir() {
        dirs.push(sys);
    }
    dirs
}

/// Base directory for all user-level Arctis Manager config files.
/// `~/.config/arctis_manager` (respects XDG_CONFIG_HOME).
pub fn user_settings_base_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"))
        .join("arctis_manager")
}

/// Path to the persisted general settings YAML file.
pub fn general_settings_path() -> PathBuf {
    user_settings_base_dir().join("general_settings.yaml")
}

// ── Per-device task ───────────────────────────────────────────────────────────

/// Shortest time between the start of two `device_init` attempts.
const MIN_INIT_RETRY_INTERVAL: Duration = Duration::from_secs(3);

/// How long to hold back the next `device_init` attempt, given the time since
/// the previous one started.
fn init_retry_delay(since_last_attempt: Duration) -> Duration {
    MIN_INIT_RETRY_INTERVAL.saturating_sub(since_last_attempt)
}

/// Initialise and run the event loop for one device.  Registers the device in
/// `app_state`, emits hotplug signals, and forwards `EmitEvent`s to the D-Bus
/// state map.
///
/// Runs a reconnect loop: if the headset is off when the daemon starts, or
/// powers off while running, the loop retries `device_init` automatically.
/// The task runs until aborted by the hotplug Removed handler (dongle removed).
/// Registers `info` in `AppState` with a placeholder command channel (replaced
/// once the first session connects) and emits `DeviceConnected`. Runs once per
/// dongle plug-in, before the reconnect loop that actually talks to the headset.
/// Returns the device's friendly display name.
async fn register_device(
    info: &DeviceInfo,
    config: &Arc<DeviceConfig>,
    app_state: &Arc<Mutex<AppState>>,
    signal_tx: &broadcast::Sender<SignalEvent>,
    path_str: &str,
) -> String {
    let friendly_name = config
        .device
        .as_ref()
        .and_then(|d| d.variants.as_ref())
        .and_then(|vs| vs.iter().find(|v| v.product_id == info.pid))
        .and_then(|v| v.name.clone())
        .unwrap_or_else(|| path_str.to_owned());

    let capabilities: Vec<String> = config
        .device
        .as_ref()
        .and_then(|d| d.capabilities.as_ref())
        .cloned()
        .unwrap_or_default();

    let (placeholder_tx, _) = mpsc::channel::<DeviceCommand>(1);
    {
        let mut s = app_state.lock().await;
        s.devices.insert(
            info.hidraw_path.clone(),
            DeviceEntry {
                config: Arc::clone(config),
                vid: info.vid,
                pid: info.pid,
                name: friendly_name.clone(),
                capabilities: capabilities.clone(),
                status: HashMap::new(),
                cmd_tx: placeholder_tx,
            },
        );
    }
    let _ = signal_tx.send(SignalEvent::DeviceConnected {
        pid: info.pid,
        name: friendly_name.clone(),
        capabilities,
    });

    friendly_name
}

async fn run_device(
    info: DeviceInfo,
    config: Arc<DeviceConfig>,
    helper_sock: PathBuf,
    app_state: Arc<Mutex<AppState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
    audio_shared: Arc<Mutex<Option<audio::AudioSetup>>>,
    visibility_shared: Arc<Mutex<Option<sink_visibility::LeaseGuard>>>,
) {
    let path_str = info.hidraw_path.to_string_lossy().to_string();
    info!("monitoring {path_str} (PID={:#06x})", info.pid);

    let friendly_name = register_device(&info, &config, &app_state, &signal_tx, &path_str).await;

    // Reconnection loop: retries whenever the headset is powered off or
    // disconnects.  Exits only when the task is aborted (dongle removed).
    let mut warned_fd_failure = false;
    'reconnect: loop {
        let fd = match hidraw_client::request_fd(&helper_sock, &path_str).await {
            Ok(fd) => fd,
            Err(e) => {
                // First failure per device is shown at the default log level
                // (a helper that rejects the node, e.g. an outdated one, would
                // otherwise leave the headset silently "not detected"); the
                // 3s retries stay at `debug!` below.
                if !warned_fd_failure {
                    warned_fd_failure = true;
                    warn!("cannot open {path_str} through the HID helper: {e} (retrying every 3s)");
                }
                // Expected/routine while the headset is off or disconnected
                // — this loop retries every 3s for as long as that's true,
                // same "not ready, retrying" situation the sibling
                // `device_init` timeout case below already logs at `info!`
                // rather than `warn!`. At `warn!` this spammed hundreds of
                // identical lines for a headset left off for any length of
                // time; `debug!` still shows it with `--log-level debug`.
                debug!("fd request failed for {path_str}: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue 'reconnect;
            }
        };

        let mut session = match DeviceSession::new((*config).clone(), fd) {
            Ok(s) => s,
            Err(e) => {
                warn!("failed to open transport for {path_str}: {e}");
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue 'reconnect;
            }
        };

        // Some device families (e.g. Nova 7 Gen2) declare a `sync_interface`
        // distinct from their `command_interface`: unsolicited notifications
        // (wireless-connection-changed, chatmix dial turns, ...) arrive on a
        // second HID interface the command channel never sees. Open it once
        // per reconnect attempt, alongside the command fd, so both the
        // reactive device_init wait below and the ongoing event loop can read
        // from the interface that actually carries these reports.
        let mut sync_transport = open_sync_transport(&config, info.pid, &helper_sock).await;
        if sync_transport.is_some() {
            info!(
                "opened sync interface for {path_str} (PID={:#06x})",
                info.pid
            );
        }

        // Inner loop: keep the fd open and wait reactively for the headset.
        // On timeout (headset off) we listen for any async HID event from the
        // dongle instead of sleeping; the wireless-connection-changed report
        // arrives as soon as the headset powers on, triggering an immediate
        // device_init retry without a fixed polling interval.
        let init_events = 'init: loop {
            let attempt = tokio::time::Instant::now();
            match session.device_init().await {
                Ok(events) => {
                    info!("headset connected: {friendly_name}");
                    break 'init events;
                }
                Err(EngineError::Io(ref e))
                    if e.kind() == std::io::ErrorKind::TimedOut
                        || e.raw_os_error() == Some(110) =>
                {
                    // Headset not responding.  Block on the open fd waiting for
                    // any async notification (typically 0xB5 wireless-connection-
                    // changed when the headset powers on).  This is reactive:
                    // we wake the moment the dongle speaks, not on a timer.
                    // When a distinct sync interface is open, wait on THAT fd
                    // instead — the command interface never carries these
                    // unsolicited reports for these device families.
                    if sync_transport.is_some() {
                        info!(
                            "headset not ready, waiting for wireless event on {path_str}'s \
                             sync interface..."
                        );
                    } else {
                        info!("headset not ready, waiting for wireless event on {path_str}...");
                    }
                    let wake = match sync_transport.as_mut() {
                        Some(t) => t
                            .read_interrupt(Duration::from_secs(30))
                            .await
                            .map_err(|e| match e {
                                ReadError::Io(io_e) => EngineError::Io(io_e),
                                ReadError::Timeout => EngineError::Io(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "sync-interface wait timed out",
                                )),
                            }),
                        None => session.read_any_report(Duration::from_secs(30)).await,
                    };
                    match wake {
                        Ok(report) => {
                            info!(
                                "async event received (cmd={:#04x}), retrying device_init",
                                report.get(1).copied().unwrap_or(0)
                            );
                        }
                        Err(EngineError::Io(ref e2))
                            if e2.kind() != std::io::ErrorKind::TimedOut =>
                        {
                            // Real transport error — need a fresh fd.
                            continue 'reconnect;
                        }
                        Err(_) => {} // 30-second timeout: try device_init again
                    }
                    // The report that woke us can be a late reply to our own
                    // init writes: never let those drive a tight retry loop.
                    tokio::time::sleep(init_retry_delay(attempt.elapsed())).await;
                }
                Err(e) => {
                    info!("headset not ready on {path_str} ({e}), retrying");
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue 'reconnect;
                }
            }
        };

        // Populate the status map with the initial snapshot and signal D-Bus.
        {
            let mut s = app_state.lock().await;
            if let Some(entry) = s.devices.get_mut(&info.hidraw_path) {
                for ev in &init_events {
                    for (field, val) in &ev.fields {
                        let dt = ev.display_types.get(field).map(String::as_str);
                        let role = ev.roles.get(field).map(String::as_str);
                        entry
                            .status
                            .insert(field.clone(), state::event_value_to_json(val, dt, role));
                    }
                }
            }
        }
        let _ = signal_tx.send(SignalEvent::StatusChanged);

        // Push a SettingsChanged so the Device settings panel shows real current
        // values (status is now populated, so build_settings_json has actuals).
        {
            let s = app_state.lock().await;
            let json = dbus::build_settings_json(&s);
            let _ = signal_tx.send(SignalEvent::SettingsChanged { json });
        }

        // Create virtual audio sinks and apply the initial chatmix balance.
        // Must run before redirect so Arctis_Media exists when set_default_sink
        // is called.
        // Skipped when the dongle is up but the headset is off: the
        // PAIRED_CONNECTED event creates them later, and creating them now
        // would just be torn down by the first NOT_CONNECTED transition.
        let radio_offline = radio_offline_in_events(&init_events);
        if radio_offline {
            info!("headset radio offline on {path_str}: deferring virtual sinks until it connects");
        }
        SINK_RELEASE.cancel();
        if !radio_offline {
            let mut guard = audio_shared.lock().await;
            if guard.is_none() {
                match audio::setup_sinks().await {
                    Ok(setup) => {
                        if let (Some(game), Some(chat)) = chatmix_from_events(&init_events) {
                            audio::set_chatmix(&setup, game, chat).await;
                        }
                        let sink_name = setup.physical_sink.clone();
                        *guard = Some(setup);
                        drop(guard);
                        audio::restore_chat_streams().await;
                        maybe_start_hiding(&app_state, &visibility_shared, sink_name).await;
                    }
                    Err(e) => warn!("audio setup failed for {path_str}: {e}"),
                }
            }
        }

        // Redirect default sink to Arctis_Media on headset connect, if enabled.
        // Runs after setup_sinks so the sink exists.
        {
            let redirect = app_state
                .lock()
                .await
                .general_settings
                .redirect_audio_on_connect;
            if redirect && !radio_offline {
                audio::set_default_sink(audio::MEDIA_SINK).await;
            }
        }

        // Fresh command channel per session.  Buffer sized to hold all re-apply
        // commands before the event loop starts consuming them.
        let (cmd_tx, cmd_rx) = mpsc::channel::<DeviceCommand>(64);

        // Re-apply persisted device settings before the event loop starts, so
        // the device state matches what the user last configured.
        let settings_file =
            device_persistence::settings_file_path(&user_settings_base_dir(), info.vid, info.pid);
        let overrides = device_persistence::load_device_settings(&settings_file);
        if !overrides.is_empty() {
            info!(
                "re-applying {} persisted setting(s) for PID={:#06x}",
                overrides.len(),
                info.pid
            );
            // Group persisted fields by their API struct so that multi-field
            // structs (e.g. stream_mix: stream_main + stream_aux + stream_mic)
            // are sent as a single WriteApi call.  Sending them one-by-one
            // causes codec "missing value" errors because the codec requires
            // every non-constant field to be present.
            let mut api_groups: HashMap<String, HashMap<String, device_config::codec::FieldValue>> =
                HashMap::new();
            for (field, json_val) in &overrides {
                let raw = serde_json::to_string(json_val).unwrap_or_default();
                if let Some(api_name) = dbus::find_api_for_field(&config, field) {
                    let wire = dbus::wire_field_name(&config, &api_name, field);
                    if let (Some(wire), Some(fv)) = (
                        wire,
                        dbus::parse_setting_value(&config, &api_name, field, &raw),
                    ) {
                        api_groups.entry(api_name).or_default().insert(wire, fv);
                    }
                }
            }
            // Siblings not in the persisted map take the device's current
            // value (the init sync read already populated `status`), else
            // their range minimum, so the codec receives a complete struct.
            let device_status = app_state
                .lock()
                .await
                .devices
                .get(&info.hidraw_path)
                .map(|e| e.status.clone())
                .unwrap_or_default();
            for (api_name, partial) in api_groups {
                let values = dbus::build_write_values_with_defaults(
                    &config,
                    &api_name,
                    partial,
                    &device_status,
                );
                let _ = cmd_tx
                    .send(DeviceCommand::WriteApi { api_name, values })
                    .await;
            }
        }

        {
            let mut s = app_state.lock().await;
            if let Some(entry) = s.devices.get_mut(&info.hidraw_path) {
                entry.cmd_tx = cmd_tx;
                // Write-only settings never get a status event, so show the
                // value the user last saved (just re-applied above) rather
                // than a schema default. Real device events overwrite these.
                for (field, json_val) in &overrides {
                    entry
                        .status
                        .entry(field.clone())
                        .or_insert_with(|| serde_json::json!({"value": json_val, "type": null}));
                }
            }
        }

        let (event_tx, event_rx) = mpsc::channel::<EmitEvent>(64);

        // Forward EmitEvents to the state map; manage audio lifecycle from
        // radio_connection_status; apply chatmix on slider changes.
        tokio::spawn(forward_events(
            event_rx,
            Arc::clone(&app_state),
            signal_tx.clone(),
            info.hidraw_path.clone(),
            Arc::clone(&audio_shared),
            Arc::clone(&visibility_shared),
        ));

        // If a distinct sync interface is open, keep draining it for the
        // lifetime of this connection too, feeding its dispatched events into
        // the same channel `forward_events` above already consumes.
        let sync_listener = sync_transport
            .take()
            .map(|t| tokio::spawn(run_sync_listener(t, Arc::clone(&config), event_tx.clone())));

        match session.run_event_loop_with_commands(event_tx, cmd_rx).await {
            Err(EngineError::Io(ref io_e))
                if io_e.kind() == std::io::ErrorKind::UnexpectedEof
                    || io_e.kind() == std::io::ErrorKind::BrokenPipe =>
            {
                info!("headset disconnected: {friendly_name}");
            }
            Err(e) => error!("event loop error for {path_str}: {e}"),
            Ok(()) => info!("headset disconnected: {friendly_name}"),
        }

        if let Some(h) = sync_listener {
            h.abort();
        }

        // Release any sinks still alive (e.g. hidraw EOF while headset was on),
        // after the grace period in case the headset comes straight back.
        schedule_sink_release(&app_state, &audio_shared, &visibility_shared).await;

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Open the device's `sync_interface` hidraw node, when the config declares
/// one distinct from its `command_interface`. Returns `None` for every device
/// that doesn't (the common case — most families answer and notify on the
/// same interface), so callers can treat it as "nothing extra to do".
///
/// The raw SteelSeries spec only ever states this as a *different* interface
/// from the implicit command one when the device genuinely splits its wire
/// protocol that way; the command interface's own fd never carries these
/// reports for those devices; see [[project-v3-device-import]] for how this
/// was discovered (Nova 7 Gen2, confirmed against the decoded vendor spec —
/// `sync-interface` directive plus a real hidraw report-descriptor capture).
///
/// Does a fresh, cheap `hotplug::scan_existing` lookup rather than relying on
/// the hotplug watcher having already handed us the sync interface's
/// `DeviceInfo` — simpler than threading interface pairing through the
/// Added/Removed event dispatch, and the node is expected to already be
/// enumerated (same physical dongle, same USB configuration) whenever the
/// command interface is.
async fn open_sync_transport(
    config: &DeviceConfig,
    pid: u16,
    helper_sock: &Path,
) -> Option<HidTransport> {
    let hid = config.device.as_ref()?.hid.as_ref()?;
    let sync = hid.sync_interface.as_ref()?;
    if hid
        .command_interface
        .as_ref()
        .is_some_and(|cmd| cmd.interface == sync.interface)
    {
        return None; // same interface as command — nothing extra to open
    }

    let devs = match hotplug::scan_existing(&[pid]) {
        Ok(devs) => devs,
        Err(e) => {
            warn!("udev scan for sync interface failed: {e}");
            return None;
        }
    };
    let Some(dev) = devs
        .into_iter()
        .find(|d| d.interface_num == Some(sync.interface))
    else {
        debug!(
            "sync interface {} not (yet) enumerated for PID {pid:#06x} — will retry \
             next reconnect attempt",
            sync.interface
        );
        return None;
    };

    match hidraw_client::request_fd(helper_sock, &dev.hidraw_path.to_string_lossy()).await {
        Ok(fd) => match HidTransport::from_fd(fd) {
            Ok(t) => Some(t.with_synthetic_read_report_id(hid.unnumbered_reports)),
            Err(e) => {
                warn!("failed to open sync-interface transport for PID {pid:#06x}: {e}");
                None
            }
        },
        Err(e) => {
            warn!(
                "sync-interface fd request failed for PID {pid:#06x} iface {}: {e}",
                sync.interface
            );
            None
        }
    }
}

/// Continuously read raw interrupt reports from a device's sync interface and
/// forward any dispatched `EmitEvent`s into `event_tx` — the same channel
/// `forward_events` drains for the command interface's own event loop, so
/// sync-interface notifications (e.g. wireless-connection-changed) merge into
/// the same `AppState`/D-Bus status pipeline as everything else.
///
/// Runs for the lifetime of one connection (spawned/aborted alongside it in
/// `run_device`'s reconnect loop); exits on its own if the interface's fd
/// errors (e.g. dongle physically removed).
async fn run_sync_listener(
    mut transport: HidTransport,
    config: Arc<DeviceConfig>,
    event_tx: mpsc::Sender<EmitEvent>,
) {
    let dispatcher = SyncDispatcher::new(&config);
    loop {
        match transport.read_interrupt(Duration::from_secs(30)).await {
            Ok(report) => match dispatcher.dispatch(&report) {
                Ok(Some(result)) => {
                    if let Some(ev) = result.emit {
                        debug!(signal = %ev.signal, fields = ?ev.fields, "sync-interface event");
                        if event_tx.send(ev).await.is_err() {
                            return; // primary session's forwarder is gone
                        }
                    }
                    // `side_effects` aren't handled here: no shipped device's
                    // sync interface reports carry a side-effect call — only
                    // plain status-changed notifications.
                }
                Ok(None) => {} // report has no sync_events entry — ignore
                Err(e) => warn!("sync-interface dispatch error: {e:?}"),
            },
            Err(ReadError::Timeout) => {} // idle — keep listening
            Err(ReadError::Io(e)) => {
                warn!("sync-interface read error, stopping listener: {e}");
                return;
            }
        }
    }
}

/// Consumes `event_rx` for the lifetime of one device session: mirrors each
/// `EmitEvent` into `AppState`'s status map, signals D-Bus, and reacts to two
/// specific fields — driving the virtual-sink lifecycle from
/// `radio_connection_status` transitions and re-applying chatmix balance from
/// `chatmix_game`/`chatmix_chat`. Runs as its own spawned task so it can keep
/// draining events while `run_event_loop_with_commands` talks to the device.
async fn forward_events(
    mut event_rx: mpsc::Receiver<EmitEvent>,
    state_for_events: Arc<Mutex<AppState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
    hidraw_path: PathBuf,
    audio_for_task: Arc<Mutex<Option<audio::AudioSetup>>>,
    visibility_for_task: Arc<Mutex<Option<sink_visibility::LeaseGuard>>>,
) {
    // Edge-detect state: the device re-emits full status (including
    // radio_connection_status and chatmix_*) on every periodic poll,
    // not only on change. Without tracking the last-seen value here,
    // the audio lifecycle/redirect logic below would re-fire every
    // poll cycle (~10s) even while nothing changed, spamming pactl
    // calls against sinks that were already torn down.
    let mut last_radio_status: Option<String> = None;
    let mut last_chatmix: Option<(u8, u8)> = None;
    while let Some(ev) = event_rx.recv().await {
        debug!(signal = %ev.signal, fields = ?ev.fields, "sync event");
        let mut chatmix_changed = false;
        let mut radio_status: Option<String> = None;
        let mut setting_changed = false;
        {
            let mut s = state_for_events.lock().await;
            if let Some(entry) = s.devices.get_mut(&hidraw_path) {
                for (field, val) in &ev.fields {
                    let dt = ev.display_types.get(field).map(String::as_str);
                    let role = ev.roles.get(field).map(String::as_str);
                    let new_json = state::event_value_to_json(val, dt, role);
                    // A user-facing setting changed on the device itself (e.g.
                    // a button on the headset): the Device tab must follow.
                    if entry.status.get(field).and_then(|v| v.get("value")) != new_json.get("value")
                        && dbus::find_api_for_field(&entry.config, field).is_some()
                    {
                        setting_changed = true;
                    }
                    entry.status.insert(field.clone(), new_json);
                    match field.as_str() {
                        "chatmix_game" | "chatmix_chat" => chatmix_changed = true,
                        "radio_connection_status" => {
                            if let EventValue::Str(s) = val {
                                radio_status = Some(s.clone());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        let _ = signal_tx.send(SignalEvent::StatusChanged);
        if setting_changed {
            let json = {
                let s = state_for_events.lock().await;
                dbus::build_settings_json(&s)
            };
            let _ = signal_tx.send(SignalEvent::SettingsChanged { json });
        }

        // Drive audio sink lifecycle from the wireless connection event.
        // Only react on an actual transition — the device re-sends the
        // same radio_connection_status on every periodic poll, and
        // acting on every poll spams pactl against already-torn-down
        // sinks and repeatedly redirects the default sink.
        // Guards are never held across .await — take/set value, drop, then await.
        if let Some(ref status) = radio_status {
            let changed = last_radio_status.as_deref() != Some(status.as_str());
            last_radio_status = Some(status.clone());
            if changed {
                if is_radio_offline(status) {
                    schedule_sink_release(&state_for_events, &audio_for_task, &visibility_for_task)
                        .await;
                } else if status == "PAIRED_CONNECTED" || status == "CONNECTED" {
                    SINK_RELEASE.cancel();
                    let needs = audio_for_task.lock().await.is_none();
                    if needs {
                        match audio::setup_sinks().await {
                            Ok(s) => {
                                info!("headset wireless on: virtual sinks created");
                                let sink_name = s.physical_sink.clone();
                                // The loopbacks were recreated at 100 %, so
                                // re-apply the last known dial position.
                                if let Some((g, c)) = last_chatmix {
                                    audio::set_chatmix(&s, g, c).await;
                                }
                                *audio_for_task.lock().await = Some(s);
                                audio::restore_chat_streams().await;
                                maybe_start_hiding(
                                    &state_for_events,
                                    &visibility_for_task,
                                    sink_name,
                                )
                                .await;

                                // Redirect default sink to Arctis_Media on
                                // wireless (re)connect, mirroring the
                                // cold-start redirect. Without this, a
                                // reconnect after the initial session start
                                // (e.g. headset powered on later) never
                                // switches the default sink.
                                let redirect = state_for_events
                                    .lock()
                                    .await
                                    .general_settings
                                    .redirect_audio_on_connect;
                                if redirect {
                                    audio::set_default_sink(audio::MEDIA_SINK).await;
                                }
                            }
                            Err(e) => warn!("audio setup on reconnect failed: {e}"),
                        }
                    }
                }
            }
        }

        if chatmix_changed {
            let (game, chat) = {
                let s = state_for_events.lock().await;
                let e = s.devices.get(&hidraw_path);
                let g = e
                    .and_then(|e| e.status.get("chatmix_game"))
                    .and_then(|v| v["value"].as_u64())
                    .map(|v| v as u8);
                let c = e
                    .and_then(|e| e.status.get("chatmix_chat"))
                    .and_then(|v| v["value"].as_u64())
                    .map(|v| v as u8);
                (g, c)
            };
            if let (Some(g), Some(c)) = (game, chat) {
                if last_chatmix != Some((g, c)) {
                    last_chatmix = Some((g, c));
                    if let Some(setup) = audio_for_task.lock().await.as_ref() {
                        audio::set_chatmix(setup, g, c).await;
                    }
                }
            }
        }
    }
}

/// Pending virtual-sink removal; cancelled when the headset comes back within
/// the `sink_removal_delay_secs` grace period so the sinks are reused.
static SINK_RELEASE: deferred::Deferred = deferred::Deferred::new();

/// Removes the virtual sinks after the configured grace period. The
/// redirect-on-disconnect (default sink + active streams) runs when the delay
/// expires, right before the removal, so a quick reconnect leaves routing alone.
async fn schedule_sink_release(
    app_state: &Arc<Mutex<state::AppState>>,
    audio_shared: &Arc<Mutex<Option<audio::AudioSetup>>>,
    visibility_shared: &Arc<Mutex<Option<sink_visibility::LeaseGuard>>>,
) {
    let (delay, target) = {
        let s = app_state.lock().await;
        let g = &s.general_settings;
        (
            Duration::from_secs(g.sink_removal_delay_secs.into()),
            g.redirect_audio_on_disconnect
                .then(|| g.redirect_audio_on_disconnect_device.clone())
                .flatten(),
        )
    };
    let audio_shared = Arc::clone(audio_shared);
    let visibility_shared = Arc::clone(visibility_shared);
    SINK_RELEASE
        .schedule(delay, async move {
            // Set default and move active streams BEFORE removing virtual sinks
            // so playback is not interrupted on disconnect.
            if let Some(ref sink) = target {
                audio::set_default_sink(sink).await;
                audio::move_virtual_sink_inputs_to(sink).await;
            }
            let setup = audio_shared.lock().await.take();
            if let Some(s) = setup {
                info!("headset gone: removing virtual sinks");
                audio::teardown_sinks(s).await;
            }
            if let Some(refresher) = visibility_shared.lock().await.take() {
                refresher.stop().await;
            }
        })
        .await;
}

/// Starts the sink-visibility lease refresher for `sink_name` if the
/// `hide_physical_sink` setting is currently on and nothing is refreshing
/// yet. Shared between the cold-start/reconnect call sites in this file and
/// the settings-toggle handler in `dbus.rs` (same crate, so this private fn
/// is reachable from that child module without needing `pub`).
async fn maybe_start_hiding(
    app_state: &Arc<Mutex<AppState>>,
    visibility_shared: &Arc<Mutex<Option<sink_visibility::LeaseGuard>>>,
    sink_name: String,
) {
    let enabled = app_state.lock().await.general_settings.hide_physical_sink;
    if !enabled {
        return;
    }
    let mut guard = visibility_shared.lock().await;
    if guard.is_none() {
        *guard = Some(sink_visibility::LeaseGuard::start(sink_name));
    }
}

async fn cleanup_device(
    app_state: &Arc<Mutex<AppState>>,
    path: &PathBuf,
    pid: u16,
    signal_tx: &broadcast::Sender<SignalEvent>,
) {
    app_state.lock().await.devices.remove(path);
    let _ = signal_tx.send(SignalEvent::DeviceDisconnected { pid });
}

/// True when a `radio_connection_status` value means the headset is not on air.
fn is_radio_offline(status: &str) -> bool {
    status.contains("NOT_CONNECTED") || status == "DISCONNECTED"
}

/// True when the init snapshot reports the headset radio as offline (dongle
/// plugged, headset off). Devices without a radio status report false.
fn radio_offline_in_events(events: &[EmitEvent]) -> bool {
    events
        .iter()
        .filter_map(|ev| ev.fields.get("radio_connection_status"))
        .filter_map(|v| match v {
            EventValue::Str(s) => Some(s.as_str()),
            _ => None,
        })
        .next_back()
        .is_some_and(is_radio_offline)
}

/// Extract the initial chatmix_game and chatmix_chat values from device init events.
fn chatmix_from_events(events: &[EmitEvent]) -> (Option<u8>, Option<u8>) {
    let mut game = None;
    let mut chat = None;
    for ev in events {
        for (field, val) in &ev.fields {
            if let EventValue::Field(FieldValue::U8(v)) = val {
                match field.as_str() {
                    "chatmix_game" => game = Some(*v),
                    "chatmix_chat" => chat = Some(*v),
                    _ => {}
                }
            }
        }
    }
    (game, chat)
}

// ── Main ──────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> ExitCode {
    // Accept --log-level=<level> or --log-level <level>; falls back to RUST_LOG, then "info".
    let log_level = std::env::args() // nosemgrep: rust.lang.security.args.args — CLI flag parsing, not a security boundary
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|w| {
            if w[0] == "--log-level" {
                Some(w[1].clone())
            } else {
                w[0].strip_prefix("--log-level=").map(str::to_owned)
            }
        });

    // `ort` bridges ONNX Runtime's own C++ logging into `tracing` at `info`
    // (`ort::logging`/`ort::ep`/`ort::load_dynamic` targets) — graph
    // optimizer/session-init internals, not this daemon's own operational
    // log, hundreds of lines per RVC chain (re)build. Quieted by appending
    // `ort=warn` to whatever base filter is in effect — *appending*, not
    // just as an unreachable fallback default, because an explicit
    // `--log-level`/`RUST_LOG` (e.g. the installed systemd unit's own
    // `RUST_LOG=info,lam_daemon::focus_monitor=debug`) would otherwise
    // bypass the plain-"info" fallback entirely and this daemon's own
    // targeted overrides would keep letting ort's flood straight through.
    // Skipped only when the base filter already mentions `ort` itself
    // (e.g. `RUST_LOG=ort=debug` to deliberately see it again) — an
    // explicit ask always wins.
    let base_filter = log_level
        .or_else(|| std::env::var("RUST_LOG").ok())
        .unwrap_or_else(|| "info".to_owned());
    let filter_str = if base_filter.contains("ort") {
        base_filter
    } else {
        format!("{base_filter},ort=warn")
    };
    let filter = tracing_subscriber::EnvFilter::new(filter_str);

    tracing_subscriber::fmt().with_env_filter(filter).init();

    info!(
        "lam-daemon {} ({})",
        env!("LAM_VERSION"),
        env!("LAM_GIT_COMMIT")
    );

    let cfg_dirs = config_dirs();
    let dir_refs: Vec<&Path> = cfg_dirs.iter().map(PathBuf::as_path).collect();
    let configs = load_configs_from_dirs(&dir_refs);
    if configs.is_empty() {
        warn!(
            "no device configs found in [{}]",
            cfg_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    } else {
        info!("loaded {} device config(s)", configs.len());
    }

    let helper_sock = helper_sock_path();

    let gs_path = general_settings_path();
    let gs = general_settings::GeneralSettings::load_from_file(&gs_path);
    info!("general settings loaded from {}", gs_path.display());

    let app_state = Arc::new(Mutex::new(AppState {
        configs: configs.clone(),
        devices: HashMap::new(),
        config_dirs: cfg_dirs,
        general_settings: gs,
        general_settings_path: gs_path,
    }));

    let (signal_tx, signal_rx) = broadcast::channel::<SignalEvent>(64);

    // Global audio shared state: set when a device session sets up virtual sinks;
    // cleared on disconnect.  Shared with the EQ D-Bus interface for routing.
    let audio_shared: Arc<Mutex<Option<audio::AudioSetup>>> = Arc::new(Mutex::new(None));

    // Set only while the physical-sink-hiding setting is on AND a device is
    // connected with sinks set up; see `sink_visibility` for why this is a
    // lease-refresh task rather than a toggled second service.
    let visibility_shared: Arc<Mutex<Option<sink_visibility::LeaseGuard>>> =
        Arc::new(Mutex::new(None));

    // NC, VC, and mic-router shared state.
    let nc_runtime: Arc<Mutex<nc_manager::NcRuntime>> =
        Arc::new(Mutex::new(nc_manager::NcRuntime::new()));
    let vc_runtime: Arc<Mutex<vc_ladspa_chain::VcLadspaRuntime>> =
        Arc::new(Mutex::new(vc_ladspa_chain::VcLadspaRuntime::new()));
    let rvc_live_runtime: Arc<Mutex<rvc_live_chain::RvcLiveRuntime>> =
        Arc::new(Mutex::new(rvc_live_chain::RvcLiveRuntime::new()));
    let mic_router: Arc<Mutex<mic_router::MicRouterState>> =
        Arc::new(Mutex::new(mic_router::MicRouterState::new()));

    // Start D-Bus service.  On failure, continue without it (headless / test env).
    let dbus_conn = match dbus::start_dbus_service(
        Arc::clone(&app_state),
        signal_rx,
        signal_tx.clone(),
        user_settings_base_dir(),
        Arc::clone(&audio_shared),
        Arc::clone(&visibility_shared),
        Arc::clone(&nc_runtime),
        Arc::clone(&mic_router),
        Arc::clone(&vc_runtime),
        Arc::clone(&rvc_live_runtime),
        Arc::new(Mutex::new(vc_calibration::CalibrationSession::new())),
    )
    .await
    {
        Ok(c) => {
            // Fire-and-forget: re-apply NC/VC if their persisted config has
            // `autostart: true` — see `dbus::autostart_nc_and_vc`'s doc
            // comment. Spawned rather than awaited so a slow/absent
            // physical mic (`find_physical_source`'s own retry loop)
            // doesn't delay the rest of startup.
            tokio::spawn(dbus::autostart_nc_and_vc(
                user_settings_base_dir(),
                Arc::clone(&nc_runtime),
                Arc::clone(&vc_runtime),
                Arc::clone(&rvc_live_runtime),
                Arc::clone(&mic_router),
                signal_tx.clone(),
            ));
            info!("D-Bus service registered");
            Some(c)
        }
        Err(e) => {
            warn!("D-Bus service unavailable: {e}, continuing without D-Bus");
            None
        }
    };

    run_main_loop(
        configs,
        helper_sock,
        app_state,
        signal_tx,
        audio_shared,
        visibility_shared,
        nc_runtime,
        vc_runtime,
        rvc_live_runtime,
        mic_router,
        dbus_conn,
    )
    .await
}

/// Keep only devices that are useful to start a task for.
///
/// If the command interface for a given PID is present in the list, discard all
/// other interfaces for that PID — they would only produce fallback matches and
/// repeated device_init timeouts.  If the command interface is absent (headset
/// off, only dongle enumerated), keep them so the reconnect loop can wait for it.
fn filter_to_command_interfaces(
    devs: &[hotplug::DeviceInfo],
    configs: &[Arc<DeviceConfig>],
) -> Vec<hotplug::DeviceInfo> {
    use std::collections::HashSet;

    // Collect (pid, command_interface) pairs that ARE present in the list.
    let present_cmd: HashSet<(u16, u8)> = devs
        .iter()
        .flat_map(|d| {
            configs.iter().find_map(|c| {
                let pid_match = c
                    .device
                    .as_ref()
                    .and_then(|dev| dev.variants.as_ref())
                    .map(|vs| vs.iter().any(|v| v.product_id == d.pid))
                    .unwrap_or(false);
                if !pid_match {
                    return None;
                }
                let cmd = c
                    .device
                    .as_ref()
                    .and_then(|dev| dev.hid.as_ref())
                    .and_then(|h| h.command_interface.as_ref())
                    .map(|ci| ci.interface)?;
                if d.interface_num == Some(cmd) {
                    Some((d.pid, cmd))
                } else {
                    None
                }
            })
        })
        .collect();

    devs.iter()
        .filter(|d| {
            // Find the expected command interface for this PID (if any).
            let cmd_iface = configs.iter().find_map(|c| {
                let pid_match = c
                    .device
                    .as_ref()
                    .and_then(|dev| dev.variants.as_ref())
                    .map(|vs| vs.iter().any(|v| v.product_id == d.pid))
                    .unwrap_or(false);
                if !pid_match {
                    return None;
                }
                c.device
                    .as_ref()
                    .and_then(|dev| dev.hid.as_ref())
                    .and_then(|h| h.command_interface.as_ref())
                    .map(|ci| ci.interface)
            });

            match cmd_iface {
                // No command_interface in config — keep the device as-is.
                None => true,
                // Command interface defined and THIS device is it — keep.
                Some(cmd) if d.interface_num == Some(cmd) => true,
                // Command interface defined, this device is NOT it, but the
                // correct one IS present — skip to avoid a useless task.
                Some(cmd) if present_cmd.contains(&(d.pid, cmd)) => false,
                // Command interface defined but not yet enumerated — keep for
                // the reconnect loop (headset off, only dongle visible).
                _ => true,
            }
        })
        .cloned()
        .collect()
}

// Same rationale as `dbus::start_dbus_service`: one param per shared
// feature-runtime handle, matching the existing pattern.
#[allow(clippy::too_many_arguments)]
async fn run_main_loop(
    configs: Vec<Arc<DeviceConfig>>,
    helper_sock: PathBuf,
    app_state: Arc<Mutex<AppState>>,
    signal_tx: broadcast::Sender<SignalEvent>,
    audio_shared: Arc<Mutex<Option<audio::AudioSetup>>>,
    visibility_shared: Arc<Mutex<Option<sink_visibility::LeaseGuard>>>,
    nc_runtime: Arc<Mutex<nc_manager::NcRuntime>>,
    vc_runtime: Arc<Mutex<vc_ladspa_chain::VcLadspaRuntime>>,
    rvc_live_runtime: Arc<Mutex<rvc_live_chain::RvcLiveRuntime>>,
    mic_router: Arc<Mutex<mic_router::MicRouterState>>,
    dbus_conn: Option<zbus::Connection>,
) -> ExitCode {
    let existing = match hotplug::scan_existing(&[]) {
        Ok(devs) => devs,
        Err(e) => {
            warn!("udev enumeration failed: {e}");
            vec![]
        }
    };

    // For each PID, if the command interface is already present in the scanned
    // list, skip non-command interfaces — they would only produce fallback matches
    // and useless device_init timeouts.
    let existing = filter_to_command_interfaces(&existing, &configs);

    // (pid, interface_num, task_handle) — interface_num lets us identify and
    // abort wrong-interface fallback tasks when the correct one arrives later.
    let mut tasks: HashMap<PathBuf, (u16, Option<u8>, JoinHandle<()>)> = HashMap::new();

    for dev in existing {
        let iface_s = dev
            .interface_num
            .map_or_else(|| "?".to_string(), |i| i.to_string());
        if let Some(name) = find_bootloader_variant(&configs, dev.pid) {
            info!(
                "device at startup: {} PID={:#06x} is {name} in firmware update mode, \
                 not running device_init",
                dev.hidraw_path.display(),
                dev.pid
            );
            let _ = signal_tx.send(SignalEvent::DeviceFirmwareUpdateMode { pid: dev.pid, name });
            continue;
        }
        if let Some(cfg) = find_config(
            &configs,
            dev.pid,
            dev.interface_num,
            dev.product_name.as_deref(),
        ) {
            let name = cfg
                .device
                .as_ref()
                .and_then(|d| d.variants.as_ref())
                .and_then(|vs| vs.iter().find(|v| v.product_id == dev.pid))
                .and_then(|v| v.name.as_deref())
                .unwrap_or("unknown");
            info!(
                "device at startup: {} PID={:#06x} iface={} ({})",
                dev.hidraw_path.display(),
                dev.pid,
                iface_s,
                name
            );
            let cfg = Arc::clone(cfg);
            let sock = helper_sock.clone();
            let path = dev.hidraw_path.clone();
            let state = Arc::clone(&app_state);
            let stx = signal_tx.clone();
            let aud = Arc::clone(&audio_shared);
            let vis = Arc::clone(&visibility_shared);
            let (pid, iface_num) = (dev.pid, dev.interface_num);
            let handle = tokio::spawn(run_device(dev, cfg, sock, state, stx, aud, vis));
            tasks.insert(path, (pid, iface_num, handle));
        } else {
            info!(
                "no config for PID={:#06x} iface={}, skipping",
                dev.pid, iface_s
            );
        }
    }

    let (tx, mut rx) = mpsc::channel::<hotplug::HotplugEvent>(16);

    // Install SIGTERM handler once before the select! loop.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| warn!("SIGTERM handler unavailable: {e}"))
        .ok();

    let aud_on_remove = Arc::clone(&audio_shared);
    let vis_on_remove = Arc::clone(&visibility_shared);

    let mut dbus_lost = false;

    tokio::select! {
        res = hotplug::watch(vec![], tx) => {
            if let Err(e) = res {
                error!("hotplug watch failed: {e}");
            }
        }
        _ = async {
            while let Some(event) = rx.recv().await {
                match event {
                    hotplug::HotplugEvent::Added(dev) => {
                        let iface_s = dev
                            .interface_num
                            .map_or_else(|| "?".to_string(), |i| i.to_string());
                        if let Some(name) = find_bootloader_variant(&configs, dev.pid) {
                            info!(
                                "hotplug add: {} PID={:#06x} is {name} in firmware update \
                                 mode, not running device_init",
                                dev.hidraw_path.display(),
                                dev.pid
                            );
                            let _ = signal_tx.send(SignalEvent::DeviceFirmwareUpdateMode {
                                pid: dev.pid,
                                name,
                            });
                            continue;
                        }
                        if let Some(cfg) = find_config(&configs, dev.pid, dev.interface_num, dev.product_name.as_deref()) {
                            let cmd_iface = cfg
                                .device
                                .as_ref()
                                .and_then(|d| d.hid.as_ref())
                                .and_then(|h| h.command_interface.as_ref())
                                .map(|ci| ci.interface);

                            let is_correct_iface = cmd_iface
                                .is_none_or(|cmd| dev.interface_num == Some(cmd));

                            if is_correct_iface {
                                // Abort any fallback (wrong-interface) task that was
                                // waiting for this PID's correct interface to appear.
                                let fallbacks: Vec<PathBuf> = tasks
                                    .iter()
                                    .filter(|(_, (pid, iface, _))| {
                                        *pid == dev.pid
                                            && cmd_iface
                                                .is_some_and(|cmd| *iface != Some(cmd))
                                    })
                                    .map(|(k, _)| k.clone())
                                    .collect();
                                for k in fallbacks {
                                    if let Some((_, fi, handle)) = tasks.remove(&k) {
                                        info!(
                                            "aborting fallback task for {:?} iface={:?} \
                                             (correct iface={} now present)",
                                            k,
                                            fi,
                                            cmd_iface.unwrap_or(0)
                                        );
                                        handle.abort();
                                        // Remove the placeholder DeviceEntry that the
                                        // fallback task registered before being aborted,
                                        // otherwise build_status_json may pick it up and
                                        // return "{}" even though the correct interface is
                                        // already running.
                                        app_state.lock().await.devices.remove(&k);
                                    }
                                }
                            } else {
                                // Fallback match: skip if the correct interface is already running.
                                let cmd_running = cmd_iface.is_some_and(|cmd| {
                                    tasks.values().any(|(_, iface, _)| *iface == Some(cmd))
                                });
                                if cmd_running {
                                    info!(
                                        "hotplug add: skipping {} iface={} \
                                         (cmd iface={} already running)",
                                        dev.hidraw_path.display(),
                                        iface_s,
                                        cmd_iface.unwrap_or(0)
                                    );
                                    continue;
                                }
                            }

                            let name = cfg
                                .device
                                .as_ref()
                                .and_then(|d| d.variants.as_ref())
                                .and_then(|vs| vs.iter().find(|v| v.product_id == dev.pid))
                                .and_then(|v| v.name.as_deref())
                                .unwrap_or("unknown");
                            info!(
                                "hotplug add: {} PID={:#06x} iface={} ({})",
                                dev.hidraw_path.display(),
                                dev.pid,
                                iface_s,
                                name
                            );
                            // A missed remove event (USB reset) leaves the previous
                            // task for this device running; abort it so two tasks
                            // don't keep replacing each other's command channel.
                            let tracked: Vec<_> = tasks
                                .iter()
                                .map(|(k, (pid, iface, _))| (k.clone(), *pid, *iface))
                                .collect();
                            for k in superseded_tasks(
                                &tracked,
                                &dev.hidraw_path,
                                dev.pid,
                                dev.interface_num,
                            ) {
                                if let Some((_, _, handle)) = tasks.remove(&k) {
                                    info!("aborting stale task for {} (superseded)", k.display());
                                    handle.abort();
                                    app_state.lock().await.devices.remove(&k);
                                }
                            }

                            let cfg = Arc::clone(cfg);
                            let sock = helper_sock.clone();
                            let path = dev.hidraw_path.clone();
                            let state = Arc::clone(&app_state);
                            let stx = signal_tx.clone();
                            let aud = Arc::clone(&audio_shared);
                            let vis = Arc::clone(&visibility_shared);
                            let (pid, iface_num) = (dev.pid, dev.interface_num);
                            let handle = tokio::spawn(run_device(dev, cfg, sock, state, stx, aud, vis));
                            tasks.insert(path, (pid, iface_num, handle));
                        } else {
                            info!(
                                "no config for PID={:#06x} iface={}, skipping",
                                dev.pid, iface_s
                            );
                        }
                    }
                    hotplug::HotplugEvent::Removed(dev) => {
                        info!(
                            "hotplug remove: {} (PID={:#06x})",
                            dev.hidraw_path.display(), dev.pid
                        );
                        if is_managed_removal(tasks.keys(), &dev.hidraw_path) {
                            if let Some((_, _, handle)) = tasks.remove(&dev.hidraw_path) {
                                handle.abort();
                            }
                        } else {
                            // Not one of our device tasks (e.g. the headset's own USB
                            // port when the charging cable is unplugged, or any other
                            // HID device).  The dongle is still connected, so leave the
                            // virtual sinks and audio chains alone.  Caveat: if a
                            // config ever matches that port's PID it gets a task, and
                            // unplugging the cable tears everything down again.
                            info!(
                                "hotplug remove: {} not managed, ignoring",
                                dev.hidraw_path.display()
                            );
                            continue;
                        }
                        // The aborted task may not have reached its own teardown;
                        // take and destroy the sinks here unconditionally.
                        if let Some(setup) = aud_on_remove.lock().await.take() {
                            info!("dongle removed: removing virtual audio sinks");
                            audio::teardown_sinks(setup).await;
                        }
                        if let Some(refresher) = vis_on_remove.lock().await.take() {
                            refresher.stop().await;
                        }
                        mic_router::teardown(&mut *mic_router.lock().await).await;
                        nc_manager::teardown_nc(&mut *nc_runtime.lock().await).await;
                        vc_ladspa_chain::teardown_vc_ladspa(&mut *vc_runtime.lock().await).await;
                        rvc_live_chain::teardown_rvc(&mut *rvc_live_runtime.lock().await).await;
                        cleanup_device(&app_state, &dev.hidraw_path, dev.pid, &signal_tx).await;
                    }
                }
            }
        } => {}
        _ = tokio::signal::ctrl_c() => {
            info!("SIGINT received, shutting down");
        }
        _ = async {
            match sigterm.as_mut() {
                Some(s) => { s.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {
            info!("SIGTERM received, shutting down");
        }
        // The session bus can go away while we keep running (e.g. GNOME restarts it
        // on logout via gnome-session-restart-dbus.service).  zbus does not
        // reconnect, so exit and let systemd restart us on the new bus.
        _ = async {
            match dbus_conn.as_ref() {
                Some(c) => c.closed().await,
                None => std::future::pending::<()>().await,
            }
        } => {
            error!("D-Bus session bus connection lost, shutting down so systemd restarts the daemon");
            dbus_lost = true;
        }
    }

    // Tear down virtual audio sinks on any exit path.
    if let Some(setup) = audio_shared.lock().await.take() {
        info!("daemon exit: removing virtual audio sinks");
        audio::teardown_sinks(setup).await;
    }
    if let Some(refresher) = visibility_shared.lock().await.take() {
        refresher.stop().await;
    }
    mic_router::teardown(&mut *mic_router.lock().await).await;
    nc_manager::teardown_nc(&mut *nc_runtime.lock().await).await;
    vc_ladspa_chain::teardown_vc_ladspa(&mut *vc_runtime.lock().await).await;
    rvc_live_chain::teardown_rvc(&mut *rvc_live_runtime.lock().await).await;

    // Non-zero so `Restart=on-failure` brings the daemon back on the new bus.
    if dbus_lost {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Paths of already-tracked tasks that a newly added device supersedes: the
/// same hidraw path (a missed remove event), or the same PID and interface on
/// a different path (the node was renumbered across a USB reset). Left alone
/// they keep running detached and fight over the device's command channel.
fn superseded_tasks(
    tasks: &[(PathBuf, u16, Option<u8>)],
    new_path: &Path,
    new_pid: u16,
    new_iface: Option<u8>,
) -> Vec<PathBuf> {
    tasks
        .iter()
        .filter(|(path, pid, iface)| path == new_path || (*pid == new_pid && *iface == new_iface))
        .map(|(path, ..)| path.clone())
        .collect()
}

/// A hotplug removal only concerns us if a device task exists for that path.
/// Other HID devices (or a path already superseded by a newer task) must not
/// tear down the shared virtual sinks.
fn is_managed_removal<'a>(mut tracked: impl Iterator<Item = &'a PathBuf>, removed: &Path) -> bool {
    tracked.any(|p| p == removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use device_config::{DeviceSection, DeviceVariant};

    #[test]
    fn removal_of_tracked_path_is_managed() {
        let tracked = [PathBuf::from("/dev/hidraw5")];
        assert!(is_managed_removal(
            tracked.iter(),
            Path::new("/dev/hidraw5")
        ));
    }

    #[test]
    fn removal_of_unknown_path_is_ignored() {
        let tracked = [PathBuf::from("/dev/hidraw5")];
        assert!(!is_managed_removal(
            tracked.iter(),
            Path::new("/dev/hidraw9")
        ));
        assert!(!is_managed_removal([].iter(), Path::new("/dev/hidraw5")));
    }

    #[test]
    fn same_path_task_is_superseded() {
        let tasks = vec![(PathBuf::from("/dev/hidraw5"), 0x227e, Some(3))];
        let got = superseded_tasks(&tasks, Path::new("/dev/hidraw5"), 0x227e, Some(3));
        assert_eq!(got, vec![PathBuf::from("/dev/hidraw5")]);
    }

    #[test]
    fn renumbered_node_with_same_pid_and_iface_is_superseded() {
        let tasks = vec![(PathBuf::from("/dev/hidraw7"), 0x227e, Some(3))];
        let got = superseded_tasks(&tasks, Path::new("/dev/hidraw5"), 0x227e, Some(3));
        assert_eq!(got, vec![PathBuf::from("/dev/hidraw7")]);
    }

    #[test]
    fn other_interface_or_pid_is_kept() {
        let tasks = vec![
            (PathBuf::from("/dev/hidraw6"), 0x227e, Some(4)),
            (PathBuf::from("/dev/hidraw9"), 0x2202, Some(3)),
        ];
        let got = superseded_tasks(&tasks, Path::new("/dev/hidraw5"), 0x227e, Some(3));
        assert!(got.is_empty());
    }

    #[test]
    fn runtime_datadir_overrides_baked_one() {
        let got = resolve_system_datadir(
            Some("/home/u/.local/share/lam".into()),
            Some("/usr/share/lam"),
        );
        assert_eq!(got, Some(PathBuf::from("/home/u/.local/share/lam")));
    }

    #[test]
    fn empty_runtime_datadir_falls_back_to_baked() {
        let got = resolve_system_datadir(Some("".into()), Some("/usr/share/lam"));
        assert_eq!(got, Some(PathBuf::from("/usr/share/lam")));
        assert_eq!(resolve_system_datadir(None, None), None);
    }

    fn config_with_variants(variants: Vec<DeviceVariant>) -> Arc<DeviceConfig> {
        Arc::new(DeviceConfig {
            device: Some(DeviceSection {
                name: Some("Test Device".to_string()),
                variants: Some(variants),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    fn named_config(name: &str, variant: &str, pid: u16, iface: u8) -> Arc<DeviceConfig> {
        Arc::new(DeviceConfig {
            device: Some(DeviceSection {
                name: Some(name.to_string()),
                variants: Some(vec![DeviceVariant {
                    name: Some(variant.to_string()),
                    product_id: pid,
                    bootloader_pid: None,
                }]),
                hid: Some(device_config::HidConfig {
                    command_interface: Some(device_config::HidInterface {
                        interface: iface,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    #[test]
    fn find_config_matches_unknown_pid_by_variant_name() {
        let configs = vec![named_config(
            "SteelSeries Arctis Nova Elite",
            "Arctis Nova Elite",
            0x2244,
            3,
        )];
        let got = find_config(&configs, 0x2272, Some(3), Some("Arctis Nova Elite"));
        assert!(got.is_some());
    }

    #[test]
    fn find_config_name_match_ignores_case_and_vendor_prefix() {
        let configs = vec![named_config(
            "SteelSeries Arctis Nova Elite",
            "Arctis Nova Elite",
            0x2244,
            3,
        )];
        assert!(find_config(
            &configs,
            0x2272,
            Some(3),
            Some("steelseries arctis nova elite")
        )
        .is_some());
    }

    #[test]
    fn find_config_name_match_requires_command_interface() {
        let configs = vec![named_config(
            "SteelSeries Arctis Nova Elite",
            "Arctis Nova Elite",
            0x2244,
            3,
        )];
        assert!(find_config(&configs, 0x2272, Some(4), Some("Arctis Nova Elite")).is_none());
    }

    #[test]
    fn find_config_name_match_is_exact() {
        let configs = vec![named_config(
            "SteelSeries Arctis Nova Elite",
            "Arctis Nova Elite",
            0x2244,
            3,
        )];
        assert!(find_config(&configs, 0x2272, Some(3), Some("Arctis Nova")).is_none());
        assert!(find_config(&configs, 0x2272, Some(3), None).is_none());
    }

    #[test]
    fn find_config_prefers_pid_match_over_name() {
        let configs = vec![
            named_config("Other", "Arctis Nova Elite", 0x1111, 3),
            named_config(
                "SteelSeries Arctis Nova Elite",
                "Arctis Nova Elite",
                0x2244,
                3,
            ),
        ];
        let got = find_config(&configs, 0x2244, Some(3), Some("Arctis Nova Elite")).unwrap();
        assert_eq!(
            got.device.as_ref().unwrap().name.as_deref(),
            Some("SteelSeries Arctis Nova Elite")
        );
    }

    #[test]
    fn find_bootloader_variant_matches_bootloader_pid() {
        let configs = vec![config_with_variants(vec![DeviceVariant {
            name: Some("Test Variant".to_string()),
            product_id: 0x1234,
            bootloader_pid: Some(0x1235),
        }])];

        assert_eq!(
            find_bootloader_variant(&configs, 0x1235),
            Some("Test Variant".to_string())
        );
    }

    #[test]
    fn find_bootloader_variant_ignores_normal_product_id() {
        let configs = vec![config_with_variants(vec![DeviceVariant {
            name: Some("Test Variant".to_string()),
            product_id: 0x1234,
            bootloader_pid: Some(0x1235),
        }])];

        // 0x1234 is the normal product_id, not the bootloader_pid — must not match.
        assert_eq!(find_bootloader_variant(&configs, 0x1234), None);
    }

    #[test]
    fn find_bootloader_variant_returns_none_for_unknown_pid() {
        let configs = vec![config_with_variants(vec![DeviceVariant {
            name: Some("Test Variant".to_string()),
            product_id: 0x1234,
            bootloader_pid: Some(0x1235),
        }])];

        assert_eq!(find_bootloader_variant(&configs, 0x9999), None);
    }

    #[test]
    fn find_bootloader_variant_falls_back_to_device_name() {
        let configs = vec![config_with_variants(vec![DeviceVariant {
            name: None,
            product_id: 0x1234,
            bootloader_pid: Some(0x1235),
        }])];

        assert_eq!(
            find_bootloader_variant(&configs, 0x1235),
            Some("Test Device".to_string())
        );
    }

    #[test]
    fn find_bootloader_variant_none_when_variant_has_no_bootloader_pid() {
        let configs = vec![config_with_variants(vec![DeviceVariant {
            name: Some("Test Variant".to_string()),
            product_id: 0x1234,
            bootloader_pid: None,
        }])];

        assert_eq!(find_bootloader_variant(&configs, 0x1234), None);
    }

    // ── open_sync_transport ──────────────────────────────────────────────────

    use device_config::{HidConfig, HidInterface};

    fn config_with_hid(hid: Option<HidConfig>) -> DeviceConfig {
        DeviceConfig {
            device: Some(DeviceSection {
                name: Some("Test Device".to_string()),
                hid,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn open_sync_transport_none_when_no_hid_section() {
        let cfg = config_with_hid(None);
        assert!(open_sync_transport(&cfg, 0x1234, Path::new("/nonexistent"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn open_sync_transport_none_when_no_sync_interface_declared() {
        let cfg = config_with_hid(Some(HidConfig {
            command_interface: Some(HidInterface {
                interface: 3,
                ..Default::default()
            }),
            sync_interface: None,
            ..Default::default()
        }));
        assert!(open_sync_transport(&cfg, 0x1234, Path::new("/nonexistent"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn open_sync_transport_none_when_sync_matches_command_interface() {
        // The common case — most shipped devices answer and notify on the
        // same interface, so there's nothing extra to open.
        let cfg = config_with_hid(Some(HidConfig {
            command_interface: Some(HidInterface {
                interface: 3,
                ..Default::default()
            }),
            sync_interface: Some(HidInterface {
                interface: 3,
                ..Default::default()
            }),
            ..Default::default()
        }));
        assert!(open_sync_transport(&cfg, 0x1234, Path::new("/nonexistent"))
            .await
            .is_none());
    }

    #[tokio::test]
    async fn open_sync_transport_none_when_distinct_sync_interface_not_enumerated() {
        // sync_interface (5) genuinely differs from command_interface (3),
        // so this doesn't short-circuit — it falls through to the udev
        // lookup, which finds nothing for a PID no real device uses. Confirms
        // the "not currently enumerated" path degrades to None rather than
        // erroring, same as a headset that's off.
        let cfg = config_with_hid(Some(HidConfig {
            command_interface: Some(HidInterface {
                interface: 3,
                ..Default::default()
            }),
            sync_interface: Some(HidInterface {
                interface: 5,
                ..Default::default()
            }),
            ..Default::default()
        }));
        assert!(open_sync_transport(&cfg, 0xFFFF, Path::new("/nonexistent"))
            .await
            .is_none());
    }

    #[test]
    fn init_retry_waits_out_the_rest_of_the_minimum_interval() {
        assert_eq!(
            init_retry_delay(Duration::from_millis(200)),
            Duration::from_millis(2800)
        );
        assert_eq!(init_retry_delay(Duration::from_secs(30)), Duration::ZERO);
    }

    fn radio_event(status: &str) -> EmitEvent {
        EmitEvent {
            signal: "radio_connection".to_string(),
            fields: HashMap::from([(
                "radio_connection_status".to_string(),
                EventValue::Str(status.to_string()),
            )]),
            display_types: HashMap::new(),
            roles: HashMap::new(),
        }
    }

    #[test]
    fn offline_radio_statuses_are_detected() {
        assert!(is_radio_offline("NOT_CONNECTED"));
        assert!(is_radio_offline("DISCONNECTED"));
        assert!(!is_radio_offline("PAIRED_CONNECTED"));
        assert!(!is_radio_offline("CONNECTED"));
    }

    #[test]
    fn init_events_with_offline_radio_skip_sink_setup() {
        assert!(radio_offline_in_events(&[radio_event("NOT_CONNECTED")]));
        assert!(radio_offline_in_events(&[radio_event("DISCONNECTED")]));
    }

    #[test]
    fn init_events_with_connected_radio_allow_sink_setup() {
        assert!(!radio_offline_in_events(&[radio_event("PAIRED_CONNECTED")]));
    }

    #[test]
    fn init_events_without_radio_status_allow_sink_setup() {
        // Wired devices never report radio_connection_status.
        assert!(!radio_offline_in_events(&[]));
    }
}
