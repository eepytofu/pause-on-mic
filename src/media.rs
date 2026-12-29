use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::core::{GUID, Interface, RuntimeType};
use windows_future::IAsyncOperation;

use crate::com::{
    ProcessInfo, device_friendly_name, resolve_aumid_registry_exe, take_co_task_mem_pwstr,
};

/// Unique event context GUID passed to `ISimpleAudioVolume::SetMasterVolume`.
const VOLUME_EVENT_CONTEXT: GUID = GUID::from_u128(0x6e4b_91d2_7a3f_4c18_9f52_c81a_4e0b_7311);

const SMTC_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const SMTC_ACTION_TIMEOUT: Duration = Duration::from_millis(1500);
const CANCEL_POLL_SLICE: Duration = Duration::from_millis(25);
const MIN_FADEABLE_VOLUME: f32 = 0.01;
/// Tolerance when comparing actual mixer volume against our last written value before
/// concluding the user manually adjusted the Volume Mixer slider.
const USER_MIXER_TOLERANCE: f32 = 0.015;

/// Bounded wait for a WinRT `IAsyncOperation<T>` so a hung media app cannot freeze the worker,
/// aborting promptly if `cancel` is signalled during Quit / `WM_ENDSESSION`.
fn wait_async<T: RuntimeType + Send + 'static>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<windows::core::Result<T>> {
    if cancel.load(Ordering::Acquire) {
        let _ = op.Cancel();
        return None;
    }

    let (tx, rx) = mpsc::sync_channel(1);
    if op
        .when(move |result| {
            let _ = tx.try_send(result);
        })
        .is_err()
    {
        return None;
    }

    let deadline = Instant::now() + timeout;
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = op.Cancel();
            return None;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let _ = op.Cancel();
            // Check once more in case completion raced the timeout right before `Cancel()`.
            return rx.try_recv().ok();
        }
        match rx.recv_timeout(remaining.min(CANCEL_POLL_SLICE)) {
            Ok(result) => return Some(result),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Handle to a specific SMTC media session managed by pause-on-mic.
#[derive(Clone)]
pub struct SmtcSessionHandle {
    pub aumid: String,
    session: GlobalSystemMediaTransportControlsSession,
    cancel: Arc<AtomicBool>,
}

impl SmtcSessionHandle {
    pub fn playback_status(
        &self,
    ) -> Option<GlobalSystemMediaTransportControlsSessionPlaybackStatus> {
        self.session
            .GetPlaybackInfo()
            .ok()
            .and_then(|info| info.PlaybackStatus().ok())
    }

    pub fn is_playing(&self) -> bool {
        self.playback_status()
            == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
    }

    pub fn is_paused_or_changing(&self) -> bool {
        matches!(
            self.playback_status(),
            Some(
                GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused
                    | GlobalSystemMediaTransportControlsSessionPlaybackStatus::Changing
            )
        )
    }

    pub fn try_pause(&self) -> bool {
        if self.cancel.load(Ordering::Acquire) {
            return false;
        }
        let Ok(op) = self.session.TryPauseAsync() else {
            return false;
        };
        matches!(
            wait_async(&op, SMTC_ACTION_TIMEOUT, &self.cancel),
            Some(Ok(true))
        )
    }

    pub fn try_play(&self) -> bool {
        if self.cancel.load(Ordering::Acquire) {
            return false;
        }
        let Ok(op) = self.session.TryPlayAsync() else {
            return false;
        };
        matches!(
            wait_async(&op, SMTC_ACTION_TIMEOUT, &self.cancel),
            Some(Ok(true))
        )
    }
}

/// Diagnostic view of an SMTC session (for `--probe`).
#[derive(Debug, Clone)]
pub struct SmtcSessionProbe {
    pub aumid: String,
    pub status: &'static str,
    pub pause_enabled: bool,
    pub play_enabled: bool,
}

/// Manages the WinRT `GlobalSystemMediaTransportControlsSessionManager` with auto-reacquire.
pub struct SmtcController {
    manager: Option<GlobalSystemMediaTransportControlsSessionManager>,
    cancel: Arc<AtomicBool>,
}

impl SmtcController {
    pub fn new(cancel: Arc<AtomicBool>) -> Self {
        Self {
            manager: None,
            cancel,
        }
    }

    fn ensure_manager(&mut self) -> Option<&GlobalSystemMediaTransportControlsSessionManager> {
        if self.cancel.load(Ordering::Acquire) {
            return None;
        }
        if self.manager.is_none() {
            let op = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?;
            let mgr = wait_async(&op, SMTC_REQUEST_TIMEOUT, &self.cancel)?.ok()?;
            self.manager = Some(mgr);
        }
        self.manager.as_ref()
    }

    fn raw_sessions(&mut self) -> Vec<GlobalSystemMediaTransportControlsSession> {
        for attempt in 0..2 {
            let Some(mgr) = self.ensure_manager() else {
                return Vec::new();
            };
            match mgr.GetSessions() {
                Ok(list) => {
                    let count = list.Size().unwrap_or(0);
                    let mut out = Vec::with_capacity(count as usize);
                    for i in 0..count {
                        if let Ok(session) = list.GetAt(i) {
                            out.push(session);
                        }
                    }
                    return out;
                }
                Err(_) if attempt == 0 => {
                    // Re-acquire once if the SMTC broker disconnected (e.g. Explorer restart).
                    self.manager = None;
                }
                Err(_) => return Vec::new(),
            }
        }
        Vec::new()
    }

    /// Returns all SMTC sessions currently in `Playing` state.
    pub fn playing_sessions(&mut self) -> Vec<SmtcSessionHandle> {
        let cancel = Arc::clone(&self.cancel);
        self.raw_sessions()
            .into_iter()
            .filter_map(|session| {
                let info = session.GetPlaybackInfo().ok()?;
                if info.PlaybackStatus().ok()?
                    != GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing
                {
                    return None;
                }
                let aumid = session.SourceAppUserModelId().ok()?.to_string_lossy();
                Some(SmtcSessionHandle {
                    aumid,
                    session,
                    cancel: Arc::clone(&cancel),
                })
            })
            .collect()
    }

    /// Returns diagnostic info for every current SMTC session.
    pub fn probe(&mut self) -> Vec<SmtcSessionProbe> {
        self.raw_sessions()
            .into_iter()
            .filter_map(|session| {
                let aumid = session.SourceAppUserModelId().ok()?.to_string_lossy();
                let info = session.GetPlaybackInfo().ok();
                let status = match info.as_ref().and_then(|i| i.PlaybackStatus().ok()) {
                    Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Closed) => {
                        "Closed"
                    }
                    Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Opened) => {
                        "Opened"
                    }
                    Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Changing) => {
                        "Changing"
                    }
                    Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Stopped) => {
                        "Stopped"
                    }
                    Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing) => {
                        "Playing"
                    }
                    Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused) => {
                        "Paused"
                    }
                    _ => "Unknown",
                };
                let controls = info.as_ref().and_then(|i| i.Controls().ok());
                let pause_enabled = controls
                    .as_ref()
                    .and_then(|c| c.IsPauseEnabled().ok())
                    .unwrap_or(false);
                let play_enabled = controls
                    .as_ref()
                    .and_then(|c| c.IsPlayEnabled().ok())
                    .unwrap_or(false);
                Some(SmtcSessionProbe {
                    aumid,
                    status,
                    pause_enabled,
                    play_enabled,
                })
            })
            .collect()
    }
}

