// Keeps the virtual sinks alive across audio-server restarts.
//
// The daemon creates `Arctis_Media` / `Arctis_Chat` (null sinks plus
// loopbacks) once per headset session and then only reacts to the headset.
// When `pipewire-pulse` restarts (a distro update, a "restart audio" helper)
// the server drops every module we loaded, but `audio_shared` still holds the
// old module ids, so nothing ever recreates them (GH #91).
//
// A dedicated libpulse context watches the server: it reports when the
// connection is lost and re-established, and on every sink change. Each event
// triggers a cheap check that the virtual sinks still exist and, if the
// session expects them, recreates them.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use libpulse_binding as pulse;
use pulse::context::subscribe::{Facility, InterestMaskSet};
use pulse::context::{Context, FlagSet, State};
use pulse::mainloop::standard::{IterateResult, Mainloop};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, Mutex};
use tracing::{info, warn};

use crate::audio::{self, AudioSetup, CHAT_SINK, MEDIA_SINK};
use crate::eq::settings::{load_eq_settings, Channel};
use crate::eq_manager::{self, EqRuntime};
use crate::mic_router::MicRouterState;
use crate::nc_manager::NcRuntime;
use crate::rvc_live_chain::RvcLiveRuntime;
use crate::state::{AppState, SignalEvent};
use crate::vc_ladspa_chain::VcLadspaRuntime;

/// Pause between reconnection attempts while the audio server is away.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);
/// Quiet period that collapses a burst of server events into one check.
const SETTLE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaEvent {
    /// The context is ready (first connection or after a loss).
    Connected,
    /// The connection to the server dropped.
    Lost,
    /// A sink appeared, changed or disappeared.
    SinkChanged,
}

/// Whether the virtual sinks must be recreated: the session expects them
/// (`has_setup`) but at least one is gone from the server.
fn needs_recovery(has_setup: bool, media_present: bool, chat_present: bool) -> bool {
    has_setup && !(media_present && chat_present)
}

// ── libpulse watcher thread ───────────────────────────────────────────────────

fn spawn_watcher() -> UnboundedReceiver<PaEvent> {
    let (tx, rx) = unbounded_channel();
    std::thread::Builder::new()
        .name("lam-audio-watchdog".into())
        .spawn(move || watcher_thread(tx))
        .expect("failed to spawn audio watchdog thread");
    rx
}

/// Connects, reports events, and reconnects forever. Returns only when the
/// receiving side is gone (daemon shutting down).
fn watcher_thread(tx: UnboundedSender<PaEvent>) {
    loop {
        if tx.is_closed() {
            return;
        }
        if !watch_once(&tx) {
            return;
        }
        std::thread::sleep(RECONNECT_DELAY);
    }
}

