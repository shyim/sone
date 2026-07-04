//! macOS platform integration: AVFoundation audio, MPRemoteCommandCenter /
//! MPNowPlayingInfoCenter media controls, and the DASH→HLS bridge.

pub mod audio;
pub mod idle_inhibit;
pub mod media_controls;

pub use audio::{
    audio_capabilities, gapless_supported, list_alsa_devices, AudioCapabilities, AudioDevice,
    AudioPlayer,
};
pub use idle_inhibit::IdleInhibitor;
pub use media_controls::{MediaCommand, MediaControls};

use crate::SoneError;
use std::path::Path;

/// No process-env quirks needed on macOS.
pub fn startup_env() {}

/// Deep links register through the app bundle's Info.plist; nothing to do at
/// runtime.
pub fn register_deep_links(_app: &tauri::App) {}

/// No system tray — the macOS media surface is the Now Playing widget
/// (see `media_controls`).
pub fn setup_tray(_app: &tauri::App) {}

/// No tray, no tooltip.
pub async fn update_tray_tooltip(_app: &tauri::AppHandle, _text: String) -> bool {
    false
}

/// WKWebView needs no tuning.
pub fn tune_main_webview(_window: &tauri::WebviewWindow) {}

/// WKWebView does not surface permission prompts through Tauri; nothing to
/// deny here.
pub fn deny_webview_permission_prompts(_window: &tauri::WebviewWindow) {}

/// No focus-time workarounds needed.
pub fn on_window_focused(_window: &tauri::Window) {}

/// DASH playback URI for AVFoundation, which cannot consume MPD manifests:
/// use the direct media URL when the manifest yields one, otherwise convert
/// the manifest to a local HLS playlist served over loopback HTTP.
/// Returns `(uri, is_dash)`; always `is_dash = false` since the audio
/// backend never sees DASH on macOS.
pub fn dash_play_uri(
    cache_dir: &Path,
    track_id: u64,
    manifest: &str,
    manifest_mime_type: Option<&str>,
    extracted_url: &str,
) -> Result<(String, bool), SoneError> {
    if extracted_url.is_empty() {
        let bridge =
            crate::platform::dash_hls::write_hls_playlist(cache_dir, track_id, manifest).map_err(
                |e| {
                    log::debug!(
                        "[dash_play_uri]: macOS DASH-to-HLS bridge failed; track_id={}, manifest_mime_type={:?}, manifest_len={}, error={}",
                        track_id,
                        manifest_mime_type,
                        manifest.len(),
                        e.log_safe()
                    );
                    SoneError::Audio(format!(
                        "macOS AVFoundation could not bridge DASH manifest to HLS: {}",
                        e.log_safe()
                    ))
                },
            )?;
        log::debug!(
            "[dash_play_uri]: macOS using DASH-to-HLS bridge for AVFoundation; track_id={}, manifest_mime_type={:?}, manifest_len={}, segments={}, target_duration={}, playlist={}",
            track_id,
            manifest_mime_type,
            manifest.len(),
            bridge.segment_count,
            bridge.target_duration,
            bridge.playlist_path.display()
        );
        Ok((bridge.uri, false))
    } else {
        log::debug!(
            "[dash_play_uri]: macOS using extracted DASH media URL for AVFoundation; track_id={}, manifest_mime_type={:?}, manifest_len={}",
            track_id,
            manifest_mime_type,
            manifest.len()
        );
        Ok((extracted_url.to_string(), false))
    }
}
