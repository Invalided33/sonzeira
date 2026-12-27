//! Android lock-screen / notification shade media controls.
//!
//! Drives three system integrations whenever audio is playing:
//!
//! 1. `android.media.session.MediaSession` so the system shows the
//!    currently-playing track on the lock screen, in Quick Settings
//!    media controls and on Bluetooth headset / car display.
//! 2. A `Notification.MediaStyle` notification in the shade so the
//!    user can transport-control from anywhere.
//! 3. A single Rust-owned `BroadcastReceiver` (backed by the DEX that
//!    `jni-min-helper` embeds) that catches the action buttons'
//!    intents and surfaces them as [`MediaEvent`]s for the UI /
//!    engine to react to.
//!
//! The public surface in this file is cross-platform: on desktop the
//! functions are no-ops so the UI code stays `cfg`-free. The Android
//! implementation lives in the private `android_impl` submodule.
//!
//! The APK also includes a foreground playback service, an activity
//! hosting audio focus, and a MediaSession callback for shade controls.

use crate::models::SavedTrack;
use std::sync::Arc;
use std::time::Duration;

// ------------------------------------------------------------------------
// Cross-platform types + facade
// ------------------------------------------------------------------------

/// Transport commands produced by the notification action buttons.
/// The engine drains them each UI frame and applies them to the
/// player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaEvent {
    Play,
    Pause,
    Next,
    Previous,
    /// The notification itself was tapped, and the app is in front.
    Show,
}

/// Snapshot of what the system should show on the lock screen /
/// notification. Passed in from the UI every time the current track
/// or playback state changes.
///
/// `cover_bytes` holds the raw PNG/JPEG of the album art (not an
/// `egui` texture). On Android it's decoded into a `Bitmap` via
/// `BitmapFactory.decodeByteArray` so it can be handed to both
/// `MediaMetadata.putBitmap(METADATA_KEY_ALBUM_ART, _)` for the lock
/// screen and `Notification.Builder.setLargeIcon(_)` for the shade.
///
/// A clone shares the track and the picture.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub track: Arc<SavedTrack>,
    pub duration_ms: u64,
    pub position_ms: u64,
    pub playing: bool,
    /// Raw cover image bytes (PNG/JPEG).
    pub cover_bytes: Option<bytes::Bytes>,
}

impl PartialEq for Snapshot {
    fn eq(&self, other: &Self) -> bool {
        self.same_metadata(other)
            && self.position_ms == other.position_ms
            && self.playing == other.playing
    }
}
impl Eq for Snapshot {}

impl Snapshot {
    fn same_metadata(&self, other: &Self) -> bool {
        let (a, b) = (&self.track, &other.track);
        (&a.title, &a.artist, &a.album) == (&b.title, &b.artist, &b.album)
            && self.duration_ms == other.duration_ms
            // Compare shared backing storage without scanning the artwork.
            && self.cover_bytes.as_ref().map(|b| (b.as_ptr(), b.len()))
                == other.cover_bytes.as_ref().map(|b| (b.as_ptr(), b.len()))
    }

    pub fn new(track: &Arc<SavedTrack>, position: Duration, playing: bool) -> Self {
        Self {
            track: Arc::clone(track),
            duration_ms: (track.duration.max(1) as u64) * 1000,
            position_ms: position.as_millis() as u64,
            playing,
            cover_bytes: None,
        }
    }

    /// Attach the raw album-art bytes to a snapshot. The caller
    /// looks the bytes up from its own cover-bytes cache (which is
    /// populated by `Event::Cover`).
    pub fn with_cover(mut self, bytes: Option<bytes::Bytes>) -> Self {
        self.cover_bytes = bytes;
        self
    }
}

