use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use crate::capture::{ActiveCaptureSession, CaptureMonitor, CaptureSignal};
use crate::com::ComGuard;
use crate::media::{
    RenderVolumeHandle, RenderVolumeMatch, SmtcController, SmtcSessionHandle,
    find_render_volumes_for_aumids,
};
use crate::tray::TrayNotifier;

const MIC_ACTIVATE_DEBOUNCE: Duration = Duration::from_millis(80);
const MIC_RELEASE_DEBOUNCE: Duration = Duration::from_millis(450);
const DUCK_FADE_OUT_DURATION: Duration = Duration::from_millis(320);
const DUCK_FADE_IN_DURATION: Duration = Duration::from_millis(360);
const FADE_TICK_INTERVAL: Duration = Duration::from_millis(10);
const FALLBACK_POLL_INITIAL: Duration = Duration::from_millis(250);
const FALLBACK_POLL_MAX: Duration = Duration::from_secs(2);
const INIT_RETRY_INITIAL: Duration = Duration::from_millis(250);
const INIT_RETRY_MAX: Duration = Duration::from_secs(2);

/// Default target volume percentage in Duck mode (20% linear amplitude).
pub const DEFAULT_DUCK_PERCENT: u32 = 20;
const MIN_DUCK_PERCENT: u32 = 5;
const MAX_DUCK_PERCENT: u32 = 90;

pub fn clamp_duck_percent(pct: u32) -> u32 {
    pct.clamp(MIN_DUCK_PERCENT, MAX_DUCK_PERCENT)
}

/// Inverse of `perceptual_gain(level) = level^1.5`, returning linear fade progress for `gain`.
pub fn duck_level_for_gain(gain: f32) -> f32 {
    gain.clamp(0.0, 1.0).powf(2.0 / 3.0)
}

/// User-selectable reaction mode when a microphone becomes active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActionMode {
    #[default]
    Pause,
    Duck,
}

impl ActionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Duck => "duck",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pause" => Some(Self::Pause),
            "duck" => Some(Self::Duck),
            _ => None,
        }
    }
}

/// High-level state presented by the system tray icon and tooltip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayStatus {
    Watching { mode: ActionMode },
    MicActiveNoMedia { mic_app: String },
    Paused { count: usize, mic_app: String },
    Ducked { count: usize, mic_app: String },
    Disabled,
    Unavailable,
}

/// Commands sent from the Win32 tray thread to the audio controller thread.
#[derive(Debug)]
enum ControllerCommand {
    SetEnabled(bool),
    SetMode(ActionMode),
    SetDuckPercent(u32),
    Quit,
}

enum WorkerMsg {
    Capture(CaptureSignal),
    Command(ControllerCommand),
}

/// Perceptual volume gain curve mapping linear progress `level` in `0.0..=1.0` to
/// WASAPI scalar amplitude (`level^1.5` stays smooth at zero without lingering near-silent on fade-in).
pub fn perceptual_gain(level: f32) -> f32 {
    let clamped = level.clamp(0.0, 1.0);
    clamped * clamped.sqrt()
}

/// Advances a linear fade progress value toward `target` at a rate derived from `full_duration`.
pub fn step_fade_toward(current: f32, target: f32, dt: Duration, full_duration: Duration) -> f32 {
    let delta = if full_duration.is_zero() {
        1.0
    } else {
        dt.as_secs_f32() / full_duration.as_secs_f32()
    };
    if current < target {
        (current + delta).min(target)
    } else if current > target {
        (current - delta).max(target)
    } else {
        target
    }
}

/// Pure debounce helper for testing mic activation and release confirmation rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicDebounceOutcome {
    Pending,
    Confirmed,
    Cancelled,
}

pub fn evaluate_debounce(
    started_at: Instant,
    now: Instant,
    threshold: Duration,
    still_holds: bool,
) -> MicDebounceOutcome {
    if !still_holds {
        MicDebounceOutcome::Cancelled
    } else if now.saturating_duration_since(started_at) >= threshold {
        MicDebounceOutcome::Confirmed
    } else {
        MicDebounceOutcome::Pending
    }
}

trait Clock {
    fn now(&self) -> Instant;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

trait CaptureBackend {
    fn active_sessions(&self) -> Vec<ActiveCaptureSession>;
}

impl CaptureBackend for CaptureMonitor {
    fn active_sessions(&self) -> Vec<ActiveCaptureSession> {
        CaptureMonitor::active_sessions(self)
    }
}

trait MediaSession: Sized {
    fn aumid(&self) -> &str;
    fn is_playing(&self) -> bool;
    fn is_paused_or_changing(&self) -> bool;
    fn try_pause(&self) -> bool;
    fn try_play(&self) -> bool;
}

impl MediaSession for SmtcSessionHandle {
    fn aumid(&self) -> &str {
        &self.aumid
    }

    fn is_playing(&self) -> bool {
        SmtcSessionHandle::is_playing(self)
    }

    fn is_paused_or_changing(&self) -> bool {
        SmtcSessionHandle::is_paused_or_changing(self)
    }

    fn try_pause(&self) -> bool {
        SmtcSessionHandle::try_pause(self)
    }

    fn try_play(&self) -> bool {
        SmtcSessionHandle::try_play(self)
    }
}

trait VolumeHandle: Sized {
    fn group_key(&self) -> &str;
    fn is_fadeable(&self) -> bool;
    fn set_scaled(&mut self, gain: f32) -> bool;
    fn needs_rebind(&self) -> bool;
    fn rebind_backing(&mut self, fresh: Self);
    fn restore(&mut self) -> bool;
}

impl VolumeHandle for RenderVolumeHandle {
    fn group_key(&self) -> &str {
        &self.group_key
    }

    fn is_fadeable(&self) -> bool {
        RenderVolumeHandle::is_fadeable(self)
    }

    fn set_scaled(&mut self, gain: f32) -> bool {
        RenderVolumeHandle::set_scaled(self, gain)
    }

    fn needs_rebind(&self) -> bool {
        RenderVolumeHandle::needs_rebind(self)
    }

    fn rebind_backing(&mut self, fresh: Self) {
        RenderVolumeHandle::rebind_backing(self, fresh);
    }

    fn restore(&mut self) -> bool {
        RenderVolumeHandle::restore(self)
    }
}

trait MediaBackend {
    type Session: MediaSession;
    type Volume: VolumeHandle;

    fn playing_sessions(&mut self) -> Vec<Self::Session>;
    fn find_render_volumes(
        &self,
        aumids: &[String],
        prefer_active: bool,
        excluded_pids: &HashSet<u32>,
        excluded_exes: &HashSet<String>,
        include_low_volume: bool,
    ) -> RenderVolumeMatch<Self::Volume>;
}

struct LiveMediaBackend {
    enumerator: IMMDeviceEnumerator,
    smtc: SmtcController,
}

impl MediaBackend for LiveMediaBackend {
    type Session = SmtcSessionHandle;
    type Volume = RenderVolumeHandle;

    fn playing_sessions(&mut self) -> Vec<Self::Session> {
        self.smtc.playing_sessions()
    }

    fn find_render_volumes(
        &self,
        aumids: &[String],
        prefer_active: bool,
        excluded_pids: &HashSet<u32>,
        excluded_exes: &HashSet<String>,
        include_low_volume: bool,
    ) -> RenderVolumeMatch<Self::Volume> {
        find_render_volumes_for_aumids(
            &self.enumerator,
            aumids,
            prefer_active,
            excluded_pids,
            excluded_exes,
            include_low_volume,
        )
    }
}

enum EnginePhase<S, V> {
    Disabled,
    Idle,
    MicActivateDebounce {
        since: Instant,
    },
    MicActiveNoMedia {
        mic_app: String,
    },
    Paused {
        mic_app: String,
        paused: Vec<S>,
        release_since: Option<Instant>,
    },
    DuckingDown {
        level: f32,
        last_tick: Instant,
        mic_app: String,
        sessions: Vec<S>,
        volumes: Vec<V>,
        conflict_paused: Vec<S>,
    },
    Ducked {
        mic_app: String,
        sessions: Vec<S>,
        volumes: Vec<V>,
        conflict_paused: Vec<S>,
        release_since: Option<Instant>,
    },
    DuckingUp {
        level: f32,
        last_tick: Instant,
        sessions: Vec<S>,
        volumes: Vec<V>,
        conflict_paused: Vec<S>,
    },
}

impl<S, V> EnginePhase<S, V> {
    fn tray_status(&self, mode: ActionMode) -> TrayStatus {
        match self {
            Self::Disabled => TrayStatus::Disabled,
            Self::Idle | Self::MicActivateDebounce { .. } | Self::DuckingUp { .. } => {
                TrayStatus::Watching { mode }
            }
            Self::MicActiveNoMedia { mic_app } => TrayStatus::MicActiveNoMedia {
                mic_app: mic_app.clone(),
            },
            Self::Paused {
                mic_app, paused, ..
            } => TrayStatus::Paused {
                count: paused.len(),
                mic_app: mic_app.clone(),
            },
            Self::DuckingDown {
                mic_app,
                sessions,
                conflict_paused,
                ..
            }
            | Self::Ducked {
                mic_app,
                sessions,
                conflict_paused,
                ..
            } => TrayStatus::Ducked {
                count: sessions.len() + conflict_paused.len(),
                mic_app: mic_app.clone(),
            },
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        match self {
            Self::Disabled
            | Self::Idle
            | Self::MicActiveNoMedia { .. }
            | Self::Paused {
                release_since: None,
                ..
            }
            | Self::Ducked {
                release_since: None,
                ..
            } => None,
            Self::MicActivateDebounce { since } => Some(*since + MIC_ACTIVATE_DEBOUNCE),
            Self::Paused {
                release_since: Some(since),
                ..
            }
            | Self::Ducked {
                release_since: Some(since),
                ..
            } => Some(*since + MIC_RELEASE_DEBOUNCE),
            Self::DuckingDown { last_tick, .. } | Self::DuckingUp { last_tick, .. } => {
                Some(*last_tick + FADE_TICK_INTERVAL)
            }
        }
    }
}

pub struct ControllerHandle {
    worker_tx: mpsc::Sender<WorkerMsg>,
    cancel: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ControllerHandle {
    pub fn set_enabled(&self, enabled: bool) {
        let _ = self
            .worker_tx
            .send(WorkerMsg::Command(ControllerCommand::SetEnabled(enabled)));
    }

    pub fn set_mode(&self, mode: ActionMode) {
        let _ = self
            .worker_tx
            .send(WorkerMsg::Command(ControllerCommand::SetMode(mode)));
    }

    pub fn set_duck_percent(&self, percent: u32) {
        let _ = self
            .worker_tx
            .send(WorkerMsg::Command(ControllerCommand::SetDuckPercent(
                clamp_duck_percent(percent),
            )));
    }

    pub fn shutdown(self) {
        drop(self);
    }
}

impl Drop for ControllerHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.join.take() {
            // Cancel any in-flight SMTC async wait first so Quit / WM_ENDSESSION never stalls.
            self.cancel.store(true, Ordering::Release);
            let _ = self
                .worker_tx
                .send(WorkerMsg::Command(ControllerCommand::Quit));
            let _ = handle.join();
        }
    }
}

/// Spawns the dedicated MTA audio/SMTC controller thread.
pub fn spawn_controller(
    initial_mode: ActionMode,
    initial_duck_percent: u32,
    shared_status: Arc<Mutex<TrayStatus>>,
    notifier: TrayNotifier,
    verbose: bool,
) -> std::io::Result<ControllerHandle> {
    let (worker_tx, worker_rx) = mpsc::channel::<WorkerMsg>();
    let cap_tx = worker_tx.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);

