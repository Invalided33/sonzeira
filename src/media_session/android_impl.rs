//! JNI-backed implementation of the lock-screen media controls.
//!
//! See the parent module docs for the architectural overview. This
//! file is only compiled on `target_os = "android"`.

use super::{MediaEvent, Snapshot};
use crate::language::{Phrase, say};
use crate::models::Text;

use anyhow::{Context, Result};
use jni::errors::Error as JniError;
use jni::objects::{JObject, JString, JValue};
use jni::refs::Global;
use jni::{Env, jni_sig, jni_str};
use jni_min_helper::{BroadcastReceiver, jni_with_env};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use winit::event::KeyEvent;
use winit::keyboard::{Key, NamedKey};

/// Our standard global-ref shape. `Global` doesn't implement `Clone`,
/// so sharing one across threads means wrapping in `Arc`.
type GlobalObj = Arc<Global<JObject<'static>>>;

// ------------------------------------------------------------------------
// Constants: broadcast actions + notification identity
// ------------------------------------------------------------------------

const ACTION_PLAY: &str = "com.esound.rs.action.PLAY";
const ACTION_PAUSE: &str = "com.esound.rs.action.PAUSE";
const ACTION_NEXT: &str = "com.esound.rs.action.NEXT";
const ACTION_PREV: &str = "com.esound.rs.action.PREV";

const CHANNEL_ID: &str = "esound.playback";
const NOTIFICATION_ID: i32 = 1337;

// ------------------------------------------------------------------------
// Process-global state
// ------------------------------------------------------------------------

struct Inner {
    /// The session and the notification manager.
    objects: Option<(GlobalObj, GlobalObj)>,
    /// Kept alive so the broadcast receiver stays registered.
    _receiver: Option<BroadcastReceiver>,
    last: Option<Snapshot>,
    posted: bool,
    /// Whether `PlaybackService` has been started as a foreground
    /// service. Flipped in `set_state` when playback begins and
    /// cleared on `hide()`.
    service_running: bool,
}

impl Inner {
    /// Share them, to talk to Android without holding the lock.
    fn objects(&self) -> Option<(GlobalObj, GlobalObj)> {
        let (session, notif_mgr) = self.objects.as_ref()?;
        Some((Arc::clone(session), Arc::clone(notif_mgr)))
    }
}

static STATE: OnceLock<Arc<Mutex<Inner>>> = OnceLock::new();
static EVENT_RX: OnceLock<Mutex<Receiver<MediaEvent>>> = OnceLock::new();
/// Sender half of the event channel, stashed so paths that aren't
/// closed over by `build_receiver` (notably the
/// `MediaSessionCallback` JNI export) can emit events too.
static EVENT_TX: OnceLock<Mutex<Sender<MediaEvent>>> = OnceLock::new();

/// Set once when the `Player` is constructed on the UI thread; held
/// forever. Writing happens from the Android main thread (the
/// BroadcastReceiver closure); the `Mutex` inside `PlayerRemote` is
/// uncontended in practice.
static PLAYER_REMOTE: OnceLock<crate::player::PlayerRemote> = OnceLock::new();

/// The egui context from the main UI, captured in `attach_ctx`.
/// Used only to request a repaint after a transport event — so the
/// UI picks up the new state the instant the user returns to the
/// app.
static CTX: OnceLock<egui::Context> = OnceLock::new();

type SkipFn = Box<dyn Fn() + Send + Sync + 'static>;

/// Callback fired by the BroadcastReceiver for the Next button.
/// Bound in `EsoundApp::new` to `Engine::media_next`.
static ON_NEXT: OnceLock<SkipFn> = OnceLock::new();
/// Same, for Previous.
static ON_PREV: OnceLock<SkipFn> = OnceLock::new();

pub fn attach_player(remote: crate::player::PlayerRemote) {
    let _ = PLAYER_REMOTE.set(remote);
}

pub fn attach_ctx(ctx: egui::Context) {
    let _ = CTX.set(ctx);
}

pub fn attach_skip_callback(
    on_next: impl Fn() + Send + Sync + 'static,
    on_prev: impl Fn() + Send + Sync + 'static,
) {
    let _ = ON_NEXT.set(Box::new(on_next));
    let _ = ON_PREV.set(Box::new(on_prev));
}

// ------------------------------------------------------------------------
// Public entry points
// ------------------------------------------------------------------------

pub fn init() -> Result<()> {
    if STATE.get().is_some() {
        return Ok(());
    }

    let (tx, rx) = channel::<MediaEvent>();
    let _ = EVENT_TX.set(Mutex::new(tx.clone()));
    let state = Arc::new(Mutex::new(Inner {
        objects: None,
        _receiver: None,
        last: None,
        posted: false,
        service_running: false,
    }));

    let setup: std::result::Result<(GlobalObj, GlobalObj, BroadcastReceiver), JniError> =
        jni_with_env(|env| {
            let ctx = get_context(env)?;
            create_notification_channel(env, &ctx)?;

            let nm = get_notification_manager(env, &ctx)?;
            let nm_global = Arc::new(env.new_global_ref(nm)?);

            let session = create_media_session(env, &ctx)?;
            // Point the MediaSession's MediaButtonReceiver at our
            // BroadcastReceiver before we hand ownership away so the
            // Quick Settings media card and the lock-screen controls
            // deliver taps to the same Rust closure that catches the
            // notification action buttons.
            wire_media_buttons(env, &ctx, &session)?;
            let tap = show_player(env)?;
            env.call_method(
                &session,
                jni_str!("setSessionActivity"),
                jni_sig!("(Landroid/app/PendingIntent;)V"),
                &[JValue::Object(&tap)],
            )?;
            let session_global = Arc::new(env.new_global_ref(session)?);

            let receiver = build_receiver(tx.clone())?;
            for a in [
                ACTION_PLAY,
                ACTION_PAUSE,
                ACTION_NEXT,
                ACTION_PREV,
                "android.intent.action.MEDIA_BUTTON",
            ] {
                receiver.register_for_action(a)?;
            }

            Ok((session_global, nm_global, receiver))
        });

    match setup {
        Ok((session, notif_mgr, receiver)) => {
            {
                let mut g = state.lock().unwrap();
                g.objects = Some((session, notif_mgr));
                g._receiver = Some(receiver);
            }
            let _ = STATE.set(state);
            let _ = EVENT_RX.set(Mutex::new(rx));
            log::info!("media session initialized");
            Ok(())
        }
        Err(e) => {
            log::warn!("media session init failed: {e:?}");
            let _ = STATE.set(state);
            let _ = EVENT_RX.set(Mutex::new(rx));
            Ok::<(), anyhow::Error>(())
        }
    }
    .context("media_session init")
}

