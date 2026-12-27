#![feature(portable_simd)]
#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]
// They are `const`, but on Android clippy only sees what the macro makes of it.
#![cfg_attr(target_os = "android", allow(clippy::missing_const_for_thread_local))]

//! Sonzeira — a Rust/egui music player: browse, search, play, favorite,
//! download and build playlists. The crate and the Android package keep its
//! first name, eSound-rs.
//!
//! [`search`] and [`deezer`] find music, [`youtube`] and [`source`] its audio,
//! [`player`] plays it and [`app`] is what the listener sees. [`engine`] runs
//! the network and disk work between them. While the app is out of sight,
//! [`media_session`] stands for it on Android, and an icon next to the clock on
//! Windows.

mod answer;
pub mod app;
pub mod audio;
pub mod cover;
pub mod deezer;
pub mod engine;
pub mod http;
pub mod http3;
pub mod icons;
pub mod language;
pub mod lyrics;
pub mod media_session;
pub mod models;
pub mod player;
pub mod queue;
pub mod search;
pub mod simd;
pub mod source;
pub mod storage;
pub mod theme;
#[cfg(windows)]
mod tray;
pub mod tunnel;
pub mod updater;
#[cfg(any(windows, target_os = "android"))]
mod window;
pub mod youtube;

use app::EsoundApp;

/// What the listener knows the app by. `AndroidManifest.xml` and `build.rs` have
/// it for what the systems show.
pub const NAME: &str = "Sonzeira";

/// Process-wide handle to the Android activity. Captured once in
/// `android_main` before the value is moved into the window, so the UI layer
/// can ask the system for live window insets (status bar at the top, gesture
/// / 3-button bar at the bottom) via `AndroidApp::content_rect`. Desktop
/// builds never touch it.
#[cfg(target_os = "android")]
pub static ANDROID_APP: std::sync::OnceLock<android_activity::AndroidApp> =
    std::sync::OnceLock::new();

/// Shared window configuration. On a computer, the window starts as large as
/// the screen, and gets the size here when the listener makes it smaller.
fn window() -> egui::ViewportBuilder {
    egui::ViewportBuilder::default()
        .with_maximized(true)
        .with_inner_size([1040.0, 720.0])
        .with_min_inner_size([760.0, 520.0])
        .with_title(NAME)
}

/// Run the app on Windows.
#[cfg(windows)]
pub fn run() -> anyhow::Result<()> {
    let Some(calls) = tray::Calls::first(&storage::Store::base_dir()) else {
        log::info!("the app runs already, and shows its window");
        return Ok(());
    };
    window::run(window(), move |ctx| {
        EsoundApp::new(ctx, &theme::icon()).with_tray(calls, ctx)
    })?;
    updater::start_new();
    Ok(())
}

/// Run the app on other computers, where eframe opens the window.
#[cfg(not(any(windows, target_os = "android")))]
pub fn run() -> anyhow::Result<()> {
    use std::sync::Arc;
    let icon = Arc::new(theme::icon());
    let options = eframe::NativeOptions {
        viewport: window().with_icon(Arc::clone(&icon)),
        ..Default::default()
    };
    eframe::run_native(
        "esound-rs",
        options,
        Box::new(move |cc| Ok(Box::new(EsoundApp::new(&cc.egui_ctx, &icon)))),
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    updater::start_new();
    Ok(())
}

/// Satisfy a C++ runtime symbol that Oboe's static C++ library references
/// but doesn't define. `__cxa_pure_virtual` is called when a pure-virtual
/// method is invoked unexpectedly (i.e. a compiler-enforced "cannot happen"
/// branch); `std::process::abort` matches the semantics of the default
/// libc++ implementation. Without this stub, `dlopen` of our native lib
/// fails with "cannot locate symbol __cxa_pure_virtual".
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "C" fn __cxa_pure_virtual() {
    std::process::abort();
}

/// Android entry point. Built only for the Android target; the desktop build
/// never compiles this, so it has no effect on the host toolchain.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(android_app: android_activity::AndroidApp) {
    // SAFETY: called once at startup before any other threads are spawned.
    unsafe {
        std::env::set_var("RUST_BACKTRACE", "full");
    }
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info),
    );

    // reqwest is built with `rustls-no-provider`, so install ring as the
    // process-wide rustls crypto provider before any HTTPS request.
    let _ = http::provider().install_default();

    // Point local storage (library/playlists/downloads) at the app's private
    // data dir, since `directories` can't resolve one on Android.
    if let Some(path) = android_app.internal_data_path() {
        // SAFETY: set once at startup before other threads/HTTP run.
        unsafe {
            std::env::set_var("ESOUND_DATA_DIR", path);
        }
    }

    // Stash a clone before the window takes the value so the UI layer can query
    // live window insets from any frame.
    let _ = ANDROID_APP.set(android_app.clone());

    // What Android shows for the app has names as well.
    language::speak(None);

    // Spin up the lock-screen / notification media session. Safe to
    // call before the window takes over: ndk_context has already been
    // populated by android-activity by the time android_main runs.
    if let Err(e) = media_session::init() {
        log::warn!("media_session::init: {e:?}");
    }

    let open = |ctx: &egui::Context| EsoundApp::new(ctx, &theme::icon());
    if let Err(error) = window::run(window(), android_app, open) {
        log::error!("the window: {error:#}");
    }
}