/// RAII wrapper around an attenuated WASAPI `ISimpleAudioVolume` session.
///
/// Keyed by `(endpoint_id, grouping_param)` (falling back to `instance_id` when ungrouped)
/// so sibling streams sharing one Volume Mixer slider collapse to a single handle, preventing
/// false user-override detection and volume ratcheting.
pub struct RenderVolumeHandle {
    pub group_key: String,
    pub process_name: String,
    volume: ISimpleAudioVolume,
    original_volume: f32,
    fadeable: bool,
    last_applied_volume: Option<f32>,
    attenuated: bool,
    user_overridden: bool,
    write_failed: bool,
}

impl RenderVolumeHandle {
    pub fn is_fadeable(&self) -> bool {
        self.fadeable
    }

    fn detect_user_override(&mut self) -> bool {
        if self.user_overridden {
            return true;
        }
        let Some(expected) = self.last_applied_volume else {
            return false;
        };
        // SAFETY: Read-only volume query on a valid `ISimpleAudioVolume`.
        if let Ok(actual) = unsafe { self.volume.GetMasterVolume() }
            && (actual - expected).abs() > USER_MIXER_TOLERANCE
        {
            self.user_overridden = true;
            self.attenuated = false;
            return true;
        }
        false
    }

    /// Applies `original_volume * gain` (clamped to `0.0..=1.0`). Returns `true` on success
    /// or when intentionally yielding to a user's manual Volume Mixer override.
    pub fn set_scaled(&mut self, gain: f32) -> bool {
        if self.detect_user_override() {
            return true;
        }
        let target = (self.original_volume * gain.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        // SAFETY: Valid `ISimpleAudioVolume` interface and valid static event-context GUID pointer.
        if unsafe { self.volume.SetMasterVolume(target, &VOLUME_EVENT_CONTEXT) }.is_ok() {
            self.last_applied_volume = Some(target);
            self.attenuated = true;
            self.write_failed = false;
            true
        } else {
            self.write_failed = true;
            false
        }
    }

    /// Returns true if the last volume write failed and this handle should adopt a live sibling
    /// COM interface for the same session group when re-scanned.
    pub fn needs_rebind(&self) -> bool {
        self.write_failed
    }

    /// Swaps in a freshly scanned `ISimpleAudioVolume` for the same session group while
    /// preserving the true pre-duck `original_volume` and override state.
    pub fn rebind_backing(&mut self, mut fresh: Self) {
        // Prevent `fresh`'s Drop from touching volume; only adopt its live COM pointer.
        fresh.attenuated = false;
        self.volume = fresh.volume.clone();
        self.write_failed = false;
    }

    /// Restores the exact original volume captured before attenuation, unless the user
    /// manually moved the slider in Volume Mixer while ducked. Returns `false` if the
    /// COM write failed (e.g. stale sibling handle that needs rebinding).
    pub fn restore(&mut self) -> bool {
        if !self.attenuated || self.detect_user_override() {
            return true;
        }
        // SAFETY: Valid `ISimpleAudioVolume` interface and valid static event-context GUID pointer.
        if unsafe {
            self.volume
                .SetMasterVolume(self.original_volume, &VOLUME_EVENT_CONTEXT)
        }
        .is_ok()
        {
            self.attenuated = false;
            self.last_applied_volume = None;
            self.write_failed = false;
            true
        } else {
            self.write_failed = true;
            false
        }
    }
}

impl Drop for RenderVolumeHandle {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// Diagnostic snapshot of a WASAPI `eRender` session (for `--probe`).
#[derive(Debug, Clone)]
pub struct RenderSessionProbe {
    pub device_name: String,
    pub pid: u32,
    pub process_name: String,
    pub process_aumid: Option<String>,
    pub state: &'static str,
    pub volume: f32,
    pub muted: bool,
}

struct ScannedRenderSession {
    group_key: String,
    pid: u32,
    proc_info: ProcessInfo,
    is_active: bool,
    fadeable: bool,
    volume: ISimpleAudioVolume,
    original_volume: f32,
}

/// Result of matching SMTC AUMIDs against active WASAPI `eRender` sessions.
pub struct RenderVolumeMatch<V = RenderVolumeHandle> {
    pub handles: Vec<V>,
    /// AUMIDs that matched at least one duckable (non-mic-owning) render volume handle.
    pub matched_aumids: HashSet<String>,
    /// AUMIDs whose matched render process also owns an active mic stream (skip ducking to avoid
    /// attenuating browser/in-app call audio; caller may fall back to SMTC Pause for these).
    pub conflict_aumids: HashSet<String>,
}

/// Finds deduplicated WASAPI `eRender` volume handles matching any of the given SMTC AUMIDs,
/// excluding any render session belonging to an active capture process (`excluded_pids`/`excluded_exes`).
///
/// When `include_low_volume` is `true` (used when refreshing/rebinding already-ducked handles),
/// sessions currently attenuated below `MIN_FADEABLE_VOLUME` are still returned so existing
/// handles stay matched and can be rebound; callers check `is_fadeable()` before attaching new ones.
pub fn find_render_volumes_for_aumids(
    enumerator: &IMMDeviceEnumerator,
    aumids: &[String],
    prefer_active: bool,
    excluded_pids: &HashSet<u32>,
    excluded_exes: &HashSet<String>,
    include_low_volume: bool,
) -> RenderVolumeMatch<RenderVolumeHandle> {
    if aumids.is_empty() {
        return RenderVolumeMatch {
            handles: Vec::new(),
            matched_aumids: HashSet::new(),
            conflict_aumids: HashSet::new(),
        };
    }

    let scanned = scan_render_sessions(enumerator);
    if scanned.is_empty() {
        return RenderVolumeMatch {
            handles: Vec::new(),
            matched_aumids: HashSet::new(),
            conflict_aumids: HashSet::new(),
        };
    }

    let registry_exes: HashMap<&str, Option<String>> = aumids
        .iter()
        .map(|a| (a.as_str(), resolve_aumid_registry_exe(a)))
        .collect();

    let mut chosen_indices = Vec::new();
    let mut seen_groups = HashSet::new();
    let mut matched_aumids = HashSet::new();
    let mut conflict_aumids = HashSet::new();

    for aumid in aumids {
        let reg_exe = registry_exes.get(aumid.as_str()).and_then(|o| o.as_deref());
        let matches: Vec<usize> = scanned
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                aumid_matches_process(
                    aumid,
                    s.proc_info.aumid.as_deref(),
                    s.proc_info.exe_name.as_deref(),
                    reg_exe,
                )
            })
            .map(|(idx, _)| idx)
            .collect();