    let join = thread::Builder::new()
        .name("pause-on-mic-audio".into())
        .spawn(move || {
            run_worker(
                initial_mode,
                clamp_duck_percent(initial_duck_percent),
                cap_tx,
                worker_rx,
                worker_cancel,
                shared_status,
                notifier,
                verbose,
            );
        })?;

    Ok(ControllerHandle {
        worker_tx,
        cancel,
        join: Some(join),
    })
}

fn log_verbose(verbose: bool, started_at: Instant, msg: &str) {
    if verbose {
        let ms = started_at.elapsed().as_millis();
        let secs = ms / 1000;
        let rem_ms = ms % 1000;
        let mins = secs / 60;
        let rem_secs = secs % 60;
        eprintln!("[pause-on-mic +{mins:02}:{rem_secs:02}.{rem_ms:03}] {msg}");
    }
}

struct PendingAudioInit {
    mode: ActionMode,
    duck_percent: u32,
    enabled: bool,
    verbose: bool,
    started_at: Instant,
}

/// Acquires `MMDeviceEnumerator` + `CaptureMonitor`, retrying with bounded backoff on transient
/// boot/service failures (e.g. early login before `Audiosrv` is ready) while still honoring tray commands.
fn init_audio_with_retry(
    worker_tx: &mpsc::Sender<WorkerMsg>,
    worker_rx: &mpsc::Receiver<WorkerMsg>,
    cancel: &AtomicBool,
    shared_status: &Arc<Mutex<TrayStatus>>,
    notifier: &TrayNotifier,
    pending: &mut PendingAudioInit,
) -> Option<(IMMDeviceEnumerator, CaptureMonitor)> {
    let mut backoff = INIT_RETRY_INITIAL;
    let mut published_unavailable = false;

    loop {
        if cancel.load(Ordering::Acquire) {
            return None;
        }

        // SAFETY: Creating `MMDeviceEnumerator` in an initialized COM MTA apartment.
        let enumerator_res = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        };
        if let Ok(enumerator) = enumerator_res {
            let tx = worker_tx.clone();
            let on_signal = Arc::new(move |sig: CaptureSignal| {
                let _ = tx.send(WorkerMsg::Capture(sig));
            });
            if let Ok(capture) = CaptureMonitor::new(enumerator.clone(), on_signal) {
                return Some((enumerator, capture));
            }
            log_verbose(
                pending.verbose,
                pending.started_at,
                "failed to initialize CaptureMonitor; retrying",
            );
        } else {
            log_verbose(
                pending.verbose,
                pending.started_at,
                "failed to create MMDeviceEnumerator; retrying",
            );
        }

        if !published_unavailable {
            publish_status(shared_status, notifier, TrayStatus::Unavailable);
            published_unavailable = true;
        }

        let retry_at = Instant::now() + backoff;
        backoff = (backoff * 2).min(INIT_RETRY_MAX);

        loop {
            let wait = retry_at.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break;
            }
            match worker_rx.recv_timeout(wait) {
                Ok(WorkerMsg::Command(ControllerCommand::Quit))
                | Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                Ok(WorkerMsg::Command(ControllerCommand::SetEnabled(enabled))) => {
                    pending.enabled = enabled;
                }
                Ok(WorkerMsg::Command(ControllerCommand::SetMode(mode))) => {
                    pending.mode = mode;
                }
                Ok(WorkerMsg::Command(ControllerCommand::SetDuckPercent(pct))) => {
                    pending.duck_percent = clamp_duck_percent(pct);
                }
                Ok(WorkerMsg::Capture(_)) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break,
            }
        }
    }
}

#[derive(Default)]
struct PendingCaptureWork {
    server_shutdown: bool,
    devices_changed: bool,
    invalidated_devices: HashSet<String>,
    dirty_session_devices: HashSet<String>,
}

impl PendingCaptureWork {
    fn is_empty(&self) -> bool {
        !self.server_shutdown
            && !self.devices_changed
            && self.invalidated_devices.is_empty()
            && self.dirty_session_devices.is_empty()
    }

    fn record(&mut self, sig: CaptureSignal) {
        match sig {
            CaptureSignal::DevicesChanged => self.devices_changed = true,
            CaptureSignal::DeviceInvalidated(id) => {
                self.invalidated_devices.insert(id);
                self.devices_changed = true;
            }
            CaptureSignal::SessionsChanged(id) => {
                self.dirty_session_devices.insert(id);
            }
            CaptureSignal::ServerShutdown => {
                self.server_shutdown = true;
                self.devices_changed = true;
            }
        }
    }

    /// Flushes accumulated capture signals into `CaptureMonitor` once per batch.
    /// Returns `(capture_dirty, devices_topology_changed)`.
    fn flush(&mut self, capture: &mut CaptureMonitor) -> (bool, bool) {
        if self.is_empty() {
            return (false, false);
        }
        let topology_changed =
            self.server_shutdown || self.devices_changed || !self.invalidated_devices.is_empty();

        if self.server_shutdown {
            capture.invalidate_all_devices();
            capture.sync_devices();
        } else {
            for id in self.invalidated_devices.drain() {
                capture.invalidate_device(&id);
            }
            if topology_changed {
                capture.sync_devices();
            }
            for id in self.dirty_session_devices.drain() {
                capture.sync_device_sessions(&id);
            }
        }

        self.server_shutdown = false;
        self.devices_changed = false;
        self.invalidated_devices.clear();
        self.dirty_session_devices.clear();
        (true, topology_changed)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    initial_mode: ActionMode,
    initial_duck_percent: u32,
    worker_tx: mpsc::Sender<WorkerMsg>,
    worker_rx: mpsc::Receiver<WorkerMsg>,
    cancel: Arc<AtomicBool>,
    shared_status: Arc<Mutex<TrayStatus>>,
    notifier: TrayNotifier,
    verbose: bool,
) {
    let started_at = Instant::now();
    let Ok(_com) = ComGuard::init_mta() else {
        log_verbose(verbose, started_at, "failed to initialize COM MTA");
        publish_status(&shared_status, &notifier, TrayStatus::Unavailable);
        return;
    };

    let mut pending_init = PendingAudioInit {
        mode: initial_mode,
        duck_percent: clamp_duck_percent(initial_duck_percent),
        enabled: true,
        verbose,
        started_at,
    };
    let Some((enumerator, mut capture)) = init_audio_with_retry(
        &worker_tx,
        &worker_rx,
        &cancel,
        &shared_status,
        &notifier,
        &mut pending_init,
    ) else {
        return;
    };

    let mut media = LiveMediaBackend {
        enumerator,
        smtc: SmtcController::new(Arc::clone(&cancel)),
    };
    let clock = SystemClock;
    let mut engine = Engine::new(
        pending_init.mode,
        pending_init.duck_percent,
        &mut capture,
        &mut media,
        &clock,
        verbose,
        started_at,
    );
    if !pending_init.enabled {
        engine.set_enabled(false, Instant::now());
    }
    publish_status(
        &shared_status,
        &notifier,
        engine.phase.tray_status(engine.mode),
    );

    // Evaluate initial state in case a mic is already active when pause-on-mic starts.
    engine.on_capture_changed(Instant::now());
    publish_status(
        &shared_status,
        &notifier,
        engine.phase.tray_status(engine.mode),
    );

    let mut next_fallback_poll: Option<Instant> = None;
    let mut fallback_backoff = FALLBACK_POLL_INITIAL;

    loop {
        if engine.capture.needs_fallback_poll() {
            next_fallback_poll.get_or_insert_with(|| Instant::now() + fallback_backoff);
        } else {
            next_fallback_poll = None;
            fallback_backoff = FALLBACK_POLL_INITIAL;
        }

        let deadline = match (engine.phase.next_deadline(), next_fallback_poll) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };

        let msg = match deadline {
            Some(deadline) => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match worker_rx.recv_timeout(wait) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
            None => match worker_rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };

        let mut should_quit = false;
        let mut capture_dirty = false;
        let mut topology_changed = false;
        let mut pending_capture = PendingCaptureWork::default();

        if let Some(first) = msg {
            process_worker_msg(
                first,
                &mut engine,
                &mut pending_capture,
                &mut capture_dirty,
                &mut topology_changed,
                &mut should_quit,
            );
            // Coalesce bursty WASAPI notifications queued at the same instant before running COM sync.
            while !should_quit {
                match worker_rx.try_recv() {
                    Ok(extra) => {
                        process_worker_msg(
                            extra,
                            &mut engine,
                            &mut pending_capture,
                            &mut capture_dirty,
                            &mut topology_changed,
                            &mut should_quit,
                        );
                    }
                    Err(_) => break,
                }
            }
        }

        if should_quit {
            engine.shutdown();
            break;
        }

        let (flushed_dirty, flushed_topology) = pending_capture.flush(engine.capture);
        capture_dirty |= flushed_dirty;
        topology_changed |= flushed_topology;

        if flushed_dirty {
            // A real audio notification arrived; reset fallback retry cadence.
            fallback_backoff = FALLBACK_POLL_INITIAL;
            if engine.capture.needs_fallback_poll() {
                next_fallback_poll = Some(Instant::now() + fallback_backoff);
            } else {
                next_fallback_poll = None;
            }
        }

        // Persistent fallback retry timer: fires only when due (never at 100 Hz during fades,
        // and never starved by unrelated message traffic).
        if let Some(due) = next_fallback_poll
            && Instant::now() >= due
        {
            engine.capture.retry_pending();
            capture_dirty = true;
            if engine.capture.needs_fallback_poll() {
                fallback_backoff = (fallback_backoff * 2).min(FALLBACK_POLL_MAX);
                next_fallback_poll = Some(Instant::now() + fallback_backoff);
            } else {
                next_fallback_poll = None;
                fallback_backoff = FALLBACK_POLL_INITIAL;
            }
        }

        let now = Instant::now();
        if topology_changed {
            engine.on_audio_devices_changed();
        }
        if capture_dirty {
            engine.on_capture_changed(now);
        }
        engine.on_tick(Instant::now());
        publish_status(
            &shared_status,
            &notifier,
            engine.phase.tray_status(engine.mode),
        );
    }
}

