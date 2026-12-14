// Per-device runtime: wires the device-config DSL components (ApiExecutor,
// SyncReader, SyncDispatcher) to HidTransport, running the init sequence and
// the ongoing sync event read loop.

use std::collections::HashMap;
use std::os::unix::io::OwnedFd;
use std::time::Duration;

use device_config::api_executor::{ApiExecutor, ReadOp, WriteAction};
use device_config::codec::FieldValue;
use device_config::sync_dispatcher::{DispatchResult, EmitEvent, SyncDispatcher};
use device_config::sync_reader::SyncReader;
use device_config::{DeviceConfig, LifecycleCall, SyncReadEntry, Transport};
use hid_transport::{HidTransport, ReadError};
use tokio::sync::mpsc;
use tracing::warn;

use crate::engine_error::EngineError;
use crate::state::DeviceCommand;

// ── DeviceSession ─────────────────────────────────────────────────────────────

/// Owns a device's HID transport and its resolved DSL config.  Provides the
/// full device lifecycle: init sequence, startup sync read, and the ongoing
/// async sync event loop.
pub struct DeviceSession {
    config: DeviceConfig,
    transport: HidTransport,
}

impl DeviceSession {
    pub fn new(config: DeviceConfig, fd: OwnedFd) -> std::io::Result<Self> {
        let unnumbered = config
            .device
            .as_ref()
            .and_then(|d| d.hid.as_ref())
            .is_some_and(|h| h.unnumbered_reports);
        Ok(Self {
            config,
            transport: HidTransport::from_fd(fd)?.with_synthetic_read_report_id(unnumbered),
        })
    }

    // ── Public API ────────────────────────────────────────────────────────────

    /// Run the complete device init sequence:
    /// 1. `lifecycle.init` commands
    /// 2. Startup sync read (populates initial state)
    /// 3. `lifecycle.post_init` commands
    ///
    /// Returns all `EmitEvent`s produced by the sync read and any lifecycle
    /// calls that trigger reads (e.g. `sync_all`).
    pub async fn device_init(&mut self) -> Result<Vec<EmitEvent>, EngineError> {
        let mut events = self.run_lifecycle_hook("init").await?;
        events.extend(self.run_sync_read().await?);
        events.extend(self.run_lifecycle_hook("post_init").await?);
        Ok(events)
    }

    /// Execute all calls in the named lifecycle hook (`init`, `post_init`, or
    /// `shutdown`) and collect any emitted events.
    pub async fn run_lifecycle_hook(&mut self, hook: &str) -> Result<Vec<EmitEvent>, EngineError> {
        let calls = lifecycle_calls(&self.config, hook)?.to_vec();
        let mut events = Vec::new();
        for call in &calls {
            events.extend(self.dispatch_lifecycle_call(call).await?);
        }
        Ok(events)
    }

    /// Iterate all `sync_read` entries, request each struct from the device,
    /// and map the responses to `EmitEvent`s.
    pub async fn run_sync_read(&mut self) -> Result<Vec<EmitEvent>, EngineError> {
        let entries: Vec<SyncReadEntry> = {
            let sr = SyncReader::new(&self.config);
            sr.entries().to_vec()
        };

        let mut events = Vec::new();
        for entry in &entries {
            let read_op = {
                let api = ApiExecutor::new(&self.config);
                api.prepare_read(&entry.struct_name)
                    .map_err(EngineError::Api)?
            };

            let (response, stray_events) = self.execute_read_op(&read_op).await?;
            events.extend(stray_events);

            let fields = {
                let api = ApiExecutor::new(&self.config);
                api.parse_response(&entry.struct_name, &response)
                    .map_err(EngineError::Api)?
            };

            let evs = {
                let sr = SyncReader::new(&self.config);
                sr.map_entry(entry, &fields)
                    .map_err(EngineError::SyncRead)?
            };
            events.extend(evs);
        }
        Ok(events)
    }