/// Set up the media session + notification channel + broadcast
/// receiver. No-op on desktop and on failures.
pub fn init() -> anyhow::Result<()> {
    #[cfg(target_os = "android")]
    {
        return android_impl::init();
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// Ask the user for the runtime `POST_NOTIFICATIONS` permission
/// (Android 13+). The media-player card on the lock screen and in
/// the shade both render from a `NotificationManager.notify` call,
/// and the system silently swallows that call when the permission
/// isn't granted — which is why the lock-screen controls go missing
/// even though our MediaSession is active and valid.
///
/// No-op on desktop and on older Android versions.
pub fn request_notification_permission() {
    #[cfg(target_os = "android")]
    {
        android_impl::request_notification_permission();
    }
}

/// Leave the app like the Home button does. Unlike closing the
/// activity, this keeps the music and the current page. No-op on desktop.
pub fn move_to_background() {
    #[cfg(target_os = "android")]
    {
        android_impl::move_to_background();
    }
}

/// Whether Android's on-screen keyboard is open. Never on desktop.
pub fn keyboard_open() -> bool {
    #[cfg(target_os = "android")]
    return android_impl::keyboard_open();
    #[cfg(not(target_os = "android"))]
    false
}

/// The app speaks another language now. No-op on desktop, where the menu of the
/// icon is new every time.
pub fn follow_language() {
    #[cfg(target_os = "android")]
    android_impl::follow_language();
}

/// While `on`, the screen does not turn off by itself. No-op on desktop.
pub fn keep_screen_on(on: bool) {
    #[cfg(target_os = "android")]
    {
        android_impl::keep_screen_on(on);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = on;
    }
}

/// Attach the audio player to the media session so the
/// broadcast receiver can toggle pause/resume synchronously, without
/// waiting for the egui UI loop (which suspends when the activity is
/// in background). No-op on desktop.
pub fn attach_player(remote: crate::player::PlayerRemote) {
    #[cfg(target_os = "android")]
    {
        android_impl::attach_player(remote);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = remote;
    }
}

/// Attach the egui `Context` so the media session can call
/// `request_repaint` after a transport event — this keeps the UI's
/// view of playback (highlighted track, mini-player icon) in sync
/// the instant the user reopens the app.
pub fn attach_ctx(ctx: &egui::Context) {
    #[cfg(target_os = "android")]
    {
        android_impl::attach_ctx(ctx.clone());
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = ctx;
    }
}

/// Register a callback the BroadcastReceiver fires for Next /
/// Previous. The app wires it to the engine's `media_next` /
/// `media_prev`, which run their own Tokio tasks — so Skip buttons
/// work even with the activity suspended.
#[cfg(target_os = "android")]
pub fn attach_skip_callback(
    on_next: impl Fn() + Send + Sync + 'static,
    on_prev: impl Fn() + Send + Sync + 'static,
) {
    android_impl::attach_skip_callback(on_next, on_prev);
}

#[cfg(not(target_os = "android"))]
pub fn attach_skip_callback(
    _on_next: impl Fn() + Send + Sync + 'static,
    _on_prev: impl Fn() + Send + Sync + 'static,
) {
}

/// Push the current playback state to the system. No-op on desktop.
pub fn set_state(snap: Snapshot) {
    #[cfg(target_os = "android")]
    {
        android_impl::set_state(snap);
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = snap;
    }
}

/// Dismiss the notification and deactivate the session. No-op on
/// desktop.
pub fn hide() {
    #[cfg(target_os = "android")]
    {
        android_impl::hide();
    }
}

/// Drain the receiver. Non-blocking. Returns `None` on desktop.
pub fn poll() -> Option<MediaEvent> {
    #[cfg(target_os = "android")]
    {
        return android_impl::poll();
    }
    #[allow(unreachable_code)]
    None
}

// ------------------------------------------------------------------------
// Android-only implementation.
// ------------------------------------------------------------------------

#[cfg(target_os = "android")]
mod android_impl;
#[cfg(target_os = "android")]
pub(crate) use android_impl::{
    has_window, install_update, press, set_cover, system_language, way_back,
};

#[cfg(target_os = "android")]
pub(crate) use android_impl::{
    abandon_audio_focus, goes_on_updating, is_network_metered, refresh_playback, refresh_position,
    request_audio_focus,
};
#[cfg(not(target_os = "android"))]
pub(crate) use desktop::{
    abandon_audio_focus, goes_on_updating, is_network_metered, refresh_playback, refresh_position,
    request_audio_focus,
};

/// Every program may play at any time, and no notification shows the song.
#[cfg(not(target_os = "android"))]
mod desktop {
    /// Nothing interrupts an update here.
    pub fn goes_on_updating() -> bool {
        false
    }
    /// A new version is as small as two songs.
    pub fn is_network_metered() -> bool {
        false
    }
    pub fn request_audio_focus(_id: i64) -> i32 {
        1
    }
    pub fn abandon_audio_focus() {}
    pub fn refresh_playback() {}
    pub fn refresh_position() {}
}