fn process_worker_msg(
    msg: WorkerMsg,
    engine: &mut Engine<'_, CaptureMonitor, LiveMediaBackend, SystemClock>,
    pending_capture: &mut PendingCaptureWork,
    capture_dirty: &mut bool,
    topology_changed: &mut bool,
    should_quit: &mut bool,
) {
    match msg {
        WorkerMsg::Capture(sig) => pending_capture.record(sig),
        WorkerMsg::Command(ControllerCommand::Quit) => {
            *should_quit = true;
        }
        WorkerMsg::Command(cmd) => {
            // Flush queued capture signals before handling commands that inspect live capture state.
            let (flushed_dirty, flushed_topology) = pending_capture.flush(engine.capture);
            *capture_dirty |= flushed_dirty;
            *topology_changed |= flushed_topology;
            match cmd {
                ControllerCommand::SetEnabled(enabled) => {
                    engine.set_enabled(enabled, Instant::now());
                }
                ControllerCommand::SetMode(mode) => {
                    engine.set_mode(mode, Instant::now());
                }
                ControllerCommand::SetDuckPercent(percent) => {
                    engine.set_duck_percent(percent);
                }
                ControllerCommand::Quit => *should_quit = true,
            }
        }
    }
}

fn publish_status(
    shared: &Arc<Mutex<TrayStatus>>,
    notifier: &TrayNotifier,
    new_status: TrayStatus,
) {
    let mut changed = false;
    if let Ok(mut guard) = shared.lock()
        && *guard != new_status
    {
        *guard = new_status;
        changed = true;
    }
    if changed {
        notifier.notify_refresh();
    }
}

struct Engine<'a, C: CaptureBackend, M: MediaBackend, K: Clock> {
    mode: ActionMode,
    duck_percent: u32,
    capture: &'a mut C,
    media: &'a mut M,
    clock: &'a K,
    phase: EnginePhase<M::Session, M::Volume>,
    verbose: bool,
    started_at: Instant,
}

impl<'a, C: CaptureBackend, M: MediaBackend, K: Clock> Engine<'a, C, M, K> {
    fn new(
        mode: ActionMode,
        duck_percent: u32,
        capture: &'a mut C,
        media: &'a mut M,
        clock: &'a K,
        verbose: bool,
        started_at: Instant,
    ) -> Self {
        Self {
            mode,
            duck_percent: clamp_duck_percent(duck_percent),
            capture,
            media,
            clock,
            phase: EnginePhase::Idle,
            verbose,
            started_at,
        }
    }

    fn duck_target_gain(&self) -> f32 {
        (self.duck_percent as f32 / 100.0).clamp(0.05, 0.90)
    }

    fn duck_target_level(&self) -> f32 {
        duck_level_for_gain(self.duck_target_gain())
    }

    fn active_capture_exclusions(&self) -> (HashSet<u32>, HashSet<String>) {
        let mut pids = HashSet::new();
        let mut exes = HashSet::new();
        for s in self.capture.active_sessions() {
            if s.pid != 0 {
                pids.insert(s.pid);
            }
            if let Some(exe) = s.exe_name {
                exes.insert(exe.to_ascii_lowercase());
            }
        }
        (pids, exes)
    }

    fn set_duck_percent(&mut self, percent: u32) {
        let clamped = clamp_duck_percent(percent);
        if self.duck_percent == clamped {
            return;
        }
        self.duck_percent = clamped;
        self.log(&format!("duck volume -> {clamped}%"));
        let gain = self.duck_target_gain();
        let mut any_failed = false;
        if let EnginePhase::Ducked { volumes, .. } = &mut self.phase {
            for v in volumes {
                if !v.set_scaled(gain) {
                    any_failed = true;
                }
            }
        }
        if any_failed {
            self.refresh_ducked_volumes(gain);
        }
    }

    fn log(&self, msg: &str) {
        log_verbose(self.verbose, self.started_at, msg);
    }

    fn active_mic_app(&self) -> Option<String> {
        self.capture
            .active_sessions()
            .first()
            .map(|s| s.process_name.clone())
    }

    /// Re-scans WASAPI render sessions while ducked so output device switches (e.g. Bluetooth
    /// A2DP -> HFP) or recreated streams are attenuated while preserving original volumes for
    /// still-live streams.
    fn on_audio_devices_changed(&mut self) {
        let gain = match &self.phase {
            EnginePhase::DuckingDown { level, .. } => Some(perceptual_gain(*level)),
            EnginePhase::Ducked { .. } => Some(self.duck_target_gain()),
            _ => None,
        };
        if let Some(gain) = gain {
            self.refresh_ducked_volumes(gain);
        }
    }

    fn refresh_ducked_volumes(&mut self, current_gain: f32) {
        let aumids: Vec<String> = match &self.phase {
            EnginePhase::DuckingDown { sessions, .. } | EnginePhase::Ducked { sessions, .. } => {
                sessions.iter().map(|s| s.aumid().to_owned()).collect()
            }
            _ => return,
        };
        if aumids.is_empty() {
            return;
        }

        let (excluded_pids, excluded_exes) = self.active_capture_exclusions();
        let found =
            self.media
                .find_render_volumes(&aumids, true, &excluded_pids, &excluded_exes, true);
        let fresh_by_key: HashMap<String, M::Volume> = found
            .handles
            .into_iter()
            .map(|v| (v.group_key().to_owned(), v))
            .collect();

        let prev = std::mem::replace(&mut self.phase, EnginePhase::Idle);
        self.phase = match prev {
            EnginePhase::DuckingDown {
                level,
                last_tick,
                mic_app,
                sessions,
                mut volumes,
                mut conflict_paused,
            } => {
                let (remaining_sessions, mut newly_paused) =
                    Self::extract_and_pause_conflicts(sessions, &found.conflict_aumids);
                conflict_paused.append(&mut newly_paused);
                let mut evicted = Self::reconcile_volume_handles(
                    &mut volumes,
                    fresh_by_key,
                    current_gain,
                    self.verbose,
                    self.started_at,
                );
                if !evicted.is_empty() {
                    self.restore_volumes_with_rebind(&aumids, &mut evicted);
                }

                if remaining_sessions.is_empty() {
                    self.restore_volumes_with_rebind(&aumids, &mut volumes);
                    self.phase_after_duck_emptied(mic_app, conflict_paused, None)
                } else {
                    EnginePhase::DuckingDown {
                        level,
                        last_tick,
                        mic_app,
                        sessions: remaining_sessions,
                        volumes,
                        conflict_paused,
                    }
                }
            }
            EnginePhase::Ducked {
                mic_app,
                sessions,
                mut volumes,
                mut conflict_paused,
                release_since,
            } => {
                let (remaining_sessions, mut newly_paused) =
                    Self::extract_and_pause_conflicts(sessions, &found.conflict_aumids);
                conflict_paused.append(&mut newly_paused);
                let mut evicted = Self::reconcile_volume_handles(
                    &mut volumes,
                    fresh_by_key,
                    current_gain,
                    self.verbose,
                    self.started_at,
                );
                if !evicted.is_empty() {
                    self.restore_volumes_with_rebind(&aumids, &mut evicted);
                }

                if remaining_sessions.is_empty() {
                    self.restore_volumes_with_rebind(&aumids, &mut volumes);
                    self.phase_after_duck_emptied(mic_app, conflict_paused, release_since)
                } else {
                    EnginePhase::Ducked {
                        mic_app,
                        sessions: remaining_sessions,
                        volumes,
                        conflict_paused,
                        release_since: self.fresh_release_since(release_since),
                    }
                }
            }
            other => other,
        };
    }

    fn rebind_failed_volumes(
        &self,
        aumids: &[String],
        volumes: &mut [M::Volume],
        target_gain: Option<f32>,
    ) {
        if aumids.is_empty() || !volumes.iter().any(VolumeHandle::needs_rebind) {
            return;
        }
        let empty_pids = HashSet::new();
        let empty_exes = HashSet::new();
        let found = self
            .media
            .find_render_volumes(aumids, false, &empty_pids, &empty_exes, true);
        let mut fresh_by_key: HashMap<String, M::Volume> = found
            .handles
            .into_iter()
            .map(|v| (v.group_key().to_owned(), v))
            .collect();
        for v in volumes {
            if v.needs_rebind()
                && let Some(fresh) = fresh_by_key.remove(v.group_key())
            {
                v.rebind_backing(fresh);
                match target_gain {
                    Some(gain) => {
                        let _ = v.set_scaled(gain);
                    }
                    None => {
                        let _ = v.restore();
                    }
                }
            }
        }
    }