    /// Read one raw interrupt report from the device, ignoring report content.
    /// Used in the reconnect loop to wait reactively for any sign of life from
    /// the dongle (e.g. a wireless-connection-changed notification) instead of
    /// sleeping a fixed interval between `device_init` retries.
    pub async fn read_any_report(&mut self, timeout: Duration) -> Result<Vec<u8>, EngineError> {
        self.transport
            .read_interrupt(timeout)
            .await
            .map_err(|e| match e {
                ReadError::Io(io_e) => EngineError::Io(io_e),
                ReadError::Timeout => EngineError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "read_any_report timed out",
                )),
            })
    }

    /// Dispatch a raw HID sync report through the sync event table.
    /// Returns `Ok(None)` when the command byte has no entry in `sync_events`.
    #[allow(dead_code)] // used in tests and by the upcoming D-Bus layer (E4)
    pub fn dispatch_sync_report(
        &self,
        report: &[u8],
    ) -> Result<Option<DispatchResult>, EngineError> {
        let dispatcher = SyncDispatcher::new(&self.config);
        dispatcher.dispatch(report).map_err(EngineError::Dispatch)
    }

    #[allow(dead_code)] // public API retained for callers that don't need command support
    /// Read sync reports in a loop and forward `EmitEvent`s to `tx`.
    /// Returns `Ok(())` when `tx` is dropped (engine shutting down) or when
    /// the device sends EOF.  Returns `Err` on unrecoverable transport errors.
    pub async fn run_event_loop(&mut self, tx: mpsc::Sender<EmitEvent>) -> Result<(), EngineError> {
        loop {
            let report = match self
                .transport
                .read_interrupt(Duration::from_millis(5000))
                .await
            {
                Ok(r) if r.is_empty() => return Ok(()), // EOF — device disconnected
                Ok(r) => r,
                Err(ReadError::Timeout) => continue,
                Err(ReadError::Io(e)) => return Err(EngineError::Io(e)),
            };

            let result = {
                let dispatcher = SyncDispatcher::new(&self.config);
                match dispatcher.dispatch(&report) {
                    Ok(r) => r,
                    Err(e) => {
                        warn!("malformed sync report: {e}");
                        continue;
                    }
                }
            };

            if let Some(dr) = result {
                if let Some(emit) = dr.emit {
                    if tx.send(emit).await.is_err() {
                        return Ok(()); // receiver dropped
                    }
                }
                for effect in dr.side_effects {
                    if let Err(e) = self.dispatch_call_by_name(&effect.call).await {
                        warn!("side effect '{}' failed: {e}", effect.call);
                    }
                }
            }
        }
    }

    /// Like `run_event_loop` but also handles `DeviceCommand`s from the D-Bus
    /// layer.  Returns `Ok(())` on clean shutdown or `Err` on transport failure.
    pub async fn run_event_loop_with_commands(
        &mut self,
        tx: mpsc::Sender<EmitEvent>,
        mut cmd_rx: mpsc::Receiver<DeviceCommand>,
    ) -> Result<(), EngineError> {
        use tokio::time::MissedTickBehavior;
        let mut periodic = tokio::time::interval(Duration::from_secs(10));
        periodic.set_missed_tick_behavior(MissedTickBehavior::Skip);
        periodic.tick().await; // skip first immediate tick — device_init already ran sync_all

        loop {
            tokio::select! {
                read_result = self.transport.read_interrupt(Duration::from_millis(5000)) => {
                    let report = match read_result {
                        Ok(r) if r.is_empty() => return Ok(()), // EOF
                        Ok(r) => r,
                        Err(ReadError::Timeout) => continue,
                        Err(ReadError::Io(e)) => return Err(EngineError::Io(e)),
                    };

                    let result = {
                        let dispatcher = SyncDispatcher::new(&self.config);
                        match dispatcher.dispatch(&report) {
                            Ok(r) => r,
                            Err(e) => {
                                warn!("malformed sync report: {e}");
                                continue;
                            }
                        }
                    };

                    if let Some(dr) = result {
                        if let Some(emit) = dr.emit {
                            if tx.send(emit).await.is_err() {
                                return Ok(()); // receiver dropped
                            }
                        }
                        for effect in dr.side_effects {
                            match self.dispatch_call_by_name(&effect.call).await {
                                Ok(side_events) => {
                                    for ev in side_events {
                                        if tx.send(ev).await.is_err() {
                                            return Ok(());
                                        }
                                    }
                                }
                                Err(e) => warn!("side effect '{}' failed: {e}", effect.call),
                            }
                        }
                    }
                }
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        Some(DeviceCommand::WriteApi { api_name, values }) => {
                            if let Err(e) = self.send_api_write(&api_name, &values).await {
                                warn!("D-Bus command '{api_name}' failed: {e}");
                            }
                        }
                        None => return Ok(()), // all senders dropped
                    }
                }
                _ = periodic.tick() => {
                    match self.run_sync_read().await {
                        Ok(events) => {
                            for ev in events {
                                if tx.send(ev).await.is_err() {
                                    return Ok(());
                                }
                            }
                        }
                        Err(e) => warn!("periodic sync_read failed: {e}"),
                    }
                }
            }
        }
    }

    // ── Private ───────────────────────────────────────────────────────────────

    async fn dispatch_lifecycle_call(
        &mut self,
        call: &LifecycleCall,
    ) -> Result<Vec<EmitEvent>, EngineError> {
        self.dispatch_call_by_name(&call.call).await
    }

    async fn dispatch_call_by_name(&mut self, name: &str) -> Result<Vec<EmitEvent>, EngineError> {
        if let Some(&(_, api_name, field, value)) =
            SIMPLE_U8_WRITES.iter().find(|(call, ..)| *call == name)
        {
            self.send_api_write(api_name, &u8_fields(&[(field, value)]))
                .await?;
            return Ok(vec![]);
        }
        match name {
            "save_to_flash" => {
                self.send_api_write("save_to_flash", &HashMap::new())
                    .await?;
                Ok(vec![])
            }
            "av6x02_init" => {
                self.send_api_write("av6x02_init", &HashMap::new()).await?;
                Ok(vec![])
            }
            // LAM does not implement Discord's microphone-certification
            // attribute exchange (no `apis:` entry backs this call in any
            // device config, on any device); accepted and ignored so the
            // init sequence that calls it doesn't fail.
            "discord_certified_set_attributes" => Ok(vec![]),
            "sync_all" | "send_init_wireless_connection_battery_status" => {
                self.run_sync_read().await
            }
            unknown => Err(EngineError::UnknownLifecycleCall(unknown.to_string())),
        }
    }

    #[cfg(test)]
    pub async fn write_api_direct(
        &mut self,
        api_name: &str,
        values: HashMap<String, FieldValue>,
    ) -> Result<(), EngineError> {
        self.send_api_write(api_name, &values).await
    }

    async fn send_api_write(
        &mut self,
        api_name: &str,
        values: &HashMap<String, FieldValue>,
    ) -> Result<(), EngineError> {
        let op = {
            let api = make_api_executor(&self.config);
            api.prepare_write(api_name, values)
                .map_err(EngineError::Api)?
        };
        for action in &op.actions {
            match action {
                WriteAction::Send { payload, transport } => match transport {
                    Transport::HidIo => {
                        self.transport
                            .write_interrupt(payload)
                            .await
                            .map_err(EngineError::Io)?;
                    }
                    Transport::HidFeature => {
                        self.transport
                            .write_feature(payload)
                            .map_err(EngineError::Io)?;
                    }
                },
                WriteAction::Sleep(duration) => {
                    tokio::time::sleep(*duration).await;
                }
            }
        }
        Ok(())
    }

    /// Returns the matched response bytes, plus any `EmitEvent`s recovered
    /// from stray reports buffered along the way (see below).
    async fn execute_read_op(
        &mut self,
        op: &ReadOp,
    ) -> Result<(Vec<u8>, Vec<EmitEvent>), EngineError> {
        match op.transport {
            Transport::HidIo => {
                self.transport
                    .write_interrupt(&op.request_bytes)
                    .await
                    .map_err(EngineError::Io)?;

                // The interrupt stream carries both command responses and
                // unsolicited device notifications.  Some devices (e.g. the
                // Nova Pro Omni) put both on the same report ID, so matching
                // on the ID alone can't tell a notification from the real
                // reply: match every leading constant the incoming struct
                // declares (report ID and, where the device echoes it, the
                // command byte).
                let mut stray_events = Vec::new();
                for _ in 0..8u8 {
                    let response = self
                        .transport
                        .read_interrupt(Duration::from_millis(1000))
                        .await
                        .map_err(|e| match e {
                            ReadError::Io(io_e) => EngineError::Io(io_e),
                            ReadError::Timeout => EngineError::Io(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "sync read timed out",
                            )),
                        })?;
                    if response.starts_with(&op.response_header) {
                        return Ok((response, stray_events));
                    }
                    // Wrong report ID/command — async notification buffered
                    // before the response (e.g. a stream-mix/chatmix push
                    // fired by a fresh radio-connect handshake during
                    // device_init). It's a legitimate sync_event, not noise —
                    // dispatch it through the same table `forward_events`
                    // uses so its value still reaches entry.status /
                    // SettingsChanged instead of being silently dropped.
                    let dispatched = {
                        let dispatcher = SyncDispatcher::new(&self.config);
                        dispatcher.dispatch(&response).ok().flatten()
                    };
                    if let Some(dr) = dispatched {
                        if let Some(emit) = dr.emit {
                            stray_events.push(emit);
                        }
                        for effect in dr.side_effects {
                            // Boxed: dispatch_call_by_name's "sync_all" arm
                            // calls run_sync_read, which calls back into
                            // execute_read_op — an async recursion cycle that
                            // needs indirection to have a finite-sized future.
                            match Box::pin(self.dispatch_call_by_name(&effect.call)).await {
                                Ok(side_events) => stray_events.extend(side_events),
                                Err(e) => warn!("side effect '{}' failed: {e}", effect.call),
                            }
                        }
                    }
                }
                Err(EngineError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "sync read: too many unexpected reports before response",
                )))
            }
            Transport::HidFeature => {
                // Unlike HID_IO, a bare HIDIOCGFEATURE doesn't select *which*
                // command's data comes back — the write side already knows
                // this (`write_api_direct` above calls `write_feature` before
                // anything else). A get-only read skipped that: it sent
                // nothing, so the device had no idea we wanted `command`'s
                // payload and just handed back its idle/default report
                // (zeros), which is why every field starting from the front
                // (`command`, then `report_id` once that was added) failed
                // its constant check. SET first, with the same encoded
                // request (report_id + command), to arm the device, then GET
                // to read back what it populated.
                self.transport
                    .write_feature(&op.request_bytes)
                    .map_err(EngineError::Io)?;

                let mut buf = vec![0u8; op.chunk_size];
                if let Some(&report_id) = op.request_bytes.first() {
                    buf[0] = report_id;
                }
                let n = self
                    .transport
                    .read_feature(&mut buf)
                    .map_err(EngineError::Io)?;
                buf.truncate(n);
                Ok((buf, Vec::new()))
            }
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn make_api_executor(config: &DeviceConfig) -> ApiExecutor<'_> {
    use device_config::biquad::{
        arctis5_commit_settings_payload, arctis5_eq_gains_payload, av6x02_eq_gains_payload,
        av6x02_init_payload,
    };
    use device_config::builtins::{
        arctis_pro_wireless_eq_bands_payload, arctis_pro_wireless_eq_preset_payload,
        dim_timer_write_payload, gamebuds_eq_bands_payload_args, gamebuds_sidetone_write_payload,
        gamebuds_transparency_write_payload, graphic_eq_gains_payload, high_gain_write_payload,
        muted_mic_brightness_write_payload, named_slot_signed_gains_payload_args,
        nova_pro_omni_mic_noise_reduction_write_payload, parametric_eq_bands_payload_args,
        parametric_eq_commit_payload_args, parametric_eq_name_payload_args,
        parametric_eq_named_slot_payload_args, power_timer_write_payload,
    };
    let mut exec = ApiExecutor::new(config);
    // Non-EQ builtins: genuinely device-specific logic, not data-parameterizable
    // the same way — they ignore `payload_transform_args`.
    exec.register_builtin("builtin:high_gain_write", |b, _args| {
        high_gain_write_payload(b)
    });
    exec.register_builtin("builtin:dim_timer_write", |b, _args| {
        dim_timer_write_payload(b)
    });
    exec.register_builtin("builtin:power_timer_write", |b, _args| {
        power_timer_write_payload(b)
    });
    exec.register_builtin("builtin:muted_mic_brightness_write", |b, _args| {
        muted_mic_brightness_write_payload(b)
    });
    exec.register_builtin(
        "builtin:nova_pro_omni_mic_noise_reduction_write",
        |b, _args| nova_pro_omni_mic_noise_reduction_write_payload(b),
    );

    // Generic EQ builtins: one function per shape, parameterised entirely by
    // `payload_transform_args` in each device's own YAML — see builtins.rs.
    exec.register_builtin("builtin:graphic_eq_gains", graphic_eq_gains_payload);
    exec.register_builtin(
        "builtin:parametric_eq_name",
        parametric_eq_name_payload_args,
    );
    exec.register_builtin(
        "builtin:parametric_eq_bands",
        parametric_eq_bands_payload_args,
    );
    exec.register_builtin(
        "builtin:parametric_eq_commit",
        parametric_eq_commit_payload_args,
    );
    // GameBuds: reuses `builtin:parametric_eq_name` (its name message matches
    // the generic shape exactly) but needs its own band-data builtin — its
    // band message has no `connection_type` byte, unlike the generic one.
    exec.register_builtin("builtin:gamebuds_eq_bands", gamebuds_eq_bands_payload_args);
    exec.register_builtin("builtin:gamebuds_sidetone_write", |b, _args| {
        gamebuds_sidetone_write_payload(b)
    });
    exec.register_builtin("builtin:gamebuds_transparency_write", |b, _args| {
        gamebuds_transparency_write_payload(b)
    });
    exec.register_builtin(
        "builtin:parametric_eq_named_slot",
        parametric_eq_named_slot_payload_args,
    );
    exec.register_builtin(
        "builtin:named_slot_signed_gains",
        named_slot_signed_gains_payload_args,
    );

    // Driver-computed biquad EQ (real DSP, chip-flavoured, no per-device
    // args needed — see biquad.rs). Shared verbatim by Arctis 7 and Arctis 1
    // Wireless (AV6X02); Arctis 5 (CX20892) is its own flavour so far.
    exec.register_builtin("builtin:av6x02_eq_gains", av6x02_eq_gains_payload);
    exec.register_builtin("builtin:av6x02_init", av6x02_init_payload);
    exec.register_builtin("builtin:arctis5_eq_gains", arctis5_eq_gains_payload);
    exec.register_builtin(
        "builtin:arctis5_commit_settings",
        arctis5_commit_settings_payload,
    );

    // Arctis Pro Wireless's plain-integer graphic EQ (no biquad math) split
    // into its two vendor-mandated HID_IO messages — see builtins.rs.
    exec.register_builtin("builtin:arctis_pro_wireless_eq_bands", |b, _args| {
        arctis_pro_wireless_eq_bands_payload(b)
    });
    exec.register_builtin("builtin:arctis_pro_wireless_eq_preset", |b, _args| {
        arctis_pro_wireless_eq_preset_payload(b)
    });
    exec
}