/// Prompt the user for `POST_NOTIFICATIONS` if we don't already have it.
///
/// Required on Android 13+ (API 33) to post any notification at all —
/// without it, `NotificationManager.notify` silently drops the posted
/// notification, which also hides the MediaSession controls from the
/// lock screen and Quick Settings media card (since both render from
/// the notification). The manifest `<uses-permission>` entry only
/// declares the permission; the user still has to grant it at
/// runtime via the OS-provided prompt.
///
/// Call this once from the UI thread after the Player is built. It
/// no-ops when the permission is already granted or the Android
/// version is older than Tiramisu.
pub fn request_notification_permission() {
    let _ = jni_with_env(|env| -> Result<(), JniError> {
        let version_class = env.find_class(jni_str!("android/os/Build$VERSION"))?;
        let sdk_int = env
            .get_static_field(version_class, jni_str!("SDK_INT"), jni_sig!("I"))?
            .i()?;
        if sdk_int < 33 {
            return Ok(());
        }
        let context = get_activity(env)?;
        let perm = env.new_string("android.permission.POST_NOTIFICATIONS")?;
        // PackageManager.PERMISSION_GRANTED = 0.
        let already_granted = env
            .call_method(
                &context,
                jni_str!("checkSelfPermission"),
                jni_sig!("(Ljava/lang/String;)I"),
                &[JValue::Object(perm.as_ref())],
            )?
            .i()?
            == 0;
        if already_granted {
            return Ok(());
        }
        // requestPermissions is defined on Activity, not Application.
        let perm_class = env.find_class(jni_str!("java/lang/String"))?;
        let array = env.new_object_array(1, perm_class, JObject::null())?;
        let perm_obj: &JObject = AsRef::<JObject>::as_ref(&perm);
        array.set_element(env, 0, perm_obj)?;
        let array_obj = AsRef::<JObject>::as_ref(&array);
        env.call_method(
            &context,
            jni_str!("requestPermissions"),
            jni_sig!("([Ljava/lang/String;I)V"),
            &[JValue::Object(array_obj), JValue::Int(1)],
        )?;
        log::info!("requested POST_NOTIFICATIONS at runtime");
        Ok(())
    });
}

/// Without one, the UI sleeps.
pub(crate) fn has_window() -> bool {
    let app = crate::ANDROID_APP.get();
    app.is_some_and(|app| app.native_window().is_some())
}

/// The picture of this song has arrived.
pub(crate) fn set_cover(track: u64, file: bytes::Bytes) {
    let (Some(state), Some(remote)) = (STATE.get(), PLAYER_REMOTE.get()) else {
        return;
    };
    let last = state.lock().unwrap().last.clone();
    if let Some(mut snap) = last.filter(|snap| snap.track.id == track) {
        snap.position_ms = remote.position().as_millis() as u64;
        snap.playing = !remote.is_paused();
        set_state(snap.with_cover(Some(file)));
    }
}

pub fn set_state(mut snap: Snapshot) {
    let Some(state) = STATE.get() else {
        return;
    };
    let mut guard = state.lock().unwrap();
    let Some((session, notif_mgr)) = guard.objects() else {
        return;
    };
    // Not everybody who tells about a song has its picture.
    if let Some(last) = guard.last.as_ref()
        && last.track.id == snap.track.id
        && snap.cover_bytes.is_none()
    {
        snap.cover_bytes.clone_from(&last.cover_bytes);
    }
    if guard.service_running && guard.last.as_ref() == Some(&snap) {
        return;
    }
    let needs_full_update = guard.last.as_ref().is_none_or(|p| !p.same_metadata(&snap));
    let needs_service_start = !guard.service_running;
    let needs_notification = needs_service_start
        || needs_full_update
        || guard
            .last
            .as_ref()
            .is_none_or(|p| p.playing != snap.playing);
    guard.last = Some(snap.clone());
    guard.posted = true;
    if needs_service_start {
        guard.service_running = true;
    }
    drop(guard);

    let result: std::result::Result<(), JniError> = jni_with_env(|env| {
        // One-shot diagnostic the first time we post: logs whether
        // POST_NOTIFICATIONS is granted. Silence from the lock
        // screen on Android 13+ almost always traces back here —
        // the manifest lists the permission but the user only sees
        // the prompt once, and if they tapped Deny every subsequent
        // `notify()` is silently dropped.
        if needs_service_start {
            // hide() deactivates the session. Reuse it after a failed track.
            env.call_method(
                session.as_ref(),
                jni_str!("setActive"),
                jni_sig!("(Z)V"),
                &[JValue::Bool(true)],
            )?;
            let context = get_context(env)?;
            let perm = env.new_string("android.permission.POST_NOTIFICATIONS")?;
            let granted = env
                .call_method(
                    &context,
                    jni_str!("checkSelfPermission"),
                    jni_sig!("(Ljava/lang/String;)I"),
                    &[JValue::Object(perm.as_ref())],
                )?
                .i()?
                == 0;
            log::info!("POST_NOTIFICATIONS granted = {granted}");
        }

        if needs_full_update {
            push_metadata(env, &session, &snap)?;
        }
        push_playback_state(env, &session, &snap)?;
        // A position heartbeat only changes PlaybackState. Rebuilding the
        // notification would decode a full album cover every second.
        if !needs_notification {
            return Ok(());
        }

        // Build the notification. On the first set_state we hand the
        // notification to the service via `startForegroundService(intent,
        // extras)` so the OS immediately binds it as a foreground
        // service. On every subsequent call we post with
        // NotificationManager.notify — same ID, so the shade just
        // updates in place.
        let notification = build_notification(env, &session, &snap)?;
        if needs_service_start {
            start_service(env, &notification)?;
        } else {
            env.call_method(
                notif_mgr.as_ref(),
                jni_str!("notify"),
                jni_sig!("(ILandroid/app/Notification;)V"),
                &[JValue::Int(NOTIFICATION_ID), JValue::Object(&notification)],
            )?;
        }
        Ok(())
    });
    if let Err(e) = result {
        log::warn!("set_state failed: {e:?}");
        // If we tried to start the service and failed, roll back the
        // flag so the next call retries (and the notification
        // manager-based fallback still updates the shade).
        let mut guard = state.lock().unwrap();
        if needs_service_start {
            guard.service_running = false;
        }
    }
}

pub fn hide() {
    let Some(state) = STATE.get() else {
        return;
    };
    let mut guard = state.lock().unwrap();
    if !guard.posted && !guard.service_running {
        return;
    }
    guard.posted = false;
    guard.last = None;
    let was_service_running = guard.service_running;
    guard.service_running = false;
    let objects = guard.objects();
    drop(guard);

    let _: std::result::Result<(), JniError> = jni_with_env(|env| {
        if was_service_running {
            stop_service(env)?;
        }
        if let Some((session, notif_mgr)) = &objects {
            env.call_method(
                notif_mgr.as_ref(),
                jni_str!("cancel"),
                jni_sig!("(I)V"),
                &[JValue::Int(NOTIFICATION_ID)],
            )?;
            env.call_method(
                session.as_ref(),
                jni_str!("setActive"),
                jni_sig!("(Z)V"),
                &[JValue::Bool(false)],
            )?;
        }
        Ok::<(), JniError>(())
    });
}

pub fn poll() -> Option<MediaEvent> {
    let rx = EVENT_RX.get()?;
    let rx = rx.lock().unwrap();
    rx.try_recv().ok()
}

// ------------------------------------------------------------------------
// JNI helpers
// ------------------------------------------------------------------------

fn get_context<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, JniError> {
    let ctx_raw = ndk_context::android_context().context() as jni::sys::jobject;
    if ctx_raw.is_null() {
        return Err(JniError::NullPtr("no Android context"));
    }
    // SAFETY: Pointer provided by ndk_context is a valid global ref
    // that lives as long as the process.
    let local = unsafe { JObject::from_raw(env, ctx_raw) };
    env.new_local_ref(&local)
}