        if matches.is_empty() {
            continue;
        }

        // Check same-process mic conflicts BEFORE filtering by fadeable volume so an already-ducked
        // browser (even attenuated below 1%) still transitions to SMTC pause instead of restoring unpaused.
        let shares_mic_process = matches.iter().any(|&idx| {
            let s = &scanned[idx];
            excluded_pids.contains(&s.pid)
                || s.proc_info
                    .exe_name
                    .as_deref()
                    .is_some_and(|e| excluded_exes.contains(&e.to_ascii_lowercase()))
        });
        if shares_mic_process {
            conflict_aumids.insert(aumid.clone());
            continue;
        }

        let eligible: Vec<usize> = matches
            .into_iter()
            .filter(|&idx| include_low_volume || scanned[idx].fadeable)
            .collect();
        if eligible.is_empty() {
            continue;
        }

        let has_active = eligible.iter().any(|&idx| scanned[idx].is_active);
        let mut added_any = false;
        for idx in eligible {
            if prefer_active && has_active && !scanned[idx].is_active {
                continue;
            }
            added_any = true;
            if seen_groups.insert(scanned[idx].group_key.clone()) {
                chosen_indices.push(idx);
            }
        }
        if added_any {
            matched_aumids.insert(aumid.clone());
        }
    }

