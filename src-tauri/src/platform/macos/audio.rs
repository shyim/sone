use crate::signal_path::SignalPathTracker;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{ClassType, MainThreadMarker, Message};
use objc2_av_foundation::{
    AVPlayerActionAtItemEnd, AVPlayerItem, AVPlayerItemDidPlayToEndTimeNotification, AVQueuePlayer,
};
use objc2_core_media::CMTime;
use objc2_foundation::{NSArray, NSNotification, NSNotificationCenter, NSString, NSURL};
use serde::Serialize;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::{mpsc, Arc, Mutex};
use tauri::Emitter;

#[derive(Debug, Clone, Serialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioCapabilities {
    pub backend: String,
    pub native_playback: bool,
    pub exclusive_mode: bool,
    pub bit_perfect: bool,
    pub gapless: bool,
    pub device_selection: bool,
}

struct ObjcHandle<T> {
    ptr: usize,
    _marker: PhantomData<*mut T>,
}

impl<T> Clone for ObjcHandle<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ObjcHandle<T> {}

unsafe impl<T> Send for ObjcHandle<T> {}
unsafe impl<T> Sync for ObjcHandle<T> {}

impl<T: Message> ObjcHandle<T> {
    fn from_retained(value: Retained<T>) -> Self {
        Self {
            ptr: Retained::into_raw(value) as usize,
            _marker: PhantomData,
        }
    }
}

impl<T> ObjcHandle<T> {
    unsafe fn as_ref(&self) -> &T {
        &*(self.ptr as *const T)
    }
}

struct NextTrack {
    item_ptr: usize,
    uri: String,
    norm_gain: f64,
    track_id: u64,
    qid: String,
    replay_gain: f64,
    peak_amplitude: f64,
}

struct MacAudioState {
    player: Option<ObjcHandle<AVQueuePlayer>>,
    current_item_ptr: Option<usize>,
    current_uri: Option<String>,
    next: Option<NextTrack>,
    has_uri: bool,
    eos: bool,
    gapless: bool,
    volume: f32,
    norm_gain: f64,
    observer_installed: bool,
}

impl Default for MacAudioState {
    fn default() -> Self {
        Self {
            player: None,
            current_item_ptr: None,
            current_uri: None,
            next: None,
            has_uri: false,
            eos: true,
            gapless: true,
            volume: 1.0,
            norm_gain: 1.0,
            observer_installed: false,
        }
    }
}

#[derive(Clone)]
pub struct AudioPlayer {
    app_handle: tauri::AppHandle,
    signal_path: Arc<SignalPathTracker>,
    state: Arc<Mutex<MacAudioState>>,
}

impl AudioPlayer {
    pub fn new(app_handle: tauri::AppHandle, signal_path: Arc<SignalPathTracker>) -> Self {
        signal_path.set_backend("AVFoundation", None);
        signal_path.set_audio_modes(false, false);
        Self {
            app_handle,
            signal_path,
            state: Arc::new(Mutex::new(MacAudioState::default())),
        }
    }

