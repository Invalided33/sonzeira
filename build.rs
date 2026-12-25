//! Build script.
//!
//! Only job today: when targeting Android, link the shared C++ runtime
//! (`libc++_shared.so` from the NDK). The `oboe` crate ships Oboe as a
//! prebuilt static library compiled against libc++ but doesn't itself
//! pull in the runtime symbols (`__cxa_pure_virtual`,
//! `__gxx_personality_v0`, etc.), so without this line the final shared
//! object fails to `dlopen` with "cannot locate symbol".
//!
//! `cargo-apk2` automatically bundles `libc++_shared.so` next to our
//! own `.so` inside the APK's `lib/<ABI>/` directory whenever the link
//! line mentions it, so one line here is enough — no manifest edits or
//! extra copy steps needed.

#![deny(clippy::redundant_clone)]
#![deny(clippy::clone_on_copy)]
#![warn(clippy::clone_on_ref_ptr)]
#![warn(clippy::unnecessary_to_owned)]

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "android" {
        println!("cargo:rustc-link-lib=dylib=c++_shared");
    }
}