fn get_activity<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, JniError> {
    // ndk_context refers to the Application in android-activity 0.6.
    let app = crate::ANDROID_APP
        .get()
        .ok_or(JniError::NullPtr("no Android activity"))?;
    let raw = app.activity_as_ptr() as jni::sys::jobject;
    // SAFETY: ANDROID_APP owns the global reference for this native session.
    let activity = unsafe { env.as_cast_raw::<Global<JObject>>(&raw)? };
    env.new_local_ref(activity)
}

/// What a tap on the notification does, see `EsoundActivity.java`.
fn show_player<'a>(env: &mut Env<'a>) -> Result<JObject<'a>, JniError> {
    let activity = get_activity(env)?;
    env.call_method(
        &activity,
        jni_str!("showPlayer"),
        jni_sig!("()Landroid/app/PendingIntent;"),
        &[],
    )?
    .l()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_esound_rs_EsoundActivity_onShowPlayer(
    _env: *mut jni::sys::JNIEnv,
    _cls: jni::sys::jclass,
) {
    send_event(MediaEvent::Show);
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

pub fn move_to_background() {
    if let Err(e) = jni_with_env(|env| -> Result<(), JniError> {
        let activity = get_activity(env)?;
        env.call_method(
            &activity,
            jni_str!("moveTaskToBack"),
            jni_sig!("(Z)Z"),
            &[JValue::Bool(true)],
        )?;
        Ok(())
    }) {
        log::warn!("moveTaskToBack: {e:?}");
    }
}

/// `AndroidApp::set_window_flags` waits for the event loop, which is what draws
/// the UI, so calling it from there never returns.
pub fn keep_screen_on(on: bool) {
    const FLAG_KEEP_SCREEN_ON: i32 = 0x80;
    let Some(app) = crate::ANDROID_APP.get() else {
        return;
    };
    // A window only takes changes from the main thread.
    app.run_on_java_main_thread(Box::new(move || {
        if let Err(e) = jni_with_env(|env| -> Result<(), JniError> {
            let activity = get_activity(env)?;
            let window = env
                .call_method(
                    &activity,
                    jni_str!("getWindow"),
                    jni_sig!("()Landroid/view/Window;"),
                    &[],
                )?
                .l()?;
            let method = if on {
                jni_str!("addFlags")
            } else {
                jni_str!("clearFlags")
            };
            env.call_method(
                &window,
                method,
                jni_sig!("(I)V"),
                &[JValue::Int(FLAG_KEEP_SCREEN_ON)],
            )?;
            Ok(())
        }) {
            log::warn!("keep the screen on: {e:?}");
        }
    }));
}

/// Hand a downloaded APK to Android's package installer.
pub(crate) fn install_update(path: &std::path::Path) -> anyhow::Result<()> {
    let path = path.to_string_lossy();
    jni_with_env(|env| -> Result<(), JniError> {
        let activity = get_activity(env)?;
        let path = env.new_string(&path)?;
        env.call_method(
            &activity,
            jni_str!("installUpdate"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[JValue::Object(path.as_ref())],
        )?;
        Ok(())
    })
    .map_err(|e| anyhow::anyhow!("installUpdate: {e:?}"))
}

/// Ask the activity what can be answered with yes or no.
fn ask(question: &jni::strings::JNIStr) -> bool {
    jni_with_env(|env| -> Result<bool, JniError> {
        let activity = get_activity(env)?;
        env.call_method(&activity, question, jni_sig!("()Z"), &[])?
            .z()
    })
    .inspect_err(|e| log::warn!("{question:?} {e:?}"))
    .unwrap_or_default()
}

pub(crate) fn is_network_metered() -> bool {
    ask(jni_str!("isNetworkMetered"))
}

pub(crate) fn goes_on_updating() -> bool {
    ask(jni_str!("goesOnUpdating"))
}

/// Android ends the app for an update. How the listener gets back into it.
pub(crate) fn way_back() -> Phrase {
    if ask(jni_str!("returnsByItself")) {
        |say| say.comes_back
    } else if ask(jni_str!("canNotify")) {
        |say| say.comes_back_by_notice
    } else {
        |say| say.comes_back_by_hand
    }
}

/// The installer's answer, see `EsoundActivity.java`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_esound_rs_EsoundActivity_onInstallResult(
    _env: *mut jni::sys::JNIEnv,
    _cls: jni::sys::jclass,
    status: jni::sys::jint,
) {
    crate::updater::finish_install(status);
}

static KEYBOARD_OPEN: AtomicBool = AtomicBool::new(false);

pub fn keyboard_open() -> bool {
    KEYBOARD_OPEN.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_esound_rs_EsoundActivity_onKeyboardChanged(
    _env: *mut jni::sys::JNIEnv,
    _cls: jni::sys::jclass,
    open: jni::sys::jboolean,
) {
    KEYBOARD_OPEN.store(open, Ordering::Relaxed);
    // Nothing else wakes the window for this.
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

/// Give the keys of a headset back to Android. While the app is in front, winit
/// takes every key but those for the volume, and the button on the cable would
/// do nothing.
pub(crate) fn press(key: &KeyEvent) {
    let Key::Named(name) = key.logical_key else {
        return;
    };
    // As in `android.view.KeyEvent`.
    let code = match name {
        NamedKey::HeadsetHook => 79,
        NamedKey::MediaPlayPause => 85,
        NamedKey::MediaStop => 86,
        NamedKey::MediaTrackNext => 87,
        NamedKey::MediaTrackPrevious => 88,
        NamedKey::MediaPlay => 126,
        NamedKey::MediaPause => 127,
        _ => return,
    };
    if !key.state.is_pressed() || key.repeat {
        return;
    }
    if let Err(e) = jni_with_env(|env| -> Result<(), JniError> {
        let activity = get_activity(env)?;
        env.call_method(
            &activity,
            jni_str!("pressMediaKey"),
            jni_sig!("(I)V"),
            &[JValue::Int(code)],
        )?;
        Ok(())
    }) {
        log::warn!("pressMediaKey: {e:?}");
    }
}

pub(crate) fn request_audio_focus(id: i64) -> i32 {
    jni_with_env(|env| -> Result<i32, JniError> {
        let activity = get_activity(env)?;
        env.call_method(
            &activity,
            jni_str!("requestPlaybackFocus"),
            jni_sig!("(J)I"),
            &[JValue::Long(id)],
        )?
        .i()
    })
    .unwrap_or_else(|e| {
        log::warn!("requestPlaybackFocus: {e:?}");
        0 // AUDIOFOCUS_REQUEST_FAILED
    })
}

pub(crate) fn abandon_audio_focus() {
    if let Err(e) = jni_with_env(|env| -> Result<(), JniError> {
        let activity = get_activity(env)?;
        env.call_method(
            &activity,
            jni_str!("abandonPlaybackFocus"),
            jni_sig!("()V"),
            &[],
        )?;
        Ok(())
    }) {
        log::warn!("abandonPlaybackFocus: {e:?}");
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_esound_rs_EsoundActivity_onAudioFocusChanged(
    _env: *mut jni::sys::JNIEnv,
    _cls: jni::sys::jclass,
    id: jni::sys::jlong,
    change: jni::sys::jint,
) {
    if let Some(remote) = PLAYER_REMOTE.get() {
        remote.focus_changed(id, change);
        refresh_playback();
    }
}

/// The first language in the settings, also if it has changed since the app
/// started. What native code gets to see stays as it was then.
pub(crate) fn system_language() -> Option<Text> {
    jni_with_env(|env| -> Result<Text, JniError> {
        let locale = env
            .call_static_method(
                jni_str!("java/util/Locale"),
                jni_str!("getDefault"),
                jni_sig!("()Ljava/util/Locale;"),
                &[],
            )?
            .l()?;
        let language = env
            .call_method(
                &locale,
                jni_str!("getLanguage"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        let language = env.cast_local::<JString>(language)?;
        Ok(language.try_to_string(env)?.into())
    })
    .inspect_err(|e| log::warn!("the language of the system: {e:?}"))
    .ok()
    .filter(|language: &Text| !language.is_empty())
}

/// Android keeps the name of the channel and the notification, which are still
/// in the language that the app has spoken until now.
pub fn follow_language() {
    let Some(state) = STATE.get() else {
        return;
    };
    let named = jni_with_env(|env| -> Result<(), JniError> {
        let context = get_context(env)?;
        create_notification_channel(env, &context)
    });
    if let Err(e) = named {
        log::warn!("media_session: the channel keeps its name: {e:?}");
    }
    // Without the last one, all of it is new.
    let mut guard = state.lock().unwrap();
    let shown = guard.last.take().filter(|_| guard.service_running);
    drop(guard);
    if let Some(shown) = shown {
        set_state(shown);
    }
}

fn create_notification_channel(env: &mut Env, context: &JObject) -> Result<(), JniError> {
    let id = env.new_string(CHANNEL_ID)?;
    let name = env.new_string(say().playback)?;
    let channel_cls = env.find_class(jni_str!("android/app/NotificationChannel"))?;
    let channel = env.new_object(
        &channel_cls,
        jni_sig!("(Ljava/lang/String;Ljava/lang/CharSequence;I)V"),
        &[
            JValue::Object(id.as_ref()),
            JValue::Object(name.as_ref()),
            JValue::Int(2),
        ],
    )?;
    env.call_method(
        &channel,
        jni_str!("setShowBadge"),
        jni_sig!("(Z)V"),
        &[JValue::Bool(false)],
    )?;

    let nm = get_notification_manager(env, context)?;
    env.call_method(
        &nm,
        jni_str!("createNotificationChannel"),
        jni_sig!("(Landroid/app/NotificationChannel;)V"),
        &[JValue::Object(&channel)],
    )?;
    Ok(())
}

fn get_notification_manager<'a>(
    env: &mut Env<'a>,
    context: &JObject,
) -> Result<JObject<'a>, JniError> {
    let service_name = env.new_string("notification")?;
    let obj = env
        .call_method(
            context,
            jni_str!("getSystemService"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
            &[JValue::Object(service_name.as_ref())],
        )?
        .l()?;
    if obj.is_null() {
        return Err(JniError::NullPtr(
            "getSystemService(notification) returned null",
        ));
    }
    Ok(obj)
}

fn create_media_session<'a>(env: &mut Env<'a>, context: &JObject) -> Result<JObject<'a>, JniError> {
    let tag = env.new_string("esound-rs")?;
    let cls = env.find_class(jni_str!("android/media/session/MediaSession"))?;
    let session = env.new_object(
        &cls,
        jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
        &[JValue::Object(context), JValue::Object(tag.as_ref())],
    )?;
    // Register the MediaSession.Callback from our DEX helper so the
    // framework delivers Play / Pause / Next / Previous / SeekTo
    // directly to Rust. Required on Android 13+ because the shade
    // and lock-screen media card drive their buttons through
    // PlaybackState actions + Callback, not through
    // setMediaButtonReceiver() broadcasts.
    attach_media_callback(env, context, &session)?;
    env.call_method(
        &session,
        jni_str!("setActive"),
        jni_sig!("(Z)V"),
        &[JValue::Bool(true)],
    )?;
    Ok(session)
}

/// Instantiate `com.esound.rs.MediaSessionCallback` and attach it
/// to `session`. The class lives in the APK's classes.dex; we have
/// to go through the activity's class loader (same reason as
/// `load_service_class`): `env.find_class` uses the system loader,
/// which doesn't see our app's classes.
fn attach_media_callback(
    env: &mut Env,
    context: &JObject,
    session: &JObject,
) -> Result<(), JniError> {
    let loader = env
        .call_method(
            context,
            jni_str!("getClassLoader"),
            jni_sig!("()Ljava/lang/ClassLoader;"),
            &[],
        )?
        .l()?;
    let name = env.new_string("com.esound.rs.MediaSessionCallback")?;
    let callback_cls_obj = env
        .call_method(
            &loader,
            jni_str!("loadClass"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
            &[JValue::Object(name.as_ref())],
        )?
        .l()?;
    // `new_object` wants a `JClass`; `loadClass` gives us a
    // `JObject` at compile time. The underlying JNI handle is the
    // same, so reinterpret through `JClass::from_raw`.
    let raw = callback_cls_obj.into_raw();
    // SAFETY: `raw` was just returned by a successful call to
    // `java.lang.ClassLoader.loadClass`, so it's a valid local ref
    // to a `java.lang.Class` instance. We immediately wrap it in a
    // `JClass` of the same lifetime.
    let callback_cls = unsafe { jni::objects::JClass::from_raw(env, raw) };
    let callback = env.new_object(&callback_cls, jni_sig!("()V"), &[])?;

    // `setCallback(Callback)` instantiates a Handler on the current
    // thread, which blows up on our android_main thread (no Looper
    // prepared). Use the 2-arg overload with a Handler bound to the
    // Android main Looper so the framework delivers callbacks there
    // — our JNI export can be invoked from any thread, so main is
    // fine.
    let looper_cls = env.find_class(jni_str!("android/os/Looper"))?;
    let main_looper = env
        .call_static_method(
            &looper_cls,
            jni_str!("getMainLooper"),
            jni_sig!("()Landroid/os/Looper;"),
            &[],
        )?
        .l()?;
    let handler_cls = env.find_class(jni_str!("android/os/Handler"))?;
    let handler = env.new_object(
        &handler_cls,
        jni_sig!("(Landroid/os/Looper;)V"),
        &[JValue::Object(&main_looper)],
    )?;
    env.call_method(
        session,
        jni_str!("setCallback"),
        jni_sig!("(Landroid/media/session/MediaSession$Callback;Landroid/os/Handler;)V"),
        &[JValue::Object(&callback), JValue::Object(&handler)],
    )?;
    Ok(())
}

// ------------------------------------------------------------------------
// JNI export: Java → Rust transport-command bridge
// ------------------------------------------------------------------------

/// Action codes matching the `ACTION_*` constants in
/// `MediaSessionCallback.java`. Keep them in lockstep.
const CB_ACTION_PLAY: i32 = 0;
const CB_ACTION_PAUSE: i32 = 1;
const CB_ACTION_NEXT: i32 = 2;
const CB_ACTION_PREV: i32 = 3;
const CB_ACTION_SEEK_TO: i32 = 4;

/// Called by the DEX-packaged `MediaSessionCallback` on the Android
/// main thread whenever the framework delivers a transport command
/// to our MediaSession (headset button, Bluetooth remote, shade /
/// lock-screen media card on Android 13+, Google Assistant voice).
/// The function body mirrors the pre-existing BroadcastReceiver
/// handler so the two paths behave identically.
///
/// # Safety
/// Called from Java. `_env` and `_cls` are the standard JNI entry
/// parameters and don't need to be touched.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_esound_rs_MediaSessionCallback_onTransport(
    _env: *mut jni::sys::JNIEnv,
    _cls: jni::sys::jclass,
    action: jni::sys::jint,
    arg: jni::sys::jlong,
) {
    log::info!("MediaSessionCallback.onTransport action={action} arg={arg}");
    match action {
        CB_ACTION_PLAY => {
            if let Some(remote) = PLAYER_REMOTE.get() {
                remote.resume();
            }
            refresh_playback();
            send_event(MediaEvent::Play);
        }
        CB_ACTION_PAUSE => {
            if let Some(remote) = PLAYER_REMOTE.get() {
                remote.pause();
            }
            refresh_playback();
            send_event(MediaEvent::Pause);
        }
        CB_ACTION_NEXT => {
            if let Some(cb) = ON_NEXT.get() {
                cb();
            }
            send_event(MediaEvent::Next);
        }
        CB_ACTION_PREV => {
            if let Some(cb) = ON_PREV.get() {
                cb();
            }
            send_event(MediaEvent::Previous);
        }
        CB_ACTION_SEEK_TO => {
            if let Some(remote) = PLAYER_REMOTE.get() {
                remote.seek(std::time::Duration::from_millis(arg.max(0) as u64));
            }
            refresh_position();
        }
        other => {
            log::warn!("MediaSessionCallback: unknown action {other}");
        }
    }
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

/// Funnel a MediaEvent through the same MPSC channel the broadcast
/// receiver uses. Keeps `drain_media_events` in `app.rs` a single
/// choke point for every transport source (notification buttons,
/// Bluetooth remote, shade card, lock screen).
fn send_event(ev: MediaEvent) {
    if let Some(tx) = EVENT_TX.get() {
        let _ = tx.lock().unwrap().send(ev);
    }
}

/// Point `MediaSession.setMediaButtonReceiver` at a PendingIntent
/// that broadcasts to our own package with
/// `ACTION_MEDIA_BUTTON` — this is how the Quick Settings media
/// card and the lock-screen controls deliver transport commands
/// to apps that don't install a `MediaSession.Callback` in Java.
fn wire_media_buttons(env: &mut Env, context: &JObject, session: &JObject) -> Result<(), JniError> {
    let intent_cls = env.find_class(jni_str!("android/content/Intent"))?;
    let action = env.new_string("android.intent.action.MEDIA_BUTTON")?;
    let intent = env.new_object(
        &intent_cls,
        jni_sig!("(Ljava/lang/String;)V"),
        &[JValue::Object(action.as_ref())],
    )?;
    let pkg = env
        .call_method(
            context,
            jni_str!("getPackageName"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;
    env.call_method(
        &intent,
        jni_str!("setPackage"),
        jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"),
        &[JValue::Object(&pkg)],
    )?;

    // FLAG_UPDATE_CURRENT | FLAG_IMMUTABLE | FLAG_CANCEL_CURRENT.
    let flags: i32 = 0x08000000 | 0x04000000;
    let pi_cls = env.find_class(jni_str!("android/app/PendingIntent"))?;
    let pi = env
        .call_static_method(
            &pi_cls,
            jni_str!("getBroadcast"),
            jni_sig!(
                "(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;"
            ),
            &[
                JValue::Object(context),
                JValue::Int(0),
                JValue::Object(&intent),
                JValue::Int(flags),
            ],
        )?
        .l()?;

    env.call_method(
        session,
        jni_str!("setMediaButtonReceiver"),
        jni_sig!("(Landroid/app/PendingIntent;)V"),
        &[JValue::Object(&pi)],
    )?;
    Ok(())
}

fn build_receiver(tx: Sender<MediaEvent>) -> Result<BroadcastReceiver, JniError> {
    BroadcastReceiver::build(move |env, _ctx, intent| {
        let action = intent.get_action(env)?.to_string();
        log::info!("media BroadcastReceiver got action: {action}");
        let event = match action.as_str() {
            ACTION_PLAY => Some(MediaEvent::Play),
            ACTION_PAUSE => Some(MediaEvent::Pause),
            ACTION_NEXT => Some(MediaEvent::Next),
            ACTION_PREV => Some(MediaEvent::Previous),
            _ => {
                // Media button intents arrive as ACTION_MEDIA_BUTTON
                // with a nested KeyEvent describing which transport
                // button fired (play/pause/next/prev on a headset,
                // the system media card, the lock screen, etc).
                // Decode it so the single receiver handles both
                // notification taps and system-media invocations.
                if action.as_str() == "android.intent.action.MEDIA_BUTTON" {
                    decode_media_button(env, &intent)
                } else {
                    None
                }
            }
        };
        if let Some(ev) = event {
            // Play/pause must land instantly, even if the activity
            // is in background (and therefore the egui UI loop is
            // suspended). Flip the audio callback flag directly here
            // and immediately rebuild the notification so the shade
            // UI switches between Pause ⇄ Play right away.
            // Next/previous need the engine's queue + URL cache, so
            // they still go through the channel.
            match ev {
                MediaEvent::Play => {
                    if let Some(remote) = PLAYER_REMOTE.get() {
                        remote.resume();
                    }
                    refresh_playback();
                }
                MediaEvent::Pause => {
                    if let Some(remote) = PLAYER_REMOTE.get() {
                        remote.pause();
                    }
                    refresh_playback();
                }
                MediaEvent::Next => {
                    if let Some(cb) = ON_NEXT.get() {
                        cb();
                    }
                }
                MediaEvent::Previous => {
                    if let Some(cb) = ON_PREV.get() {
                        cb();
                    }
                }
                // Android opens the activity for this one.
                MediaEvent::Show => {}
            }
            let _ = tx.send(ev);
            // Kick the UI loop so next/previous (which still need
            // engine access to resolve the next track) get drained
            // even when the activity is backgrounded.
            if let Some(ctx) = CTX.get() {
                ctx.request_repaint();
            }
        }
        Ok(())
    })
}

/// Rebuild metadata + playback state + notification from the last
/// snapshot we posted, but with the `playing` flag overridden. Called
/// from the BroadcastReceiver thread when the UI loop is paused
/// (activity in background), so the lock-screen / shade controls stay
/// in sync without waiting for the next egui frame.
pub(crate) fn refresh_playback() {
    publish_playback(false);
}

/// The system extrapolates the position it was last told. Correct it after a
/// seek, which changes nothing else.
pub(crate) fn refresh_position() {
    publish_playback(true);
}

fn publish_playback(moved: bool) {
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
    let Some(remote) = PLAYER_REMOTE.get() else {
        return;
    };
    let playing = !remote.is_paused();
    let position = remote.position();
    let Some(state) = STATE.get() else {
        return;
    };
    let mut guard = state.lock().unwrap();
    let Some((session, notif_mgr)) = guard.objects() else {
        return;
    };
    let Some(last) = &mut guard.last else {
        return;
    };
    if last.playing == playing && !moved {
        return;
    }
    last.playing = playing;
    last.position_ms = position.as_millis() as u64;
    let snap = last.clone();
    drop(guard);

    let _ = jni_with_env(|env| -> Result<(), JniError> {
        push_playback_state(env, &session, &snap)?;
        let notification = build_notification(env, &session, &snap)?;
        env.call_method(
            notif_mgr.as_ref(),
            jni_str!("notify"),
            jni_sig!("(ILandroid/app/Notification;)V"),
            &[JValue::Int(NOTIFICATION_ID), JValue::Object(&notification)],
        )?;
        Ok(())
    });
}

fn decode_media_button(env: &mut Env, intent: &jni_min_helper::Intent) -> Option<MediaEvent> {
    // Intent.getParcelableExtra("android.intent.extra.KEY_EVENT")
    // → KeyEvent → getKeyCode() / getAction().
    let extra_key = env.new_string("android.intent.extra.KEY_EVENT").ok()?;
    let intent_obj: &JObject = AsRef::<JObject>::as_ref(intent);
    let key_event = env
        .call_method(
            intent_obj,
            jni_str!("getParcelableExtra"),
            jni_sig!("(Ljava/lang/String;)Landroid/os/Parcelable;"),
            &[JValue::Object(extra_key.as_ref())],
        )
        .ok()?
        .l()
        .ok()?;
    if key_event.is_null() {
        return None;
    }
    // Only react to ACTION_DOWN so we don't get two events per press.
    let action = env
        .call_method(&key_event, jni_str!("getAction"), jni_sig!("()I"), &[])
        .ok()?
        .i()
        .ok()?;
    if action != 0 {
        return None; // ACTION_UP == 1, ACTION_MULTIPLE == 2
    }
    let code = env
        .call_method(&key_event, jni_str!("getKeyCode"), jni_sig!("()I"), &[])
        .ok()?
        .i()
        .ok()?;
    // KeyEvent codes:
    // 85 KEYCODE_MEDIA_PLAY_PAUSE
    // 86 KEYCODE_MEDIA_STOP
    // 87 KEYCODE_MEDIA_NEXT
    // 88 KEYCODE_MEDIA_PREVIOUS
    // 126 KEYCODE_MEDIA_PLAY
    // 127 KEYCODE_MEDIA_PAUSE
    match code {
        85 => Some(MediaEvent::Play), // play/pause toggle — treat as Play; engine resolves to resume if paused.
        87 => Some(MediaEvent::Next),
        88 => Some(MediaEvent::Previous),
        126 => Some(MediaEvent::Play),
        127 => Some(MediaEvent::Pause),
        _ => None,
    }
}

// ---- metadata ----

fn push_metadata(env: &mut Env, session: &GlobalObj, snap: &Snapshot) -> Result<(), JniError> {
    let builder_cls = env.find_class(jni_str!("android/media/MediaMetadata$Builder"))?;
    let builder = env.new_object(&builder_cls, jni_sig!("()V"), &[])?;

    let k_title = key(env, jni_str!("METADATA_KEY_TITLE"))?;
    let k_artist = key(env, jni_str!("METADATA_KEY_ARTIST"))?;
    let k_album = key(env, jni_str!("METADATA_KEY_ALBUM"))?;
    let k_duration = key(env, jni_str!("METADATA_KEY_DURATION"))?;
    let k_display_title = key(env, jni_str!("METADATA_KEY_DISPLAY_TITLE"))?;
    let k_display_subtitle = key(env, jni_str!("METADATA_KEY_DISPLAY_SUBTITLE"))?;

    let v_title = env.new_string(&snap.track.title)?;
    let v_artist = env.new_string(&snap.track.artist)?;
    let v_album = env.new_string(&snap.track.album)?;

    put_string(env, &builder, &k_title, v_title.as_ref())?;
    put_string(env, &builder, &k_artist, v_artist.as_ref())?;
    put_string(env, &builder, &k_album, v_album.as_ref())?;
    put_string(env, &builder, &k_display_title, v_title.as_ref())?;
    put_string(env, &builder, &k_display_subtitle, v_artist.as_ref())?;

    env.call_method(
        &builder,
        jni_str!("putLong"),
        jni_sig!("(Ljava/lang/String;J)Landroid/media/MediaMetadata$Builder;"),
        &[
            JValue::Object(&k_duration),
            JValue::Long(snap.duration_ms as i64),
        ],
    )?;

    // Album art. `METADATA_KEY_ALBUM_ART` is the canonical key; the
    // System UI (Quick Settings media card, lock screen) picks it up
    // automatically.
    if let Some(bitmap) = decode_cover_bitmap(env, snap)? {
        let k_art = key(env, jni_str!("METADATA_KEY_ALBUM_ART"))?;
        env.call_method(
            &builder,
            jni_str!("putBitmap"),
            jni_sig!(
                "(Ljava/lang/String;Landroid/graphics/Bitmap;)Landroid/media/MediaMetadata$Builder;"
            ),
            &[JValue::Object(&k_art), JValue::Object(&bitmap)],
        )?;
    }

    let metadata = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!("()Landroid/media/MediaMetadata;"),
            &[],
        )?
        .l()?;
    env.call_method(
        session.as_ref(),
        jni_str!("setMetadata"),
        jni_sig!("(Landroid/media/MediaMetadata;)V"),
        &[JValue::Object(&metadata)],
    )?;
    Ok(())
}

/// Decode the snapshot's raw cover bytes into an
/// `android.graphics.Bitmap` using `BitmapFactory.decodeByteArray`.
/// Returns `None` when the snapshot has no cover or decoding fails;
/// the caller is expected to just omit the album-art fields in that
/// case.
fn decode_cover_bitmap<'a>(
    env: &mut Env<'a>,
    snap: &Snapshot,
) -> Result<Option<JObject<'a>>, JniError> {
    let Some(bytes) = snap.cover_bytes.as_ref() else {
        return Ok(None);
    };
    let data = bytes.as_ref();
    if data.is_empty() {
        return Ok(None);
    }
    let arr = env.new_byte_array(data.len())?;
    // Reinterpret &[u8] as &[i8] for JNI (jbyte is i8).
    let signed: &[i8] =
        unsafe { std::slice::from_raw_parts(data.as_ptr() as *const i8, data.len()) };
    #[allow(deprecated)]
    env.set_byte_array_region(&arr, 0, signed)?;

    let cls = env.find_class(jni_str!("android/graphics/BitmapFactory"))?;
    let bitmap = env
        .call_static_method(
            &cls,
            jni_str!("decodeByteArray"),
            jni_sig!("([BII)Landroid/graphics/Bitmap;"),
            &[
                JValue::Object(&arr),
                JValue::Int(0),
                JValue::Int(data.len() as i32),
            ],
        )?
        .l()?;
    if bitmap.is_null() {
        return Ok(None);
    }
    Ok(Some(bitmap))
}

fn key<'a>(env: &mut Env<'a>, name: &jni::strings::JNIStr) -> Result<JObject<'a>, JniError> {
    env.get_static_field(
        jni_str!("android/media/MediaMetadata"),
        name,
        jni_sig!("Ljava/lang/String;"),
    )?
    .l()
}

fn put_string(
    env: &mut Env,
    builder: &JObject,
    key: &JObject,
    value: &JObject,
) -> Result<(), JniError> {
    env.call_method(
        builder,
        jni_str!("putString"),
        jni_sig!("(Ljava/lang/String;Ljava/lang/String;)Landroid/media/MediaMetadata$Builder;"),
        &[JValue::Object(key), JValue::Object(value)],
    )?;
    Ok(())
}

// ---- playback state ----

// Android calls `MediaSessionCallback` only for what is listed here.
const ACT_STOP: i64 = 1;
const ACT_PAUSE: i64 = 1 << 1;
const ACT_PLAY: i64 = 1 << 2;
const ACT_SKIP_PREV: i64 = 1 << 4;
const ACT_SKIP_NEXT: i64 = 1 << 5;
const ACT_SEEK_TO: i64 = 1 << 8;
const ACT_PLAY_PAUSE: i64 = 1 << 9;

const STATE_PAUSED: i32 = 2;
const STATE_PLAYING: i32 = 3;

fn push_playback_state(
    env: &mut Env,
    session: &GlobalObj,
    snap: &Snapshot,
) -> Result<(), JniError> {
    let builder_cls = env.find_class(jni_str!("android/media/session/PlaybackState$Builder"))?;
    let builder = env.new_object(&builder_cls, jni_sig!("()V"), &[])?;

    let actions = ACT_STOP
        | ACT_PAUSE
        | ACT_PLAY
        | ACT_SKIP_PREV
        | ACT_SKIP_NEXT
        | ACT_SEEK_TO
        | ACT_PLAY_PAUSE;
    env.call_method(
        &builder,
        jni_str!("setActions"),
        jni_sig!("(J)Landroid/media/session/PlaybackState$Builder;"),
        &[JValue::Long(actions)],
    )?;

    let state = if snap.playing {
        STATE_PLAYING
    } else {
        STATE_PAUSED
    };
    env.call_method(
        &builder,
        jni_str!("setState"),
        jni_sig!("(IJF)Landroid/media/session/PlaybackState$Builder;"),
        &[
            JValue::Int(state),
            JValue::Long(snap.position_ms as i64),
            JValue::Float(if snap.playing { 1.0 } else { 0.0 }),
        ],
    )?;

    let state_obj = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!("()Landroid/media/session/PlaybackState;"),
            &[],
        )?
        .l()?;
    env.call_method(
        session.as_ref(),
        jni_str!("setPlaybackState"),
        jni_sig!("(Landroid/media/session/PlaybackState;)V"),
        &[JValue::Object(&state_obj)],
    )?;
    Ok(())
}

// ---- notification ----

/// Build the notification without posting it. Callers either hand it
/// to the foreground service (first call) or to NotificationManager
/// (subsequent calls).
fn build_notification<'a>(
    env: &mut Env<'a>,
    session: &GlobalObj,
    snap: &Snapshot,
) -> Result<JObject<'a>, JniError> {
    let context = get_context(env)?;

    let builder_cls = env.find_class(jni_str!("android/app/Notification$Builder"))?;
    let channel_id = env.new_string(CHANNEL_ID)?;
    let builder = env.new_object(
        &builder_cls,
        jni_sig!("(Landroid/content/Context;Ljava/lang/String;)V"),
        &[
            JValue::Object(&context),
            JValue::Object(channel_id.as_ref()),
        ],
    )?;

    let title = env.new_string(&snap.track.title)?;
    let text = env.new_string(&snap.track.artist)?;
    chain_set_charseq(env, &builder, jni_str!("setContentTitle"), title.as_ref())?;
    chain_set_charseq(env, &builder, jni_str!("setContentText"), text.as_ref())?;

    // Large icon = album art. Decoded separately from the one used
    // in MediaMetadata so each Bitmap is owned by its own JNI
    // reference frame (handing the same bitmap to both settings
    // works but adds a cross-thread ref that we don't need).
    if let Some(bitmap) = decode_cover_bitmap(env, snap)? {
        env.call_method(
            &builder,
            jni_str!("setLargeIcon"),
            jni_sig!("(Landroid/graphics/Bitmap;)Landroid/app/Notification$Builder;"),
            &[JValue::Object(&bitmap)],
        )?;
    }

    let small_icon = own_drawable_id(env, &context, "ic_notification")?;
    env.call_method(
        &builder,
        jni_str!("setSmallIcon"),
        jni_sig!("(I)Landroid/app/Notification$Builder;"),
        &[JValue::Int(small_icon)],
    )?;
    let tap = show_player(env)?;
    env.call_method(
        &builder,
        jni_str!("setContentIntent"),
        jni_sig!("(Landroid/app/PendingIntent;)Landroid/app/Notification$Builder;"),
        &[JValue::Object(&tap)],
    )?;
    chain_set_bool(env, &builder, jni_str!("setOnlyAlertOnce"), true)?;
    chain_set_bool(env, &builder, jni_str!("setOngoing"), snap.playing)?;
    chain_set_bool(env, &builder, jni_str!("setShowWhen"), false)?;

    add_action(
        env,
        &context,
        &builder,
        "ic_media_previous",
        say().previous,
        ACTION_PREV,
    )?;
    if snap.playing {
        add_action(
            env,
            &context,
            &builder,
            "ic_media_pause",
            say().pause,
            ACTION_PAUSE,
        )?;
    } else {
        add_action(
            env,
            &context,
            &builder,
            "ic_media_play",
            say().play,
            ACTION_PLAY,
        )?;
    }
    add_action(
        env,
        &context,
        &builder,
        "ic_media_next",
        say().next,
        ACTION_NEXT,
    )?;

    let style_cls = env.find_class(jni_str!("android/app/Notification$MediaStyle"))?;
    let style = env.new_object(&style_cls, jni_sig!("()V"), &[])?;
    let token = env
        .call_method(
            session.as_ref(),
            jni_str!("getSessionToken"),
            jni_sig!("()Landroid/media/session/MediaSession$Token;"),
            &[],
        )?
        .l()?;
    env.call_method(
        &style,
        jni_str!("setMediaSession"),
        jni_sig!(
            "(Landroid/media/session/MediaSession$Token;)Landroid/app/Notification$MediaStyle;"
        ),
        &[JValue::Object(&token)],
    )?;
    let compact = env.new_int_array(3)?;
    compact.set_region(env, 0, &[0i32, 1, 2])?;
    env.call_method(
        &style,
        jni_str!("setShowActionsInCompactView"),
        jni_sig!("([I)Landroid/app/Notification$MediaStyle;"),
        &[JValue::Object(&compact)],
    )?;
    env.call_method(
        &builder,
        jni_str!("setStyle"),
        jni_sig!("(Landroid/app/Notification$Style;)Landroid/app/Notification$Builder;"),
        &[JValue::Object(&style)],
    )?;

    let notification = env
        .call_method(
            &builder,
            jni_str!("build"),
            jni_sig!("()Landroid/app/Notification;"),
            &[],
        )?
        .l()?;
    Ok(notification)
}

