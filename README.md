# <img src="assets/app.png" width="64" height="64" align="absmiddle" alt=""> pause-on-mic

Windows tray utility for pausing or ducking media while a mic is active.

## Features

- Pause (default): pauses playing media via SMTC and resumes only what it paused.
- Duck: fades media volume down and back up afterward. If the same app is using the mic, it pauses instead so call audio isn't lowered.
- Watches WASAPI capture streams directly, so Electron/Chromium apps and non-default microphones work too.

## Install

Download from [Releases](https://github.com/eepytofu/pause-on-mic/releases) and run it. Click the tray icon to switch modes, pick a duck volume, or enable "Start with Windows".

## CLI flags

- `--mode <pause|duck>`: override the saved mode for this run
- `--duck-level <5-90>`: override duck volume percentage for this run
- `--probe`: print active capture, SMTC, and render sessions, then exit
- `-v, --verbose`: log state transitions to the attached console
- `-V, --version`: print version and exit
- `-h, --help`: print help and exit

## Build from source

Requires stable Rust with the MSVC toolchain:

```powershell
git clone https://github.com/eepytofu/pause-on-mic.git
cd pause-on-mic
cargo build --release
```

The binary is built at `target\release\pause-on-mic.exe`.

## License

[MIT](LICENSE)
