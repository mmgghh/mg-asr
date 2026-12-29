#!/usr/bin/env bash
# Build and verify the native Debian packages.
#
# Usage (from anywhere; the repository root is detected from this script):
#   bash tools/verify-deb.sh
#
# This script:
#   - asserts no model binaries or audio fixtures are tracked by git;
#   - verifies local model assets against models/*/manifest.toml;
#   - builds both binary packages in an isolated temporary source tree using
#     dpkg-buildpackage -us -uc -b (no committed-tree build artifacts);
#   - checks package contents, dependencies, desktop/app ID, and absence of
#     maintainer scripts via dpkg-deb;
#   - runs lintian if available and fails on lintian errors.
#
# The disposable Debian 13 VM clean-install check (plan Step 4) is a manual
# verification step and is not performed on the host by this script.

set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

if [ -d "$HOME/.cargo/bin" ]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mg-asr-deb.XXXXXX")"
cleanup() {
    rm -rf "$TMP_ROOT"
    rm -rf "$REPO_ROOT/target/deb-src"
}
trap cleanup EXIT

die() {
    echo "error: $*" >&2
    exit 1
}

info() {
    echo "==> $*"
}

cd "$REPO_ROOT"
initial_status="$(git status --porcelain)"

info "Checking that model binaries and audio fixtures are not tracked"
tracked="$(git ls-files -- \
    '*.onnx' '*.onnx.gz' '*.tzf' '*.tzf.gz' '*.tpar' '*.wav' \
    'models/en-punctuation/bpe.vocab' \
    'models/fa-punctuation/tokenizer.json' \
    'models/fa-punctuation/config.json')"
if [ -n "$tracked" ]; then
    echo "$tracked" >&2
    die "model binaries or audio fixtures must not be committed to git"
fi

info "Checking local model assets and SHA-256 manifests"
if ! bash tools/fetch-models.sh --check; then
    die "model assets are missing or failed verification; run bash tools/fetch-models.sh for release preparation (no runtime download is used)"
fi

