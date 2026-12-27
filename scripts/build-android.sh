#!/usr/bin/env bash
# Build the Android release APK.
#
# Keeps all the toolchain env vars in one place so the YouTube Opus
# pipeline can cross-compile its one C dependency (libopus via
# opus-head-sys → cmake-rs) against the Android NDK without the user
# having to remember cmake generator flags.
#
# Prereqs (install once):
#   - Android SDK (C:\Android\sdk or %ANDROID_HOME%) with an NDK, a platform
#     and build-tools 35 or later
#   - JDK 17 (any vendor) under %JAVA_HOME%
#   - CMake  (ships with VS BuildTools or install standalone)
#   - Ninja  (drop-in binary; cmake-rs defaults to MSBuild without it)
#   - cargo-apk2 1.4 or later (`cargo install cargo-apk2`)
#
# Running:
#   bash scripts/build-android.sh
#
# The resulting APK lands in
#   target/release/apk/esound-rs.apk
# and what the updates are made of, with the library for one processor only, in
#   target/release/apk/esound-rs-aarch64.apk and esound-rs-x86_64.apk
#
# Signing: Android only updates an app with one signed by the same key. The key
# and its password are not in the repository. `signing.env` names them:
#   CARGO_APK_RELEASE_KEYSTORE=release.keystore
#   CARGO_APK_RELEASE_KEYSTORE_PASSWORD=...
# Without that file, the script creates a key for this copy of the project.

set -euo pipefail

# Older versions make a manifest of their own without a word.
apk2="$(cargo apk2 --version | awk '{print $NF}')"
if [[ "$(printf '1.4.0\n%s\n' "$apk2" | sort -V | head -n 1)" != 1.4.0 ]]; then
    echo "ERROR: cargo-apk2 $apk2 is too old, run 'cargo install cargo-apk2'"; exit 1
fi

# --- toolchain locations -------------------------------------------------
#
# Set ANDROID_HOME if the SDK is somewhere else, ANDROID_NDK_ROOT for another
# NDK than the newest one in there, and CMAKE_DIR or NINJA_DIR for those tools.

cd "$(dirname "$0")/.."
export PATH="${NINJA_DIR:-$HOME/bin}:$PATH"
source scripts/toolchain.sh

# Windows has paths and endings of its own.
if command -v cygpath > /dev/null; then
    unix() { cygpath -u "$1"; }
    native() { cygpath -w "$1"; }
    exe=.exe cmd=.cmd bat=.bat
else
    unix() { printf '%s' "$1"; }
    native() { printf '%s' "$1"; }
    exe= cmd= bat=
fi

export ANDROID_HOME="${ANDROID_HOME:-C:\\Android\\sdk}"
sdk="$(unix "$ANDROID_HOME")"
ndk="${ANDROID_NDK_ROOT:-${ANDROID_NDK_HOME:-$(newest "$sdk"/ndk/*)}}"
[[ -n "$ndk" ]] || { echo "ERROR: no NDK in $sdk/ndk"; exit 1; }
ndk="$(unix "$ndk")"
export ANDROID_NDK_ROOT="$(native "$ndk")"
export ANDROID_NDK_HOME="$ANDROID_NDK_ROOT"
if [[ -z "${JAVA_HOME:-}" ]]; then
    export JAVA_HOME="$(native "$(newest "/c/Program Files/Microsoft/jdk-17"*)")"
fi

# --- cross-compile env (per-target CC / linker) --------------------------

# The oldest Android that the app runs on.
api="$(sed -n 's/^min_sdk_version = //p' Cargo.toml)"
# Named after the computer it runs on. The shims in there make Rust's cc crate
# pick up the right --target per ABI.
llvm="$(newest "$ndk"/toolchains/llvm/prebuilt/*)/bin"
export PATH="$llvm:$PATH"
for arch in aarch64 x86_64; do
    clang="$llvm/$arch-linux-android$api-clang"
    export "CC_${arch}_linux_android=$(native "$clang$cmd")"
    export "CXX_${arch}_linux_android=$(native "$clang++$cmd")"
    export "AR_${arch}_linux_android=$(native "$llvm/llvm-ar$exe")"
    export "CARGO_TARGET_${arch^^}_LINUX_ANDROID_LINKER=$(native "$clang$cmd")"
done

# --- cmake-rs settings for libopus --------------------------------------

# Use Ninja instead of cmake-rs's default (MSBuild / VS projects),
# which can't cross-compile to Android.
export CMAKE_GENERATOR="Ninja"
# Route every CMake project through the NDK toolchain file so the
# right sysroot, -target, and -D flags land.
export CMAKE_TOOLCHAIN_FILE="$(native "$ndk/build/cmake/android.toolchain.cmake")"
# cmake 4.x refuses `cmake_minimum_required(VERSION <3.5)`. libopus
# still declares 2.6; allow it.
export CMAKE_POLICY_VERSION_MINIMUM=3.5
export ANDROID_PLATFORM="$api"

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

# --- manifest -----------------------------------------------------------

