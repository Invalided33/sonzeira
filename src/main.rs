// Desktop entry point. The real logic lives in the library crate so the same
// code can also be built as an Android `cdylib` (see `lib.rs::android_main`).

// Without this, Windows opens a console beside the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    esound_rs::run()
}