    fn on_main<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut MacAudioState) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        if MainThreadMarker::new().is_some() {
            let mut state = self.state.lock().map_err(|_| "audio state lock poisoned")?;
            return f(&mut state);
        }

        let state = Arc::clone(&self.state);
        let (tx, rx) = mpsc::channel();
        self.app_handle
            .run_on_main_thread(move || {
                let result = match state.lock() {
                    Ok(mut state) => f(&mut state),
                    Err(_) => Err("audio state lock poisoned".into()),
                };
                let _ = tx.send(result);
            })
            .map_err(|e| format!("failed to schedule audio command on main thread: {e}"))?;
        rx.recv()
            .map_err(|_| "audio main-thread command failed".to_string())?
    }

    pub fn play_url(&self, uri: &str) -> Result<(), String> {
        let uri = uri.to_string();
        let app_handle = self.app_handle.clone();
        let signal_path = Arc::clone(&self.signal_path);
        let shared_state = Arc::clone(&self.state);
        self.on_main(move |state| {
            let mtm = main_thread_marker()?;
            if uri.starts_with("data:application/dash+xml") {
                return Err("macOS AVFoundation playback requires a direct stream URL".into());
            }

            let player = ensure_player(state, mtm, &app_handle, &signal_path, &shared_state)?;
            let item = player_item_for_uri(&uri, mtm)?;
            let item_ptr = Retained::as_ptr(&item) as usize;

            unsafe {
                let player = player.as_ref();
                player.removeAllItems();
                player.insertItem_afterItem(&item, None);
                player.as_super().setVolume(combined_volume(state));
                player.as_super().play();
            }

            state.current_item_ptr = Some(item_ptr);
            state.current_uri = Some(uri);
            state.next = None;
            state.has_uri = true;
            state.eos = false;

            signal_path.reset_for_track();
            signal_path.set_backend("AVFoundation", None);
            signal_path.set_audio_modes(false, false);
            signal_path.set_user_volume(state.volume);
            signal_path.set_norm_gain_factor(state.norm_gain as f32);
            Ok(())
        })
    }

    pub fn pause(&self) -> Result<(), String> {
        self.on_main(|state| {
            if let Some(player) = state.player {
                unsafe { player.as_ref().as_super().pause() };
            }
            Ok(())
        })
    }

    pub fn resume(&self) -> Result<(), String> {
        self.on_main(|state| {
            if let Some(player) = state.player {
                unsafe { player.as_ref().as_super().play() };
            }
            Ok(())
        })
    }

    pub fn stop(&self) -> Result<(), String> {
        let signal_path = Arc::clone(&self.signal_path);
        self.on_main(move |state| {
            if let Some(player) = state.player {
                unsafe {
                    let player = player.as_ref();
                    player.as_super().pause();
                    player.removeAllItems();
                }
            }
            state.current_item_ptr = None;
            state.current_uri = None;
            state.next = None;
            state.has_uri = false;
            state.eos = true;
            signal_path.reset_for_track();
            signal_path.set_backend("AVFoundation", None);
            signal_path.set_audio_modes(false, false);
            Ok(())
        })
    }

    pub fn set_volume(&self, level: f32) -> Result<(), String> {
        let signal_path = Arc::clone(&self.signal_path);
        self.on_main(move |state| {
            state.volume = level.clamp(0.0, 1.0);
            if let Some(player) = state.player {
                unsafe { player.as_ref().as_super().setVolume(combined_volume(state)) };
            }
            signal_path.set_user_volume(state.volume);
            Ok(())
        })
    }

    pub fn set_normalization_gain(&self, gain: f64) -> Result<(), String> {
        let signal_path = Arc::clone(&self.signal_path);
        self.on_main(move |state| {
            state.norm_gain = if gain.is_finite() && gain > 0.0 {
                gain
            } else {
                1.0
            };
            if let Some(player) = state.player {
                unsafe { player.as_ref().as_super().setVolume(combined_volume(state)) };
            }
            signal_path.set_norm_gain_factor(state.norm_gain as f32);
            Ok(())
        })
    }

    pub fn seek(&self, position_secs: f32) -> Result<(), String> {
        self.on_main(move |state| {
            if let Some(player) = state.player {
                let time = unsafe { CMTime::with_seconds(position_secs.max(0.0) as f64, 600) };
                unsafe { player.as_ref().as_super().seekToTime(time) };
                state.eos = false;
            }
            Ok(())
        })
    }

    pub fn get_position(&self) -> Result<f32, String> {
        self.on_main(|state| {
            if let Some(player) = state.player {
                let seconds = unsafe { player.as_ref().as_super().currentTime().seconds() };
                return Ok(if seconds.is_finite() {
                    seconds.max(0.0) as f32
                } else {
                    0.0
                });
            }
            Ok(0.0)
        })
    }

    pub fn is_finished(&self) -> Result<bool, String> {
        self.on_main(|state| Ok(state.eos || !state.has_uri))
    }

    pub fn set_exclusive_mode(&self, enabled: bool, _device: Option<String>) -> Result<(), String> {
        if enabled {
            Err("exclusive output is not supported by the macOS AVFoundation backend".into())
        } else {
            self.signal_path.set_audio_modes(false, false);
            Ok(())
        }
    }

    pub fn set_bit_perfect(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            Err("bit-perfect output is not supported by the macOS AVFoundation backend".into())
        } else {
            self.signal_path.set_audio_modes(false, false);
            Ok(())
        }
    }

    pub fn set_gapless(&self, enabled: bool) -> Result<(), String> {
        self.on_main(move |state| {
            state.gapless = enabled;
            if !enabled {
                clear_queued_items(state)?;
                state.next = None;
            }
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_next_track(
        &self,
        uri: String,
        norm_gain: f64,
        track_id: u64,
        qid: String,
        replay_gain: f64,
        peak_amplitude: f64,
        is_dash: bool,
    ) -> Result<(), String> {
        self.on_main(move |state| {
            if !state.gapless || !state.has_uri {
                return Ok(());
            }
            if is_dash || uri.starts_with("data:application/dash+xml") {
                return Err(
                    "macOS AVFoundation gapless playback requires a direct stream URL".into(),
                );
            }

            let mtm = main_thread_marker()?;
            let Some(player) = state.player else {
                return Ok(());
            };
            clear_queued_items(state)?;
            let item = player_item_for_uri(&uri, mtm)?;
            let item_ptr = Retained::as_ptr(&item) as usize;
            unsafe {
                let player = player.as_ref();
                let after_item = player.as_super().currentItem();
                if !player.canInsertItem_afterItem(&item, after_item.as_deref()) {
                    return Err("AVFoundation rejected the queued track".into());
                }
                player.insertItem_afterItem(&item, after_item.as_deref());
            }
            state.next = Some(NextTrack {
                item_ptr,
                uri,
                norm_gain,
                track_id,
                qid,
                replay_gain,
                peak_amplitude,
            });
            Ok(())
        })
    }

    pub fn clear_next_track(&self) -> Result<(), String> {
        self.on_main(|state| {
            clear_queued_items(state)?;
            state.next = None;
            Ok(())
        })
    }

    pub fn list_devices(&self) -> Result<Vec<AudioDevice>, String> {
        Ok(Vec::new())
    }

    pub fn snapshot_decoded_caps(&self) -> Option<crate::pipeline_probe::PadCaps> {
        None
    }

    pub fn snapshot_output_caps(&self) -> Option<crate::pipeline_probe::PadCaps> {
        None
    }

    pub fn exclusive_device(&self) -> Option<String> {
        None
    }
}

fn ensure_player(
    state: &mut MacAudioState,
    mtm: MainThreadMarker,
    app_handle: &tauri::AppHandle,
    signal_path: &Arc<SignalPathTracker>,
    shared_state: &Arc<Mutex<MacAudioState>>,
) -> Result<ObjcHandle<AVQueuePlayer>, String> {
    if let Some(player) = state.player {
        return Ok(player);
    }

    let player = unsafe { AVQueuePlayer::new(mtm) };
    unsafe {
        player
            .as_super()
            .setActionAtItemEnd(AVPlayerActionAtItemEnd::Advance);
    }
    let handle = ObjcHandle::from_retained(player);
    state.player = Some(handle);

    if !state.observer_installed {
        install_end_observer(
            app_handle.clone(),
            Arc::clone(signal_path),
            Arc::clone(shared_state),
        );
        state.observer_installed = true;
    }

    Ok(handle)
}

fn install_end_observer(
    app_handle: tauri::AppHandle,
    signal_path: Arc<SignalPathTracker>,
    state: Arc<Mutex<MacAudioState>>,
) {
    let block = RcBlock::new(move |notification: NonNull<NSNotification>| {
        let object_ptr = unsafe {
            notification
                .as_ref()
                .object()
                .map(|object| Retained::as_ptr(&object) as usize)
        };
        let Some(object_ptr) = object_ptr else {
            return;
        };

        let mut state = match state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        if state.current_item_ptr != Some(object_ptr) {
            return;
        }

        if let Some(next) = state.next.take() {
            state.current_item_ptr = Some(next.item_ptr);
            state.current_uri = Some(next.uri);
            state.norm_gain = if next.norm_gain.is_finite() && next.norm_gain > 0.0 {
                next.norm_gain
            } else {
                1.0
            };
            let applied_norm_gain = state.norm_gain;
            state.eos = false;
            state.has_uri = true;
            if let Some(player) = state.player {
                unsafe {
                    player
                        .as_ref()
                        .as_super()
                        .setVolume(combined_volume(&state))
                };
            }
            drop(state);

            signal_path.reset_for_track();
            signal_path.set_backend("AVFoundation", None);
            signal_path.set_audio_modes(false, false);
            signal_path.set_norm_gain_factor(applied_norm_gain as f32);
            let _ = app_handle.emit(
                "track-advanced",
                serde_json::json!({
                    "trackId": next.track_id,
                    "qid": next.qid,
                    "replayGain": next.replay_gain,
                    "peakAmplitude": next.peak_amplitude
                }),
            );
        } else {
            state.eos = true;
            drop(state);
            let _ = app_handle.emit("track-finished", ());
        }
    });

    let center = NSNotificationCenter::defaultCenter();
    unsafe {
        let _observer = center.addObserverForName_object_queue_usingBlock(
            Some(AVPlayerItemDidPlayToEndTimeNotification),
            None,
            None,
            &block,
        );
    }
}

fn player_item_for_uri(uri: &str, mtm: MainThreadMarker) -> Result<Retained<AVPlayerItem>, String> {
    let url_string = NSString::from_str(uri);
    let url = NSURL::URLWithString(&url_string).ok_or_else(|| "invalid stream URL".to_string())?;
    Ok(unsafe { AVPlayerItem::playerItemWithURL(&url, mtm) })
}

fn clear_queued_items(state: &mut MacAudioState) -> Result<(), String> {
    let Some(player) = state.player else {
        return Ok(());
    };
    unsafe {
        let player = player.as_ref();
        let current_ptr = player
            .as_super()
            .currentItem()
            .map(|item| Retained::as_ptr(&item) as usize);
        let items: Retained<NSArray<AVPlayerItem>> = player.items();
        let mut remove = Vec::new();
        for idx in 0..items.len() {
            let item = items.objectAtIndex(idx);
            let ptr = Retained::as_ptr(&item) as usize;
            if Some(ptr) != current_ptr {
                remove.push(item);
            }
        }
        for item in remove {
            player.removeItem(&item);
        }
    }
    Ok(())
}

fn combined_volume(state: &MacAudioState) -> f32 {
    (state.volume * state.norm_gain as f32).clamp(0.0, 1.0)
}

fn main_thread_marker() -> Result<MainThreadMarker, String> {
    MainThreadMarker::new().ok_or_else(|| "audio command did not run on the main thread".into())
}

pub fn list_alsa_devices() -> Result<Vec<AudioDevice>, String> {
    Ok(Vec::new())
}

pub fn gapless_supported() -> bool {
    true
}

pub fn audio_capabilities() -> AudioCapabilities {
    AudioCapabilities {
        backend: "AVFoundation".into(),
        native_playback: true,
        exclusive_mode: false,
        bit_perfect: false,
        gapless: gapless_supported(),
        device_selection: false,
    }
}