    fn restore_volumes_with_rebind(&self, aumids: &[String], volumes: &mut [M::Volume]) {
        let mut any_failed = false;
        for v in volumes.iter_mut() {
            if !v.restore() {
                any_failed = true;
            }
        }
        if any_failed {
            self.rebind_failed_volumes(aumids, volumes, None);
        }
    }

    fn extract_and_pause_conflicts(
        sessions: Vec<M::Session>,
        conflict_aumids: &HashSet<String>,
    ) -> (Vec<M::Session>, Vec<M::Session>) {
        if conflict_aumids.is_empty() {
            return (sessions, Vec::new());
        }
        let mut remaining = Vec::new();
        let mut newly_paused = Vec::new();
        for s in sessions {
            if conflict_aumids.contains(s.aumid()) {
                if s.is_playing() && s.try_pause() {
                    newly_paused.push(s);
                }
            } else {
                remaining.push(s);
            }
        }
        (remaining, newly_paused)
    }

    fn reconcile_volume_handles(
        volumes: &mut Vec<M::Volume>,
        mut fresh_by_key: HashMap<String, M::Volume>,
        current_gain: f32,
        verbose: bool,
        started_at: Instant,
    ) -> Vec<M::Volume> {
        // Keep existing handles whose session group still exists (preserving their true
        // pre-duck original volume) and proactively refresh their backing COM pointer so
        // closed sibling streams never leave a stale handle behind. Return evicted handles
        // so the caller can restore them with sibling rebinding if needed.
        let mut kept = Vec::with_capacity(volumes.len());
        let mut evicted = Vec::new();
        for mut v in volumes.drain(..) {
            let Some(fresh) = fresh_by_key.remove(v.group_key()) else {
                evicted.push(v);
                continue;
            };
            let had_failure = v.needs_rebind();
            v.rebind_backing(fresh);
            if had_failure {
                let _ = v.set_scaled(current_gain);
            }
            kept.push(v);
        }
        *volumes = kept;

        let mut added = 0usize;
        for (_, mut new_handle) in fresh_by_key {
            // Only attach brand-new handles that are unmuted and above the fadeable floor.
            if !new_handle.is_fadeable() {
                continue;
            }
            let _ = new_handle.set_scaled(current_gain);
            volumes.push(new_handle);
            added += 1;
        }
        if added > 0 {
            log_verbose(
                verbose,
                started_at,
                &format!("refreshed ducked render volumes -> attached {added} new stream(s)"),
            );
        }
        evicted
    }

    fn phase_after_duck_emptied(
        &self,
        mic_app: String,
        conflict_paused: Vec<M::Session>,
        existing_release: Option<Instant>,
    ) -> EnginePhase<M::Session, M::Volume> {
        if !conflict_paused.is_empty() {
            EnginePhase::Paused {
                mic_app,
                paused: conflict_paused,
                release_since: self.fresh_release_since(existing_release),
            }
        } else if let Some(app) = self.active_mic_app() {
            EnginePhase::MicActiveNoMedia { mic_app: app }
        } else {
            EnginePhase::Idle
        }
    }

    fn set_mode(&mut self, new_mode: ActionMode, _now: Instant) {
        if self.mode == new_mode {
            return;
        }
        self.mode = new_mode;
        self.log(&format!("mode -> {}", new_mode.as_str()));

        let prev = std::mem::replace(&mut self.phase, EnginePhase::Idle);
        self.phase = match (prev, new_mode) {
            (
                EnginePhase::Paused {
                    mic_app,
                    paused,
                    release_since,
                },
                ActionMode::Duck,
            ) => {
                // Switch live from Paused to Ducked: resume non-conflicting still-paused media
                // at ducked gain, keeping same-process mic conflicts paused so call audio is
                // never ducked.
                let still_paused: Vec<M::Session> = paused
                    .into_iter()
                    .filter(|s| s.is_paused_or_changing())
                    .collect();
                if still_paused.is_empty() {
                    if let Some(app) = self.active_mic_app() {
                        EnginePhase::MicActiveNoMedia { mic_app: app }
                    } else {
                        EnginePhase::Idle
                    }
                } else {
                    let aumids: Vec<String> =
                        still_paused.iter().map(|s| s.aumid().to_owned()).collect();
                    let (excluded_pids, excluded_exes) = self.active_capture_exclusions();
                    let found = self.media.find_render_volumes(
                        &aumids,
                        false,
                        &excluded_pids,
                        &excluded_exes,
                        false,
                    );
                    let mut to_duck = Vec::new();
                    let mut conflict_paused = Vec::new();
                    let mut unmatched = Vec::new();
                    for s in still_paused {
                        if found.conflict_aumids.contains(s.aumid()) {
                            conflict_paused.push(s);
                        } else if found.matched_aumids.contains(s.aumid()) {
                            to_duck.push(s);
                        } else {
                            unmatched.push(s);
                        }
                    }

                    if !unmatched.is_empty() || to_duck.is_empty() {
                        // Do not resume any session if a non-conflicting session couldn't be
                        // matched to a render volume (or if all sessions conflict with the mic).
                        let mut kept = to_duck;
                        kept.extend(conflict_paused);
                        kept.extend(unmatched);
                        self.log(
                            "switch Pause -> Duck kept Paused (not every session could be ducked)",
                        );
                        EnginePhase::Paused {
                            mic_app,
                            paused: kept,
                            release_since,
                        }
                    } else {
                        let mut volumes = found.handles;
                        let duck_gain = self.duck_target_gain();
                        let all_ducked = !volumes.is_empty()
                            && volumes.iter_mut().all(|v| v.set_scaled(duck_gain));
                        if !all_ducked {
                            self.restore_volumes_with_rebind(&aumids, &mut volumes);
                            let mut kept = to_duck;
                            kept.extend(conflict_paused);
                            self.log("switch Pause -> Duck kept Paused (duck volume write failed)");
                            EnginePhase::Paused {
                                mic_app,
                                paused: kept,
                                release_since,
                            }
                        } else {
                            let mut resumed = Vec::new();
                            let mut failed = Vec::new();
                            for s in to_duck {
                                if s.try_play() {
                                    resumed.push(s);
                                } else {
                                    failed.push(s);
                                }
                            }
                            if !failed.is_empty() {
                                // Keep switching all-or-nothing so no paused session is dropped if
                                // one player refuses `try_play()`.
                                for s in resumed {
                                    let _ = s.try_pause();
                                    failed.push(s);
                                }
                                failed.extend(conflict_paused);
                                self.restore_volumes_with_rebind(&aumids, &mut volumes);
                                self.log(
                                    "switch Pause -> Duck kept Paused (a session refused resume)",
                                );
                                let release_since = self.fresh_release_since(release_since);
                                EnginePhase::Paused {
                                    mic_app,
                                    paused: failed,
                                    release_since,
                                }
                            } else {
                                let release_since = self.fresh_release_since(release_since);
                                EnginePhase::Ducked {
                                    mic_app,
                                    sessions: resumed,
                                    volumes,
                                    conflict_paused,
                                    release_since,
                                }
                            }
                        }
                    }
                }
            }
            (
                EnginePhase::DuckingDown {
                    mic_app,
                    sessions,
                    volumes,
                    conflict_paused,
                    ..
                },
                ActionMode::Pause,
            )
            | (
                EnginePhase::Ducked {
                    mic_app,
                    sessions,
                    volumes,
                    conflict_paused,
                    release_since: None,
                },
                ActionMode::Pause,
            ) => self.switch_ducked_to_paused(mic_app, sessions, volumes, conflict_paused),
            (other, _) => other,
        };
    }

    fn fresh_release_since(&self, existing: Option<Instant>) -> Option<Instant> {
        if self.active_mic_app().is_none() {
            Some(existing.unwrap_or_else(|| self.clock.now()))
        } else {
            None
        }
    }

    fn resume_sessions(&self, sessions: Vec<M::Session>, reason: &str) {
        let mut resumed = 0usize;
        for s in sessions {
            if s.is_paused_or_changing() {
                self.log(&format!("{reason} -> resuming {}", s.aumid()));
                if s.try_play() {
                    resumed += 1;
                }
            }
        }
        if resumed > 0 {
            self.log(&format!("{reason} -> resumed {resumed} session(s)"));
        }
    }

    fn set_enabled(&mut self, enabled: bool, now: Instant) {
        if !enabled {
            let prev = std::mem::replace(&mut self.phase, EnginePhase::Disabled);
            match prev {
                EnginePhase::DuckingDown {
                    sessions,
                    mut volumes,
                    conflict_paused,
                    ..
                }
                | EnginePhase::Ducked {
                    sessions,
                    mut volumes,
                    conflict_paused,
                    ..
                }
                | EnginePhase::DuckingUp {
                    sessions,
                    mut volumes,
                    conflict_paused,
                    ..
                } => {
                    let aumids: Vec<String> =
                        sessions.iter().map(|s| s.aumid().to_owned()).collect();
                    self.restore_volumes_with_rebind(&aumids, &mut volumes);
                    self.resume_sessions(conflict_paused, "disabled while ducked");
                }
                EnginePhase::Paused { paused, .. } => {
                    self.resume_sessions(paused, "disabled while paused");
                }
                _ => {}
            }
            self.log("state -> Disabled");
        } else if matches!(self.phase, EnginePhase::Disabled) {
            self.phase = EnginePhase::Idle;
            self.log("state -> Watching");
            self.on_capture_changed(now);
        }
    }

    fn shutdown(&mut self) {
        let prev = std::mem::replace(&mut self.phase, EnginePhase::Disabled);
        // Restore any attenuated Duck volumes; intentionally leave `Paused` / `conflict_paused`
        // sessions paused on Quit / `WM_ENDSESSION` so exiting mid-call or shutting down Windows
        // never blasts music or stalls logoff waiting on `TryPlayAsync`.
        if let EnginePhase::DuckingDown {
            sessions,
            mut volumes,
            ..
        }
        | EnginePhase::Ducked {
            sessions,
            mut volumes,
            ..
        }
        | EnginePhase::DuckingUp {
            sessions,
            mut volumes,
            ..
        } = prev
        {
            let aumids: Vec<String> = sessions.iter().map(|s| s.aumid().to_owned()).collect();
            self.restore_volumes_with_rebind(&aumids, &mut volumes);
        }
    }