    let handles = chosen_indices
        .into_iter()
        .map(|idx| {
            let s = &scanned[idx];
            RenderVolumeHandle {
                group_key: s.group_key.clone(),
                process_name: s.proc_info.display_name(),
                volume: s.volume.clone(),
                original_volume: s.original_volume,
                fadeable: s.fadeable,
                last_applied_volume: None,
                attenuated: false,
                user_overridden: false,
                write_failed: false,
            }
        })
        .collect();

    RenderVolumeMatch {
        handles,
        matched_aumids,
        conflict_aumids,
    }
}

fn scan_render_sessions(enumerator: &IMMDeviceEnumerator) -> Vec<ScannedRenderSession> {
    // SAFETY: Enumerating active render endpoints on the MTA thread.
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    // SAFETY: Valid `IMMDeviceCollection`.
    let Ok(dev_count) = (unsafe { collection.GetCount() }) else {
        return Vec::new();
    };

    let mut proc_cache: HashMap<u32, ProcessInfo> = HashMap::new();
    let mut out = Vec::new();

    for d in 0..dev_count {
        // SAFETY: `d < dev_count`.
        let Ok(device) = (unsafe { collection.Item(d) }) else {
            continue;
        };
        // SAFETY: `GetId` allocates via `CoTaskMemAlloc`.
        let device_id = unsafe { device.GetId() }
            .map(take_co_task_mem_pwstr)
            .unwrap_or_default();
        // SAFETY: Activating `IAudioSessionManager2` on an active render device.
        let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        // SAFETY: Valid `IAudioSessionManager2`.
        let Ok(session_enum) = (unsafe { manager.GetSessionEnumerator() }) else {
            continue;
        };
        // SAFETY: Valid `IAudioSessionEnumerator`.
        let Ok(sess_count) = (unsafe { session_enum.GetCount() }) else {
            continue;
        };

        for s in 0..sess_count {
            // SAFETY: `s < sess_count`.
            let Ok(control) = (unsafe { session_enum.GetSession(s) }) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            // SAFETY: Querying session state.
            let Ok(state) = (unsafe { control2.GetState() }) else {
                continue;
            };
            if state == AudioSessionStateExpired {
                continue;
            }
            // SAFETY: System sounds are never SMTC media players.
            if unsafe { control2.IsSystemSoundsSession() } == S_OK {
                continue;
            }
            // SAFETY: Querying PID.
            let Ok(pid) = (unsafe { control2.GetProcessId() }) else {
                continue;
            };
            if pid == 0 {
                continue;
            }
            let Ok(volume) = control2.cast::<ISimpleAudioVolume>() else {
                continue;
            };
            // SAFETY: Reading mute and master volume before any modification.
            let muted = unsafe { volume.GetMute() }
                .map(|b| b.as_bool())
                .unwrap_or(false);
            // SAFETY: Reading current master volume.
            let Ok(original_volume) = (unsafe { volume.GetMasterVolume() }) else {
                continue;
            };
            let fadeable = !muted && original_volume > MIN_FADEABLE_VOLUME;
            // SAFETY: `GetSessionInstanceIdentifier` allocates via `CoTaskMemAlloc`.
            let Ok(raw_inst) = (unsafe { control2.GetSessionInstanceIdentifier() }) else {
                continue;
            };
            let instance_id = take_co_task_mem_pwstr(raw_inst);
            if instance_id.is_empty() {
                continue;
            }
            // Group sessions sharing a WASAPI GroupingParam on the same endpoint into one handle
            // because `Audiosrv` backs them with a single shared Volume Mixer scalar.
            // SAFETY: Read-only grouping parameter query on a live `IAudioSessionControl2`.
            let group_key = match unsafe { control2.GetGroupingParam() } {
                Ok(g) if g != GUID::zeroed() && !device_id.is_empty() => {
                    format!("{device_id}|group:{g:?}")
                }
                _ => instance_id,
            };

            let proc_info = proc_cache
                .entry(pid)
                .or_insert_with(|| ProcessInfo::query(pid))
                .clone();

            out.push(ScannedRenderSession {
                group_key,
                pid,
                proc_info,
                is_active: state == AudioSessionStateActive,
                fadeable,
                volume,
                original_volume: original_volume.clamp(0.0, 1.0),
            });
        }
    }

    out
}

