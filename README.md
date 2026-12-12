<div align="center">
  <img src="docs/screenshots/app-icon.png" alt="Autopause app icon" width="96" height="96" />
  <h1>Autopause</h1>
  <p>
    <strong>Automatic audio fade and pause when your Mac microphone turns on.</strong><br />
    Built in Rust with <a href="https://gpui-kit.com">GPUI Kit</a> for macOS 14.2+.
  </p>
  <p>
    <img src="https://img.shields.io/badge/macOS-14.2%2B-1C2426?style=flat-square" alt="macOS 14.2+" />
    <img src="https://img.shields.io/badge/Rust-2024-0F9E90?style=flat-square" alt="Rust" />
    <img src="https://img.shields.io/badge/UI-GPUI%20Kit-222B2D?style=flat-square" alt="GPUI Kit" />
    <img src="https://img.shields.io/badge/License-MIT-586969?style=flat-square" alt="MIT License" />
  </p>
</div>

<p align="center">
  <img src="docs/screenshots/hero-showcase.png" alt="Autopause popover showing Listening, Muted for mic, and Restoring states" width="100%" />
</p>

## Why Autopause

Using a microphone button in ChatGPT, a browser, or macOS Dictation on Bluetooth headphones (such as Sony WH-1000XM4/XM5 or AirPods) switches the headset from stereo A2DP to hands-free HFP, turning background music tinny and distracting. Autopause watches macOS CoreAudio process state **without opening the microphone**, smoothly fades or pauses your audio while the mic is active, and restores it cleanly after a configurable delay once your headphones switch back to stereo.

- **Zero microphone permission** — monitors CoreAudio process input flags (`kAudioHardwarePropertyProcessObjectList` / `kAudioProcessPropertyIsRunningInput`) passively. Because no input stream is ever opened, monitoring never triggers Bluetooth HFP downgrade.
- **Two modes**:
  - **Mute** (default) — smoothly fades your Mac's output volume to silence and fades back to your original level. Works with every audio source (browsers, Spotify, Apple Music, games, podcasts). Uses a curved perceptual fade (`0–1500 ms`, `0` = instant), handles Bluetooth A2DP ↔ HFP profile transitions without losing your original volume, preserves stereo L/R balance, and falls back to hardware mute on fixed-volume devices.
  - **Pause** — pauses Apple Music and Spotify via Apple Events (without launching closed apps) plus a `MediaRemote.framework` fallback for browser / Now Playing sessions, and resumes only what Autopause itself paused.
- **Bluetooth-friendly restore delay** — waits `0–5.0 s` (default `2.0 s`) after the microphone closes before fading audio back in, so Bluetooth headphones finish returning to high-quality A2DP first. Using the mic again during the delay stays muted without re-triggering.
- **Per-app trigger filter** — trigger on **Any app** or restrict to **Only selected** apps (for example, ChatGPT, Google Chrome, or Apple Dictation) so meetings like Zoom never mute everyone's voice.
- **Clear live status** — shows the exact triggering app when identified (e.g. `Muted for ChatGPT`), or `Muted for mic` / `Paused for mic` when triggered from an unidentified source.
- **Menu-bar native** — runs as a lightweight `LSUIElement` accessory app (no Dock icon, no Cmd+Tab clutter). Left-click the mic icon for the popover; right-click for quick toggle, mode switch, Launch at Login, and Quit.

---

## Screenshots

### Per-App Filter

Use the mic once in any app and it appears automatically in **Only selected**. Apps currently using the microphone show an amber indicator dot — unselected apps (like Zoom below) leave your audio untouched.

<p align="center">
  <img src="docs/screenshots/popover-selected-dark.png" alt="Autopause per-app trigger filter with ChatGPT, Apple Dictation, and Google Chrome selected and Zoom live but unselected" width="320" />
</p>

### Light Appearance

Follows macOS Light and Dark appearance automatically.

<p align="center">
  <img src="docs/screenshots/light-showcase.png" alt="Autopause Light appearance in Listening and Muted for mic states" width="680" />
</p>

---

## Install

### From DMG (recommended)

1. Download **`Autopause-0.1.0.dmg`** from [GitHub Releases](https://github.com/1905/autopause/releases/latest) (Apple Silicon / `arm64`, macOS 14.2+).
2. Open the DMG and drag **Autopause.app** into **Applications**.
3. On first launch, prebuilt releases are ad-hoc signed (not Apple-notarized), so if macOS Gatekeeper warns that the app is from an unidentified developer, either right-click **Autopause.app** → **Open**, or run `xattr -cr /Applications/Autopause.app` and launch normally. A microphone icon appears in the macOS menu bar.
4. *(Optional)* Enable **Launch at login** from the popover footer or right-click menu.

<p align="center">
  <img src="docs/screenshots/dmg-installer.png" alt="Autopause macOS DMG installer window" width="600" />
</p>

> **Tip for Bluetooth headphones:** Start in **Mute** mode with a **200–300 ms** fade (or **0 ms / Instant** if you want degraded audio cut immediately) and a **2.0 s** restore delay. Switch **Trigger** to **Only selected** after using your mic once so calls in Zoom or Meet aren't muted.

### Build from Source

Requires macOS 14.2+, Rust (`cargo`), and `rsvg-convert` (`brew install librsvg`) for bundling the icon and DMG.

```sh
# Run directly in release mode
cargo run --release

# Build signed Autopause.app in dist/Autopause.app
./scripts/bundle-app.sh

# Build styled macOS installer DMG in dist/Autopause-0.1.0.dmg
./scripts/build-dmg.sh

# Optional: Developer ID signing + Apple notarization for Gatekeeper-verified distribution
CODESIGN_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
NOTARY_PROFILE="notarytool-profile" \
  ./scripts/build-dmg.sh
```

---

## Behaviour & State Machine

`Idle → Pending (50 ms debounce) → Active → Grace (restore delay) → Idle`

- **Blip filter:** Microphone spikes shorter than 50 ms are ignored.
- **Pre-duck volume capture:** Output volume is sampled while idle so Bluetooth A2DP → HFP profile volume jumps don't corrupt the restored A2DP level.
- **Manual override awareness:** If your Mac was already muted before dictation, Autopause leaves it silent on restore. Adjusting volume manually while settled in a duck adopts your chosen level instead of overwriting it.
- **Clean exit:** Disabling monitoring or quitting while ducked restores your audio immediately.
- **Settings file:** Stored at `~/Library/Application Support/Autopause/config.json`.

## Permissions & Privacy

Autopause records nothing, opens no audio streams, and makes zero network requests.

| Feature | macOS Prompt |
| --- | --- |
| Microphone detection | None — passive CoreAudio query only |
| Mute mode (volume fade) | None |
| Pause mode (Apple Music / Spotify) | Automation permission on first pause of each app |
| Pause mode (browsers via MediaRemote) | None (gracefully skipped if symbols are unavailable) |
| Launch at login | Writes `~/Library/LaunchAgents/com.local.autopause.plist` |

## Development

```sh
# Run unit tests
cargo test

# Preview any popover state without touching system audio or saved config
cargo run -- --demo listening --appearance dark
cargo run -- --demo ducking --appearance dark
cargo run -- --demo restoring --appearance dark
cargo run -- --demo selected --appearance dark
cargo run -- --demo listening --appearance light

# Render real Metal screenshots of demo states (no Screen Recording permission needed)
cargo run --features screenshot -- --demo ducking --appearance dark --screenshot out.png
```

## License

MIT — see [LICENSE](LICENSE).
