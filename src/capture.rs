use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use windows::Win32::Foundation::{PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AudioSessionDisconnectReason,
    AudioSessionState, AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, DisconnectReasonDeviceRemoval, DisconnectReasonExclusiveModeOverride,
    DisconnectReasonFormatChanged, DisconnectReasonServerShutdown, EDataFlow, ERole,
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionEvents, IAudioSessionEvents_Impl,
    IAudioSessionManager2, IAudioSessionNotification, IAudioSessionNotification_Impl,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, eCapture,
};
use windows::Win32::System::Com::CLSCTX_ALL;
use windows::core::{BOOL, GUID, HRESULT, Interface, PCWSTR, Ref, Result, implement};

use crate::com::{ProcessInfo, device_friendly_name, take_co_task_mem_pwstr};

/// Signals emitted by WASAPI COM callbacks on Windows audio RPC threads.
///
/// Callbacks never invoke WASAPI methods re-entrantly; they only forward these
/// lightweight signals to the MTA controller thread.
#[derive(Debug, Clone)]
pub enum CaptureSignal {
    DevicesChanged,
    DeviceInvalidated(String),
    SessionsChanged(String),
    ServerShutdown,
}

/// Summary of an actively capturing microphone session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveCaptureSession {
    pub pid: u32,
    pub process_name: String,
    pub exe_name: Option<String>,
}

/// Diagnostic snapshot of a capture device and its current sessions (for `--probe`).
#[derive(Debug, Clone)]
pub struct CaptureDeviceProbe {
    pub id: String,
    pub name: String,
    pub sessions: Vec<CaptureSessionProbe>,
}

#[derive(Debug, Clone)]
pub struct CaptureSessionProbe {
    pub pid: u32,
    pub process_name: String,
    pub state: &'static str,
    pub is_system_sounds: bool,
}

pub type CaptureCallback = Arc<dyn Fn(CaptureSignal) + Send + Sync>;

fn pwstr_to_string(ptr: &PCWSTR) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Non-null NUL-terminated UTF-16 string supplied by WASAPI callback.
    let s = unsafe { ptr.to_string().ok()? };
    if s.is_empty() { None } else { Some(s) }
}

const HRESULT_RPC_SERVER_UNAVAILABLE: HRESULT = HRESULT(0x8007_06BA_u32 as i32);
const HRESULT_RPC_CALL_FAILED: HRESULT = HRESULT(0x8007_06BE_u32 as i32);

fn is_audio_service_error(code: HRESULT) -> bool {
    code == AUDCLNT_E_SERVICE_NOT_RUNNING
        || code == HRESULT_RPC_SERVER_UNAVAILABLE
        || code == HRESULT_RPC_CALL_FAILED
}

#[implement(IMMNotificationClient)]
struct DeviceNotificationClient {
    on_signal: CaptureCallback,
}