# Only Cargo.toml has the versions. Android compares the number, which goes on
# from what cargo-apk2 gave to the versions before 0.6.0.
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)"
IFS=. read -r major minor patch <<< "$version"
mkdir -p target
sed -e "s/\${versionName}/$version/" \
    -e "s/\${versionCode}/$((1 << 24 | major << 16 | minor << 8 | patch))/" \
    -e "s/\${minSdkVersion}/$api/" \
    -e "s/\${targetSdkVersion}/$(sed -n 's/^target_sdk_version = //p' Cargo.toml)/" \
    AndroidManifest.xml > target/AndroidManifest.xml

# --- build --------------------------------------------------------------

# Installs the toolchain of rust-toolchain.toml as well, if it is not there yet.
rustup target add aarch64-linux-android x86_64-linux-android
export RUSTFLAGS="$RUSTFLAGS $(remap_paths)"

if [[ ! -f signing.env ]]; then
    password="$(openssl rand -hex 16)"
    "$(unix "$JAVA_HOME")/bin/keytool" -genkeypair \
        -keystore release.keystore -storepass "$password" -keypass "$password" \
        -alias app -keyalg RSA -keysize 2048 -validity 10000 -dname "CN=Sonzeira"
    printf 'CARGO_APK_RELEASE_KEYSTORE=release.keystore\nCARGO_APK_RELEASE_KEYSTORE_PASSWORD=%s\n' \
        "$password" > signing.env
fi
set -a; source signing.env; set +a
CARGO_APK_RELEASE_KEYSTORE="$(native "$(realpath "$CARGO_APK_RELEASE_KEYSTORE")")"

# Build the two ABIs individually so ANDROID_ABI (required by the NDK
# toolchain file) gets the right value for each one. Doing both via a
# single `cargo apk2 build` can mix cmake flags from one ABI into the
# other.
ANDROID_ABI=arm64-v8a cargo build --target aarch64-linux-android --lib --release
ANDROID_ABI=x86_64    cargo build --target x86_64-linux-android  --lib --release

# cargo-apk2 reuses its javac output directory. Drop only compiled classes
# from our own package so deleted Java sources cannot linger in the DEX.
rm -f -- target/release/apk/classes/com/esound/rs/*.class

# Package the resulting libraries into a signed APK. This step
# itself only touches Rust artifacts already on disk; no new C code
# gets compiled here. It warns that Cargo.toml has no activities, because
# it does not look into the manifest.
ANDROID_ABI=arm64-v8a cargo apk2 build --lib --release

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

APK="target/release/apk/esound-rs"

ZIPALIGN="$(newest "$sdk"/build-tools/*/zipalign$exe)"
if [ -z "$ZIPALIGN" ]; then
    echo "ERROR: zipalign not found — install Android build-tools 35+"
    exit 1
fi
APKSIGNER="$(newest "$sdk"/build-tools/*/apksigner$bat)"
if [ -z "$APKSIGNER" ]; then
    echo "ERROR: apksigner not found — install Android build-tools 35+"
    exit 1
fi

# finish_apk OUT ABI... : an APK from what cargo-apk2 made, with the libraries
# for these processors.
finish_apk() {
    local out="$1"; shift

    # Step 1: rebuild the zip with .so entries stored (no deflate).
    # zipalign's `-p` + `-P 16` page-aligns uncompressed .so entries
    # but doesn't change compressed → stored. Do that with python.
    python - "$APK.packaged.apk" "$out.unaligned.apk" "$@" <<'PY'
import sys, zipfile
src, dst, *abis = sys.argv[1:]
with zipfile.ZipFile(src) as zi, zipfile.ZipFile(dst, "w") as zo:
    for info in zi.infolist():
        folder, _, rest = info.filename.partition("/")
        if folder == "lib" and rest.split("/")[0] not in abis:
            continue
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
PY

    # Step 2: zipalign with -P 16 so uncompressed .so offsets land on
    # 16 KB boundaries. This also handles the regular 4-byte entry
    # alignment zipalign has always done.
    # `-P 16` implies `-p` with 16 KB page alignment for uncompressed
    # .so entries; `-p` and `-P` are mutually exclusive. `4` is the
    # minimum alignment for every other zip entry.
    "$ZIPALIGN" -f -v -P 16 4 "$out.unaligned.apk" "$out" 2>&1 | tail -n 3
    rm -f "$out.unaligned.apk"

    # Step 3: re-sign with the release keystore the build was signed
    # with originally. `apksigner` understands the zipalign-first
    # convention; `jarsigner` would mis-align the zip.
    "$APKSIGNER" sign \
        --ks "$CARGO_APK_RELEASE_KEYSTORE" \
        --ks-pass env:CARGO_APK_RELEASE_KEYSTORE_PASSWORD \
        --key-pass env:CARGO_APK_RELEASE_KEYSTORE_PASSWORD \
        --v2-signing-enabled true \
        --v3-signing-enabled true \
        "$out" 2>&1 | tail -n 3
}

mv "$APK.apk" "$APK.packaged.apk"
finish_apk "$APK-aarch64.apk" arm64-v8a
finish_apk "$APK-x86_64.apk" x86_64
finish_apk "$APK.apk" arm64-v8a x86_64
rm -f "$APK.packaged.apk"

echo
echo "APK built at $APK.apk (16 KB page compatible)"
