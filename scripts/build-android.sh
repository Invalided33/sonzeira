#!/usr/bin/env bash
# Build the Android release APK.
#
# Keeps all the toolchain env vars in one place so the YouTube Opus
# pipeline can cross-compile its one C dependency (libopus via
# opus-head-sys → cmake-rs) against the Android NDK without the user
# having to remember cmake generator flags.
#
# Prereqs (install once):
#   - Android SDK + NDK 27.3.13750724 under C:\Android\sdk
#   - JDK 17 (any vendor) under %JAVA_HOME%
#   - CMake  (ships with VS BuildTools or install standalone)
#   - Ninja  (drop-in binary; cmake-rs defaults to MSBuild without it)
#
# Running:
#   bash scripts/build-android.sh
#
# The resulting APK lands in
#   target/release/apk/esound-rs.apk
#
# Signing: Android only updates an app with one signed by the same key. The key
# and its password are not in the repository. `signing.env` names them:
#   CARGO_APK_RELEASE_KEYSTORE=release.keystore
#   CARGO_APK_RELEASE_KEYSTORE_PASSWORD=...
# Without that file, the script creates a key for this copy of the project.

set -euo pipefail

# ESOUND_SIMD=1 builds the portable SIMD volume kernel with a pinned nightly.
# rustup target add --toolchain nightly-2026-12-15 aarch64-linux-android x86_64-linux-android
features=()
if [[ "${ESOUND_SIMD:-0}" == 1 ]]; then
    export RUSTUP_TOOLCHAIN=nightly-2026-12-15
    features=(--features portable-simd)
fi

# --- toolchain locations (edit if yours differ) -------------------------

export ANDROID_HOME="${ANDROID_HOME:-C:\\Android\\sdk}"
export ANDROID_NDK_ROOT="${ANDROID_NDK_ROOT:-C:\\Android\\sdk\\ndk\\27.3.13750724}"
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$ANDROID_NDK_ROOT}"
export JAVA_HOME="${JAVA_HOME:-C:\\Program Files\\Microsoft\\jdk-17.0.21.21-hotspot}"

# NDK's prebuilt LLVM toolchain. The .cmd shims make Rust's cc crate
# pick up the right --target per ABI.
TOOLCHAIN="C:\\Android\\sdk\\ndk\\27.3.13750724\\toolchains\\llvm\\prebuilt\\windows-x86_64\\bin"
NINJA_DIR="${NINJA_DIR:-$HOME/bin}"
CMAKE_DIR="${CMAKE_DIR:-/c/Program Files (x86)/Microsoft Visual Studio/18/BuildTools/Common7/IDE/CommonExtensions/Microsoft/CMake/CMake/bin}"

export PATH="$NINJA_DIR:$CMAKE_DIR:/c/Android/sdk/ndk/27.3.13750724/toolchains/llvm/prebuilt/windows-x86_64/bin:$PATH"

# --- cross-compile env (per-target CC / linker) --------------------------

export CC_aarch64_linux_android="$TOOLCHAIN\\aarch64-linux-android26-clang.cmd"
export CC_x86_64_linux_android="$TOOLCHAIN\\x86_64-linux-android26-clang.cmd"
export CXX_aarch64_linux_android="$TOOLCHAIN\\aarch64-linux-android26-clang++.cmd"
export CXX_x86_64_linux_android="$TOOLCHAIN\\x86_64-linux-android26-clang++.cmd"
export AR_aarch64_linux_android="$TOOLCHAIN\\llvm-ar.exe"
export AR_x86_64_linux_android="$TOOLCHAIN\\llvm-ar.exe"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$TOOLCHAIN\\aarch64-linux-android26-clang.cmd"
export CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER="$TOOLCHAIN\\x86_64-linux-android26-clang.cmd"

# --- cmake-rs settings for libopus --------------------------------------

# Use Ninja instead of cmake-rs's default (MSBuild / VS projects),
# which can't cross-compile to Android.
export CMAKE_GENERATOR="Ninja"
# Route every CMake project through the NDK toolchain file so the
# right sysroot, -target, and -D flags land.
export CMAKE_TOOLCHAIN_FILE="C:\\Android\\sdk\\ndk\\27.3.13750724\\build\\cmake\\android.toolchain.cmake"
# cmake 4.x refuses `cmake_minimum_required(VERSION <3.5)`. libopus
# still declares 2.6; allow it.
export CMAKE_POLICY_VERSION_MINIMUM=3.5
export ANDROID_PLATFORM=26

# --- 16 KB page alignment ------------------------------------------
#
# Android 15 ships devices (Pixel 9, Samsung A35, etc.) whose kernel
# runs on 16 KB memory pages. Any `.so` whose ELF LOAD segments are
# aligned to the NDK default of 4 KB fails to `dlopen` on those
# devices with "unsupported page size 16384", which manifests as the
# app crashing on launch in a loop. `-z max-page-size=16384` tells
# the Rust linker (clang under the hood) to lay segments out on
# 16 KB boundaries so the loader is happy on both page sizes.
#
# Setting RUSTFLAGS here guarantees the flag lands even if the
# per-target `.cargo/config.toml` rules happen to be masked by
# cargo-apk2's own invocation of cargo build.
export RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384"

# --- build --------------------------------------------------------------

cd "$(dirname "$0")/.."
source scripts/remap-paths.sh
export RUSTFLAGS="$RUSTFLAGS $(remap_paths)"