fn lifecycle_calls<'a>(
    config: &'a DeviceConfig,
    hook: &str,
) -> Result<&'a [LifecycleCall], EngineError> {
    let lc = match config.lifecycle.as_ref() {
        Some(lc) => lc,
        None => {
            return match hook {
                "init" | "post_init" | "shutdown" => Ok(&[]),
                _ => Err(EngineError::UnknownLifecycleHook(hook.to_string())),
            };
        }
    };
    match hook {
        "init" => Ok(lc.init.as_deref().unwrap_or(&[])),
        "post_init" => Ok(lc.post_init.as_deref().unwrap_or(&[])),
        "shutdown" => Ok(lc.shutdown.as_deref().unwrap_or(&[])),
        _ => Err(EngineError::UnknownLifecycleHook(hook.to_string())),
    }
}

/// Lifecycle call name -> (api_name, field_name, value) for calls that just
/// write a single fixed `u8` field and emit nothing. Looked up by
/// `dispatch_call_by_name` before falling back to the calls that need
/// bespoke handling (dynamic args, empty payload, or a different return type).
const SIMPLE_U8_WRITES: &[(&str, &str, &str, u8)] = &[
    ("enable_sonar", "set_sonar_present", "is_present", 1),
    ("disable_sonar", "set_sonar_present", "is_present", 0),
    ("reset_eq_preset", "selected_eq_preset", "eq_preset", 0),
    ("enable_chatmix", "software_chatmix_status", "status", 1),
    ("disable_chatmix", "software_chatmix_status", "status", 0),
];

fn u8_fields(pairs: &[(&str, u8)]) -> HashMap<String, FieldValue> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), FieldValue::U8(*v)))
        .collect()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use device_config::sync_dispatcher::EventValue;
    use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};

    fn make_pair() -> (OwnedFd, OwnedFd) {
        // SOCK_SEQPACKET preserves message boundaries: each write() is a
        // separate read(), matching the per-report semantics of real hidraw fds.
        socketpair(
            AddressFamily::Unix,
            SockType::SeqPacket,
            None,
            SockFlag::SOCK_CLOEXEC,
        )
        .expect("socketpair")
    }

    fn cfg(yaml: &str) -> DeviceConfig {
        serde_yaml::from_str(yaml).unwrap()
    }

    // ── E1-S4: init sequence ──────────────────────────────────────────────────

    #[tokio::test]
    async fn device_init_with_empty_config_succeeds() {
        let (engine_fd, _peer) = make_pair();
        let mut session = DeviceSession::new(cfg("{}"), engine_fd).expect("from_fd");
        let events = session.device_init().await.unwrap();
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn device_init_unknown_call_returns_error() {
        let (engine_fd, _peer) = make_pair();
        let mut session = DeviceSession::new(
            cfg(r#"
lifecycle:
  init:
    - call: reticulate_splines
"#),
            engine_fd,
        )
        .expect("from_fd");
        assert!(matches!(
            session.device_init().await.unwrap_err(),
            EngineError::UnknownLifecycleCall(s) if s == "reticulate_splines"
        ));
    }

    #[tokio::test]
    async fn device_init_sends_write_command() {
        let (engine_fd, peer_fd) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
structs:
  save_to_flash:
    - {name: report_id, type: uint8, constant: 0x06}
    - {name: command,   type: uint8, constant: 0x09}
apis:
  save_to_flash:
    write: {transport: HID_IO, chunk_size: 8}
lifecycle:
  init:
    - call: save_to_flash
"#),
            engine_fd,
        )
        .expect("from_fd");

        let task = tokio::spawn(async move {
            let mut s = session;
            s.device_init().await
        });

        // Read what the engine sent.
        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("engine should have sent a report");

        let events = task.await.unwrap().unwrap();
        assert!(events.is_empty());
        // First two bytes are the struct constants; rest is zero padding.
        assert_eq!(received[0], 0x06); // report_id constant
        assert_eq!(received[1], 0x09); // command constant
        assert_eq!(&received[2..], &[0u8; 6]);
    }

    #[tokio::test]
    async fn reset_eq_preset_lifecycle_selects_flat() {
        let (engine_fd, peer_fd) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
structs:
  selected_eq_preset:
    - {name: report_id, type: uint8, constant: 0x06}
    - {name: command,   type: uint8, constant: 0x2E}
    - {name: eq_preset, type: uint8, range: [0, 18]}
apis:
  selected_eq_preset:
    write: {transport: HID_IO, chunk_size: 8}
lifecycle:
  init:
    - call: reset_eq_preset
"#),
            engine_fd,
        )
        .expect("from_fd");

        let task = tokio::spawn(async move {
            let mut s = session;
            s.device_init().await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("engine should have sent the flat preset report");

        task.await.unwrap().unwrap();
        assert_eq!(&received[..3], &[0x06, 0x2E, 0x00]);
    }

    #[tokio::test]
    async fn shutdown_hook_sends_correct_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
structs:
  save_to_flash:
    - {name: report_id, type: uint8, constant: 0x06}
    - {name: command,   type: uint8, constant: 0x09}
apis:
  save_to_flash:
    write: {transport: HID_IO, chunk_size: 4}
lifecycle:
  shutdown:
    - call: save_to_flash
"#),
            engine_fd,
        )
        .expect("from_fd");

        let task = tokio::spawn(async move {
            let mut s = session;
            s.run_lifecycle_hook("shutdown").await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();

        task.await.unwrap().unwrap();
        assert_eq!(&received[..2], &[0x06, 0x09]);
    }

    #[tokio::test]
    async fn run_lifecycle_hook_unknown_name_errors() {
        let (engine_fd, _peer) = make_pair();
        let mut session = DeviceSession::new(cfg("{}"), engine_fd).expect("from_fd");
        assert!(matches!(
            session.run_lifecycle_hook("flurp").await.unwrap_err(),
            EngineError::UnknownLifecycleHook(s) if s == "flurp"
        ));
    }

    #[tokio::test]
    async fn run_sync_read_sends_request_and_maps_response() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  audio_settings:
    outgoing:
      - {name: report_id,  type: uint8, constant: 0x00}
      - {name: command,    type: uint8, constant: 0x45}
    incoming:
      - {name: report_id,  type: uint8, constant: 0x00}
      - {name: command,    type: uint8, constant: 0x45}
      - {name: mic_volume, type: uint8}
apis:
  audio_settings:
    read: {transport: HID_IO, chunk_size: 8}
sync_read:
  - struct: audio_settings
    maps:
      - {emit: mic_volume_changed, field: mic_volume}
"#);
        let session_config = config.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
            let result = s.run_sync_read().await;
            let _ = tx.send(result);
        });

        // Serve the read: receive the request, send back a response.
        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        peer.read_interrupt(Duration::from_millis(500))
            .await
            .expect("engine should send read request");

        let mut resp = vec![0u8; 8];
        resp[0] = 0x00; // report_id
        resp[1] = 0x45; // command
        resp[2] = 42; // mic_volume
        peer.write_interrupt(&resp).await.unwrap();

        task.await.unwrap();
        let events = rx.await.unwrap().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].signal, "mic_volume_changed");
    }

    /// Regression test for the Nova 7 Gen2 device_init hang: a real
    /// hid-recorder capture on a bug reporter's own hardware showed the
    /// device's actual reply starting directly with the command byte, no
    /// leading report_id — confirmed via the HID descriptor having no
    /// Report ID tag at all. Linux hidraw needs a synthetic report_id byte
    /// on writes regardless but never adds one back on reads, so every real
    /// reply was silently misclassified as a stray event and discarded,
    /// forever. `hid.unnumbered_reports: true` makes `DeviceSession`
    /// synthesize the byte back onto every read so the existing struct
    /// layout (report_id assumed first, symmetric with the write side)
    /// still applies without any byte-offset changes.
    #[tokio::test]
    async fn run_sync_read_with_unnumbered_reports_prepends_missing_report_id() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
