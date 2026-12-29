#![cfg_attr(not(test), windows_subsystem = "windows")]

mod capture;
mod com;
mod engine;
mod media;
mod tray;

use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::Media::Audio::{IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::PCWSTR;

use crate::capture::CaptureMonitor;
use crate::com::{ComGuard, OwnedHandle, to_wide_null};
use crate::engine::{ActionMode, TrayStatus};
use crate::media::{SmtcController, find_render_volumes_for_aumids, probe_render_sessions};

const SINGLE_INSTANCE_MUTEX: &str = r"Local\pause-on-mic-single-instance-v1";

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOptions {
    help: bool,
    version: bool,
    probe: bool,
    verbose: bool,
    mode: Option<ActionMode>,
    duck_percent: Option<u32>,
}

fn parse_cli_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => opts.help = true,
            "--version" | "-V" => opts.version = true,
            "--probe" => opts.probe = true,
            "--verbose" | "-v" => opts.verbose = true,
            "--mode" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --mode (expected pause|duck)".to_owned())?;
                opts.mode = Some(ActionMode::parse(val).ok_or_else(|| {
                    format!("invalid --mode value '{val}' (expected pause|duck)")
                })?);
            }
            "--duck-level" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --duck-level (expected 5-90)".to_owned())?;
                opts.duck_percent = Some(parse_duck_value(val)?);
            }
            _ => {
                if let Some(val) = arg.strip_prefix("--mode=") {
                    opts.mode = Some(ActionMode::parse(val).ok_or_else(|| {
                        format!("invalid --mode value '{val}' (expected pause|duck)")
                    })?);
                } else if let Some(val) = arg.strip_prefix("--duck-level=") {
                    opts.duck_percent = Some(parse_duck_value(val)?);
                } else {
                    return Err(format!("unknown flag '{arg}' (try --help)"));
                }
            }
        }
    }
    Ok(opts)
}

fn parse_duck_value(raw: &str) -> Result<u32, String> {
    raw.trim()
        .trim_end_matches('%')
        .parse::<u32>()
        .map(engine::clamp_duck_percent)
        .map_err(|_| format!("invalid --duck-level value '{raw}' (expected 5-90)"))
}

