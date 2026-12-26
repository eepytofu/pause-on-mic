use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use crate::capture::{CaptureMonitor, CaptureSignal};
use crate::com::ComGuard;
use crate::media::{
    RenderVolumeHandle, SmtcController, SmtcSessionHandle, find_render_volumes_for_aumids,
};
use crate::tray::TrayNotifier;

const MIC_ACTIVATE_DEBOUNCE: Duration = Duration::from_millis(80);
const MIC_RELEASE_DEBOUNCE: Duration = Duration::from_millis(450);
const DUCK_FADE_OUT_DURATION: Duration = Duration::from_millis(320);
const DUCK_FADE_IN_DURATION: Duration = Duration::from_millis(360);
const FADE_TICK_INTERVAL: Duration = Duration::from_millis(10);
const UNREGISTERED_FALLBACK_POLL: Duration = Duration::from_millis(250);

/// Default target volume percentage in Duck mode (20% linear amplitude).
pub const DEFAULT_DUCK_PERCENT: u32 = 20;
pub const MIN_DUCK_PERCENT: u32 = 5;
pub const MAX_DUCK_PERCENT: u32 = 90;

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
}

/// Commands sent from the Win32 tray thread to the audio controller thread.
#[derive(Debug)]
pub enum ControllerCommand {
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

enum EnginePhase {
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
        paused: Vec<SmtcSessionHandle>,
        release_since: Option<Instant>,
    },
    DuckingDown {
        level: f32,
        last_tick: Instant,
        mic_app: String,
        sessions: Vec<SmtcSessionHandle>,
        volumes: Vec<RenderVolumeHandle>,
    },
    Ducked {
        mic_app: String,
        sessions: Vec<SmtcSessionHandle>,
        volumes: Vec<RenderVolumeHandle>,
        release_since: Option<Instant>,
    },
    DuckingUp {
        level: f32,
        last_tick: Instant,
        sessions: Vec<SmtcSessionHandle>,
        volumes: Vec<RenderVolumeHandle>,
    },
}