    fn on_capture_changed(&mut self, now: Instant) {
        let mic_app = self.active_mic_app();
        let prev = std::mem::replace(&mut self.phase, EnginePhase::Idle);
        let mut recheck_duck_gain: Option<f32> = None;

        self.phase = match (prev, mic_app) {
            (EnginePhase::Disabled, _) => EnginePhase::Disabled,

            (EnginePhase::Idle, Some(app)) => {
                self.log(&format!("mic opened ({app}) -> activate debounce"));
                EnginePhase::MicActivateDebounce { since: now }
            }
            (EnginePhase::Idle, None) => EnginePhase::Idle,

            (EnginePhase::MicActivateDebounce { since }, Some(_)) => {
                EnginePhase::MicActivateDebounce { since }
            }
            (EnginePhase::MicActivateDebounce { .. }, None) => {
                self.log("mic closed during activate debounce -> Idle");
                EnginePhase::Idle
            }

            (EnginePhase::MicActiveNoMedia { .. }, Some(app)) => {
                EnginePhase::MicActiveNoMedia { mic_app: app }
            }
            (EnginePhase::MicActiveNoMedia { .. }, None) => {
                self.log("mic inactive (no media held) -> Idle");
                EnginePhase::Idle
            }

            (EnginePhase::Paused { paused, .. }, Some(app)) => EnginePhase::Paused {
                mic_app: app,
                paused,
                release_since: None,
            },
            (
                EnginePhase::Paused {
                    mic_app,
                    paused,
                    release_since,
                },
                None,
            ) => {
                if release_since.is_none() {
                    self.log("mic inactive -> waiting release debounce");
                }
                EnginePhase::Paused {
                    mic_app,
                    paused,
                    release_since: Some(release_since.unwrap_or(now)),
                }
            }

            (
                EnginePhase::DuckingDown {
                    level,
                    last_tick,
                    sessions,
                    volumes,
                    conflict_paused,
                    ..
                },
                Some(app),
            ) => {
                // Re-evaluate active capture exclusions in case a currently ducked process
                // (e.g. a browser) just opened its own mic mid-call.
                recheck_duck_gain = Some(perceptual_gain(level));
                EnginePhase::DuckingDown {
                    level,
                    last_tick,
                    mic_app: app,
                    sessions,
                    volumes,
                    conflict_paused,
                }
            }
            (
                EnginePhase::DuckingDown {
                    level,
                    sessions,
                    volumes,
                    conflict_paused,
                    ..
                },
                None,
            ) => {
                self.log("mic closed mid duck-down -> fading back up");
                EnginePhase::DuckingUp {
                    level,
                    last_tick: now,
                    sessions,
                    volumes,
                    conflict_paused,
                }
            }

            (
                EnginePhase::Ducked {
                    sessions,
                    volumes,
                    conflict_paused,
                    ..
                },
                Some(app),
            ) => match self.mode {
                ActionMode::Duck => {
                    recheck_duck_gain = Some(self.duck_target_gain());
                    EnginePhase::Ducked {
                        mic_app: app,
                        sessions,
                        volumes,
                        conflict_paused,
                        release_since: None,
                    }
                }
                // Mode switched to Pause during release debounce; pause now that the mic reopened.
                ActionMode::Pause => {
                    self.switch_ducked_to_paused(app, sessions, volumes, conflict_paused)
                }
            },
            (
                EnginePhase::Ducked {
                    mic_app,
                    sessions,
                    volumes,
                    conflict_paused,
                    release_since,
                },
                None,
            ) => {
                if release_since.is_none() {
                    self.log("mic inactive while ducked -> waiting release debounce");
                }
                EnginePhase::Ducked {
                    mic_app,
                    sessions,
                    volumes,
                    conflict_paused,
                    release_since: Some(release_since.unwrap_or(now)),
                }
            }

            (
                EnginePhase::DuckingUp {
                    level,
                    sessions,
                    mut volumes,
                    conflict_paused,
                    ..
                },
                Some(app),
            ) => match self.mode {
                ActionMode::Duck => {
                    self.log("mic reopened mid duck-up -> reversing preserving original volume");
                    recheck_duck_gain = Some(perceptual_gain(level));
                    EnginePhase::DuckingDown {
                        level,
                        last_tick: now,
                        mic_app: app,
                        sessions,
                        volumes,
                        conflict_paused,
                    }
                }
                ActionMode::Pause => {
                    // Pause while still attenuated; if any playing session refuses pause,
                    // keep ducking it down instead of restoring it to 100% into a live mic.
                    let all_aumids: Vec<String> =
                        sessions.iter().map(|s| s.aumid().to_owned()).collect();
                    let still_playing: Vec<M::Session> =
                        sessions.into_iter().filter(|s| s.is_playing()).collect();
                    let mut paused = Vec::new();
                    let mut unpaused = Vec::new();
                    for s in still_playing {
                        if s.try_pause() {
                            paused.push(s);
                        } else {
                            unpaused.push(s);
                        }
                    }
                    if !unpaused.is_empty() {
                        for s in paused {
                            let _ = s.try_play();
                            unpaused.push(s);
                        }
                        self.log(
                            "mic reopened mid duck-up in Pause mode -> kept ducking (pause refused)",
                        );
                        // Sample fresh timestamp after blocking SMTC calls so next tick doesn't snap.
                        let fresh_now = self.clock.now();
                        if let Some(current_app) = self.active_mic_app() {
                            EnginePhase::DuckingDown {
                                level,
                                last_tick: fresh_now,
                                mic_app: current_app,
                                sessions: unpaused,
                                volumes,
                                conflict_paused,
                            }
                        } else {
                            EnginePhase::DuckingUp {
                                level,
                                last_tick: fresh_now,
                                sessions: unpaused,
                                volumes,
                                conflict_paused,
                            }
                        }
                    } else {
                        self.restore_volumes_with_rebind(&all_aumids, &mut volumes);
                        paused.extend(conflict_paused);
                        let fresh_now = self.clock.now();
                        if paused.is_empty() {
                            if let Some(current_app) = self.active_mic_app() {
                                EnginePhase::MicActiveNoMedia {
                                    mic_app: current_app,
                                }
                            } else {
                                EnginePhase::Idle
                            }
                        } else {
                            let release_since = if self.active_mic_app().is_none() {
                                Some(fresh_now)
                            } else {
                                None
                            };
                            EnginePhase::Paused {
                                mic_app: app,
                                paused,
                                release_since,
                            }
                        }
                    }
                }
            },
            (
                EnginePhase::DuckingUp {
                    level,
                    last_tick,
                    sessions,
                    volumes,
                    conflict_paused,
                },
                None,
            ) => EnginePhase::DuckingUp {
                level,
                last_tick,
                sessions,
                volumes,
                conflict_paused,
            },
        };

        if let Some(gain) = recheck_duck_gain {
            self.refresh_ducked_volumes(gain);
        }
    }

    fn on_tick(&mut self, now: Instant) {
        let prev = std::mem::replace(&mut self.phase, EnginePhase::Idle);
        let mut need_volume_refresh: Option<f32> = None;

        self.phase = match prev {
            EnginePhase::MicActivateDebounce { since } => {
                let mic_app = self.active_mic_app();
                match evaluate_debounce(since, now, MIC_ACTIVATE_DEBOUNCE, mic_app.is_some()) {
                    MicDebounceOutcome::Pending => EnginePhase::MicActivateDebounce { since },
                    MicDebounceOutcome::Cancelled => EnginePhase::Idle,
                    MicDebounceOutcome::Confirmed => {
                        let app = mic_app.unwrap_or_else(|| "microphone".to_owned());
                        self.begin_mic_active_action(app)
                    }
                }
            }

            EnginePhase::Paused {
                mic_app,
                paused,
                release_since: Some(since),
            } => {
                let mic_still_off = self.active_mic_app().is_none();
                match evaluate_debounce(since, now, MIC_RELEASE_DEBOUNCE, mic_still_off) {
                    MicDebounceOutcome::Pending => EnginePhase::Paused {
                        mic_app,
                        paused,
                        release_since: Some(since),
                    },
                    MicDebounceOutcome::Cancelled => EnginePhase::Paused {
                        mic_app: self.active_mic_app().unwrap_or(mic_app),
                        paused,
                        release_since: None,
                    },
                    MicDebounceOutcome::Confirmed => self.resume_paused_sessions(paused),
                }
            }

            EnginePhase::DuckingDown {
                level,
                last_tick,
                mic_app,
                sessions,
                mut volumes,
                conflict_paused,
            } => {
                let dt = now.saturating_duration_since(last_tick);
                let target_level = self.duck_target_level();
                let target_gain = self.duck_target_gain();
                let next_level = step_fade_toward(level, target_level, dt, DUCK_FADE_OUT_DURATION);
                let gain = perceptual_gain(next_level);
                let mut any_failed = false;
                for v in &mut volumes {
                    if !v.set_scaled(gain) {
                        any_failed = true;
                    }
                }
                if (next_level - target_level).abs() <= 1e-4 {
                    for v in &mut volumes {
                        if !v.set_scaled(target_gain) {
                            any_failed = true;
                        }
                    }
                    if any_failed {
                        need_volume_refresh = Some(target_gain);
                    }
                    self.log(&format!(
                        "ducked {} session(s) to {}%",
                        sessions.len(),
                        self.duck_percent
                    ));
                    let release_since = if self.active_mic_app().is_none() {
                        Some(now)
                    } else {
                        None
                    };
                    EnginePhase::Ducked {
                        mic_app,
                        sessions,
                        volumes,
                        conflict_paused,
                        release_since,
                    }
                } else {
                    if any_failed {
                        need_volume_refresh = Some(gain);
                    }
                    EnginePhase::DuckingDown {
                        level: next_level,
                        last_tick: now,
                        mic_app,
                        sessions,
                        volumes,
                        conflict_paused,
                    }
                }
            }

            EnginePhase::Ducked {
                mic_app,
                sessions,
                volumes,
                conflict_paused,
                release_since: Some(since),
            } => {
                let mic_still_off = self.active_mic_app().is_none();
                match evaluate_debounce(since, now, MIC_RELEASE_DEBOUNCE, mic_still_off) {
                    MicDebounceOutcome::Pending => EnginePhase::Ducked {
                        mic_app,
                        sessions,
                        volumes,
                        conflict_paused,
                        release_since: Some(since),
                    },
                    MicDebounceOutcome::Cancelled => EnginePhase::Ducked {
                        mic_app: self.active_mic_app().unwrap_or(mic_app),
                        sessions,
                        volumes,
                        conflict_paused,
                        release_since: None,
                    },
                    MicDebounceOutcome::Confirmed => {
                        self.log("mic stopped -> fading ducked media back up");
                        EnginePhase::DuckingUp {
                            level: self.duck_target_level(),
                            last_tick: now,
                            sessions,
                            volumes,
                            conflict_paused,
                        }
                    }
                }
            }

            EnginePhase::DuckingUp {
                level,
                last_tick,
                sessions,
                mut volumes,
                conflict_paused,
            } => {
                let dt = now.saturating_duration_since(last_tick);
                let next_level = step_fade_toward(level, 1.0, dt, DUCK_FADE_IN_DURATION);
                let aumids: Vec<String> = sessions.iter().map(|s| s.aumid().to_owned()).collect();
                if next_level >= 1.0 {
                    self.restore_volumes_with_rebind(&aumids, &mut volumes);
                    self.resume_sessions(conflict_paused, "duck restore complete");
                    self.log("duck restore complete -> Idle");
                    EnginePhase::Idle
                } else {
                    let gain = perceptual_gain(next_level);
                    let mut any_failed = false;
                    for v in &mut volumes {
                        if !v.set_scaled(gain) {
                            any_failed = true;
                        }
                    }
                    if any_failed {
                        self.rebind_failed_volumes(&aumids, &mut volumes, Some(gain));
                    }
                    EnginePhase::DuckingUp {
                        level: next_level,
                        last_tick: now,
                        sessions,
                        volumes,
                        conflict_paused,
                    }
                }
            }

            other => other,
        };

        if let Some(gain) = need_volume_refresh {
            self.refresh_ducked_volumes(gain);
        }
    }