impl IMMNotificationClient_Impl for DeviceNotificationClient_Impl {
    fn OnDeviceStateChanged(&self, pwstrdeviceid: &PCWSTR, dwnewstate: DEVICE_STATE) -> Result<()> {
        if dwnewstate != DEVICE_STATE_ACTIVE
            && let Some(id) = pwstr_to_string(pwstrdeviceid)
        {
            // Drop any cached manager for a device that left ACTIVE state, even if it
            // bounces back to ACTIVE before `EnumAudioEndpoints` runs.
            (self.on_signal)(CaptureSignal::DeviceInvalidated(id));
        } else {
            (self.on_signal)(CaptureSignal::DevicesChanged);
        }
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> Result<()> {
        (self.on_signal)(CaptureSignal::DevicesChanged);
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> Result<()> {
        if let Some(id) = pwstr_to_string(pwstrdeviceid) {
            (self.on_signal)(CaptureSignal::DeviceInvalidated(id));
        } else {
            (self.on_signal)(CaptureSignal::DevicesChanged);
        }
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> Result<()> {
        (self.on_signal)(CaptureSignal::DevicesChanged);
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

#[implement(IAudioSessionNotification)]
struct SessionNotificationClient {
    device_id: String,
    on_signal: CaptureCallback,
}

impl IAudioSessionNotification_Impl for SessionNotificationClient_Impl {
    fn OnSessionCreated(&self, _newsession: Ref<'_, IAudioSessionControl>) -> Result<()> {
        (self.on_signal)(CaptureSignal::SessionsChanged(self.device_id.clone()));
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEventsClient {
    device_id: String,
    on_signal: CaptureCallback,
}

impl IAudioSessionEvents_Impl for SessionEventsClient_Impl {
    fn OnDisplayNameChanged(
        &self,
        _newdisplayname: &PCWSTR,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnIconPathChanged(&self, _newiconpath: &PCWSTR, _eventcontext: *const GUID) -> Result<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        _newvolume: f32,
        _newmute: BOOL,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _channelcount: u32,
        _newchannelvolumearray: *const f32,
        _changedchannel: u32,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        _newgroupingparam: *const GUID,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _newstate: AudioSessionState) -> Result<()> {
        (self.on_signal)(CaptureSignal::SessionsChanged(self.device_id.clone()));
        Ok(())
    }

    fn OnSessionDisconnected(&self, disconnectreason: AudioSessionDisconnectReason) -> Result<()> {
        let signal = if disconnectreason == DisconnectReasonServerShutdown {
            CaptureSignal::ServerShutdown
        } else if disconnectreason == DisconnectReasonDeviceRemoval
            || disconnectreason == DisconnectReasonFormatChanged
            || disconnectreason == DisconnectReasonExclusiveModeOverride
        {
            CaptureSignal::DeviceInvalidated(self.device_id.clone())
        } else {
            CaptureSignal::SessionsChanged(self.device_id.clone())
        };
        (self.on_signal)(signal);
        Ok(())
    }
}

struct WatchedCaptureSession {
    control: IAudioSessionControl2,
    events: Option<IAudioSessionEvents>,
}

impl Drop for WatchedCaptureSession {
    fn drop(&mut self) {
        if let Some(events) = &self.events {
            // SAFETY: Unregistering a callback previously registered on this exact session control.
            let _ = unsafe { self.control.UnregisterAudioSessionNotification(events) };
        }
    }
}

struct WatchedCaptureDevice {
    id: String,
    name: String,
    manager: IAudioSessionManager2,
    session_notif: IAudioSessionNotification,
    sessions_enumerated: bool,
    sessions: HashMap<String, WatchedCaptureSession>,
}

impl Drop for WatchedCaptureDevice {
    fn drop(&mut self) {
        // Drop sessions first so every `IAudioSessionEvents` unregisters before the manager callback.
        self.sessions.clear();
        // SAFETY: Unregistering the notification previously registered on this manager.
        let _ = unsafe {
            self.manager
                .UnregisterSessionNotification(&self.session_notif)
        };
    }
}

/// Watches every active `eCapture` audio endpoint via WASAPI notifications.
pub struct CaptureMonitor {
    enumerator: IMMDeviceEnumerator,
    device_client: IMMNotificationClient,
    devices: HashMap<String, WatchedCaptureDevice>,
    needs_device_resync: bool,
    on_signal: CaptureCallback,
    self_pid: u32,
}

impl CaptureMonitor {
    pub fn new(enumerator: IMMDeviceEnumerator, on_signal: CaptureCallback) -> Result<Self> {
        let device_client: IMMNotificationClient = DeviceNotificationClient {
            on_signal: Arc::clone(&on_signal),
        }
        .into();
        // SAFETY: `device_client` stays alive for the lifetime of `CaptureMonitor` and is
        // unregistered in `Drop` before `enumerator` is released.
        unsafe {
            enumerator.RegisterEndpointNotificationCallback(&device_client)?;
        }

        let mut monitor = Self {
            enumerator,
            device_client,
            devices: HashMap::new(),
            needs_device_resync: false,
            on_signal,
            self_pid: std::process::id(),
        };
        monitor.sync_devices();
        Ok(monitor)
    }

    /// Drops a single cached device manager so the next `sync_devices` re-activates it if active.
    pub fn invalidate_device(&mut self, device_id: &str) {
        if self.devices.remove(device_id).is_some() {
            self.needs_device_resync = true;
        }
    }

    /// Drops every cached device manager (e.g. after `Audiosrv` restart) and schedules re-sync.
    pub fn invalidate_all_devices(&mut self) {
        self.devices.clear();
        self.needs_device_resync = true;
    }

    /// Reconciles watched capture endpoints against currently `DEVICE_STATE_ACTIVE` `eCapture` devices.
    pub fn sync_devices(&mut self) {
        // SAFETY: Enumerating active capture endpoints on an MTA COM thread.
        let collection = match unsafe {
            self.enumerator
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
        } {
            Ok(c) => c,
            Err(e) => {
                if is_audio_service_error(e.code()) {
                    self.devices.clear();
                }
                self.needs_device_resync = true;
                return;
            }
        };
        // SAFETY: Valid `IMMDeviceCollection`.
        let Ok(count) = (unsafe { collection.GetCount() }) else {
            self.needs_device_resync = true;
            return;
        };

        let mut live_ids = HashSet::with_capacity(count as usize);
        let mut new_device_ids = Vec::new();
        let mut all_attached = true;

        for i in 0..count {
            // SAFETY: `i < count` from `GetCount()`.
            let Ok(device) = (unsafe { collection.Item(i) }) else {
                all_attached = false;
                continue;
            };
            // SAFETY: `GetId` allocates via `CoTaskMemAlloc`; freed by `take_co_task_mem_pwstr`.
            let Ok(raw_id) = (unsafe { device.GetId() }) else {
                all_attached = false;
                continue;
            };
            let id = take_co_task_mem_pwstr(raw_id);
            if id.is_empty() {
                all_attached = false;
                continue;
            }
            live_ids.insert(id.clone());

            if self.devices.contains_key(&id) {
                continue;
            }

            let name = device_friendly_name(&device, &id);
            // SAFETY: Activating `IAudioSessionManager2` on an active `IMMDevice`.
            let Ok(manager) =
                (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
            else {
                all_attached = false;
                continue;
            };
            let session_notif: IAudioSessionNotification = SessionNotificationClient {
                device_id: id.clone(),
                on_signal: Arc::clone(&self.on_signal),
            }
            .into();
            // SAFETY: Registered callback is unregistered in `WatchedCaptureDevice::drop`.
            if unsafe { manager.RegisterSessionNotification(&session_notif) }.is_err() {
                all_attached = false;
                continue;
            }

            self.devices.insert(
                id.clone(),
                WatchedCaptureDevice {
                    id: id.clone(),
                    name,
                    manager,
                    session_notif,
                    sessions_enumerated: false,
                    sessions: HashMap::new(),
                },
            );
            new_device_ids.push(id);
        }

        self.devices.retain(|id, _| live_ids.contains(id));
        self.needs_device_resync = !all_attached;

        // WASAPI requires `GetSessionEnumerator` after `RegisterSessionNotification`
        // to activate future `OnSessionCreated` callbacks on each device.
        for id in new_device_ids {
            self.sync_device_sessions(&id);
        }
    }

    /// Re-enumerates capture sessions on one device and attaches `IAudioSessionEvents` to new ones.
    pub fn sync_device_sessions(&mut self, device_id: &str) {
        let Some(watched) = self.devices.get_mut(device_id) else {
            return;
        };

        // SAFETY: Valid `IAudioSessionManager2` on the MTA thread.
        let session_enum = match unsafe { watched.manager.GetSessionEnumerator() } {
            Ok(e) => e,
            Err(e) if e.code() == AUDCLNT_E_DEVICE_INVALIDATED => {
                // Endpoint was invalidated (driver reset, HFP switch, exclusive mode); drop
                // the stale manager and mark for re-sync so active endpoints re-attach.
                self.devices.remove(device_id);
                self.needs_device_resync = true;
                return;
            }
            Err(e) if is_audio_service_error(e.code()) => {
                self.devices.clear();
                self.needs_device_resync = true;
                return;
            }
            Err(_) => return,
        };

        // SAFETY: Valid `IAudioSessionEnumerator`.
        let Ok(count) = (unsafe { session_enum.GetCount() }) else {
            return;
        };
        watched.sessions_enumerated = true;

        let mut live_instance_ids = HashSet::with_capacity(usize::try_from(count).unwrap_or(0));
        let mut enumeration_complete = true;

        for i in 0..count {
            // SAFETY: `i < count` from `GetCount()`.
            let Ok(control) = (unsafe { session_enum.GetSession(i) }) else {
                enumeration_complete = false;
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                enumeration_complete = false;
                continue;
            };
            // SAFETY: Querying state on a live session control.
            let Ok(state) = (unsafe { control2.GetState() }) else {
                enumeration_complete = false;
                continue;
            };
            if state == AudioSessionStateExpired {
                continue;
            }
            // SAFETY: `GetSessionInstanceIdentifier` allocates via `CoTaskMemAlloc`.
            let Ok(raw_inst) = (unsafe { control2.GetSessionInstanceIdentifier() }) else {
                enumeration_complete = false;
                continue;
            };
            let inst_id = take_co_task_mem_pwstr(raw_inst);
            if inst_id.is_empty() {
                enumeration_complete = false;
                continue;
            }
            live_instance_ids.insert(inst_id.clone());

            if let Some(existing) = watched.sessions.get_mut(&inst_id) {
                // Retry registering session events if an earlier attempt failed transiently.
                if existing.events.is_none() {
                    let events: IAudioSessionEvents = SessionEventsClient {
                        device_id: watched.id.clone(),
                        on_signal: Arc::clone(&self.on_signal),
                    }
                    .into();
                    // SAFETY: Registered callback is unregistered in `WatchedCaptureSession::drop`.
                    if unsafe { existing.control.RegisterAudioSessionNotification(&events) }.is_ok()
                    {
                        existing.events = Some(events);
                    }
                }
                continue;
            }

            let events: IAudioSessionEvents = SessionEventsClient {
                device_id: watched.id.clone(),
                on_signal: Arc::clone(&self.on_signal),
            }
            .into();
            // SAFETY: Registered callback is unregistered in `WatchedCaptureSession::drop`.
            let registered = unsafe { control2.RegisterAudioSessionNotification(&events) }
                .is_ok()
                .then_some(events);
            // Track the session even if event registration transiently failed so `active_sessions()`
            // still detects an already-active mic and retries registration on fallback ticks.
            watched.sessions.insert(
                inst_id,
                WatchedCaptureSession {
                    control: control2,
                    events: registered,
                },
            );
        }

        if enumeration_complete {
            watched
                .sessions
                .retain(|inst_id, _| live_instance_ids.contains(inst_id));
        } else {
            // Avoid pruning live sessions after a partial enumeration failure; drop expired or dead ones.
            watched.sessions.retain(|_, session| {
                // SAFETY: Read-only state check on a tracked session control.
                matches!(unsafe { session.control.GetState() }, Ok(s) if s != AudioSessionStateExpired)
            });
        }
    }

    /// Returns true if any endpoint or capture session failed initial setup/event registration
    /// and therefore needs a bounded fallback retry until attachment succeeds.
    pub fn needs_fallback_poll(&self) -> bool {
        self.needs_device_resync
            || self
                .devices
                .values()
                .any(|d| !d.sessions_enumerated || d.sessions.values().any(|s| s.events.is_none()))
    }

    /// Retries any pending device re-syncs, un-enumerated managers, or unregistered sessions.
    pub fn retry_pending(&mut self) {
        if self.needs_device_resync {
            self.sync_devices();
        }
        let ids: Vec<String> = self
            .devices
            .iter()
            .filter(|(_, d)| {
                !d.sessions_enumerated || d.sessions.values().any(|s| s.events.is_none())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.sync_device_sessions(&id);
        }
    }

    /// Returns all currently active (`AudioSessionStateActive`) capture sessions across all mics,
    /// sorted deterministically by process name and PID.
    pub fn active_sessions(&self) -> Vec<ActiveCaptureSession> {
        let mut active = Vec::new();
        let mut proc_cache: HashMap<u32, ProcessInfo> = HashMap::new();

        for device in self.devices.values() {
            for session in device.sessions.values() {
                // SAFETY: Reading state, system-sound flag, and PID from a live session.
                let Ok(state) = (unsafe { session.control.GetState() }) else {
                    continue;
                };
                if state != AudioSessionStateActive {
                    continue;
                }
                // SAFETY: Returns `S_OK` for system sounds, `S_FALSE` otherwise.
                if unsafe { session.control.IsSystemSoundsSession() } == S_OK {
                    continue;
                }
                // SAFETY: Reading process ID of the capture session.
                let Ok(pid) = (unsafe { session.control.GetProcessId() }) else {
                    continue;
                };
                if pid == 0 || pid == self.self_pid {
                    continue;
                }
                let proc_info = proc_cache
                    .entry(pid)
                    .or_insert_with(|| ProcessInfo::query_exe_only(pid));
                active.push(ActiveCaptureSession {
                    pid,
                    process_name: proc_info.display_name(),
                    exe_name: proc_info.exe_name.clone(),
                });
            }
        }

        active.sort_by(|a, b| {
            a.process_name
                .to_ascii_lowercase()
                .cmp(&b.process_name.to_ascii_lowercase())
                .then_with(|| a.pid.cmp(&b.pid))
        });
        active.dedup_by(|a, b| a.pid == b.pid && a.process_name == b.process_name);
        active
    }

    /// Snapshots all active capture devices and their sessions for `--probe`.
    pub fn probe(&self) -> Vec<CaptureDeviceProbe> {
        let mut out = Vec::new();
        for device in self.devices.values() {
            let mut sessions = Vec::new();
            for session in device.sessions.values() {
                // SAFETY: Read-only session inspection for diagnostics.
                let state = match unsafe { session.control.GetState() } {
                    Ok(s) if s == AudioSessionStateActive => "Active",
                    Ok(s) if s == AudioSessionStateExpired => "Expired",
                    Ok(_) => "Inactive",
                    Err(_) => "Error",
                };
                // SAFETY: Read-only PID query.
                let pid = unsafe { session.control.GetProcessId() }.unwrap_or(0);
                // SAFETY: Read-only system-sounds query.
                let is_system_sounds = unsafe { session.control.IsSystemSoundsSession() } == S_OK;
                let process_name = ProcessInfo::query_exe_only(pid).display_name();
                sessions.push(CaptureSessionProbe {
                    pid,
                    process_name,
                    state,
                    is_system_sounds,
                });
            }
            out.push(CaptureDeviceProbe {
                id: device.id.clone(),
                name: device.name.clone(),
                sessions,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

impl Drop for CaptureMonitor {
    fn drop(&mut self) {
        // Unregister all per-device session callbacks before endpoint callback.
        self.devices.clear();
        // SAFETY: Unregistering the endpoint callback registered in `CaptureMonitor::new`.
        let _ = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.device_client)
        };
    }
}