/// `Context.startForegroundService(new Intent(ctx, PlaybackService.class)
///       .putExtra("notification", notif))`
///
/// Android requires the service to call `startForeground(id, notif)` within
/// 5 seconds of startForegroundService(), which is why we pass the already
/// built notification as an Intent extra and have the Java service simply
/// hand it back through `startForeground`.
/// Look up `com.esound.rs.PlaybackService` through the application's
/// own class loader. `env.find_class` goes through the system class
/// loader, which under a NativeActivity does NOT know about the
/// classes we shipped in our own `classes.dex` (that one lives on
/// the activity's loader). The resulting `Class<?>` is handed back
/// as a plain `JObject` because the `Intent(Context, Class)`
/// constructor accepts any Class.
fn load_service_class<'a>(env: &mut Env<'a>, context: &JObject) -> Result<JObject<'a>, JniError> {
    let loader = env
        .call_method(
            context,
            jni_str!("getClassLoader"),
            jni_sig!("()Ljava/lang/ClassLoader;"),
            &[],
        )?
        .l()?;
    let name = env.new_string("com.esound.rs.PlaybackService")?;
    env.call_method(
        &loader,
        jni_str!("loadClass"),
        jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
        &[JValue::Object(name.as_ref())],
    )?
    .l()
}

fn start_service(env: &mut Env, notification: &JObject) -> Result<(), JniError> {
    let context = get_context(env)?;
    let service_cls = load_service_class(env, &context)?;
    let intent_cls = env.find_class(jni_str!("android/content/Intent"))?;
    let intent = env.new_object(
        &intent_cls,
        jni_sig!("(Landroid/content/Context;Ljava/lang/Class;)V"),
        &[JValue::Object(&context), JValue::Object(&service_cls)],
    )?;
    let extra_name = env.new_string("notification")?;
    env.call_method(
        &intent,
        jni_str!("putExtra"),
        jni_sig!("(Ljava/lang/String;Landroid/os/Parcelable;)Landroid/content/Intent;"),
        &[
            JValue::Object(extra_name.as_ref()),
            JValue::Object(notification),
        ],
    )?;
    env.call_method(
        &context,
        jni_str!("startForegroundService"),
        jni_sig!("(Landroid/content/Intent;)Landroid/content/ComponentName;"),
        &[JValue::Object(&intent)],
    )?;
    log::info!("started PlaybackService (foreground)");
    Ok(())
}