if [[ ! -f signing.env ]]; then
    password="$(openssl rand -hex 16)"
    "$(cygpath -u "$JAVA_HOME" 2>/dev/null || echo "$JAVA_HOME")/bin/keytool" -genkeypair \
        -keystore release.keystore -storepass "$password" -keypass "$password" \
        -alias app -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Sonzeira"
    printf 'CARGO_APK_RELEASE_KEYSTORE=release.keystore\nCARGO_APK_RELEASE_KEYSTORE_PASSWORD=%s\n' \
        "$password" > signing.env
fi
set -a; source signing.env; set +a
CARGO_APK_RELEASE_KEYSTORE="$(realpath "$CARGO_APK_RELEASE_KEYSTORE")"
if command -v cygpath > /dev/null; then
    CARGO_APK_RELEASE_KEYSTORE="$(cygpath -m "$CARGO_APK_RELEASE_KEYSTORE")"
fi

# Build the two ABIs individually so ANDROID_ABI (required by the NDK
# toolchain file) gets the right value for each one. Doing both via a
# single `cargo apk2 build` can mix cmake flags from one ABI into the
# other.
ANDROID_ABI=arm64-v8a cargo build --target aarch64-linux-android --lib --release "${features[@]}"
ANDROID_ABI=x86_64    cargo build --target x86_64-linux-android  --lib --release "${features[@]}"

# cargo-apk2 reuses its javac output directory. Drop only compiled classes
# from our own package so deleted Java sources cannot linger in the DEX.
rm -f -- target/release/apk/classes/com/esound/rs/*.class

# Package the resulting libraries into a signed APK. This step
# itself only touches Rust artifacts already on disk; no new C code
# gets compiled here.
ANDROID_ABI=arm64-v8a cargo apk2 build --lib --release "${features[@]}"

# --- 16 KB page-size post-processing -------------------------------
#
# Beyond the ELF LOAD alignment (handled by `RUSTFLAGS` above),
# Android 15 devices with 16 KB kernel pages also need:
#
#   1. `.so` entries in the APK stored uncompressed, so the loader
#      can `mmap` them straight out of the zip. cargo-apk2 defaults
#      to Deflate, which forces an alloc-and-copy that Android's
#      loader currently refuses to carry out on 16 KB-page kernels.
#   2. Each `.so` entry's offset inside the APK aligned to 16384
#      bytes, so `mmap` lands on a kernel page boundary.
#
# `cargo apk2` doesn't expose either knob, so we rewrite the zip
# with `zipalign -P 16 -p` after the build and resign with the same
# keystore. This is the exact pattern the Android build-tools docs
# recommend for 16 KB readiness.

APK_IN="target/release/apk/esound-rs.apk"
APK_WORK="target/release/apk/esound-rs.unaligned.apk"
APK_OUT="target/release/apk/esound-rs.apk"

# Step 1: rebuild the zip with .so entries stored (no deflate).
# zipalign's `-p` + `-P 16` page-aligns uncompressed .so entries
# but doesn't change compressed → stored. Do that with python.
python - <<'PY'
import zipfile, shutil, os
src = "target/release/apk/esound-rs.apk"
dst = "target/release/apk/esound-rs.rezip.apk"
with zipfile.ZipFile(src) as zi, zipfile.ZipFile(dst, "w") as zo:
    for info in zi.infolist():
        data = zi.read(info.filename)
        new_info = zipfile.ZipInfo(info.filename, date_time=info.date_time)
        new_info.external_attr = info.external_attr
        # Store .so uncompressed so the Android loader can mmap it
        # directly out of the APK. Everything else keeps its Deflate
        # setting to avoid blowing up the APK size.
        if info.filename.endswith(".so"):
            new_info.compress_type = zipfile.ZIP_STORED
        else:
            new_info.compress_type = info.compress_type
        zo.writestr(new_info, data)
shutil.move(dst, src)
PY

# Step 2: zipalign with -P 16 so uncompressed .so offsets land on
# 16 KB boundaries. This also handles the regular 4-byte entry
# alignment zipalign has always done.
ZIPALIGN="$(ls /c/Android/sdk/build-tools/*/zipalign.exe 2>/dev/null | sort -V | tail -n 1)"
if [ -z "$ZIPALIGN" ]; then
    echo "ERROR: zipalign not found — install Android build-tools 35+"
    exit 1
fi
mv "$APK_OUT" "$APK_WORK"
# `-P 16` implies `-p` with 16 KB page alignment for uncompressed
# .so entries; `-p` and `-P` are mutually exclusive. `4` is the
# minimum alignment for every other zip entry.
"$ZIPALIGN" -f -v -P 16 4 "$APK_WORK" "$APK_OUT" 2>&1 | tail -n 3
rm -f "$APK_WORK"

# Step 3: re-sign with the release keystore the build was signed
# with originally. `apksigner` understands the zipalign-first
# convention; `jarsigner` would mis-align the zip.
APKSIGNER="$(ls /c/Android/sdk/build-tools/*/apksigner.bat 2>/dev/null | sort -V | tail -n 1)"
if [ -z "$APKSIGNER" ]; then
    echo "ERROR: apksigner not found — install Android build-tools 35+"
    exit 1
fi
"$APKSIGNER" sign \
    --ks "$CARGO_APK_RELEASE_KEYSTORE" \
    --ks-pass env:CARGO_APK_RELEASE_KEYSTORE_PASSWORD \
    --key-pass env:CARGO_APK_RELEASE_KEYSTORE_PASSWORD \
    --v2-signing-enabled true \
    --v3-signing-enabled true \
    "$APK_OUT" 2>&1 | tail -n 3

echo
echo "APK built at target/release/apk/esound-rs.apk (16 KB page compatible)"