device:
  hid:
    unnumbered_reports: true
structs:
  audio_settings:
    outgoing:
      - {name: report_id,  type: uint8, constant: 0x00}
      - {name: command,    type: uint8, constant: 0x45}
    incoming:
      - {name: report_id,  type: uint8, constant: 0x00}
      - {name: command,    type: uint8, constant: 0x45}
      - {name: mic_volume, type: uint8}
apis:
  audio_settings:
    read: {transport: HID_IO, chunk_size: 8}
sync_read:
  - struct: audio_settings
    maps:
      - {emit: mic_volume_changed, field: mic_volume}
"#);
        let session_config = config.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
            let result = s.run_sync_read().await;
            let _ = tx.send(result);
        });

        // Serve the read: receive the request (still framed with the
        // synthetic leading byte — writes are unaffected), reply with the
        // REAL device framing — no leading report_id, command byte first.
        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        peer.read_interrupt(Duration::from_millis(500))
            .await
            .expect("engine should send read request");

        let resp = [0x45u8, 42, 0, 0, 0, 0, 0]; // no leading 0x00
        peer.write_interrupt(&resp).await.unwrap();

        task.await.unwrap();
        let events = rx.await.unwrap().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].signal, "mic_volume_changed");
    }

    /// Arctis Pro Wireless, shipped config and replies as framed on hardware:
    /// no report_id and no echoed command byte (`0x12` -> `06 01 0c ...`),
    /// and a battery level of 0-4 in the first byte of the `0x40` reply.
    #[tokio::test]
    async fn arctis_pro_wireless_sync_read_decodes_hardware_replies() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let config =
            device_config::load(&dir.join("arctis_pro_wireless.yaml"), &[dir.as_path()]).unwrap();

        for (raw_level, percent) in [(0u8, 0u8), (1, 25), (2, 50), (3, 75), (4, 100)] {
            let (engine_fd, peer_fd) = make_pair();
            let session_config = config.clone();
            let task = tokio::spawn(async move {
                let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
                s.run_sync_read().await
            });
            let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");

            let request = peer
                .read_interrupt(Duration::from_millis(500))
                .await
                .expect("settings request");
            assert_eq!(&request[..3], [0x00, 0x12, 0xAA]);
            let mut settings = [0u8; 32];
            settings[..20]
                .copy_from_slice(&[6, 1, 12, 0, 2, 1, 10, 0, 0, 0, 0, 3, 1, 0, 0, 6, 6, 6, 6, 6]);
            peer.write_interrupt(&settings).await.unwrap();

            let request = peer
                .read_interrupt(Duration::from_millis(500))
                .await
                .expect("battery request");
            assert_eq!(&request[..3], [0x00, 0x40, 0xAA]);
            let mut battery = [0u8; 32];
            battery[0] = raw_level;
            peer.write_interrupt(&battery).await.unwrap();

            let events = task.await.unwrap().unwrap();
            let value = |signal: &str, field: &str| {
                events
                    .iter()
                    .find(|e| e.signal == signal)
                    .unwrap_or_else(|| panic!("{signal} not emitted"))
                    .fields[field]
                    .clone()
            };
            let u8_value = |v| EventValue::Field(FieldValue::U8(v));
            assert_eq!(value("sidetone_changed", "sidetone"), u8_value(6));
            assert_eq!(value("off_time_changed", "off_time"), u8_value(12));
            assert_eq!(
                value("display_timeout_changed", "display_timeout"),
                u8_value(3)
            );
            assert_eq!(value("custom_eq_changed", "band_8000"), u8_value(6));
            assert_eq!(
                value("battery_changed", "battery_level"),
                u8_value(percent),
                "raw level {raw_level}"
            );
        }
    }

    /// Arctis Nova 3 wired (1038:12ec), shipped config: interface 3 is a
    /// Consumer Control node (media keys, Report ID 3), the vendor page
    /// 0xFFC0 with Report ID 6 in/out lives on interface 4 (descriptors in a
    /// real bug report, #92). Commands sent to interface 3 never get a reply,
    /// so the headset was never seen as connected.
    #[test]
    fn arctis_nova_3_commands_go_to_the_vendor_interface() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let config =
            device_config::load(&dir.join("arctis_nova_3.yaml"), &[dir.as_path()]).unwrap();
        let hid = config
            .device
            .as_ref()
            .and_then(|d| d.hid.as_ref())
            .expect("hid section");
        assert_eq!(hid.command_interface.as_ref().unwrap().interface, 4);
    }

    /// Arctis Nova 5 (1038:2232), shipped config, reply as framed on
    /// hardware: the iface 3 HID descriptor has no Report ID tag, so the
    /// `0xB0` status reply starts directly with the command byte
    /// (`b0 <radio> <unused> <battery> <charging> <game> <chat>`, the same
    /// layout HeadsetControl reads). Without `unnumbered_reports` the reply
    /// was discarded as a stray event, `device_init` timed out forever and
    /// the daemon waited for a wireless event that never came (#94).
    #[tokio::test]
    async fn arctis_nova_5_status_read_decodes_unnumbered_reply() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let config = device_config::load(&dir.join("nova_5.yaml"), &[dir.as_path()]).unwrap();

        let (engine_fd, peer_fd) = make_pair();
        let session_config = config.clone();
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
            let read_op = {
                let api = ApiExecutor::new(&s.config);
                api.prepare_read("headset_status").unwrap()
            };
            let (response, _stray) = s.execute_read_op(&read_op).await?;
            let api = ApiExecutor::new(&s.config);
            Ok::<_, EngineError>(api.parse_response("headset_status", &response).unwrap())
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let request = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("status request");
        assert_eq!(&request[..2], [0x00, 0xB0]);

        // Real framing: command byte first, no leading report_id.
        let mut reply = [0u8; 64];
        reply[..7].copy_from_slice(&[0xB0, 0x03, 0x00, 0x63, 0x03, 0x64, 0x32]);
        peer.write_interrupt(&reply).await.unwrap();

        let fields = task.await.unwrap().unwrap();
        assert_eq!(fields["radio_connection_status"], FieldValue::U8(3));
        assert_eq!(fields["battery_status"], FieldValue::U8(99));
        assert_eq!(fields["charging_status"], FieldValue::U8(3));
        assert_eq!(fields["chatmix_game"], FieldValue::U8(100));
        assert_eq!(fields["chatmix_chat"], FieldValue::U8(50));
    }

    /// Regression test for the Nova Pro Omni init hang: a device that shares
    /// one report ID across both async notifications and command replies
    /// (confirmed by its HID report descriptor, which declares numbered
    /// reports but never a second ID for "notification vs. reply") can send
    /// an unsolicited report between our write and the real answer. Matching
    /// on report ID alone can't tell them apart — the drain loop must also
    /// check the echoed command byte, or it hands the notification to
    /// `parse_response` as if it were the reply, permanently failing the
    /// struct's `command` constant check.
    #[tokio::test]
    async fn run_sync_read_skips_async_notification_sharing_the_reply_report_id() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  audio_settings:
    outgoing:
      - {name: report_id,  type: uint8, constant: 0x01}
      - {name: command,    type: uint8, constant: 0x20}
    incoming:
      - {name: report_id,  type: uint8, constant: 0x01}
      - {name: command,    type: uint8, constant: 0x20}
      - {name: mic_volume, type: uint8}
apis:
  audio_settings:
    read: {transport: HID_IO, chunk_size: 8}
sync_read:
  - struct: audio_settings
    maps:
      - {emit: mic_volume_changed, field: mic_volume}