info "Validating desktop entry and required identifiers"
if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate packaging/desktop/org.mgasr.MgAsr.desktop
fi
desktop_file="packaging/desktop/org.mgasr.MgAsr.desktop"
portal_id="$(sed -n 's/.*APP_ID: &str = "\([^"]*\)".*/\1/p' crates/mg-asr-desktop/src/probe.rs | head -n 1)"
[ -n "$portal_id" ] || portal_id="org.mgasr.MgAsr"
[ "$(basename "$desktop_file" .desktop)" = "$portal_id" ] \
    || die "desktop file basename does not match portal app ID $portal_id"
grep -Fxq "Exec=/usr/bin/mg-asr tui" "$desktop_file" \
    || die "desktop entry Exec must launch /usr/bin/mg-asr tui"
grep -Fxq "Exec=/usr/bin/mg-asr daemon --hidden" packaging/autostart/mg-asr-daemon.desktop \
    || die "autostart entry must launch /usr/bin/mg-asr daemon --hidden"
grep -Fxq "ExecStart=/usr/bin/mg-asr daemon --hidden" packaging/systemd/mg-asr.service \
    || die "systemd unit must launch /usr/bin/mg-asr daemon --hidden"

info "Staging isolated source tree for dpkg-buildpackage"
# Use a fixed ignored build path so Cargo workspace fingerprints stay warm
# across repeated verification runs; the directory is recreated each time.
SOURCE_DIR="$REPO_ROOT/target/deb-src"
rm -rf "$SOURCE_DIR"
mkdir -p "$SOURCE_DIR"
for entry in Cargo.toml Cargo.lock rust-toolchain.toml LICENSE NOTICE models packaging tools; do
    [ -e "$REPO_ROOT/$entry" ] || continue
    ln -s "$REPO_ROOT/$entry" "$SOURCE_DIR/$entry"
done
for entry in crates vendor .cargo; do
    [ -e "$REPO_ROOT/$entry" ] || continue
    ln -s "$REPO_ROOT/$entry" "$SOURCE_DIR/$entry"
done
mkdir -p "$SOURCE_DIR/debian"
cp -a "$REPO_ROOT/packaging/debian/." "$SOURCE_DIR/debian/"
rm -f "$REPO_ROOT"/target/mg-asr*.deb "$REPO_ROOT"/target/mg-asr*.changes "$REPO_ROOT"/target/mg-asr*.buildinfo
export CARGO_TARGET_DIR="$REPO_ROOT/target"

info "Running dpkg-buildpackage -us -uc -b"
build_log="$REPO_ROOT/target/deb-build.log"
if ! (cd "$SOURCE_DIR" && dpkg-buildpackage -us -uc -b) >"$build_log" 2>&1; then
    echo "---- dpkg-buildpackage output (tail) ----" >&2
    tail -n 80 "$build_log" >&2
    die "dpkg-buildpackage failed"
fi
tail -n 20 "$build_log"

OUT_DIR="$REPO_ROOT/target/deb"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"
shopt -s nullglob
debs=("$REPO_ROOT"/target/*.deb)
shopt -u nullglob
[ "${#debs[@]}" -eq 2 ] || die "expected exactly two .deb files from dpkg-buildpackage, found ${#debs[@]}"
for deb in "${debs[@]}"; do
    mv "$deb" "$OUT_DIR/"
done
rm -f "$REPO_ROOT"/target/mg-asr*.changes "$REPO_ROOT"/target/mg-asr*.buildinfo

version="$(cd "$SOURCE_DIR" && dpkg-parsechangelog -SVersion)"
arch="$(dpkg-architecture -qDEB_HOST_ARCH)"
mg_deb="$OUT_DIR/mg-asr_${version}_${arch}.deb"
fa_deb="$OUT_DIR/mg-asr-models-fa-punctuation_${version}_${arch}.deb"
[ -f "$mg_deb" ] || die "missing built package: $mg_deb"
[ -f "$fa_deb" ] || die "missing built package: $fa_deb"

info "Built packages"
for deb in "$mg_deb" "$fa_deb"; do
    echo "  $deb"
    dpkg-deb -I "$deb" | sed -n '1,20p'
done

info "Checking mg-asr package fields and contents"
[ "$(dpkg-deb -f "$mg_deb" Package)" = "mg-asr" ] || die "wrong Package for $mg_deb"
depends="$(dpkg-deb -f "$mg_deb" Depends)"
recommends="$(dpkg-deb -f "$mg_deb" Recommends)"
printf '%s\n' "$depends" | grep -Eq '(^|, )ffmpeg( |,|$)' \
    || die "mg-asr Depends missing ffmpeg: $depends"
printf '%s\n' "$depends" | grep -Eq '(^|, )libc6( |,|$)' \
    || die "mg-asr Depends missing libc6: $depends"
printf '%s\n' "$recommends" | grep -Fq 'pipewire-bin | pulseaudio-utils' \
    || die "mg-asr Recommends missing pipewire-bin | pulseaudio-utils: $recommends"
for tool in wl-clipboard xclip xdotool xdg-desktop-portal; do
    printf '%s\n' "$recommends" | grep -Eq "(^|, )${tool}( |,|$)" \
        || die "mg-asr Recommends missing $tool: $recommends"
done

mg_contents="$(dpkg-deb -c "$mg_deb" | awk '{print $6}')"
has_path() {
    local contents="$1" path="$2"
    printf '%s\n' "$contents" | grep -Fxq "./$path"
}
for path in \
    usr/bin/mg-asr \
    usr/share/applications/org.mgasr.MgAsr.desktop \
    etc/xdg/autostart/mg-asr-daemon.desktop \
    usr/lib/systemd/user/mg-asr.service \
    usr/share/mg-asr/models/en-fa.tzf \
    usr/share/mg-asr/models/silero_vad.onnx \
    usr/share/mg-asr/models/en-punctuation/model.int8.onnx \
    usr/share/mg-asr/models/en-punctuation/bpe.vocab \
    usr/share/mg-asr/models/en-punctuation/manifest.toml \
    usr/share/doc/mg-asr/copyright
do
    has_path "$mg_contents" "$path" || die "mg-asr missing required path: /$path"
done
for doc in LICENSE NOTICE TINYASR-SOURCE; do
    has_path "$mg_contents" "usr/share/doc/mg-asr/$doc" \
        || die "mg-asr missing documentation/notices: $doc"
done
if has_path "$mg_contents" "usr/bin/mg-asr-fa-punct"; then
    die "mg-asr base package must not include the optional mg-asr-fa-punct worker"
fi
if printf '%s\n' "$mg_contents" | grep -q '^\./usr/share/mg-asr/models/fa-punctuation/'; then
    die "mg-asr base package must not include the optional fa-punctuation model pack"
fi
if dpkg-deb --ctrl-tarfile "$mg_deb" | tar -tf - | grep -Eq '^\./(postinst|preinst|prerm|postrm|config)$'; then
    die "mg-asr must not ship maintainer scripts (no postinst enabling services or prompting)"
fi
dpkg-deb --fsys-tarfile "$mg_deb" \
    | tar -xOf - ./usr/share/applications/org.mgasr.MgAsr.desktop \
    | cmp -s - "$desktop_file" \
    || die "installed desktop entry differs from packaging/desktop/org.mgasr.MgAsr.desktop"

info "Checking mg-asr-models-fa-punctuation package fields and contents"
[ "$(dpkg-deb -f "$fa_deb" Package)" = "mg-asr-models-fa-punctuation" ] \
    || die "wrong Package for $fa_deb"
fa_depends="$(dpkg-deb -f "$fa_deb" Depends)"
printf '%s\n' "$fa_depends" | grep -Fq "mg-asr (= ${version})" \
    || die "optional package must depend on mg-asr (= ${version}): $fa_depends"

fa_contents="$(dpkg-deb -c "$fa_deb" | awk '{print $6}')"
for path in \
    usr/bin/mg-asr-fa-punct \
    usr/share/mg-asr/models/fa-punctuation/model.onnx \
    usr/share/mg-asr/models/fa-punctuation/tokenizer.json \
    usr/share/mg-asr/models/fa-punctuation/labels.json \
    usr/share/mg-asr/models/fa-punctuation/manifest.toml \
    usr/share/mg-asr/models/fa-punctuation/config.json \
    usr/share/doc/mg-asr-models-fa-punctuation/copyright
do
    has_path "$fa_contents" "$path" || die "optional package missing required path: /$path"
done
for doc in LICENSE NOTICE TINYASR-SOURCE; do
    has_path "$fa_contents" "usr/share/doc/mg-asr-models-fa-punctuation/$doc" \
        || die "optional package missing documentation/notices: $doc"
done
if dpkg-deb --ctrl-tarfile "$fa_deb" | tar -tf - | grep -Eq '^\./(postinst|preinst|prerm|postrm|config)$'; then
    die "optional package must not ship maintainer scripts"
fi

if command -v lintian >/dev/null 2>&1; then
    info "Running lintian"
    lintian_log="$TMP_ROOT/lintian.log"
    set +e
    lintian --tag-display-limit 0 "$mg_deb" "$fa_deb" >"$lintian_log" 2>&1
    lintian_status=$?
    set -e
    cat "$lintian_log"
    echo "lintian exit status: $lintian_status"
    if grep -qE '^E: ' "$lintian_log"; then
        die "lintian reported errors"
    fi
    if [ "$lintian_status" -ne 0 ] && [ "$lintian_status" -ne 2 ]; then
        # lintian uses 2 for warnings in some versions; anything unexpected is a failure.
        die "lintian failed with exit status $lintian_status"
    fi
    if [ "$lintian_status" -eq 1 ]; then
        die "lintian failed with exit status $lintian_status"
    fi
else
    info "lintian not installed; skipping lintian checks"
fi

final_status="$(git status --porcelain)"
if [ "$final_status" != "$initial_status" ]; then
    echo "warning: working tree status changed during verification" >&2
    echo "before: $initial_status" >&2
    echo "after: $final_status" >&2
    die "verify-deb dirtied the working tree"
fi

info "Verification complete"
echo "Packages:"
echo "  $mg_deb"
echo "  $fa_deb"
echo "Note: clean-install verification on a disposable Debian 13 VM/snapshot (manual Step 4) was not run by this script."