impl EnginePhase {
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
                mic_app, sessions, ..
            }
            | Self::Ducked {
                mic_app, sessions, ..
            } => TrayStatus::Ducked {
                count: sessions.len(),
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

    pub fn shutdown(mut self) {
        let _ = self
            .worker_tx
            .send(WorkerMsg::Command(ControllerCommand::Quit));
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ControllerHandle {
    fn drop(&mut self) {
        let _ = self
            .worker_tx
            .send(WorkerMsg::Command(ControllerCommand::Quit));
        if let Some(handle) = self.join.take() {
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

    let join = thread::Builder::new()
        .name("pause-on-mic-audio".into())
        .spawn(move || {
            run_worker(
                initial_mode,
                clamp_duck_percent(initial_duck_percent),
                cap_tx,
                worker_rx,
                shared_status,
                notifier,
                verbose,
            );
        })?;

    Ok(ControllerHandle {
        worker_tx,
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

fn run_worker(
    initial_mode: ActionMode,
    initial_duck_percent: u32,
    worker_tx: mpsc::Sender<WorkerMsg>,
    worker_rx: mpsc::Receiver<WorkerMsg>,
    shared_status: Arc<Mutex<TrayStatus>>,
    notifier: TrayNotifier,
    verbose: bool,
) {
    let started_at = Instant::now();
    let Ok(_com) = ComGuard::init_mta() else {
        log_verbose(verbose, started_at, "failed to initialize COM MTA");
        return;
    };

    // SAFETY: Creating `MMDeviceEnumerator` in an initialized COM MTA apartment.
    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        log_verbose(verbose, started_at, "failed to create MMDeviceEnumerator");
        return;
    };

    let on_signal = Arc::new(move |sig: CaptureSignal| {
        let _ = worker_tx.send(WorkerMsg::Capture(sig));
    });

    let Ok(mut capture) = CaptureMonitor::new(enumerator.clone(), on_signal) else {
        log_verbose(verbose, started_at, "failed to initialize CaptureMonitor");
        return;
    };
    let mut smtc = SmtcController::new();
    let mut engine = Engine::new(
        initial_mode,
        initial_duck_percent,
        enumerator,
        &mut capture,
        &mut smtc,
        verbose,
        started_at,
    );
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

    loop {
        let fallback_deadline = engine
            .capture
            .has_unregistered_sessions()
            .then(|| Instant::now() + UNREGISTERED_FALLBACK_POLL);
        let deadline = match (engine.phase.next_deadline(), fallback_deadline) {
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

        if let Some(first) = msg {
            handle_msg(first, &mut engine, &mut capture_dirty, &mut should_quit);
            // Coalesce bursty WASAPI notifications queued at the same instant.
            while !should_quit {
                match worker_rx.try_recv() {
                    Ok(extra) => {
                        handle_msg(extra, &mut engine, &mut capture_dirty, &mut should_quit);
                    }
                    Err(_) => break,
                }
            }
        } else if engine.capture.has_unregistered_sessions() {
            // Bounded fallback poll only while a capture session failed event registration.
            engine.capture.retry_unregistered_sessions();
            capture_dirty = true;
        }

        if should_quit {
            engine.shutdown();
            break;
        }

        let now = Instant::now();
        if capture_dirty {
            engine.on_capture_changed(now);
        }
        engine.on_tick(now);
        publish_status(
            &shared_status,
            &notifier,
            engine.phase.tray_status(engine.mode),
        );
    }
}

fn handle_msg(
    msg: WorkerMsg,
    engine: &mut Engine<'_>,
    capture_dirty: &mut bool,
    should_quit: &mut bool,
) {
    match msg {
        WorkerMsg::Capture(CaptureSignal::DevicesChanged) => {
            engine.capture.sync_devices();
            *capture_dirty = true;
        }
        WorkerMsg::Capture(CaptureSignal::SessionsChanged(device_id)) => {
            engine.capture.sync_device_sessions(&device_id);
            *capture_dirty = true;
        }
        WorkerMsg::Command(ControllerCommand::SetEnabled(enabled)) => {
            engine.set_enabled(enabled, Instant::now());
        }
        WorkerMsg::Command(ControllerCommand::SetMode(mode)) => {
            engine.set_mode(mode, Instant::now());
        }
        WorkerMsg::Command(ControllerCommand::SetDuckPercent(percent)) => {
            engine.set_duck_percent(percent);
        }
        WorkerMsg::Command(ControllerCommand::Quit) => {
            *should_quit = true;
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

struct Engine<'a> {
    mode: ActionMode,
    duck_percent: u32,
    enumerator: IMMDeviceEnumerator,
    capture: &'a mut CaptureMonitor,
    smtc: &'a mut SmtcController,
    phase: EnginePhase,
    verbose: bool,
    started_at: Instant,
}

impl<'a> Engine<'a> {
    fn new(
        mode: ActionMode,
        duck_percent: u32,
        enumerator: IMMDeviceEnumerator,
        capture: &'a mut CaptureMonitor,
        smtc: &'a mut SmtcController,
        verbose: bool,
        started_at: Instant,
    ) -> Self {
        Self {
            mode,
            duck_percent: clamp_duck_percent(duck_percent),
            enumerator,
            capture,
            smtc,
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

    fn set_duck_percent(&mut self, percent: u32) {
        let clamped = clamp_duck_percent(percent);
        if self.duck_percent == clamped {
            return;
        }
        self.duck_percent = clamped;
        self.log(&format!("duck volume -> {clamped}%"));
        let gain = self.duck_target_gain();
        if let EnginePhase::Ducked { volumes, .. } = &mut self.phase {
            for v in volumes {
                v.set_scaled(gain);
            }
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

    fn set_mode(&mut self, new_mode: ActionMode, now: Instant) {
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
                // Switch live from Paused to Ducked: resume still-paused (or mid-transition)
                // media at ducked gain, skipping anything the user already resumed or closed.
                let still_paused: Vec<SmtcSessionHandle> = paused
                    .into_iter()
                    .filter(|s| s.is_paused_or_changing())
                    .collect();
                if still_paused.is_empty() {
                    if self.active_mic_app().is_some() {
                        EnginePhase::MicActiveNoMedia { mic_app }
                    } else {
                        EnginePhase::Idle
                    }
                } else {
                    let aumids: Vec<String> =
                        still_paused.iter().map(|s| s.aumid.clone()).collect();
                    let found = find_render_volumes_for_aumids(&self.enumerator, &aumids, false);
                    let mut volumes = found.handles;
                    let duck_gain = self.duck_target_gain();
                    let all_ducked = found.all_matched
                        && !volumes.is_empty()
                        && volumes.iter_mut().all(|v| v.set_scaled(duck_gain));
                    if !all_ducked {
                        // Do not resume any session unless every session to resume has a
                        // successfully ducked render handle, preventing full-volume bleed into a mic.
                        for v in &mut volumes {
                            v.restore();
                        }
                        self.log(
                            "switch Pause -> Duck kept Paused (not every session could be ducked)",
                        );
                        EnginePhase::Paused {
                            mic_app,
                            paused: still_paused,
                            release_since,
                        }
                    } else {
                        let mut resumed = Vec::new();
                        let mut failed = Vec::new();
                        for s in still_paused {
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
                            for v in &mut volumes {
                                v.restore();
                            }
                            self.log("switch Pause -> Duck kept Paused (a session refused resume)");
                            EnginePhase::Paused {
                                mic_app,
                                paused: failed,
                                release_since,
                            }
                        } else {
                            EnginePhase::Ducked {
                                mic_app,
                                sessions: resumed,
                                volumes,
                                release_since,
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
                    ..
                },
                ActionMode::Pause,
            )
            | (
                EnginePhase::Ducked {
                    mic_app,
                    sessions,
                    volumes,
                    release_since: None,
                },
                ActionMode::Pause,
            ) => self.switch_ducked_to_paused(mic_app, sessions, volumes, now),
            (other, _) => other,
        };
    }

    fn set_enabled(&mut self, enabled: bool, now: Instant) {
        if !enabled {
            let prev = std::mem::replace(&mut self.phase, EnginePhase::Disabled);
            match prev {
                EnginePhase::DuckingDown { mut volumes, .. }
                | EnginePhase::Ducked { mut volumes, .. }
                | EnginePhase::DuckingUp { mut volumes, .. } => {
                    for v in &mut volumes {
                        v.restore();
                    }
                }
                EnginePhase::Paused { paused, .. } => {
                    for s in paused {
                        if s.is_paused_or_changing() {
                            self.log(&format!("disabled while paused -> resuming {}", s.aumid));
                            let _ = s.try_play();
                        }
                    }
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
        // Restore any attenuated Duck volumes; intentionally leave `Paused` sessions paused
        // on Quit / `WM_ENDSESSION` so exiting mid-call or shutting down Windows never blasts
        // music or stalls logoff waiting on `TryPlayAsync`.
        if let EnginePhase::DuckingDown { mut volumes, .. }
        | EnginePhase::Ducked { mut volumes, .. }
        | EnginePhase::DuckingUp { mut volumes, .. } = prev
        {
            for v in &mut volumes {
                v.restore();
            }
        }
    }

    fn on_capture_changed(&mut self, now: Instant) {
        let mic_app = self.active_mic_app();
        let prev = std::mem::replace(&mut self.phase, EnginePhase::Idle);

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
                    ..
                },
                Some(app),
            ) => EnginePhase::DuckingDown {
                level,
                last_tick,
                mic_app: app,
                sessions,
                volumes,
            },
            (
                EnginePhase::DuckingDown {
                    level,
                    sessions,
                    volumes,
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
                }
            }

            (
                EnginePhase::Ducked {
                    sessions, volumes, ..
                },
                Some(app),
            ) => match self.mode {
                ActionMode::Duck => EnginePhase::Ducked {
                    mic_app: app,
                    sessions,
                    volumes,
                    release_since: None,
                },
                // Mode switched to Pause during release debounce; pause now that the mic reopened.
                ActionMode::Pause => self.switch_ducked_to_paused(app, sessions, volumes, now),
            },
            (
                EnginePhase::Ducked {
                    mic_app,
                    sessions,
                    volumes,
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
                    release_since: Some(release_since.unwrap_or(now)),
                }
            }

            (
                EnginePhase::DuckingUp {
                    level,
                    sessions,
                    mut volumes,
                    ..
                },
                Some(app),
            ) => match self.mode {
                ActionMode::Duck => {
                    self.log("mic reopened mid duck-up -> reversing preserving original volume");
                    EnginePhase::DuckingDown {
                        level,
                        last_tick: now,
                        mic_app: app,
                        sessions,
                        volumes,
                    }
                }
                ActionMode::Pause => {
                    // Pause while still attenuated; if any playing session refuses pause,
                    // keep ducking it down instead of restoring it to 100% into a live mic.
                    let still_playing: Vec<SmtcSessionHandle> =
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
                        EnginePhase::DuckingDown {
                            level,
                            last_tick: now,
                            mic_app: app,
                            sessions: unpaused,
                            volumes,
                        }
                    } else {
                        for v in &mut volumes {
                            v.restore();
                        }
                        if paused.is_empty() {
                            EnginePhase::MicActiveNoMedia { mic_app: app }
                        } else {
                            EnginePhase::Paused {
                                mic_app: app,
                                paused,
                                release_since: None,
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
                },
                None,
            ) => EnginePhase::DuckingUp {
                level,
                last_tick,
                sessions,
                volumes,
            },
        };
    }

    fn on_tick(&mut self, now: Instant) {
        let prev = std::mem::replace(&mut self.phase, EnginePhase::Idle);

        self.phase = match prev {
            EnginePhase::MicActivateDebounce { since } => {
                let mic_app = self.active_mic_app();
                match evaluate_debounce(since, now, MIC_ACTIVATE_DEBOUNCE, mic_app.is_some()) {
                    MicDebounceOutcome::Pending => EnginePhase::MicActivateDebounce { since },
                    MicDebounceOutcome::Cancelled => EnginePhase::Idle,
                    MicDebounceOutcome::Confirmed => {
                        let app = mic_app.unwrap_or_else(|| "microphone".to_owned());
                        self.begin_mic_active_action(app, now)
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
            } => {
                let dt = now.saturating_duration_since(last_tick);
                let target_level = self.duck_target_level();
                let target_gain = self.duck_target_gain();
                let next_level = step_fade_toward(level, target_level, dt, DUCK_FADE_OUT_DURATION);
                let gain = perceptual_gain(next_level);
                for v in &mut volumes {
                    v.set_scaled(gain);
                }
                if (next_level - target_level).abs() <= 1e-4 {
                    for v in &mut volumes {
                        v.set_scaled(target_gain);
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
                        release_since,
                    }
                } else {
                    EnginePhase::DuckingDown {
                        level: next_level,
                        last_tick: now,
                        mic_app,
                        sessions,
                        volumes,
                    }
                }
            }

            EnginePhase::Ducked {
                mic_app,
                sessions,
                volumes,
                release_since: Some(since),
            } => {
                let mic_still_off = self.active_mic_app().is_none();
                match evaluate_debounce(since, now, MIC_RELEASE_DEBOUNCE, mic_still_off) {
                    MicDebounceOutcome::Pending => EnginePhase::Ducked {
                        mic_app,
                        sessions,
                        volumes,
                        release_since: Some(since),
                    },
                    MicDebounceOutcome::Cancelled => EnginePhase::Ducked {
                        mic_app: self.active_mic_app().unwrap_or(mic_app),
                        sessions,
                        volumes,
                        release_since: None,
                    },
                    MicDebounceOutcome::Confirmed => {
                        self.log("mic stopped -> fading ducked media back up");
                        EnginePhase::DuckingUp {
                            level: self.duck_target_level(),
                            last_tick: now,
                            sessions,
                            volumes,
                        }
                    }
                }
            }

            EnginePhase::DuckingUp {
                level,
                last_tick,
                sessions,
                mut volumes,
            } => {
                let dt = now.saturating_duration_since(last_tick);
                let next_level = step_fade_toward(level, 1.0, dt, DUCK_FADE_IN_DURATION);
                if next_level >= 1.0 {
                    for v in &mut volumes {
                        v.restore();
                    }
                    self.log("duck restore complete -> Idle");
                    EnginePhase::Idle
                } else {
                    let gain = perceptual_gain(next_level);
                    for v in &mut volumes {
                        v.set_scaled(gain);
                    }
                    EnginePhase::DuckingUp {
                        level: next_level,
                        last_tick: now,
                        sessions,
                        volumes,
                    }
                }
            }

            other => other,
        };
    }

    fn begin_mic_active_action(&mut self, mic_app: String, now: Instant) -> EnginePhase {
        let sessions = self.smtc.playing_sessions();
        if sessions.is_empty() {
            self.log(&format!("mic active ({mic_app}), no playing SMTC media"));
            return EnginePhase::MicActiveNoMedia { mic_app };
        }

        match self.mode {
            ActionMode::Pause => self.pause_sessions_directly(mic_app, sessions, now),
            ActionMode::Duck => {
                let aumids: Vec<String> = sessions.iter().map(|s| s.aumid.clone()).collect();
                let volumes =
                    find_render_volumes_for_aumids(&self.enumerator, &aumids, true).handles;
                self.log(&format!(
                    "mic active ({mic_app}) [duck] -> {} SMTC session(s) ({} render volume handle(s))",
                    sessions.len(),
                    volumes.len()
                ));
                if volumes.is_empty() {
                    // In Duck mode, never unexpectedly pause if no render volume handle matched.
                    EnginePhase::MicActiveNoMedia { mic_app }
                } else {
                    // Use a fresh timestamp after SMTC + WASAPI enumeration so slow session
                    // discovery cannot consume the first tick and jump straight to ducked gain.
                    EnginePhase::DuckingDown {
                        level: 1.0,
                        last_tick: Instant::now(),
                        mic_app,
                        sessions,
                        volumes,
                    }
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
        sessions: Vec<SmtcSessionHandle>,
        mut volumes: Vec<RenderVolumeHandle>,
        now: Instant,
    ) -> EnginePhase {
        let still_playing: Vec<SmtcSessionHandle> =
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
                v.set_scaled(duck_gain);
            }
            for s in paused {
                let _ = s.try_play();
                unpaused.push(s);
            }
            self.log("switch Duck -> Pause kept Ducked (a playing session refused pause)");
            EnginePhase::Ducked {
                mic_app,
                sessions: unpaused,
                volumes,
                release_since: None,
            }
        } else {
            for v in &mut volumes {
                v.restore();
            }
            if paused.is_empty() {
                EnginePhase::MicActiveNoMedia { mic_app }
            } else {
                let release_since = if self.active_mic_app().is_none() {
                    Some(now)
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
        sessions: Vec<SmtcSessionHandle>,
        now: Instant,
    ) -> EnginePhase {
        let paused: Vec<SmtcSessionHandle> = sessions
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

        let release_since = if self.active_mic_app().is_none() {
            Some(now)
        } else {
            None
        };

        EnginePhase::Paused {
            mic_app,
            paused,
            release_since,
        }
    }

    fn resume_paused_sessions(&mut self, paused: Vec<SmtcSessionHandle>) -> EnginePhase {
        // Resume ONLY sessions that are still paused or mid-transition (skip any the user
        // manually resumed, stopped, or closed).
        let still_paused: Vec<SmtcSessionHandle> = paused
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