    fn begin_mic_active_action(&mut self, mic_app: String) -> EnginePhase<M::Session, M::Volume> {
        let sessions = self.media.playing_sessions();
        if sessions.is_empty() {
            self.log(&format!("mic active ({mic_app}), no playing SMTC media"));
            return if let Some(app) = self.active_mic_app() {
                EnginePhase::MicActiveNoMedia { mic_app: app }
            } else {
                EnginePhase::Idle
            };
        }

        match self.mode {
            ActionMode::Pause => self.pause_sessions_directly(mic_app, sessions),
            ActionMode::Duck => {
                let aumids: Vec<String> = sessions.iter().map(|s| s.aumid().to_owned()).collect();
                let (excluded_pids, excluded_exes) = self.active_capture_exclusions();
                let found = self.media.find_render_volumes(
                    &aumids,
                    true,
                    &excluded_pids,
                    &excluded_exes,
                    false,
                );

                let mut ducked_sessions = Vec::new();
                let mut conflict_sessions = Vec::new();
                for s in sessions {
                    if found.conflict_aumids.contains(s.aumid()) {
                        conflict_sessions.push(s);
                    } else if found.matched_aumids.contains(s.aumid()) {
                        ducked_sessions.push(s);
                    }
                }

                // Pause any media session sharing a process with the active mic (e.g. a music
                // tab in the same browser as a web call) so we never attenuate call audio.
                let conflict_paused: Vec<M::Session> = conflict_sessions
                    .into_iter()
                    .filter(|s| s.is_playing() && s.try_pause())
                    .collect();

                self.log(&format!(
                    "mic active ({mic_app}) [duck] -> {} ducked session(s) ({} render handle(s)), {} same-process conflict(s) paused",
                    ducked_sessions.len(),
                    found.handles.len(),
                    conflict_paused.len()
                ));

                let fresh_now = self.clock.now();
                if !found.handles.is_empty() && !ducked_sessions.is_empty() {
                    if self.active_mic_app().is_none() {
                        // Mic closed while pausing conflicting sessions; skip ducking and let
                        // release debounce handle any paused conflict sessions.
                        if conflict_paused.is_empty() {
                            EnginePhase::Idle
                        } else {
                            EnginePhase::Paused {
                                mic_app,
                                paused: conflict_paused,
                                release_since: Some(fresh_now),
                            }
                        }
                    } else {
                        // Use a fresh timestamp after SMTC + WASAPI enumeration so slow session
                        // discovery cannot consume the first tick and jump straight to ducked gain.
                        EnginePhase::DuckingDown {
                            level: 1.0,
                            last_tick: fresh_now,
                            mic_app,
                            sessions: ducked_sessions,
                            volumes: found.handles,
                            conflict_paused,
                        }
                    }
                } else if !conflict_paused.is_empty() {
                    let release_since = if self.active_mic_app().is_none() {
                        Some(fresh_now)
                    } else {
                        None
                    };
                    EnginePhase::Paused {
                        mic_app,
                        paused: conflict_paused,
                        release_since,
                    }
                } else if let Some(app) = self.active_mic_app() {
                    // In Duck mode, never unexpectedly pause unrelated sessions if no render handle matched.
                    EnginePhase::MicActiveNoMedia { mic_app: app }
                } else {
                    EnginePhase::Idle
                }
            }
        }
    }

    /// Pauses still-playing sessions while their Duck volumes are still attenuated, then
    /// restores original volumes. If any playing session refuses pause, rolls back partial
    /// pauses and stays `Ducked` so full-volume media never bleeds into an active mic.
    fn switch_ducked_to_paused(
        &mut self,
        mic_app: String,
        sessions: Vec<M::Session>,
        mut volumes: Vec<M::Volume>,
        conflict_paused: Vec<M::Session>,
    ) -> EnginePhase<M::Session, M::Volume> {
        let all_aumids: Vec<String> = sessions.iter().map(|s| s.aumid().to_owned()).collect();
        let still_playing: Vec<M::Session> =
            sessions.into_iter().filter(|s| s.is_playing()).collect();
        let mut paused = Vec::new();
        let mut unpaused = Vec::new();
        for s in still_playing {
            if s.try_pause() {
                paused.push(s);
            } else {
                unpaused.push(s);
            }
        }
        if !unpaused.is_empty() {
            let duck_gain = self.duck_target_gain();
            for v in &mut volumes {
                let _ = v.set_scaled(duck_gain);
            }
            for s in paused {
                let _ = s.try_play();
                unpaused.push(s);
            }
            self.log("switch Duck -> Pause kept Ducked (a playing session refused pause)");
            let release_since = if self.active_mic_app().is_none() {
                Some(self.clock.now())
            } else {
                None
            };
            EnginePhase::Ducked {
                mic_app,
                sessions: unpaused,
                volumes,
                conflict_paused,
                release_since,
            }
        } else {
            self.restore_volumes_with_rebind(&all_aumids, &mut volumes);
            paused.extend(conflict_paused);
            let fresh_now = self.clock.now();
            if paused.is_empty() {
                if let Some(app) = self.active_mic_app() {
                    EnginePhase::MicActiveNoMedia { mic_app: app }
                } else {
                    EnginePhase::Idle
                }
            } else {
                let release_since = if self.active_mic_app().is_none() {
                    Some(fresh_now)
                } else {
                    None
                };
                EnginePhase::Paused {
                    mic_app,
                    paused,
                    release_since,
                }
            }
        }
    }

    /// Sends SMTC Pause directly without muting WASAPI session volume first so players with
    /// built-in pause fades (NetEase, QQ Music, Spotify) fade out audibly with zero skipped seconds.
    fn pause_sessions_directly(
        &mut self,
        mic_app: String,
        sessions: Vec<M::Session>,
    ) -> EnginePhase<M::Session, M::Volume> {
        let paused: Vec<M::Session> = sessions
            .into_iter()
            .filter(|s| s.is_playing() && s.try_pause())
            .collect();

        if paused.is_empty() {
            self.log("no SMTC sessions paused");
            if let Some(app) = self.active_mic_app() {
                return EnginePhase::MicActiveNoMedia { mic_app: app };
            }
            return EnginePhase::Idle;
        }

        self.log(&format!(
            "mic active ({mic_app}) [pause] -> paused {} session(s)",
            paused.len()
        ));

        let fresh_now = self.clock.now();
        let release_since = if self.active_mic_app().is_none() {
            Some(fresh_now)
        } else {
            None
        };

        EnginePhase::Paused {
            mic_app,
            paused,
            release_since,
        }
    }