/// `Context.stopService(new Intent(ctx, PlaybackService.class))` — tears
/// down the foreground service, which also lets Android drop the
/// media-playback-type restriction and the "app is running in the
/// background" shade entry.
fn stop_service(env: &mut Env) -> Result<(), JniError> {
    let context = get_context(env)?;
    let service_cls = load_service_class(env, &context)?;
    let intent_cls = env.find_class(jni_str!("android/content/Intent"))?;
    let intent = env.new_object(
        &intent_cls,
        jni_sig!("(Landroid/content/Context;Ljava/lang/Class;)V"),
        &[JValue::Object(&context), JValue::Object(&service_cls)],
    )?;
    env.call_method(
        &context,
        jni_str!("stopService"),
        jni_sig!("(Landroid/content/Intent;)Z"),
        &[JValue::Object(&intent)],
    )?;
    log::info!("stopped PlaybackService");
    Ok(())
}

fn chain_set_charseq(
    env: &mut Env,
    builder: &JObject,
    method: &jni::strings::JNIStr,
    value: &JObject,
) -> Result<(), JniError> {
    env.call_method(
        builder,
        method,
        jni_sig!("(Ljava/lang/CharSequence;)Landroid/app/Notification$Builder;"),
        &[JValue::Object(value)],
    )?;
    Ok(())
}

