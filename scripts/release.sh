#!/usr/bin/env bash
# Build the version in Cargo.toml and publish it as a release on GitHub, where
# the update button of the installed apps finds it (src/updater.rs).
#
#   bash scripts/release.sh            build into dist/ and publish
#   bash scripts/release.sh --build    only build into dist/
#
# Needs what build-android.sh needs, and `gh auth login`. Commit and push first:
# the release marks the current commit. It takes the notes from CHANGELOG.md.

set -euo pipefail
cd "$(dirname "$0")/.."

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
# GitHub shows each line break of the notes. Join the lines of an entry.
notes="$(awk -v v="## $version" '
    $0 == v {on = 1; next}
    /^## /  {on = 0}
    on      {if (!sub(/^  +/, " ")) printf "\n"; printf "%s", $0}
' CHANGELOG.md)"
[[ -n "$notes" ]] || { echo "CHANGELOG.md has no section '## $version'"; exit 1; }
if [[ "${1:-}" != --build && -n "$(git status --porcelain)" ]]; then
    echo "Commit your changes first."; exit 1
fi

rm -rf dist && mkdir dist
bash scripts/build-android.sh
cp target/release/apk/esound-rs.apk dist/Sonzeira.apk
if [[ "${OS:-}" == Windows_NT ]]; then
    source scripts/toolchain.sh
    # RUSTFLAGS replaces the flags in .cargo/config.toml.
    RUSTFLAGS="-C target-feature=+crt-static $(remap_paths)" \
        cargo build --release --bin esound-rs
    cp target/release/esound-rs.exe dist/Sonzeira-windows-x64.exe
fi

# What the update button fetches: packed, and nothing that only other devices
# need. The names end with what Rust calls the system and the processor.
updates=target/release/updates
rm -rf "$updates" && mkdir "$updates"
for arch in aarch64 x86_64; do
    cp "target/release/apk/esound-rs-$arch.apk" "$updates/update-android-$arch"
done
if [[ "${OS:-}" == Windows_NT ]]; then
    cp dist/Sonzeira-windows-x64.exe "$updates/update-windows-x86_64"
fi
jobs=()
for file in "$updates"/*; do
    cargo -Zscript run --quiet --release --manifest-path scripts/pack.rs -- \
        "$file" "dist/${file##*/}.br" &
    jobs+=($!)
done
for job in "${jobs[@]}"; do wait "$job"; done

VERSION="$version" python - "$updates" <<'PY'
import hashlib, json, os, pathlib, sys
dist = pathlib.Path("dist")
def about(path, **size):
    return {**size, "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
latest = {
    "version": os.environ["VERSION"],
    # Versions before 0.6.0 look for these.
    "files": {
        path.name: about(path, size=path.stat().st_size)
        for path in sorted(dist.glob("Sonzeira*"))
    },
    "updates": {
        f"{path.name}.br": about(
            path, size=(dist / f"{path.name}.br").stat().st_size, unpacked=path.stat().st_size
        )
        for path in sorted(pathlib.Path(sys.argv[1]).iterdir())
    },
}
(dist / "latest.json").write_text(json.dumps(latest, indent=2) + "\n")
PY
cat dist/latest.json

[[ "${1:-}" == --build ]] && exit
gh release create "v$version" dist/* --target "$(git rev-parse HEAD)" \
    --title "Sonzeira $version" --notes "$notes"
