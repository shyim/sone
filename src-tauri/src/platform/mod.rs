//! Platform integration layer.
//!
//! All OS-specific code lives under this module. `platform::linux` and
//! `platform::macos` export the same surface; the right one is selected at
//! compile time and re-exported flatly as `crate::platform::*`. Shared code
//! must not use `#[cfg(target_os = ...)]` — when something needs to differ
//! per OS, add a hook here and implement it in both submodules.
//!
//! Each platform module provides:
//!
//! - **Audio**: `AudioPlayer`, `AudioDevice`, `AudioCapabilities`,
//!   `audio_capabilities()`, `gapless_supported()`, `list_alsa_devices()`.
//!   GStreamer (with ALSA exclusive/bit-perfect modes) on Linux;
//!   AVFoundation on macOS.
//! - **Media controls**: `MediaControls` / `MediaCommand` — system
//!   now-playing metadata and remote commands (MPRIS over D-Bus on Linux;
//!   MPNowPlayingInfoCenter / MPRemoteCommandCenter on macOS). Both emit the
//!   same `tray:`/`mpris:` events to the frontend.
//! - **Idle inhibition**: `IdleInhibitor` — keeps the screen awake while the
//!   maximized player is visible (D-Bus/Wayland/X11 screensaver inhibitors on
//!   Linux; an IOKit display-sleep assertion on macOS). System sleep during
//!   playback needs no handling on macOS — coreaudiod already asserts it.
//! - **Glue hooks** called from shared code:
//!   - `startup_env()` — process-env quirks applied before Tauri starts.
//!   - `register_deep_links()` — runtime deep-link registration.
//!   - `setup_tray()` — system tray icon.
//!   - `update_tray_tooltip()` — returns whether a tray consumed the text.
//!   - `tune_main_webview()` — per-OS webview settings for the main window.
//!   - `deny_webview_permission_prompts()` — silence camera/mic/geolocation
//!     prompts in the login webview.
//!   - `on_window_focused()` — focus-time window workarounds.
//!   - `dash_play_uri()` — turn a DASH manifest into a URI the audio backend
//!     can play (data: URI for GStreamer; local HLS bridge for AVFoundation).

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("SONE native platform support currently covers Linux and macOS only");

// DASH→HLS conversion is pure manifest/HTTP logic consumed only by the macOS
// audio path, but it compiles everywhere so its tests run on any dev machine.
pub mod dash_hls;
