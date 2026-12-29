# <img src="assets/app.png" width="64" height="64" align="absmiddle" alt=""> pause-on-mic

Tiny Windows system-tray utility that pauses or ducks playing media whenever any microphone is active, then restores it when recording stops.

## Why

Windows privacy-registry tools miss apps (especially Electron/Chromium apps) that open a WASAPI capture stream without updating `ConsentStore\microphone`, or that record on a non-default microphone. `pause-on-mic` watches all active WASAPI `eCapture` endpoints directly through COM notifications with zero background polling when idle.

## Modes

- **Pause** (default): pauses playing media via Windows SMTC and resumes only what it paused when the mic closes.
- **Duck**: lowers playing media while a mic is active (10%, 20%, 35%, or 50% from the tray menu) and fades it back up when recording stops. If the playing media shares a browser or app process with the active mic, pauses that media session instead so call audio stays at full volume.

## Non-goals

- Does not pause music when another playback app, voice note, or browser tab starts playing (only reacts to active microphone capture).
- Does not modify microphone gain, mute the mic, or process/route audio.
- Does not install a background service or make network requests.

## Install

Download `pause-on-mic-x64.exe` from [Releases](https://github.com/eepytofu/pause-on-mic/releases) and run it from wherever you want to keep it. Toggle **Start with Windows** in the tray menu if you want it at login.

`pause-on-mic-arm64.exe` is also built in CI for Windows on ARM64, though it hasn't been tested on ARM64 hardware yet.

## CLI flags

- `--mode pause|duck`: override the saved mode for this run.
- `--duck-level <5-90>`: override the Duck volume percentage for this run.
- `--probe`: print active capture devices, SMTC media sessions, and matched render sessions, then exit.
- `--verbose`: log timestamped state transitions to the attached console.
- `--version`: print version and exit.
- `--help`: print CLI usage and exit.

## Build from source

Requires Rust 1.88+ with the MSVC toolchain on Windows:

```powershell
cargo build --release
```

The binary is output at `target\release\pause-on-mic.exe`.

## License

[MIT](LICENSE)