/// One connection's lifetime. Returns `false` when the receiver is closed.
fn watch_once(tx: &UnboundedSender<PaEvent>) -> bool {
    let Some(mut mainloop) = Mainloop::new() else {
        warn!("audio watchdog: PA mainloop init failed");
        return true;
    };
    let Some(mut context) = Context::new(&mainloop, "lam-audio-watchdog") else {
        warn!("audio watchdog: PA context init failed");
        return true;
    };
    if context.connect(None, FlagSet::NOAUTOSPAWN, None).is_err() {
        return true;
    }

    let mut ready = false;
    loop {
        match mainloop.iterate(false) {
            IterateResult::Quit(_) | IterateResult::Err(_) => break,
            IterateResult::Success(_) => {}
        }
        match context.get_state() {
            State::Ready if !ready => {
                ready = true;
                context.subscribe(InterestMaskSet::SINK, |_| {});
                let sink_tx = tx.clone();
                context.set_subscribe_callback(Some(Box::new(move |facility, _, _| {
                    if facility == Some(Facility::Sink) {
                        let _ = sink_tx.send(PaEvent::SinkChanged);
                    }
                })));
                if tx.send(PaEvent::Connected).is_err() {
                    return false;
                }
            }
            State::Failed | State::Terminated => break,
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if ready {
        info!("audio watchdog: connection to the audio server lost");
        if tx.send(PaEvent::Lost).is_err() {
            return false;
        }
    }
    true
}

// ── Recovery ──────────────────────────────────────────────────────────────────

/// Recreates the virtual sinks (and what depends on them) when the session
/// holds a setup whose sinks no longer exist on the server.
async fn recover_if_needed(
    audio_shared: &Arc<Mutex<Option<AudioSetup>>>,
    eq_rt: &Arc<Mutex<EqRuntime>>,
    app_state: &Arc<Mutex<AppState>>,
    base_dir: &Path,
) {
    let mut guard = audio_shared.lock().await;
    let media = audio::virtual_sink_exists(MEDIA_SINK).await;
    let chat = audio::virtual_sink_exists(CHAT_SINK).await;
    if !needs_recovery(guard.is_some(), media, chat) {
        return;
    }
    warn!("audio: virtual sinks are gone (audio server restarted?), recreating them");
    let setup = match audio::setup_sinks().await {
        Ok(s) => s,
        // The physical sink may not be back yet: the stale setup stays in
        // place and the next sink event retries.
        Err(e) => {
            warn!("audio: recreating the virtual sinks failed, will retry: {e}");
            return;
        }
    };
    if let Some((game, chat)) = current_chatmix(app_state).await {
        audio::set_chatmix(&setup, game, chat).await;
    }
    *guard = Some(setup);
    drop(guard);
    info!("audio: virtual sinks recreated");

    audio::restore_chat_streams().await;
    if app_state
        .lock()
        .await
        .general_settings
        .redirect_audio_on_connect
    {
        audio::set_default_sink(MEDIA_SINK).await;
    }
    reapply_software_eq(audio_shared, eq_rt, app_state, base_dir).await;
}

async fn current_chatmix(app_state: &Arc<Mutex<AppState>>) -> Option<(u8, u8)> {
    let s = app_state.lock().await;
    s.devices.values().find_map(|e| {
        let get = |k: &str| e.status.get(k)?["value"].as_u64().map(|v| v as u8);
        Some((get("chatmix_game")?, get("chatmix_chat")?))
    })
}

/// The LADSPA EQ modules died with the server: forget their ids, then load the
/// enabled channels again from the saved settings.
async fn reapply_software_eq(
    audio_shared: &Arc<Mutex<Option<AudioSetup>>>,
    eq_rt: &Arc<Mutex<EqRuntime>>,
    app_state: &Arc<Mutex<AppState>>,
    base_dir: &Path,
) {
    *eq_rt.lock().await = EqRuntime::default();
    let settings = load_eq_settings(base_dir);
    let hw_ctx = {
        let st = app_state.lock().await;
        eq_manager::build_hw_eq_context(&st)
    };
    for channel in [Channel::Media, Channel::Chat] {
        let ch = channel.settings(&settings);
        if ch.enabled {
            eq_manager::apply_channel_eq(
                ch,
                channel,
                base_dir,
                audio_shared,
                eq_rt,
                hw_ctx.as_ref(),
            )
            .await;
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Everything the watchdog needs to rebuild after a server restart.
pub struct Shared {
    pub base_dir: PathBuf,
    pub audio: Arc<Mutex<Option<AudioSetup>>>,
    pub eq_rt: Arc<Mutex<EqRuntime>>,
    pub app_state: Arc<Mutex<AppState>>,
    pub nc_runtime: Arc<Mutex<NcRuntime>>,
    pub vc_runtime: Arc<Mutex<VcLadspaRuntime>>,
    pub rvc_live: Arc<Mutex<RvcLiveRuntime>>,
    pub mic_router: Arc<Mutex<MicRouterState>>,
    pub signal_tx: broadcast::Sender<SignalEvent>,
}

pub async fn run(sh: Shared) {
    let mut rx = spawn_watcher();
    let mut server_restarted = false;
    while let Some(event) = rx.recv().await {
        server_restarted |= event == PaEvent::Lost;
        if event == PaEvent::Lost {
            continue;
        }
        // Let a burst of events (a restart emits many) settle, then check once.
        tokio::time::sleep(SETTLE).await;
        while let Ok(e) = rx.try_recv() {
            server_restarted |= e == PaEvent::Lost;
        }
        recover_if_needed(&sh.audio, &sh.eq_rt, &sh.app_state, &sh.base_dir).await;
        if std::mem::take(&mut server_restarted) {
            crate::dbus::reapply_mic_chains_after_audio_restart(
                sh.base_dir.clone(),
                Arc::clone(&sh.nc_runtime),
                Arc::clone(&sh.vc_runtime),
                Arc::clone(&sh.rvc_live),
                Arc::clone(&sh.mic_router),
                sh.signal_tx.clone(),
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_needed_when_expected_sinks_are_missing() {
        assert!(needs_recovery(true, false, false));
        assert!(needs_recovery(true, true, false));
        assert!(needs_recovery(true, false, true));
    }

    #[test]
    fn no_recovery_while_the_sinks_are_present() {
        assert!(!needs_recovery(true, true, true));
    }

    #[test]
    fn no_recovery_when_the_session_does_not_expect_sinks() {
        // Headset off or gone: the sinks were released on purpose.
        assert!(!needs_recovery(false, false, false));
        assert!(!needs_recovery(false, true, true));
    }
}