    fn resume_paused_sessions(
        &mut self,
        paused: Vec<M::Session>,
    ) -> EnginePhase<M::Session, M::Volume> {
        // Resume ONLY sessions that are still paused or mid-transition (skip any the user
        // manually resumed, stopped, or closed).
        let still_paused: Vec<M::Session> = paused
            .into_iter()
            .filter(|s| s.is_paused_or_changing())
            .collect();

        if still_paused.is_empty() {
            self.log("nothing left paused (user already resumed or closed media) -> Idle");
            return EnginePhase::Idle;
        }

        let mut resumed = 0usize;
        for s in still_paused {
            if s.try_play() {
                resumed += 1;
            }
        }

        self.log(&format!("resumed {resumed} session(s) -> Idle"));
        EnginePhase::Idle
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::*;

    struct FakeClock {
        now: Cell<Instant>,
    }

    impl FakeClock {
        fn new(start: Instant) -> Self {
            Self {
                now: Cell::new(start),
            }
        }

        fn advance(&self, dt: Duration) -> Instant {
            let next = self.now.get() + dt;
            self.now.set(next);
            next
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.now.get()
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum MockStatus {
        Playing,
        Paused,
        Stopped,
    }

    struct MockSessionState {
        status: MockStatus,
        allow_pause: bool,
        allow_play: bool,
        pause_delay: Duration,
        close_mic_on_pause: bool,
    }

    #[derive(Clone)]
    struct MockSession {
        state: Rc<RefCell<MockSessionState>>,
        clock: Rc<FakeClock>,
        mic: Rc<RefCell<Vec<ActiveCaptureSession>>>,
    }

    #[derive(Clone)]
    struct MockSessionHandle {
        aumid: String,
        inner: MockSession,
    }

    impl MockSessionHandle {
        fn new(
            aumid: &str,
            clock: &Rc<FakeClock>,
            mic: &Rc<RefCell<Vec<ActiveCaptureSession>>>,
        ) -> Self {
            Self {
                aumid: aumid.to_owned(),
                inner: MockSession {
                    state: Rc::new(RefCell::new(MockSessionState {
                        status: MockStatus::Playing,
                        allow_pause: true,
                        allow_play: true,
                        pause_delay: Duration::ZERO,
                        close_mic_on_pause: false,
                    })),
                    clock: Rc::clone(clock),
                    mic: Rc::clone(mic),
                },
            }
        }

        fn status(&self) -> MockStatus {
            self.inner.state.borrow().status
        }

        fn set_status(&self, status: MockStatus) {
            self.inner.state.borrow_mut().status = status;
        }
    }

    impl MediaSession for MockSessionHandle {
        fn aumid(&self) -> &str {
            &self.aumid
        }

        fn is_playing(&self) -> bool {
            self.inner.state.borrow().status == MockStatus::Playing
        }

        fn is_paused_or_changing(&self) -> bool {
            self.inner.state.borrow().status == MockStatus::Paused
        }

        fn try_pause(&self) -> bool {
            let (allow, delay, close_mic) = {
                let s = self.inner.state.borrow();
                (s.allow_pause, s.pause_delay, s.close_mic_on_pause)
            };
            if !delay.is_zero() {
                self.inner.clock.advance(delay);
            }
            if close_mic {
                self.inner.mic.borrow_mut().clear();
            }
            if allow {
                self.inner.state.borrow_mut().status = MockStatus::Paused;
                true
            } else {
                false
            }
        }

        fn try_play(&self) -> bool {
            let allow = self.inner.state.borrow().allow_play;
            if allow {
                self.inner.state.borrow_mut().status = MockStatus::Playing;
                true
            } else {
                false
            }
        }
    }

    struct MockVolumeState {
        aumid: String,
        pid: u32,
        exe_name: String,
        original_volume: f32,
        gain: f32,
        restored_count: usize,
        fail_writes: bool,
    }

    #[derive(Clone)]
    struct MockVolume {
        instance_id: String,
        state: Rc<RefCell<MockVolumeState>>,
    }

    impl MockVolume {
        fn new(instance_id: &str, aumid: &str, pid: u32, exe_name: &str) -> Self {
            Self::with_original(instance_id, aumid, pid, exe_name, 1.0)
        }

        fn with_original(
            instance_id: &str,
            aumid: &str,
            pid: u32,
            exe_name: &str,
            original_volume: f32,
        ) -> Self {
            Self {
                instance_id: instance_id.to_owned(),
                state: Rc::new(RefCell::new(MockVolumeState {
                    aumid: aumid.to_owned(),
                    pid,
                    exe_name: exe_name.to_owned(),
                    original_volume,
                    gain: 1.0,
                    restored_count: 0,
                    fail_writes: false,
                })),
            }
        }

        fn gain(&self) -> f32 {
            self.state.borrow().gain
        }

        fn current_level(&self) -> f32 {
            let s = self.state.borrow();
            s.original_volume * s.gain
        }
    }

    impl VolumeHandle for MockVolume {
        fn group_key(&self) -> &str {
            &self.instance_id
        }

        fn is_fadeable(&self) -> bool {
            self.current_level() > 0.01
        }

        fn set_scaled(&mut self, gain: f32) -> bool {
            let mut s = self.state.borrow_mut();
            if s.fail_writes {
                return false;
            }
            s.gain = gain;
            true
        }

        fn needs_rebind(&self) -> bool {
            self.state.borrow().fail_writes
        }

        fn rebind_backing(&mut self, fresh: Self) {
            self.state = fresh.state;
        }

        fn restore(&mut self) -> bool {
            let mut s = self.state.borrow_mut();
            if s.fail_writes {
                return false;
            }
            s.gain = 1.0;
            s.restored_count += 1;
            true
        }
    }

    struct MockCapture {
        sessions: Rc<RefCell<Vec<ActiveCaptureSession>>>,
    }

    impl CaptureBackend for MockCapture {
        fn active_sessions(&self) -> Vec<ActiveCaptureSession> {
            self.sessions.borrow().clone()
        }
    }

    struct MockMedia {
        sessions: Vec<MockSessionHandle>,
        volumes: Vec<MockVolume>,
    }

    impl MediaBackend for MockMedia {
        type Session = MockSessionHandle;
        type Volume = MockVolume;

        fn playing_sessions(&mut self) -> Vec<Self::Session> {
            self.sessions
                .iter()
                .filter(|s| s.is_playing())
                .cloned()
                .collect()
        }

        fn find_render_volumes(
            &self,
            aumids: &[String],
            _prefer_active: bool,
            excluded_pids: &HashSet<u32>,
            excluded_exes: &HashSet<String>,
            include_low_volume: bool,
        ) -> RenderVolumeMatch<Self::Volume> {
            let mut handles = Vec::new();
            let mut matched_aumids = HashSet::new();
            let mut conflict_aumids = HashSet::new();
            let mut seen = HashSet::new();

            for aumid in aumids {
                let matching: Vec<&MockVolume> = self
                    .volumes
                    .iter()
                    .filter(|v| v.state.borrow().aumid == *aumid)
                    .collect();
                if matching.is_empty() {
                    continue;
                }
                let conflicts = matching.iter().any(|v| {
                    let s = v.state.borrow();
                    excluded_pids.contains(&s.pid)
                        || excluded_exes.contains(&s.exe_name.to_ascii_lowercase())
                });
                if conflicts {
                    conflict_aumids.insert(aumid.clone());
                    continue;
                }
                let eligible: Vec<&MockVolume> = matching
                    .into_iter()
                    .filter(|v| include_low_volume || v.is_fadeable())
                    .collect();
                if eligible.is_empty() {
                    continue;
                }
                matched_aumids.insert(aumid.clone());
                for v in eligible {
                    if seen.insert(v.instance_id.clone()) {
                        handles.push(v.clone());
                    }
                }
            }

            RenderVolumeMatch {
                handles,
                matched_aumids,
                conflict_aumids,
            }
        }
    }

    fn mic_session(pid: u32, exe: &str) -> ActiveCaptureSession {
        ActiveCaptureSession {
            pid,
            process_name: exe.to_owned(),
            exe_name: Some(exe.to_owned()),
        }
    }

    #[test]
    fn pause_mode_debounce_pause_and_resume_respects_user_manual_resume() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        let mic = Rc::new(RefCell::new(Vec::new()));
        let spotify = MockSessionHandle::new("Spotify.exe", &clock, &mic);
        let netease = MockSessionHandle::new("cloudmusic.exe", &clock, &mic);
        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![spotify.clone(), netease.clone()],
            volumes: vec![],
        };
        let mut engine = Engine::new(
            ActionMode::Pause,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        mic.borrow_mut().push(mic_session(42, "Discord.exe"));
        engine.on_capture_changed(clock.now());
        assert_eq!(
            engine.phase.tray_status(engine.mode),
            TrayStatus::Watching {
                mode: ActionMode::Pause
            }
        );

        // Confirm activate debounce -> both sessions paused.
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);
        assert_eq!(spotify.status(), MockStatus::Paused);
        assert_eq!(netease.status(), MockStatus::Paused);
        assert_eq!(
            engine.phase.tray_status(engine.mode),
            TrayStatus::Paused {
                count: 2,
                mic_app: "Discord.exe".to_owned(),
            }
        );

        // User manually stops NetEase mid-call; only Spotify should resume on release.
        netease.set_status(MockStatus::Stopped);
        mic.borrow_mut().clear();
        engine.on_capture_changed(clock.now());
        let t2 = clock.advance(MIC_RELEASE_DEBOUNCE);
        engine.on_tick(t2);
        assert_eq!(spotify.status(), MockStatus::Playing);
        assert_eq!(netease.status(), MockStatus::Stopped);
        assert_eq!(
            engine.phase.tray_status(engine.mode),
            TrayStatus::Watching {
                mode: ActionMode::Pause
            }
        );
    }

    #[test]
    fn slow_try_pause_uses_fresh_timestamp_so_release_debounce_is_not_skipped() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        let mic = Rc::new(RefCell::new(vec![mic_session(42, "Discord.exe")]));
        let spotify = MockSessionHandle::new("Spotify.exe", &clock, &mic);
        {
            let mut s = spotify.inner.state.borrow_mut();
            s.pause_delay = Duration::from_millis(600);
            s.close_mic_on_pause = true;
        }
        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![spotify.clone()],
            volumes: vec![],
        };
        let mut engine = Engine::new(
            ActionMode::Pause,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);

        // Mic closed during the 600ms try_pause; release_since must be sampled AFTER try_pause,
        // so ticking immediately must NOT skip the 450ms release debounce.
        engine.on_tick(clock.now());
        assert_eq!(spotify.status(), MockStatus::Paused);

        let t2 = clock.advance(Duration::from_millis(300));
        engine.on_tick(t2);
        assert_eq!(spotify.status(), MockStatus::Paused);

