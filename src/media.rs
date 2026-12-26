use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::Duration;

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
const MIN_FADEABLE_VOLUME: f32 = 0.01;

/// Bounded wait for a WinRT `IAsyncOperation<T>` so a hung media app cannot freeze the worker.
fn wait_async<T: RuntimeType + Send + 'static>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
) -> Option<windows::core::Result<T>> {
    let (tx, rx) = mpsc::sync_channel(1);
    if op
        .when(move |result| {
            let _ = tx.try_send(result);
        })
        .is_err()
    {
        return None;
    }
    match rx.recv_timeout(timeout) {
        Ok(result) => Some(result),
        Err(_) => {
            let _ = op.Cancel();
            // Check once more in case completion raced the timeout right before `Cancel()`.
            rx.try_recv().ok()
        }
    }
}

/// Handle to a specific SMTC media session managed by pause-on-mic.
#[derive(Clone)]
pub struct SmtcSessionHandle {
    pub aumid: String,
    pub session: GlobalSystemMediaTransportControlsSession,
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
        let Ok(op) = self.session.TryPauseAsync() else {
            return false;
        };
        matches!(wait_async(&op, SMTC_ACTION_TIMEOUT), Some(Ok(true)))
    }

    pub fn try_play(&self) -> bool {
        let Ok(op) = self.session.TryPlayAsync() else {
            return false;
        };
        matches!(wait_async(&op, SMTC_ACTION_TIMEOUT), Some(Ok(true)))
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
}

impl SmtcController {
    pub fn new() -> Self {
        Self { manager: None }
    }

    fn ensure_manager(&mut self) -> Option<&GlobalSystemMediaTransportControlsSessionManager> {
        if self.manager.is_none() {
            let op = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().ok()?;
            let mgr = wait_async(&op, SMTC_REQUEST_TIMEOUT)?.ok()?;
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
                Some(SmtcSessionHandle { aumid, session })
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
/// Stores the true un-attenuated `original_volume` and guarantees restoration on
/// `Drop` (including early abort, quit, or unwind) so media is never left muted.
pub struct RenderVolumeHandle {
    pub process_name: String,
    volume: ISimpleAudioVolume,
    original_volume: f32,
    attenuated: bool,
}

impl RenderVolumeHandle {
    /// Applies `original_volume * gain` (clamped to `0.0..=1.0`). Returns `true` on success.
    pub fn set_scaled(&mut self, gain: f32) -> bool {
        let target = (self.original_volume * gain.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        // SAFETY: Valid `ISimpleAudioVolume` interface and valid static event-context GUID pointer.
        if unsafe { self.volume.SetMasterVolume(target, &VOLUME_EVENT_CONTEXT) }.is_ok() {
            self.attenuated = true;
            true
        } else {
            false
        }
    }

    /// Restores the exact original volume captured before attenuation.
    pub fn restore(&mut self) {
        if self.attenuated {
            // SAFETY: Valid `ISimpleAudioVolume` interface and valid static event-context GUID pointer.
            if unsafe {
                self.volume
                    .SetMasterVolume(self.original_volume, &VOLUME_EVENT_CONTEXT)
            }
            .is_ok()
            {
                self.attenuated = false;
            }
        }
    }
}

impl Drop for RenderVolumeHandle {
    fn drop(&mut self) {
        self.restore();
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
    instance_id: String,
    proc_info: ProcessInfo,
    is_active: bool,
    volume: ISimpleAudioVolume,
    original_volume: f32,
}

/// Result of matching SMTC AUMIDs against active WASAPI `eRender` sessions.
pub struct RenderVolumeMatch {
    pub handles: Vec<RenderVolumeHandle>,
    /// True only when every requested AUMID matched at least one render volume handle.
    pub all_matched: bool,
}

/// Finds deduplicated WASAPI `eRender` volume handles matching any of the given SMTC AUMIDs.
///
/// Captures `original_volume` once per unique `session_instance_id` before any attenuation
/// occurs, preventing volume ratcheting when multiple SMTC tabs share one browser audio session.
pub fn find_render_volumes_for_aumids(
    enumerator: &IMMDeviceEnumerator,
    aumids: &[String],
    prefer_active: bool,
) -> RenderVolumeMatch {
    if aumids.is_empty() {
        return RenderVolumeMatch {
            handles: Vec::new(),
            all_matched: true,
        };
    }

    let scanned = scan_render_sessions(enumerator);
    if scanned.is_empty() {
        return RenderVolumeMatch {
            handles: Vec::new(),
            all_matched: false,
        };
    }

    let registry_exes: HashMap<&str, Option<String>> = aumids
        .iter()
        .map(|a| (a.as_str(), resolve_aumid_registry_exe(a)))
        .collect();

    let mut chosen_indices = Vec::new();
    let mut seen_instances = HashSet::new();
    let mut all_matched = true;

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
            all_matched = false;
            continue;
        }

        let has_active = matches.iter().any(|&idx| scanned[idx].is_active);
        for idx in matches {
            if prefer_active && has_active && !scanned[idx].is_active {
                continue;
            }
            if seen_instances.insert(scanned[idx].instance_id.clone()) {
                chosen_indices.push(idx);
            }
        }
    }

    let handles = chosen_indices
        .into_iter()
        .map(|idx| {
            let s = &scanned[idx];
            RenderVolumeHandle {
                process_name: s.proc_info.display_name(),
                volume: s.volume.clone(),
                original_volume: s.original_volume,
                attenuated: false,
            }
        })
        .collect();

    RenderVolumeMatch {
        handles,
        all_matched,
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
            if muted {
                continue;
            }
            // SAFETY: Reading current master volume.
            let Ok(original_volume) = (unsafe { volume.GetMasterVolume() }) else {
                continue;
            };
            if original_volume <= MIN_FADEABLE_VOLUME {
                continue;
            }
            // SAFETY: `GetSessionInstanceIdentifier` allocates via `CoTaskMemAlloc`.
            let Ok(raw_inst) = (unsafe { control2.GetSessionInstanceIdentifier() }) else {
                continue;
            };
            let instance_id = take_co_task_mem_pwstr(raw_inst);
            if instance_id.is_empty() {
                continue;
            }

            let proc_info = proc_cache
                .entry(pid)
                .or_insert_with(|| ProcessInfo::query(pid))
                .clone();

            out.push(ScannedRenderSession {
                instance_id,
                proc_info,
                is_active: state == AudioSessionStateActive,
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
    if let Some(pa) = proc_aumid
        && pa.eq_ignore_ascii_case(smtc)
    {
        return true;
    }

    let Some(exe) = exe_name.map(str::trim).filter(|e| !e.is_empty()) else {
        return false;
    };
    let exe_lower = exe.to_ascii_lowercase();
    let exe_stem = exe_lower.strip_suffix(".exe").unwrap_or(&exe_lower);

    // 2. Registry AppUserModelId IconUri resolution (Firefox, LibreWolf, Electron toast AUMIDs).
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
        if app_id.eq_ignore_ascii_case(exe_stem) || app_id.eq_ignore_ascii_case(&exe_lower) {
            return true;
        }
        let family_prefix = family.split('_').next().unwrap_or(family);
        if family_prefix
            .split('.')
            .any(|part| part.eq_ignore_ascii_case(exe_stem) && part.len() >= 4)
        {
            return true;
        }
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

    false
}