/// Snapshots all non-expired WASAPI `eRender` sessions across active output devices (for `--probe`).
pub fn probe_render_sessions(enumerator: &IMMDeviceEnumerator) -> Vec<RenderSessionProbe> {
    // SAFETY: Read-only enumeration of active render devices.
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    // SAFETY: Valid `IMMDeviceCollection`.
    let Ok(dev_count) = (unsafe { collection.GetCount() }) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for d in 0..dev_count {
        // SAFETY: `d < dev_count`.
        let Ok(device) = (unsafe { collection.Item(d) }) else {
            continue;
        };
        // SAFETY: `GetId` allocates via `CoTaskMemAlloc`.
        let id = unsafe { device.GetId() }
            .map(take_co_task_mem_pwstr)
            .unwrap_or_default();
        let device_name = device_friendly_name(&device, &id);
        // SAFETY: Read-only session manager activation.
        let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            continue;
        };
        // SAFETY: Valid `IAudioSessionManager2`.
        let Ok(session_enum) = (unsafe { manager.GetSessionEnumerator() }) else {
            continue;
        };
        // SAFETY: Valid `IAudioSessionEnumerator`.
        let Ok(sess_count) = (unsafe { session_enum.GetCount() }) else {
            continue;
        };

        for s in 0..sess_count {
            // SAFETY: `s < sess_count`.
            let Ok(control) = (unsafe { session_enum.GetSession(s) }) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            // SAFETY: Read-only state query.
            let state = match unsafe { control2.GetState() } {
                Ok(st) if st == AudioSessionStateActive => "Active",
                Ok(st) if st == AudioSessionStateExpired => continue,
                Ok(_) => "Inactive",
                Err(_) => continue,
            };
            // SAFETY: Skip system sounds in probe noise.
            if unsafe { control2.IsSystemSoundsSession() } == S_OK {
                continue;
            }
            // SAFETY: Read-only PID query.
            let pid = unsafe { control2.GetProcessId() }.unwrap_or(0);
            if pid == 0 {
                continue;
            }
            let proc_info = ProcessInfo::query(pid);
            let (volume, muted) = control2
                .cast::<ISimpleAudioVolume>()
                .ok()
                .map(|v| {
                    // SAFETY: Read-only volume inspection.
                    let vol = unsafe { v.GetMasterVolume() }.unwrap_or(0.0);
                    // SAFETY: Read-only mute inspection.
                    let mute = unsafe { v.GetMute() }.map(|b| b.as_bool()).unwrap_or(false);
                    (vol, mute)
                })
                .unwrap_or((0.0, false));

            out.push(RenderSessionProbe {
                device_name: device_name.clone(),
                pid,
                process_name: proc_info.display_name(),
                process_aumid: proc_info.aumid,
                state,
                volume,
                muted,
            });
        }
    }

    out
}