        let t3 = clock.advance(Duration::from_millis(200));
        engine.on_tick(t3);
        assert_eq!(spotify.status(), MockStatus::Playing);
    }

    #[test]
    fn duck_mode_avoids_browser_self_ducking_and_counts_only_matched_sessions() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        // Chrome is using the mic (e.g. Google Meet) while playing YouTube + Spotify Desktop + unmatched player.
        let mic = Rc::new(RefCell::new(vec![mic_session(100, "chrome.exe")]));
        let yt_chrome = MockSessionHandle::new("Chrome", &clock, &mic);
        let spotify = MockSessionHandle::new("Spotify.exe", &clock, &mic);
        let unmatched = MockSessionHandle::new("UnknownPlayer.exe", &clock, &mic);

        let chrome_vol = MockVolume::new("inst-chrome", "Chrome", 100, "chrome.exe");
        let spotify_vol = MockVolume::new("inst-spotify", "Spotify.exe", 200, "Spotify.exe");

        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![yt_chrome.clone(), spotify.clone(), unmatched.clone()],
            volumes: vec![chrome_vol.clone(), spotify_vol.clone()],
        };
        let mut engine = Engine::new(
            ActionMode::Duck,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);

        // Chrome volume is untouched (call stays at 100%), YouTube tab is paused, unmatched is ignored.
        assert_eq!(chrome_vol.gain(), 1.0);
        assert_eq!(yt_chrome.status(), MockStatus::Paused);
        assert_eq!(unmatched.status(), MockStatus::Playing);
        assert_eq!(
            engine.phase.tray_status(engine.mode),
            TrayStatus::Ducked {
                count: 2, // 1 ducked (Spotify) + 1 conflict-paused (Chrome YouTube), excluding unmatched
                mic_app: "chrome.exe".to_owned(),
            }
        );

        // Finish duck fade down.
        let t2 = clock.advance(DUCK_FADE_OUT_DURATION);
        engine.on_tick(t2);
        assert!((spotify_vol.gain() - 0.20).abs() < 1e-4);
        assert_eq!(chrome_vol.gain(), 1.0);

        // End call -> after release debounce + fade-in, Spotify restores to 1.0 and YouTube resumes.
        mic.borrow_mut().clear();
        engine.on_capture_changed(clock.now());
        let t3 = clock.advance(MIC_RELEASE_DEBOUNCE);
        engine.on_tick(t3);
        let t4 = clock.advance(DUCK_FADE_IN_DURATION);
        engine.on_tick(t4);
        assert_eq!(spotify_vol.gain(), 1.0);
        assert_eq!(yt_chrome.status(), MockStatus::Playing);
    }

    #[test]
    fn duck_mode_refreshes_volumes_when_output_device_switches_mid_call() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        let mic = Rc::new(RefCell::new(vec![mic_session(42, "Discord.exe")]));
        let spotify = MockSessionHandle::new("Spotify.exe", &clock, &mic);
        let a2dp_vol = MockVolume::new("inst-a2dp", "Spotify.exe", 200, "Spotify.exe");
        let hfp_vol = MockVolume::new("inst-hfp", "Spotify.exe", 200, "Spotify.exe");

        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![spotify.clone()],
            volumes: vec![a2dp_vol.clone()],
        };
        let mut engine = Engine::new(
            ActionMode::Duck,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);
        let t2 = clock.advance(DUCK_FADE_OUT_DURATION);
        engine.on_tick(t2);
        assert!((a2dp_vol.gain() - 0.20).abs() < 1e-4);

        // Simulate Bluetooth headset switching playback endpoint from A2DP to HFP mid-call.
        engine.media.volumes = vec![hfp_vol.clone()];
        engine.on_audio_devices_changed();
        assert!((hfp_vol.gain() - 0.20).abs() < 1e-4);

        // Shutdown restores the active HFP volume.
        engine.shutdown();
        assert_eq!(hfp_vol.gain(), 1.0);
    }

    #[test]
    fn live_mode_switch_duck_to_pause_rolls_back_when_session_refuses_pause() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        let mic = Rc::new(RefCell::new(vec![mic_session(42, "Discord.exe")]));
        let s1 = MockSessionHandle::new("Spotify.exe", &clock, &mic);
        let s2 = MockSessionHandle::new("cloudmusic.exe", &clock, &mic);
        s2.inner.state.borrow_mut().allow_pause = false;

        let v1 = MockVolume::new("inst-1", "Spotify.exe", 200, "Spotify.exe");
        let v2 = MockVolume::new("inst-2", "cloudmusic.exe", 201, "cloudmusic.exe");

        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![s1.clone(), s2.clone()],
            volumes: vec![v1.clone(), v2.clone()],
        };
        let mut engine = Engine::new(
            ActionMode::Duck,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);
        let t2 = clock.advance(DUCK_FADE_OUT_DURATION);
        engine.on_tick(t2);

        // Switch live Duck -> Pause: s2 refuses pause, so s1 is rolled back to Playing and both stay ducked.
        engine.set_mode(ActionMode::Pause, clock.now());
        assert_eq!(s1.status(), MockStatus::Playing);
        assert_eq!(s2.status(), MockStatus::Playing);
        assert!((v1.gain() - 0.20).abs() < 1e-4);
        assert!((v2.gain() - 0.20).abs() < 1e-4);
        assert!(matches!(
            engine.phase.tray_status(engine.mode),
            TrayStatus::Ducked { count: 2, .. }
        ));
    }

    #[test]
    fn ducked_browser_opening_mic_mid_call_restores_volume_and_pauses_media_tab() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        // Discord opens mic first while Chrome is playing YouTube in Duck mode.
        let mic = Rc::new(RefCell::new(vec![mic_session(42, "Discord.exe")]));
        let yt_chrome = MockSessionHandle::new("Chrome", &clock, &mic);
        let chrome_vol = MockVolume::new("group-chrome", "Chrome", 100, "chrome.exe");

        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![yt_chrome.clone()],
            volumes: vec![chrome_vol.clone()],
        };
        let mut engine = Engine::new(
            ActionMode::Duck,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);
        let t2 = clock.advance(DUCK_FADE_OUT_DURATION);
        engine.on_tick(t2);
        assert!((chrome_vol.gain() - 0.20).abs() < 1e-4);
        assert_eq!(yt_chrome.status(), MockStatus::Playing);

        // Chrome now opens its own mic mid-call (e.g. joining Google Meet while Discord is open).
        mic.borrow_mut().push(mic_session(100, "chrome.exe"));
        engine.on_capture_changed(clock.now());
        // Chrome's slider must immediately restore to 1.0 (call at 100%) and YouTube tab must pause.
        assert_eq!(chrome_vol.gain(), 1.0);
        assert_eq!(yt_chrome.status(), MockStatus::Paused);
        assert!(matches!(
            engine.phase.tray_status(engine.mode),
            TrayStatus::Paused { count: 1, .. }
        ));

        // When both mics close, YouTube resumes cleanly after release debounce.
        mic.borrow_mut().clear();
        engine.on_capture_changed(clock.now());
        let t3 = clock.advance(MIC_RELEASE_DEBOUNCE);
        engine.on_tick(t3);
        assert_eq!(yt_chrome.status(), MockStatus::Playing);
    }

    #[test]
    fn low_volume_ducked_session_survives_refresh_and_still_detects_mid_call_conflict() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        let mic = Rc::new(RefCell::new(vec![mic_session(42, "Discord.exe")]));
        let yt_chrome = MockSessionHandle::new("Chrome", &clock, &mic);
        // Starts at 3% mixer volume; at 20% ducking it drops to 0.6% (< MIN_FADEABLE_VOLUME 1%).
        let chrome_vol =
            MockVolume::with_original("group-chrome", "Chrome", 100, "chrome.exe", 0.03);

        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![yt_chrome.clone()],
            volumes: vec![chrome_vol.clone()],
        };
        let mut engine = Engine::new(
            ActionMode::Duck,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);
        let t2 = clock.advance(DUCK_FADE_OUT_DURATION);
        engine.on_tick(t2);
        assert!((chrome_vol.gain() - 0.20).abs() < 1e-4);
        assert!(chrome_vol.current_level() < 0.01);

        // Unrelated audio device refresh must NOT drop/un-duck the <1% attenuated handle.
        engine.on_audio_devices_changed();
        assert!((chrome_vol.gain() - 0.20).abs() < 1e-4);

        // Chrome opens its own mic mid-call while attenuated below 1% -> still detected as conflict!
        mic.borrow_mut().push(mic_session(100, "chrome.exe"));
        engine.on_capture_changed(clock.now());
        assert_eq!(chrome_vol.gain(), 1.0);
        assert_eq!(yt_chrome.status(), MockStatus::Paused);
    }

    #[test]
    fn ducking_up_rebinds_stale_sibling_handle_and_restores_live_stream() {
        let t0 = Instant::now();
        let clock = Rc::new(FakeClock::new(t0));
        let mic = Rc::new(RefCell::new(vec![mic_session(42, "Discord.exe")]));
        let spotify = MockSessionHandle::new("Spotify.exe", &clock, &mic);
        let stale_vol = MockVolume::new("group-spotify", "Spotify.exe", 200, "Spotify.exe");
        let live_sibling = MockVolume::new("group-spotify", "Spotify.exe", 200, "Spotify.exe");
        live_sibling.state.borrow_mut().gain = 0.20;

        let mut capture = MockCapture {
            sessions: Rc::clone(&mic),
        };
        let mut media = MockMedia {
            sessions: vec![spotify.clone()],
            volumes: vec![stale_vol.clone()],
        };
        let mut engine = Engine::new(
            ActionMode::Duck,
            DEFAULT_DUCK_PERCENT,
            &mut capture,
            &mut media,
            clock.as_ref(),
            false,
            t0,
        );

        engine.on_capture_changed(clock.now());
        let t1 = clock.advance(MIC_ACTIVATE_DEBOUNCE);
        engine.on_tick(t1);
        let t2 = clock.advance(DUCK_FADE_OUT_DURATION);
        engine.on_tick(t2);

        // Original backing stream expires mid-call while a sibling in the same group stays live.
        stale_vol.state.borrow_mut().fail_writes = true;
        engine.media.volumes = vec![live_sibling.clone()];

        // Mic closes -> release debounce -> DuckingUp rebinds to `live_sibling` and restores it to 1.0.
        mic.borrow_mut().clear();
        engine.on_capture_changed(clock.now());
        let t3 = clock.advance(MIC_RELEASE_DEBOUNCE);
        engine.on_tick(t3);
        let t4 = clock.advance(Duration::from_millis(100));
        engine.on_tick(t4);
        assert!(live_sibling.gain() > 0.20);
        let t5 = clock.advance(DUCK_FADE_IN_DURATION);
        engine.on_tick(t5);
        assert_eq!(live_sibling.gain(), 1.0);
    }
}