fn chain_set_bool(
    env: &mut Env,
    builder: &JObject,
    method: &jni::strings::JNIStr,
    value: bool,
) -> Result<(), JniError> {
    env.call_method(
        builder,
        method,
        jni_sig!("(Z)Landroid/app/Notification$Builder;"),
        &[JValue::Bool(value)],
    )?;
    Ok(())
}

fn add_action(
    env: &mut Env,
    context: &JObject,
    builder: &JObject,
    icon_name: &str,
    title: &str,
    action: &str,
) -> Result<(), JniError> {
    let icon = system_drawable_id(env, icon_name).unwrap_or(0);
    let title_j = env.new_string(title)?;

    let intent_cls = env.find_class(jni_str!("android/content/Intent"))?;
    let action_j = env.new_string(action)?;
    let intent = env.new_object(
        &intent_cls,
        jni_sig!("(Ljava/lang/String;)V"),
        &[JValue::Object(action_j.as_ref())],
    )?;

    let pkg = env
        .call_method(
            context,
            jni_str!("getPackageName"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;
    env.call_method(
        &intent,
        jni_str!("setPackage"),
        jni_sig!("(Ljava/lang/String;)Landroid/content/Intent;"),
        &[JValue::Object(&pkg)],
    )?;

    let flags: i32 = 0x08000000 | 0x04000000;
    let request_code = match action {
        ACTION_PLAY => 1,
        ACTION_PAUSE => 2,
        ACTION_NEXT => 3,
        ACTION_PREV => 4,
        _ => 0,
    };
    let pi_cls = env.find_class(jni_str!("android/app/PendingIntent"))?;
    let pi = env
        .call_static_method(
            &pi_cls,
            jni_str!("getBroadcast"),
            jni_sig!(
                "(Landroid/content/Context;ILandroid/content/Intent;I)Landroid/app/PendingIntent;"
            ),
            &[
                JValue::Object(context),
                JValue::Int(request_code),
                JValue::Object(&intent),
                JValue::Int(flags),
            ],
        )?
        .l()?;

    let ab_cls = env.find_class(jni_str!("android/app/Notification$Action$Builder"))?;
    let action_builder = env.new_object(
        &ab_cls,
        jni_sig!("(ILjava/lang/CharSequence;Landroid/app/PendingIntent;)V"),
        &[
            JValue::Int(icon),
            JValue::Object(title_j.as_ref()),
            JValue::Object(&pi),
        ],
    )?;
    let action_obj = env
        .call_method(
            &action_builder,
            jni_str!("build"),
            jni_sig!("()Landroid/app/Notification$Action;"),
            &[],
        )?
        .l()?;

    env.call_method(
        builder,
        jni_str!("addAction"),
        jni_sig!("(Landroid/app/Notification$Action;)Landroid/app/Notification$Builder;"),
        &[JValue::Object(&action_obj)],
    )?;
    Ok(())
}

/// A file in `res/drawable`, which the build only numbers for Java.
fn own_drawable_id(env: &mut Env, context: &JObject, name: &str) -> Result<i32, JniError> {
    let resources = env
        .call_method(
            context,
            jni_str!("getResources"),
            jni_sig!("()Landroid/content/res/Resources;"),
            &[],
        )?
        .l()?;
    let package = env
        .call_method(
            context,
            jni_str!("getPackageName"),
            jni_sig!("()Ljava/lang/String;"),
            &[],
        )?
        .l()?;
    let name = env.new_string(name)?;
    let kind = env.new_string("drawable")?;
    env.call_method(
        &resources,
        jni_str!("getIdentifier"),
        jni_sig!("(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)I"),
        &[
            JValue::Object(name.as_ref()),
            JValue::Object(kind.as_ref()),
            JValue::Object(&package),
        ],
    )?
    .i()
}

fn system_drawable_id(env: &mut Env, name: &str) -> Option<i32> {
    use jni::strings::JNIString;
    let cls = env.find_class(jni_str!("android/R$drawable")).ok()?;
    let name_jni = JNIString::from(name);
    let id = env
        .get_static_field(&cls, &name_jni, jni_sig!("I"))
        .ok()?
        .i()
        .ok()?;
    Some(id)
}
