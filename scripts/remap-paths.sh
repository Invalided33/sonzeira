# Sourced by the build scripts. Panic messages name source files, and these
# flags keep the folders of this computer out of the published ones.
remap_paths() {
    local pair folder
    for pair in "${CARGO_HOME:-$HOME/.cargo}=cargo" "${RUSTUP_HOME:-$HOME/.rustup}=rustup" "$PWD=sonzeira"; do
        folder="${pair%=*}"
        if command -v cygpath > /dev/null; then folder="$(cygpath -w "$folder")"; fi
        printf -- '--remap-path-prefix=%s=%s ' "$folder" "${pair##*=}"
    done
}

# The same for the assertions of libopus, which is C.
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
if command -v cygpath > /dev/null; then cargo_home="$(cygpath -m "$cargo_home")"; fi
export CFLAGS_aarch64_linux_android="-ffile-prefix-map=$cargo_home=cargo"
export CFLAGS_x86_64_linux_android="$CFLAGS_aarch64_linux_android"
export CFLAGS_x86_64_pc_windows_msvc="-d1trimfile:${cargo_home//\//\\}\\"