/// Pure matcher pairing an SMTC `SourceAppUserModelId` with a WASAPI `eRender` process.
pub fn aumid_matches_process(
    smtc_aumid: &str,
    proc_aumid: Option<&str>,
    exe_name: Option<&str>,
    registry_exe: Option<&str>,
) -> bool {
    let smtc = smtc_aumid.trim();
    if smtc.is_empty() {
        return false;
    }

    // 1. Exact packaged/MSIX AUMID match (UWP/Store apps like Apple Music, Media Player, Store Spotify).
    if let Some(pa) = proc_aumid {
        if pa.eq_ignore_ascii_case(smtc) {
            return true;
        }
        // If both sides carry packaged `PackageFamily!AppId` identities and differ, never fall
        // through to weaker exe/substring heuristics.
        if smtc.contains('!') {
            return false;
        }
    }

    let Some(exe) = exe_name.map(str::trim).filter(|e| !e.is_empty()) else {
        return false;
    };
    let exe_lower = exe.to_ascii_lowercase();
    let exe_stem = exe_lower.strip_suffix(".exe").unwrap_or(&exe_lower);

    // 2. Registry AppUserModelId IconUri/IconResource resolution (Firefox, LibreWolf, Electron toast AUMIDs).
    if let Some(reg) = registry_exe
        && reg.eq_ignore_ascii_case(&exe_lower)
    {
        return true;
    }

    // 3. Direct exe filename or path AUMID (e.g. `cloudmusic.exe`, `C:\...\Spotify.exe`).
    let smtc_leaf = smtc.rsplit(['\\', '/']).next().unwrap_or(smtc);
    if smtc_leaf.eq_ignore_ascii_case(&exe_lower) || smtc_leaf.eq_ignore_ascii_case(exe_stem) {
        return true;
    }

    // 4. `PackageFamily!AppId` fallback when process lacked GetApplicationUserModelId.
    if let Some((family, app_id)) = smtc.split_once('!') {
        if !app_id.eq_ignore_ascii_case("app")
            && (app_id.eq_ignore_ascii_case(exe_stem) || app_id.eq_ignore_ascii_case(&exe_lower))
        {
            return true;
        }
        let family_prefix = family.split('_').next().unwrap_or(family);
        if family_prefix
            .split('.')
            .any(|part| is_distinctive_segment(part) && part.eq_ignore_ascii_case(exe_stem))
        {
            return true;
        }
        return false;
    }

    // 5. Known browser / player short AUMIDs (e.g. `MSEdge`, `Chrome`, `Chrome.ABCDEF`, `Brave`).
    let smtc_lower = smtc_leaf.to_ascii_lowercase();
    let token = smtc_lower
        .split(['.', '-', '_'])
        .next()
        .unwrap_or(&smtc_lower);
    let known_exe = match token {
        "msedge" | "edge" => Some("msedge.exe"),
        "chrome" => Some("chrome.exe"),
        "chromium" => Some("chromium.exe"),
        "brave" => Some("brave.exe"),
        "firefox" | "firefoxtoast" => Some("firefox.exe"),
        "librewolf" | "librewolfportabletoast" => Some("librewolf.exe"),
        "opera" => Some("opera.exe"),
        "vivaldi" => Some("vivaldi.exe"),
        "zen" => Some("zen.exe"),
        "waterfox" => Some("waterfox.exe"),
        "floorp" => Some("floorp.exe"),
        "arc" => Some("arc.exe"),
        "spotify" => Some("spotify.exe"),
        _ => None,
    };
    if let Some(expected) = known_exe
        && exe_lower == expected
    {
        return true;
    }

    // 6. Reverse-DNS / Squirrel / Electron AUMIDs (e.g. `com.squirrel.TIDAL.TIDAL`,
    // `com.github.th-ch.youtube-music`, `sh.cider.cider`).
    if smtc_lower.contains('.') {
        let exe_compact = strip_separators(exe_stem);
        for segment in smtc_lower.split('.') {
            if !is_distinctive_segment(segment) {
                continue;
            }
            if segment == exe_stem {
                return true;
            }
            let seg_compact = strip_separators(segment);
            if seg_compact.len() >= 3 && seg_compact == exe_compact {
                return true;
            }
        }
    }

    false
}

fn is_distinctive_segment(seg: &str) -> bool {
    if seg.len() < 3 {
        return false;
    }
    !matches!(
        seg.to_ascii_lowercase().as_str(),
        "com" | "org" | "net" | "app" | "win" | "exe" | "inc" | "squirrel" | "github" | "electron"
    )
}

fn strip_separators(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect()
}