"#);
        let session_config = config.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
            let result = s.run_sync_read().await;
            let _ = tx.send(result);
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        peer.read_interrupt(Duration::from_millis(500))
            .await
            .expect("engine should send read request");

        // Unsolicited notification: same report ID (0x01) as the real reply,
        // different command byte — must NOT be mistaken for the response.
        let mut notification = vec![0u8; 8];
        notification[0] = 0x01; // report_id — same as the real reply
        notification[1] = 0xb0; // command — a device-initiated push, not 0x20
        peer.write_interrupt(&notification).await.unwrap();

        let mut resp = vec![0u8; 8];
        resp[0] = 0x01; // report_id
        resp[1] = 0x20; // command — the actual reply
        resp[2] = 42; // mic_volume
        peer.write_interrupt(&resp).await.unwrap();

        task.await.unwrap();
        let events = rx.await.unwrap().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].signal, "mic_volume_changed");
    }

    /// Regression test for the Nova Elite "missing sliders on cold daemon
    /// start" bug: a report buffered ahead of a sync_read reply isn't always
    /// noise — if its command byte matches a `sync_events` entry (e.g. the
    /// stream-mix push fired by a fresh radio-connect handshake happening
    /// right as device_init runs), it must still be dispatched and its
    /// EmitEvent surfaced, not silently discarded like a true stray report.
    #[tokio::test]
    async fn run_sync_read_captures_known_sync_event_buffered_before_the_reply() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  audio_settings:
    outgoing:
      - {name: report_id,  type: uint8, constant: 0x01}
      - {name: command,    type: uint8, constant: 0x20}
    incoming:
      - {name: report_id,  type: uint8, constant: 0x01}
      - {name: command,    type: uint8, constant: 0x20}
      - {name: mic_volume, type: uint8}
apis:
  audio_settings:
    read: {transport: HID_IO, chunk_size: 8}
sync_read:
  - struct: audio_settings
    maps:
      - {emit: mic_volume_changed, field: mic_volume}
sync_events:
  0x47:
    emit: stream_mix_changed
    fields:
      - {name: stream_main, byte: 2}
