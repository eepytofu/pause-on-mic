#![cfg_attr(not(test), windows_subsystem = "windows")]

mod capture;
mod com;
mod engine;
mod media;
mod tray;

use std::io::{self, Write};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

use crate::capture::CaptureMonitor;
use crate::com::{ComGuard, OwnedHandle, to_wide_null};
use crate::engine::{ActionMode, TrayStatus};
use crate::media::{SmtcController, find_render_volumes_for_aumids, probe_render_sessions};

const SINGLE_INSTANCE_MUTEX: &str = r"Local\pause-on-mic-single-instance-v1";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let probe_mode = args.iter().any(|a| a == "--probe");
    let verbose = args.iter().any(|a| a == "--verbose" || a == "-v");
    let version_mode = args.iter().any(|a| a == "--version" || a == "-V");
    let cli_mode = parse_mode_arg(&args);
    let cli_duck_percent = parse_duck_level_arg(&args);

    if probe_mode || verbose || version_mode {
        // SAFETY: Attaching to parent console when invoked from a shell; fails harmlessly if GUI-launched.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }

    if version_mode {
        let _ = writeln!(io::stdout(), "pause-on-mic {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if probe_mode {
        run_probe();
        return;
    }

    let _instance_lock = match acquire_single_instance() {
        SingleInstance::Acquired(handle) => handle,
        SingleInstance::AlreadyRunning => {
            if verbose {
                eprintln!("[pause-on-mic] another instance is already running");
            }
            return;
        }
        SingleInstance::Error(err) => {
            if verbose {
                eprintln!("[pause-on-mic] failed to create single-instance mutex: {err}");
            }
            return;
        }
    };

    tray::reconcile_startup_path();

    let initial_mode = cli_mode.unwrap_or_else(tray::load_saved_mode);
    let initial_duck_percent = cli_duck_percent.unwrap_or_else(tray::load_saved_duck_percent);
    let shared_status = Arc::new(Mutex::new(TrayStatus::Watching { mode: initial_mode }));
    let worker_status = Arc::clone(&shared_status);

    if let Err(err) = tray::run(
        initial_mode,
        initial_duck_percent,
        shared_status,
        move |notifier| {
            engine::spawn_controller(
                initial_mode,
                initial_duck_percent,
                worker_status,
                notifier,
                verbose,
            )
        },
    ) && verbose
    {
        eprintln!("[pause-on-mic] fatal tray error: {err}");
    }
}

fn parse_duck_level_arg(args: &[String]) -> Option<u32> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let raw = if arg == "--duck-level" {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("--duck-level=")
        };
        if let Some(val) = raw
            && let Ok(pct) = val.trim().trim_end_matches('%').parse::<u32>()
        {
            return Some(engine::clamp_duck_percent(pct));
        }
    }
    None
}

fn parse_mode_arg(args: &[String]) -> Option<ActionMode> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--mode"
            && let Some(val) = iter.next()
        {
            return ActionMode::parse(val);
        }
        if let Some(val) = arg.strip_prefix("--mode=") {
            return ActionMode::parse(val);
        }
    }
    None
}

enum SingleInstance {
    Acquired(OwnedHandle),
    AlreadyRunning,
    Error(windows::core::Error),
}

fn acquire_single_instance() -> SingleInstance {
    let name_w = to_wide_null(SINGLE_INSTANCE_MUTEX);
    // SAFETY: Creating a process-wide named mutex; handle is closed cleanly on exit via `OwnedHandle`.
    let handle = match unsafe { CreateMutexW(None, false, PCWSTR(name_w.as_ptr())) } {
        Ok(h) => h,
        Err(err) => return SingleInstance::Error(err),
    };
    let owned = OwnedHandle(handle);
    // SAFETY: Immediately reading `GetLastError` after `CreateMutexW`.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        return SingleInstance::AlreadyRunning;
    }
    SingleInstance::Acquired(owned)
}

