//! Linux platform integration: GStreamer/ALSA audio, MPRIS media controls,
//! ksni system tray, idle inhibition, and WebKitGTK quirks.

pub mod audio;
pub mod idle_inhibit;
pub mod media_controls;
pub mod tray;

pub use audio::{
    audio_capabilities, gapless_supported, list_alsa_devices, AudioCapabilities, AudioDevice,
    AudioPlayer,
};
pub use idle_inhibit::IdleInhibitor;
pub use media_controls::{MediaCommand, MediaControls};

use crate::SoneError;
use std::path::Path;

/// WebKitGTK's DMA-BUF renderer is unreliable on the NVIDIA proprietary
/// driver: GBM buffer allocation fails (blank/corrupt page rendering) and
/// the GStreamer video path tears and stutters (WebKit Bugzilla #261874
/// and #260654, tauri-apps/tauri#9394). This affects BOTH X11 and Wayland
/// — the web process renders surfaceless, so the DMA-BUF renderer is used
/// regardless of session type. Fall back to shared-memory rendering
/// whenever an NVIDIA kernel module is loaded. Pre-set
/// WEBKIT_DISABLE_DMABUF_RENDERER to override.
///
/// TODO: revisit when WebKitGTK resolves the NVIDIA DMA-BUF bug
/// (upstream #262607 is WONTFIX as of 2026).
pub fn startup_env() {
    let already_overridden = std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some();

    if !already_overridden {
        let nvidia_loaded = std::fs::read_to_string("/proc/modules")
            .map(|modules| {
                modules.lines().any(|line| {
                    line.split_whitespace()
                        .next()
                        .map(|name| name == "nvidia" || name.starts_with("nvidia_"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);

        if nvidia_loaded {
            eprintln!(
                "[sone] NVIDIA detected; setting \
                 WEBKIT_DISABLE_DMABUF_RENDERER=1 to avoid WebKitGTK GBM \
                 allocation failure and video corruption. Pre-set the \
                 variable to override."
            );
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }
}

/// Runtime deep-link registration — needed for AppImage/dev builds where no
/// desktop file advertises the scheme.
pub fn register_deep_links(app: &tauri::App) {
    use tauri_plugin_deep_link::DeepLinkExt;
    if let Err(e) = app.deep_link().register_all() {
        log::warn!("Deep link registration failed: {e}");
    }
}

/// System tray icon (ksni — native D-Bus StatusNotifierItem).
pub fn setup_tray(app: &tauri::App) {
    tray::setup(app);
}

/// Pushes the given text to the tray tooltip. Returns false when no tray is
/// available.
pub async fn update_tray_tooltip(app: &tauri::AppHandle, text: String) -> bool {
    use tauri::Manager;
    if let Some(tray_handle) = app.try_state::<tray::TrayHandle>() {
        tray_handle.inner().update_tooltip(text).await;
        return true;
    }
    false
}

/// WebKitGTK rendering settings for the main window.
pub fn tune_main_webview(window: &tauri::WebviewWindow) {
    use webkit2gtk::{SettingsExt, WebViewExt};
    window
        .with_webview(|webview| {
            let wv = webview.inner();
            if let Some(settings) = wv.settings() {
                // Use OnDemand (default) — Always can cause severe lag
                // on dual-GPU systems (NVIDIA + iGPU) with WebKitGTK
                settings.set_hardware_acceleration_policy(
                    webkit2gtk::HardwareAccelerationPolicy::OnDemand,
                );
                settings.set_enable_webgl(true);
                settings.set_enable_smooth_scrolling(true);
            }
        })
        .ok();
}

/// Deny all WebKit permission prompts (camera/mic/geolocation/notifications).
/// Tidal's Turnstile human-check can request the camera; login works fine
/// without it.
pub fn deny_webview_permission_prompts(window: &tauri::WebviewWindow) {
    use webkit2gtk::{PermissionRequestExt, WebViewExt};
    let _ = window.with_webview(|webview| {
        let wv: webkit2gtk::WebView = webview.inner();
        wv.connect_permission_request(|_wv, request| {
            request.deny();
            true
        });
    });
}

/// Re-apply the miniplayer's GTK shadow width whenever it regains focus.
pub fn on_window_focused(window: &tauri::Window) {
    use tauri::Manager;
    if window.label() == "miniplayer" {
        if let Some(ww) = window.app_handle().get_webview_window("miniplayer") {
            let _ = ww.with_webview(|webview| {
                use gtk::prelude::WidgetExt;
                let wv: webkit2gtk::WebView = webview.inner();
                if let Some(toplevel) = wv.toplevel() {
                    if let Some(gdk_win) = toplevel.window() {
                        gdk_win.set_shadow_width(12, 12, 12, 12);
                    }
                }
            });
        }
    }
}

/// DASH playback URI: GStreamer's dashdemux consumes the MPD manifest
/// directly, so pass it through as a data: URI. Returns `(uri, is_dash)`.
pub fn dash_play_uri(
    _cache_dir: &Path,
    _track_id: u64,
    manifest: &str,
    _manifest_mime_type: Option<&str>,
    _extracted_url: &str,
) -> Result<(String, bool), SoneError> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(manifest.as_bytes());
    Ok((format!("data:application/dash+xml;base64,{}", b64), true))
}