"#);
        let session_config = config.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
            let result = s.run_sync_read().await;
            let _ = tx.send(result);
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        peer.read_interrupt(Duration::from_millis(500))
            .await
            .expect("engine should send read request");

        // Buffered ahead of the reply: a known sync_event (0x47, stream mix),
        // same as what a real reconnect handshake fires unsolicited.
        let mut stream_mix = vec![0u8; 8];
        stream_mix[0] = 0x01;
        stream_mix[1] = 0x47;
        stream_mix[2] = 75; // stream_main
        peer.write_interrupt(&stream_mix).await.unwrap();

        let mut resp = vec![0u8; 8];
        resp[0] = 0x01;
        resp[1] = 0x20;
        resp[2] = 42; // mic_volume
        peer.write_interrupt(&resp).await.unwrap();

        task.await.unwrap();
        let events = rx.await.unwrap().unwrap();
        assert_eq!(
            events.len(),
            2,
            "both the stray sync_event and the sync_read reply must surface"
        );
        assert!(events.iter().any(|e| e.signal == "stream_mix_changed"));
        assert!(events.iter().any(|e| e.signal == "mic_volume_changed"));
    }

    // ── E1-S5: async event loop ───────────────────────────────────────────────

    #[tokio::test]
    async fn dispatch_sync_report_emits_known_event() {
        let (engine_fd, _peer) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
sync_events:
  0x42:
    emit: battery_changed
    fields:
      - {name: level, byte: 2}
"#),
            engine_fd,
        )
        .expect("from_fd");

        let report = [0x00u8, 0x42, 80, 0, 0, 0, 0, 0]; // level = 80
        let result = session
            .dispatch_sync_report(&report)
            .unwrap()
            .expect("should dispatch");

        let emit = result.emit.unwrap();
        assert_eq!(emit.signal, "battery_changed");
        assert_eq!(
            emit.fields["level"],
            device_config::sync_dispatcher::EventValue::Field(FieldValue::U8(80))
        );
    }

    #[tokio::test]
    async fn dispatch_sync_report_returns_none_for_unknown_command() {
        let (engine_fd, _peer) = make_pair();
        let session = DeviceSession::new(cfg("{}"), engine_fd).expect("from_fd");
        let report = [0x00u8, 0xFF, 0x00, 0x00];
        assert!(session.dispatch_sync_report(&report).unwrap().is_none());
    }

    #[tokio::test]
    async fn run_event_loop_dispatches_report_to_channel() {
        let (engine_fd, peer_fd) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
sync_events:
  0x10:
    emit: status_update
    fields: []
"#),
            engine_fd,
        )
        .expect("from_fd");

        let (event_tx, mut event_rx) = mpsc::channel(8);

        let task = tokio::spawn(async move {
            let mut s = session;
            s.run_event_loop(event_tx).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let report = [0x00u8, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        peer.write_interrupt(&report).await.unwrap();

        let event = tokio::time::timeout(Duration::from_millis(500), event_rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("channel closed prematurely");
        assert_eq!(event.signal, "status_update");

        // Shut down: drop the channel so the loop exits on next recv.
        drop(event_rx);
        // Also close the peer to trigger EOF / IO error so the loop unblocks.
        drop(peer);
        // The task should finish (either Ok or Err(Io)).
        let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
    }

    #[tokio::test]
    async fn run_event_loop_skips_unknown_command_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
sync_events:
  0x20:
    emit: known_event
    fields: []
"#),
            engine_fd,
        )
        .expect("from_fd");

        let (event_tx, mut event_rx) = mpsc::channel(8);

        let task = tokio::spawn(async move {
            let mut s = session;
            s.run_event_loop(event_tx).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        // Unknown command — should be skipped without error.
        peer.write_interrupt(&[0x00u8, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])
            .await
            .unwrap();
        // Known command — should be dispatched.
        peer.write_interrupt(&[0x00u8, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])
            .await
            .unwrap();

        let event = tokio::time::timeout(Duration::from_millis(500), event_rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        assert_eq!(event.signal, "known_event");

        drop(event_rx);
        drop(peer);
        let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
    }

    // ── E6-S3: custom EQ write (builtin:custom_eq_gains) ─────────────────────

    #[tokio::test]
    async fn write_custom_eq_converts_float_gains_to_firmware_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  custom_eq:
    - {name: report_id, type: uint8,   constant: 0x06}
    - {name: command,   type: uint8,   constant: 0x33}
    - {name: gain1,     type: float32, range: [-10.0, 10.0]}
    - {name: gain2,     type: float32, range: [-10.0, 10.0]}
    - {name: gain3,     type: float32, range: [-10.0, 10.0]}
    - {name: gain4,     type: float32, range: [-10.0, 10.0]}
    - {name: gain5,     type: float32, range: [-10.0, 10.0]}
    - {name: gain6,     type: float32, range: [-10.0, 10.0]}
    - {name: gain7,     type: float32, range: [-10.0, 10.0]}
    - {name: gain8,     type: float32, range: [-10.0, 10.0]}
    - {name: gain9,     type: float32, range: [-10.0, 10.0]}
    - {name: gain10,    type: float32, range: [-10.0, 10.0]}
apis:
  custom_eq:
    write:
      transport: HID_IO
      chunk_size: 64
      payload_transform: "builtin:graphic_eq_gains"
      payload_transform_args: {offset_db: 10.0, clamp_max: 255}
"#);
        let mut values = HashMap::new();
        for i in 1..=10u8 {
            values.insert(format!("gain{i}"), FieldValue::F32(0.0));
        }
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("custom_eq", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        // bytes[0]=0x06 (report_id), bytes[1]=0x33 (command), bytes[2..12]=20 each
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("read failed");
        task.await.unwrap().unwrap();

        assert_eq!(received[0], 0x06);
        assert_eq!(received[1], 0x33);
        assert_eq!(
            &received[2..12],
            &[20u8; 10],
            "all 0 dB gains → firmware 20"
        );
    }

    /// Regression test for a real bug found while building Nova 7 Gen2's EQ
    /// builtins: `codec::write_fv` serialises float32 fields big-endian, but
    /// `gains_to_firmware_values`/`gains_to_firmware_values_7plus` used to
    /// decode them little-endian — silently corrupting every non-zero gain
    /// sent through the real `prepare_write` pipeline (0.0 dB is
    /// endianness-blind, which is why the test above never caught it). Uses
    /// non-zero, asymmetric gains specifically so a BE/LE mismatch fails loudly.
    #[tokio::test]
    async fn write_custom_eq_nonzero_gains_survive_the_full_pipeline() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  custom_eq:
    - {name: report_id, type: uint8,   constant: 0x06}
    - {name: command,   type: uint8,   constant: 0x33}
    - {name: gain1,     type: float32, range: [-10.0, 10.0]}
    - {name: gain2,     type: float32, range: [-10.0, 10.0]}
    - {name: gain3,     type: float32, range: [-10.0, 10.0]}
    - {name: gain4,     type: float32, range: [-10.0, 10.0]}
    - {name: gain5,     type: float32, range: [-10.0, 10.0]}
    - {name: gain6,     type: float32, range: [-10.0, 10.0]}
    - {name: gain7,     type: float32, range: [-10.0, 10.0]}
    - {name: gain8,     type: float32, range: [-10.0, 10.0]}
    - {name: gain9,     type: float32, range: [-10.0, 10.0]}
    - {name: gain10,    type: float32, range: [-10.0, 10.0]}
apis:
  custom_eq:
    write:
      transport: HID_IO
      chunk_size: 64
      payload_transform: "builtin:graphic_eq_gains"
      payload_transform_args: {offset_db: 10.0, clamp_max: 255}
"#);
        let mut values = HashMap::new();
        // -10 dB -> 0, +10 dB -> 40, -5 dB -> 10, +5 dB -> 30, rest flat (20).
        let gains_db = [-10.0, 10.0, -5.0, 5.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        for (i, db) in gains_db.iter().enumerate() {
            values.insert(format!("gain{}", i + 1), FieldValue::F32(*db));
        }
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("custom_eq", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("read failed");
        task.await.unwrap().unwrap();

        assert_eq!(
            &received[2..12],
            &[0, 40, 10, 30, 20, 20, 20, 20, 20, 20],
            "non-zero gains must round-trip through the real codec (big-endian) \
             encoding, not the little-endian shape the builtin used to assume"
        );
    }

    // ── Nova 7 Gen2: parametric EQ multi-step write ───────────────────────────

    /// End-to-end proof of the new `write.steps` sequence primitive: one
    /// logical `SetSettings` call for `parametric_eq` must reach the device
    /// as three separate physical HID reports, in order, each built from the
    /// same serialised struct via its own `payload_transform` builtin.
    #[tokio::test]
    async fn write_parametric_eq_sends_three_messages_in_order() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  parametric_eq:
    - {name: report_id,        type: uint8, constant: 0x00}
    - {name: eq_name_command,  type: uint8, constant: 0xA7}
    - {name: connection_type,  type: uint8, constant: 0x00}
    - {name: preset_type,      type: uint8, range: [0, 1]}
    - {name: eqband_command,   type: uint8, constant: 0x33}
    - {name: update_complete,  type: uint8, constant: 0x27}
    - {name: band1_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band1_filter_type, type: uint8,   range: [0, 6]}
    - {name: band1_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band1_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band2_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band2_filter_type, type: uint8,   range: [0, 6]}
    - {name: band2_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band2_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band3_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band3_filter_type, type: uint8,   range: [0, 6]}
    - {name: band3_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band3_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band4_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band4_filter_type, type: uint8,   range: [0, 6]}
    - {name: band4_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band4_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band5_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band5_filter_type, type: uint8,   range: [0, 6]}
    - {name: band5_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band5_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band6_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band6_filter_type, type: uint8,   range: [0, 6]}
    - {name: band6_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band6_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band7_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band7_filter_type, type: uint8,   range: [0, 6]}
    - {name: band7_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band7_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band8_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band8_filter_type, type: uint8,   range: [0, 6]}
    - {name: band8_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band8_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band9_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band9_filter_type, type: uint8,   range: [0, 6]}
    - {name: band9_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band9_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band10_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band10_filter_type, type: uint8,   range: [0, 6]}
    - {name: band10_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band10_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: name, type: varstring, size: 60}
apis:
  parametric_eq:
    write:
      steps:
        - {transport: HID_IO, chunk_size: 65, payload_transform: "builtin:parametric_eq_name", payload_transform_args: {header_len: 6, band_count: 10}}
        - {transport: HID_IO, chunk_size: 65, payload_transform: "builtin:parametric_eq_bands", payload_transform_args: {header_len: 6, band_count: 10, gain_flavour: signed_tenths_db}}
        - {transport: HID_IO, chunk_size: 65, payload_transform: "builtin:parametric_eq_commit", payload_transform_args: {commit_byte_offset: 5}}
"#);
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
                (0u16, 0u8, 0.0f32, 0.0f32)
            };
            values.insert(format!("band{band}_frequency"), FieldValue::U16(freq));
            values.insert(
                format!("band{band}_filter_type"),
                FieldValue::U8(filter_type),
            );
            values.insert(format!("band{band}_gain"), FieldValue::F32(gain));
            values.insert(format!("band{band}_q_factor"), FieldValue::F32(q));
        }

        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("parametric_eq", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let msg1 = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("message 1 (name)");
        let msg2 = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("message 2 (bands)");
        let msg3 = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("message 3 (commit)");
        task.await.unwrap().unwrap();

        // Message 1: report_id, 0xA7, connection_type, preset_type, name bytes.
        assert_eq!(&msg1[0..4], [0x00, 0xA7, 0x00, 0x01]);
        assert_eq!(&msg1[4..14], b"Bass Boost");

        // Message 2: report_id, 0x33, connection_type, then band1's re-encoded
        // data (freq 1000 = 0x03E8 BE, filter 1, gain -1.2dB -> -12 (0xF4),
        // Q 1.414 -> 1414 little-endian [0x86, 0x05]).
        assert_eq!(&msg2[0..3], [0x00, 0x33, 0x00]);
        assert_eq!(&msg2[3..9], [0x03, 0xE8, 0x01, 0xF4, 0x86, 0x05]);

        // Message 3: report_id, 0x27 (commit).
        assert_eq!(&msg3[0..2], [0x00, 0x27]);
    }

    // ── E7-S8: Nova 5 parametric EQ multi-step write ──────────────────────────

    /// Nova 5's own parametric EQ write, using the *generic*
    /// `builtin:parametric_eq_name`/`builtin:parametric_eq_bands` (with
    /// Nova 5's own `payload_transform_args`) — proves the
    /// [`parametric_eq_name_payload`]/[`parametric_eq_bands_payload`] core
    /// shared with Nova 7 Gen2 handles a real second device shape correctly:
    /// only 2 messages (no commit step — Nova 5's struct has no
    /// `update_complete` field), a different name-command byte (0xA5 vs
    /// 0xA7), and the unsigned half-dB-offset gain encoding instead of Gen2's
    /// signed-tenths-dB one. Also exercises the real `{sleep_ms: 600}` step
    /// between messages 1 and 2, matching the vendor spec's explicit
    /// inter-message timing requirement for this device.
    #[tokio::test]
    async fn write_nova5_parametric_eq_sends_two_messages_with_sleep_between() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  parametric_eq:
    - {name: report_id,        type: uint8, constant: 0x00}
    - {name: eq_name_command,  type: uint8, constant: 0xA5}
    - {name: connection_type,  type: uint8, constant: 0x00}
    - {name: preset_type,      type: uint8, range: [0, 1]}
    - {name: eqband_command,   type: uint8, constant: 0x33}
    - {name: band1_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band1_filter_type, type: uint8,   range: [1, 5]}
    - {name: band1_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band1_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band2_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band2_filter_type, type: uint8,   range: [1, 5]}
    - {name: band2_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band2_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band3_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band3_filter_type, type: uint8,   range: [1, 5]}
    - {name: band3_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band3_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band4_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band4_filter_type, type: uint8,   range: [1, 5]}
    - {name: band4_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band4_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band5_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band5_filter_type, type: uint8,   range: [1, 5]}
    - {name: band5_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band5_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band6_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band6_filter_type, type: uint8,   range: [1, 5]}
    - {name: band6_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band6_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band7_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band7_filter_type, type: uint8,   range: [1, 5]}
    - {name: band7_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band7_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band8_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band8_filter_type, type: uint8,   range: [1, 5]}
    - {name: band8_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band8_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band9_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band9_filter_type, type: uint8,   range: [1, 5]}
    - {name: band9_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band9_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: band10_frequency,   type: uint16,  range: [20, 20001]}
    - {name: band10_filter_type, type: uint8,   range: [1, 5]}
    - {name: band10_gain,        type: float32, range: [-12.0, 12.0]}
    - {name: band10_q_factor,    type: float32, range: [0.2, 10.0]}
    - {name: name, type: varstring, size: 60}
apis:
  parametric_eq:
    write:
      steps:
        - {transport: HID_IO, chunk_size: 65, payload_transform: "builtin:parametric_eq_name", payload_transform_args: {header_len: 5, band_count: 10}}
        - {sleep_ms: 600}
        - {transport: HID_IO, chunk_size: 65, payload_transform: "builtin:parametric_eq_bands", payload_transform_args: {header_len: 5, band_count: 10, gain_flavour: unsigned_half_db_offset, offset_db: 10.0, clamp_max: 40, connection_type_byte: false, frequency_byte_order: little}}
"#);
        let mut values = HashMap::new();
        values.insert("preset_type".to_string(), FieldValue::U8(1));
        values.insert("name".to_string(), FieldValue::Str("Bass".to_string()));
        for band in 1..=10u8 {
            let (freq, filter_type, gain, q) = if band == 1 {
                (1000u16, 1u8, -1.2f32, 1.414f32)
            } else {
                (0u16, 0u8, 0.0f32, 0.0f32)
            };
            values.insert(format!("band{band}_frequency"), FieldValue::U16(freq));
            values.insert(
                format!("band{band}_filter_type"),
                FieldValue::U8(filter_type),
            );
            values.insert(format!("band{band}_gain"), FieldValue::F32(gain));
            values.insert(format!("band{band}_q_factor"), FieldValue::F32(q));
        }

        let started = std::time::Instant::now();
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("parametric_eq", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let msg1 = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .expect("message 1 (name)");
        let msg2 = peer
            .read_interrupt(Duration::from_secs(2))
            .await
            .expect("message 2 (bands)");
        task.await.unwrap().unwrap();

        // Message 1: report_id, 0xA5 (Nova 5's name command, not Gen2's
        // 0xA7), connection_type, preset_type, name bytes.
        assert_eq!(&msg1[0..4], [0x00, 0xA5, 0x00, 0x01]);
        assert_eq!(&msg1[4..8], b"Bass");

        // Message 2: report_id, 0x33 and, with no connection_type byte in
        // between, band1's re-encoded data (freq 1000 = 0x03E8 little-endian,
        // filter 1, gain -1.2dB -> round(2*(10-1.2))=18 (0x12, unsigned — not
        // Gen2's signed -12), Q 1.414 -> 1414 little-endian [0x86, 0x05]).
        assert_eq!(&msg2[0..2], [0x00, 0x33]);
        assert_eq!(&msg2[2..8], [0xE8, 0x03, 0x01, 0x12, 0x86, 0x05]);

        assert!(
            started.elapsed() >= Duration::from_millis(600),
            "the {{sleep_ms: 600}} step between messages must actually elapse"
        );
    }

    /// The shipped Nova 5 config, against bytes captured on a real Arctis
    /// Nova 5 (dongle firmware 0.1.22.0, headset 1.7): the flat curve its
    /// `0x20`/`0x22` readback returns must go out as `0x33`/`0x34` followed
    /// directly by the same 60 band bytes (frequency little-endian, no
    /// connection byte) — the framing that reads back bit-exact on hardware.
    #[tokio::test]
    async fn arctis_nova_5_parametric_eq_write_matches_hardware_framing() {
        const FLAT_BANDS: [u8; 60] = [
            0x20, 0x00, 0x01, 0x14, 0x86, 0x05, 0x40, 0x00, 0x01, 0x14, 0x86, 0x05, 0x7d, 0x00,
            0x01, 0x14, 0x86, 0x05, 0xfa, 0x00, 0x01, 0x14, 0x86, 0x05, 0xf4, 0x01, 0x01, 0x14,
            0x86, 0x05, 0xe8, 0x03, 0x01, 0x14, 0x86, 0x05, 0xd0, 0x07, 0x01, 0x14, 0x86, 0x05,
            0xa0, 0x0f, 0x01, 0x14, 0x86, 0x05, 0x40, 0x1f, 0x01, 0x14, 0x86, 0x05, 0x80, 0x3e,
            0x01, 0x14, 0x86, 0x05,
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let config = device_config::load(&dir.join("nova_5.yaml"), &[dir.as_path()]).unwrap();

        let freqs: [u16; 10] = [32, 64, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
        for (api_name, slot, band_command) in [
            ("parametric_eq", 0x00u8, 0x33u8),
            ("parametric_eq_bt", 0x01, 0x34),
        ] {
            let mut values = HashMap::new();
            values.insert("preset_type".to_string(), FieldValue::U8(1));
            values.insert("name".to_string(), FieldValue::Str("Flat".to_string()));
            for (i, freq) in freqs.iter().enumerate() {
                let band = i + 1;
                values.insert(format!("band{band}_frequency"), FieldValue::U16(*freq));
                values.insert(format!("band{band}_filter_type"), FieldValue::U8(1));
                values.insert(format!("band{band}_gain"), FieldValue::F32(0.0));
                values.insert(format!("band{band}_q_factor"), FieldValue::F32(1.414));
            }

            let (engine_fd, peer_fd) = make_pair();
            let session_config = config.clone();
            let task = tokio::spawn(async move {
                let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
                s.write_api_direct(api_name, values).await
            });

            let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
            let name_msg = peer
                .read_interrupt(Duration::from_millis(500))
                .await
                .expect("name message");
            let bands_msg = peer
                .read_interrupt(Duration::from_secs(2))
                .await
                .expect("bands message");
            task.await.unwrap().unwrap();

            // `A5 <slot> <class> <name>`, zero-padded.
            assert_eq!(&name_msg[0..4], [0x00, 0xA5, slot, 0x01]);
            assert_eq!(&name_msg[4..8], b"Flat");
            assert!(name_msg[8..].iter().all(|&b| b == 0));

            assert_eq!(&bands_msg[0..2], [0x00, band_command], "{api_name}");
            assert_eq!(&bands_msg[2..62], FLAT_BANDS, "{api_name}");
            assert!(bands_msg[62..].iter().all(|&b| b == 0), "{api_name}");
        }
    }

    /// The engine's hardware EQ path end to end on the shipped Nova 5 config:
    /// the flat preset, turned into field values by `eq_manager`, must leave
    /// the session as the exact flat curve a real Nova 5 (dongle firmware
    /// 0.1.22.0, headset 1.7) reports through `0x20`, on both radio domains.
    #[tokio::test]
    async fn arctis_nova_5_hw_eq_flat_preset_writes_factory_flat_curve() {
        use crate::eq::preset::{flat_preset, BandMode};
        use crate::eq_manager::{parametric_bands, parametric_eq_values, parametric_hw_eq};

        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../device-configs");
        let config = device_config::load(&dir.join("nova_5.yaml"), &[dir.as_path()]).unwrap();
        let hw = parametric_hw_eq(&config).unwrap();
        let bands = parametric_bands(&flat_preset(BandMode::Fixed10)).unwrap();
        let values = parametric_eq_values(&hw, &bands, "Flat").unwrap();

        let reply_hex = "20 00 01 14 86 05 40 00 01 14 86 05 7d 00 01 14 86 05 fa 00 01 14 86 05 \
                         f4 01 01 14 86 05 e8 03 01 14 86 05 d0 07 01 14 86 05 a0 0f 01 14 86 05 \
                         40 1f 01 14 86 05 80 3e 01 14 86 05";
        let flat_bands: Vec<u8> = reply_hex
            .split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect();

        for (api_name, band_command) in [("parametric_eq", 0x33u8), ("parametric_eq_bt", 0x34)] {
            let (engine_fd, peer_fd) = make_pair();
            let session_config = config.clone();
            let api_values = values.clone();
            let api = api_name.to_string();
            let task = tokio::spawn(async move {
                let mut s = DeviceSession::new(session_config, engine_fd).expect("from_fd");
                s.write_api_direct(&api, api_values).await
            });
            let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
            let _name_msg = peer
                .read_interrupt(Duration::from_millis(500))
                .await
                .expect("name message");
            let bands_msg = peer
                .read_interrupt(Duration::from_secs(2))
                .await
                .expect("bands message");
            task.await.unwrap().unwrap();
            assert_eq!(&bands_msg[0..2], [0x00, band_command], "{api_name}");
            assert_eq!(&bands_msg[2..62], flat_bands.as_slice(), "{api_name}");
        }
    }

    // ── E6-S4: EQ preset selection ────────────────────────────────────────────

    #[tokio::test]
    async fn write_selected_eq_preset_sends_correct_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  selected_eq_preset:
    - {name: report_id, type: uint8, constant: 0x06}
    - {name: command,   type: uint8, constant: 0x2E}
    - {name: eq_preset, type: uint8, range: [0, 18]}
apis:
  selected_eq_preset:
    write: {transport: HID_IO, chunk_size: 8}
"#);
        let mut values = HashMap::new();
        values.insert("eq_preset".to_string(), FieldValue::U8(4));
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("selected_eq_preset", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(received[0], 0x06);
        assert_eq!(received[1], 0x2E);
        assert_eq!(received[2], 4);
    }

    // ── E6-S5: line out mode and stream mix ───────────────────────────────────

    #[tokio::test]
    async fn write_line_out_mode_sends_correct_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  line_out_mode:
    - {name: report_id,     type: uint8, constant: 0x06}
    - {name: command,       type: uint8, constant: 0x43}
    - {name: line_out_mode, type: uint8, range: [1, 2]}
apis:
  line_out_mode:
    write: {transport: HID_IO, chunk_size: 8}
"#);
        let mut values = HashMap::new();
        values.insert("line_out_mode".to_string(), FieldValue::U8(2));
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("line_out_mode", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(&received[..3], &[0x06, 0x43, 2]);
    }

    #[tokio::test]
    async fn write_stream_mix_inserts_unused_byte_and_correct_values() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  stream_mix:
    - {name: report_id,   type: uint8, constant: 0x06}
    - {name: command,     type: uint8, constant: 0x47}
    - {name: stream_main, type: uint8, range: [0, 100]}
    - {name: unused,      type: uint8, constant: 0x00}
    - {name: stream_aux,  type: uint8, range: [0, 100]}
    - {name: stream_mic,  type: uint8, range: [0, 100]}
apis:
  stream_mix:
    write: {transport: HID_IO, chunk_size: 8}
"#);
        let mut values = HashMap::new();
        values.insert("stream_main".to_string(), FieldValue::U8(70));
        values.insert("stream_aux".to_string(), FieldValue::U8(30));
        values.insert("stream_mic".to_string(), FieldValue::U8(50));
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("stream_mix", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(received[0], 0x06);
        assert_eq!(received[1], 0x47);
        assert_eq!(received[2], 70, "stream_main");
        assert_eq!(received[3], 0x00, "unused byte zero");
        assert_eq!(received[4], 30, "stream_aux");
        assert_eq!(received[5], 50, "stream_mic");
    }

    // ── E6-S6: OLED / dim timer ───────────────────────────────────────────────

    #[tokio::test]
    async fn write_dim_timer_maps_minutes_to_firmware_enum() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  dim_timer:
    - {name: report_id, type: uint8, constant: 0x06}
    - {name: command,   type: uint8, constant: 0x83}
    - {name: dim_timer, type: uint8, range: [0, 60]}
apis:
  dim_timer:
    write:
      transport: HID_IO
      chunk_size: 8
      payload_transform: "builtin:dim_timer_write"
"#);
        let mut values = HashMap::new();
        values.insert("dim_timer".to_string(), FieldValue::U8(30)); // 30 minutes → enum 5
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("dim_timer", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(received[0], 0x06);
        assert_eq!(received[1], 0x83);
        assert_eq!(received[2], 5, "30 minutes → device enum 5");
    }

    #[tokio::test]
    async fn write_oled_brightness_sends_level_directly() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  oled_brightness:
    - {name: report_id,       type: uint8, constant: 0x06}
    - {name: command,         type: uint8, constant: 0x85}
    - {name: oled_brightness, type: uint8, range: [1, 10]}
apis:
  oled_brightness:
    write: {transport: HID_IO, chunk_size: 8}
"#);
        let mut values = HashMap::new();
        values.insert("oled_brightness".to_string(), FieldValue::U8(7));
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("oled_brightness", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(&received[..3], &[0x06, 0x85, 7]);
    }

    // ── E6-S7: Bluetooth startup and call behavior ────────────────────────────

    #[tokio::test]
    async fn write_bluetooth_startup_sends_correct_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  bluetooth_startup:
    - {name: report_id,        type: uint8, constant: 0x06}
    - {name: command,          type: uint8, constant: 0xB2}
    - {name: bt_power_default, type: uint8, range: [0, 1]}
apis:
  bluetooth_startup:
    write: {transport: HID_IO, chunk_size: 8}
"#);
        let mut values = HashMap::new();
        values.insert("bt_power_default".to_string(), FieldValue::U8(1));
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("bluetooth_startup", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(&received[..3], &[0x06, 0xB2, 1]);
    }

    #[tokio::test]
    async fn write_bt_call_default_sends_correct_bytes() {
        let (engine_fd, peer_fd) = make_pair();
        let config = cfg(r#"
structs:
  bt_call_default:
    - {name: report_id,       type: uint8, constant: 0x06}
    - {name: command,         type: uint8, constant: 0xB3}
    - {name: bt_call_default, type: uint8, range: [0, 2]}
apis:
  bt_call_default:
    write: {transport: HID_IO, chunk_size: 8}
"#);
        let mut values = HashMap::new();
        values.insert("bt_call_default".to_string(), FieldValue::U8(2));
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.write_api_direct("bt_call_default", values).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        let received = peer
            .read_interrupt(Duration::from_millis(500))
            .await
            .unwrap();
        task.await.unwrap().unwrap();

        assert_eq!(&received[..3], &[0x06, 0xB3, 2]);
    }

    // ── E6-S9: save_to_flash via shutdown lifecycle ───────────────────────────

    #[tokio::test]
    async fn shutdown_lifecycle_sends_save_to_flash() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("device-configs");
        let nova_path = dir.join("nova_pro_wireless.yaml");
        if !nova_path.exists() {
            return; // skip when device-configs not present
        }
        let config = device_config::load(&nova_path, &[dir.as_path()])
            .expect("nova_pro_wireless.yaml must load");

        let (engine_fd, peer_fd) = make_pair();
        let task = tokio::spawn(async move {
            let mut s = DeviceSession::new(config, engine_fd).expect("from_fd");
            s.run_lifecycle_hook("shutdown").await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");
        // shutdown: disable_chatmix (0x49 0x00), disable_sonar (0x8D 0x00), save_to_flash (0x09)
        let mut save_found = false;
        for _ in 0..3 {
            let received = tokio::time::timeout(
                Duration::from_millis(500),
                peer.read_interrupt(Duration::from_millis(500)),
            )
            .await
            .expect("timed out waiting for shutdown command")
            .expect("read failed");
            if received[0] == 0x06 && received[1] == 0x09 {
                save_found = true;
                break;
            }
        }
        assert!(
            save_found,
            "save_to_flash (0x06 0x09) must be sent during shutdown"
        );

        let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
    }

    // ── E1-S8: side-effect events forwarded through channel ──────────────────

    #[tokio::test]
    async fn side_effect_sync_all_events_forwarded_to_channel() {
        use device_config::sync_dispatcher::EventValue;

        let (engine_fd, peer_fd) = make_pair();
        let session = DeviceSession::new(
            cfg(r#"
structs:
  status_settings:
    outgoing:
      - {name: report_id,    type: uint8, constant: 0x00}
      - {name: command,      type: uint8, constant: 0xB0}
    incoming:
      - {name: report_id,    type: uint8, constant: 0x00}
      - {name: command,      type: uint8, constant: 0xB0}
      - {name: status_field, type: uint8}
apis:
  status_settings:
    read: {transport: HID_IO, chunk_size: 8}
sync_events:
  0x10:
    emit: trigger_event
    fields: []
    side_effects:
      - call: sync_all
sync_read:
  - struct: status_settings
    maps:
      - {emit: status_field_changed, field: status_field}
"#),
            engine_fd,
        )
        .expect("from_fd");

        let (event_tx, mut event_rx) = mpsc::channel(8);
        let (_cmd_tx, cmd_rx) = mpsc::channel::<DeviceCommand>(8);

        let task = tokio::spawn(async move {
            let mut s = session;
            s.run_event_loop_with_commands(event_tx, cmd_rx).await
        });

        let mut peer = HidTransport::from_fd(peer_fd).expect("from_fd");

        // Send trigger event 0x10 — has sync_all as side effect.
        let mut trigger = vec![0u8; 8];
        trigger[1] = 0x10;
        peer.write_interrupt(&trigger).await.unwrap();

        // Engine runs sync_all: sends a read request for status_settings.
        let _req = tokio::time::timeout(
            Duration::from_millis(500),
            peer.read_interrupt(Duration::from_millis(500)),
        )
        .await
        .expect("engine should send sync_read request")
        .expect("read ok");

        // Serve the sync_read response with status_field = 99.
        let mut resp = vec![0u8; 8];
        resp[0] = 0x00; // report_id
        resp[1] = 0xB0; // command
        resp[2] = 99; // status_field
        peer.write_interrupt(&resp).await.unwrap();

        // Expect trigger_event first, then status_field_changed from sync_all.
        let ev1 = tokio::time::timeout(Duration::from_millis(500), event_rx.recv())
            .await
            .expect("timed out waiting for trigger_event")
            .expect("channel closed");
        let ev2 = tokio::time::timeout(Duration::from_millis(500), event_rx.recv())
            .await
            .expect("timed out waiting for status_field_changed — side effect events not forwarded")
            .expect("channel closed");

        let signals = [ev1.signal.as_str(), ev2.signal.as_str()];
        assert!(
            signals.contains(&"trigger_event"),
            "trigger_event missing: {signals:?}"
        );
        assert!(
            signals.contains(&"status_field_changed"),
            "status_field_changed missing — side effect events are being discarded: {signals:?}"
        );

        let sync_ev = if ev1.signal == "status_field_changed" {
            &ev1
        } else {
            &ev2
        };
        assert_eq!(
            sync_ev.fields.get("status_field"),
            Some(&EventValue::Field(FieldValue::U8(99))),
            "status_field value mismatch"
        );

        drop(event_rx);
        drop(peer);
        let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
    }
}