fn run_probe() {
    let Ok(_com) = ComGuard::init_mta() else {
        eprintln!("COM MTA initialization failed");
        return;
    };
    // SAFETY: Creating `MMDeviceEnumerator` in an initialized COM MTA apartment.
    let Ok(enumerator) = (unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }) else {
        eprintln!("Failed to create MMDeviceEnumerator");
        return;
    };

    let Ok(monitor) = CaptureMonitor::new(enumerator.clone(), Arc::new(|_| {})) else {
        eprintln!("Failed to initialize CaptureMonitor");
        return;
    };

    let mut out = io::stdout().lock();
    let _ = writeln!(out, "=== Active Capture Devices (eCapture) ===");
    for dev in monitor.probe() {
        let _ = writeln!(out, "- {} [{}]", dev.name, dev.id);
        if dev.sessions.is_empty() {
            let _ = writeln!(out, "    (no sessions)");
        }
        for s in dev.sessions {
            let _ = writeln!(
                out,
                "    pid={} process={} state={} sys={}",
                s.pid, s.process_name, s.state, s.is_system_sounds
            );
        }
    }

    let mut smtc = SmtcController::new();
    let smtc_sessions = smtc.probe();
    let _ = writeln!(out, "\n=== SMTC Media Sessions ===");
    if smtc_sessions.is_empty() {
        let _ = writeln!(out, "(none)");
    }
    for s in &smtc_sessions {
        let matched =
            find_render_volumes_for_aumids(&enumerator, std::slice::from_ref(&s.aumid), false)
                .handles;
        let matched_names: Vec<&str> = matched.iter().map(|m| m.process_name.as_str()).collect();
        let _ = writeln!(
            out,
            "- aumid={} status={} pause={} play={} matched_render={:?}",
            s.aumid, s.status, s.pause_enabled, s.play_enabled, matched_names
        );
    }

    let _ = writeln!(out, "\n=== Active Render Sessions (eRender) ===");
    let render = probe_render_sessions(&enumerator);
    if render.is_empty() {
        let _ = writeln!(out, "(none)");
    }
    for r in render {
        let _ = writeln!(
            out,
            "- [{}] pid={} process={} aumid={:?} state={} vol={:.2} muted={}",
            r.device_name, r.pid, r.process_name, r.process_aumid, r.state, r.volume, r.muted
        );
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use crate::com::extract_exe_from_icon_uri;
    use crate::engine::{
        ActionMode, DEFAULT_DUCK_PERCENT, MicDebounceOutcome, duck_level_for_gain,
        evaluate_debounce, perceptual_gain, step_fade_toward,
    };
    use crate::media::aumid_matches_process;
    use crate::{parse_duck_level_arg, parse_mode_arg};

    #[test]
    fn aumid_matches_unpackaged_win32_apps() {
        assert!(aumid_matches_process(
            "cloudmusic.exe",
            None,
            Some("cloudmusic.exe"),
            None
        ));
        assert!(aumid_matches_process(
            r"C:\Program Files\Spotify\Spotify.exe",
            None,
            Some("spotify.exe"),
            None
        ));
        assert!(!aumid_matches_process(
            "cloudmusic.exe",
            None,
            Some("Discord.exe"),
            None
        ));
    }

    #[test]
    fn aumid_matches_packaged_and_browser_apps() {
        assert!(aumid_matches_process(
            "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App",
            Some("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"),
            Some("AppleMusic.exe"),
            None
        ));
        assert!(aumid_matches_process(
            "MSEdge",
            None,
            Some("msedge.exe"),
            None
        ));
        assert!(aumid_matches_process(
            "Chrome.ABCDEF123456",
            None,
            Some("chrome.exe"),
            None
        ));
        assert!(aumid_matches_process(
            "308046B0AF4A39CB",
            None,
            Some("firefox.exe"),
            Some("firefox.exe")
        ));
    }

    #[test]
    fn icon_uri_extracts_exe_name() {
        assert_eq!(
            extract_exe_from_icon_uri(r#""C:\Program Files\Mozilla Firefox\firefox.exe",0"#),
            Some("firefox.exe".to_owned())
        );
        assert_eq!(
            extract_exe_from_icon_uri("file:///C:/Apps/Zen/zen.exe"),
            Some("zen.exe".to_owned())
        );
        assert_eq!(extract_exe_from_icon_uri(r"C:\icons\app.png"), None);
    }

    #[test]
    fn perceptual_gain_and_duck_level_agree() {
        assert_eq!(perceptual_gain(-0.5), 0.0);
        assert_eq!(perceptual_gain(0.0), 0.0);
        assert!((perceptual_gain(0.25) - 0.125).abs() < 1e-6);
        let default_gain = DEFAULT_DUCK_PERCENT as f32 / 100.0;
        let default_level = duck_level_for_gain(default_gain);
        assert!((perceptual_gain(default_level) - default_gain).abs() < 1e-5);
        assert_eq!(perceptual_gain(1.0), 1.0);
        assert_eq!(perceptual_gain(1.5), 1.0);
    }

    #[test]
    fn fade_steps_and_duck_reversals_stay_bounded() {
        let dur = Duration::from_millis(200);
        let half = step_fade_toward(1.0, 0.0, Duration::from_millis(100), dur);
        assert!((half - 0.5).abs() < 1e-4);

        let reversed = step_fade_toward(half, 1.0, Duration::from_millis(50), dur);
        assert!((reversed - 0.75).abs() < 1e-4);

        let duck_level = duck_level_for_gain(0.20);
        let ducked = step_fade_toward(1.0, duck_level, Duration::from_millis(500), dur);
        assert_eq!(ducked, duck_level);

        let restored = step_fade_toward(duck_level, 1.0, Duration::from_millis(500), dur);
        assert_eq!(restored, 1.0);
    }

    #[test]
    fn debounce_cancels_or_confirms() {
        let t0 = Instant::now();
        let threshold = Duration::from_millis(450);
        assert_eq!(
            evaluate_debounce(t0, t0 + Duration::from_millis(100), threshold, true),
            MicDebounceOutcome::Pending
        );
        assert_eq!(
            evaluate_debounce(t0, t0 + Duration::from_millis(100), threshold, false),
            MicDebounceOutcome::Cancelled
        );
        assert_eq!(
            evaluate_debounce(t0, t0 + Duration::from_millis(450), threshold, true),
            MicDebounceOutcome::Confirmed
        );
    }

    #[test]
    fn action_mode_parses_cli_and_strings() {
        assert_eq!(ActionMode::parse("pause"), Some(ActionMode::Pause));
        assert_eq!(ActionMode::parse("DUCK"), Some(ActionMode::Duck));
        assert_eq!(ActionMode::parse("invalid"), None);
        assert_eq!(
            parse_mode_arg(&["--mode".to_owned(), "duck".to_owned()]),
            Some(ActionMode::Duck)
        );
        assert_eq!(
            parse_mode_arg(&["--mode=pause".to_owned()]),
            Some(ActionMode::Pause)
        );
        assert_eq!(
            parse_duck_level_arg(&["--duck-level".to_owned(), "35".to_owned()]),
            Some(35)
        );
        assert_eq!(
            parse_duck_level_arg(&["--duck-level=2%".to_owned()]),
            Some(5)
        );
        assert_eq!(
            parse_duck_level_arg(&["--duck-level=99".to_owned()]),
            Some(90)
        );
    }
}