fn print_usage(out: &mut impl Write) {
    let _ = writeln!(
        out,
        "pause-on-mic {}\n\
         Usage: pause-on-mic [OPTIONS]\n\n\
         Options:\n  \
           --mode <pause|duck>    Override saved mode for this run\n  \
           --duck-level <5-90>    Override Duck volume percentage for this run\n  \
           --probe                Print active capture, SMTC, and render sessions, then exit\n  \
           -v, --verbose          Log timestamped state transitions to the attached console\n  \
           -V, --version          Print version and exit\n  \
           -h, --help             Print this help and exit",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() {
    // Restrict DLL loading to System32 so running the portable binary from Downloads or another
    // untrusted directory cannot hijack system DLLs like `uxtheme.dll`.
    // SAFETY: Process-wide loader hardening before any optional DLL or COM object is loaded.
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_cli_args(&args) {
        Ok(o) => o,
        Err(err) => {
            // SAFETY: Attaching to parent console when invoked from a shell; fails harmlessly if GUI-launched.
            let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
            let _ = writeln!(io::stderr(), "pause-on-mic: {err}");
            std::process::exit(2);
        }
    };

    if opts.help || opts.probe || opts.verbose || opts.version {
        // SAFETY: Attaching to parent console when invoked from a shell; fails harmlessly if GUI-launched.
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }

    if opts.help {
        print_usage(&mut io::stdout());
        return;
    }

    if opts.version {
        let _ = writeln!(io::stdout(), "pause-on-mic {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if opts.probe {
        run_probe();
        return;
    }

    let _instance_lock = match acquire_single_instance() {
        SingleInstance::Acquired(handle) => handle,
        SingleInstance::AlreadyRunning => {
            if opts.verbose {
                eprintln!("[pause-on-mic] another instance is already running");
            }
            return;
        }
        SingleInstance::Error(err) => {
            if opts.verbose {
                eprintln!("[pause-on-mic] failed to create single-instance mutex: {err}");
            }
            return;
        }
    };

    tray::reconcile_startup_path();

    let initial_mode = opts.mode.unwrap_or_else(tray::load_saved_mode);
    let initial_duck_percent = opts
        .duck_percent
        .unwrap_or_else(tray::load_saved_duck_percent);
    let shared_status = Arc::new(Mutex::new(TrayStatus::Watching { mode: initial_mode }));
    let worker_status = Arc::clone(&shared_status);
    let verbose = opts.verbose;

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

    let mut smtc = SmtcController::new(Arc::new(AtomicBool::new(false)));
    let smtc_sessions = smtc.probe();
    let empty_pids = HashSet::new();
    let empty_exes = HashSet::new();
    let _ = writeln!(out, "\n=== SMTC Media Sessions ===");
    if smtc_sessions.is_empty() {
        let _ = writeln!(out, "(none)");
    }
    for s in &smtc_sessions {
        let matched = find_render_volumes_for_aumids(
            &enumerator,
            std::slice::from_ref(&s.aumid),
            false,
            &empty_pids,
            &empty_exes,
            false,
        )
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
    use crate::{CliOptions, parse_cli_args};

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
    fn aumid_matches_packaged_browser_and_reverse_dns_apps() {
        assert!(aumid_matches_process(
            "AppleInc.AppleMusicWin_nzyj5cx40ttqa!App",
            Some("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"),
            Some("AppleMusic.exe"),
            None
        ));
        // Mismatched packaged identities must not fall through to generic `!App` or exe heuristics.
        assert!(!aumid_matches_process(
            "OtherVendor.Player_abc123!App",
            Some("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App"),
            Some("app.exe"),
            None
        ));
        assert!(!aumid_matches_process(
            "OtherVendor.Player_abc123!App",
            None,
            Some("app.exe"),
            None
        ));
        // 3-letter packaged exes like VLC / MPV / Zen match family segments.
        assert!(aumid_matches_process(
            "VideoLAN.VLC_12345!App",
            None,
            Some("vlc.exe"),
            None
        ));
        // Reverse-DNS Squirrel / Electron AUMIDs.
        assert!(aumid_matches_process(
            "com.squirrel.TIDAL.TIDAL",
            None,
            Some("TIDAL.exe"),
            None
        ));
        assert!(aumid_matches_process(
            "com.github.th-ch.youtube-music",
            None,
            Some("YouTube Music.exe"),
            None
        ));
        assert!(aumid_matches_process(
            "sh.cider.cider",
            None,
            Some("Cider.exe"),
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
    fn cli_args_parse_last_wins_help_and_reject_invalid() {
        assert_eq!(ActionMode::parse("pause"), Some(ActionMode::Pause));
        assert_eq!(ActionMode::parse("DUCK"), Some(ActionMode::Duck));
        assert_eq!(ActionMode::parse("invalid"), None);

        let parsed = parse_cli_args(&[
            "--mode".to_owned(),
            "pause".to_owned(),
            "--mode=duck".to_owned(),
            "--duck-level".to_owned(),
            "35".to_owned(),
            "--duck-level=2%".to_owned(),
            "-v".to_owned(),
        ])
        .unwrap();
        assert_eq!(
            parsed,
            CliOptions {
                verbose: true,
                mode: Some(ActionMode::Duck),
                duck_percent: Some(5),
                ..CliOptions::default()
            }
        );

        let clamped_high = parse_cli_args(&["--duck-level=99".to_owned()]).unwrap();
        assert_eq!(clamped_high.duck_percent, Some(90));

        let help = parse_cli_args(&["-h".to_owned()]).unwrap();
        assert!(help.help);

        assert!(parse_cli_args(&["--mode".to_owned(), "bad".to_owned()]).is_err());
        assert!(parse_cli_args(&["--unknown".to_owned()]).is_err());
    }
}
