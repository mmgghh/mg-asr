#!/usr/bin/env bash
# Fetch and SHA-256-verify model assets for release packaging.
#
# This script is release-preparation tooling only. The installed application
# never downloads models at runtime and never contacts the network. Manifest
# files under models/*/manifest.toml are the source of truth for URLs and
# hashes. Verified downloads are cached under target/model-cache/ (ignored by
# git), and the runtime files are placed in the git-ignored model directories.
#
# Usage:
#   tools/fetch-models.sh [--all | --tinyasr | --en | --fa] [--check]
#   tools/fetch-models.sh --check
#
# --check verifies the local files against the manifests without downloading.

set -euo pipefail

usage() {
    cat <<'EOF'
Usage: tools/fetch-models.sh [--all | --tinyasr | --en | --fa] [--check]

Downloads and SHA-256-verifies the release model assets from the pinned
manifest files. With --check, only verifies local files and does not
download anything. No runtime network access is involved.
EOF
}

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
MODELS_DIR="$REPO_ROOT/models"
CACHE_DIR="${MG_ASR_MODEL_CACHE:-$REPO_ROOT/target/model-cache}"

FETCH_TINYASR=1
FETCH_EN=1
FETCH_FA=1
CHECK_ONLY=0

while [ "$#" -gt 0 ]; do
    case "$1" in
        --all) FETCH_TINYASR=1; FETCH_EN=1; FETCH_FA=1 ;;
        --tinyasr) FETCH_TINYASR=1; FETCH_EN=0; FETCH_FA=0 ;;
        --en) FETCH_TINYASR=0; FETCH_EN=1; FETCH_FA=0 ;;
        --fa) FETCH_TINYASR=0; FETCH_EN=0; FETCH_FA=1 ;;
        --check) CHECK_ONLY=1 ;;
        -h|--help) usage; exit 0 ;;
        *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mg-asr-models.XXXXXX")"
TMP_INSTALLS=()
cleanup() {
    rm -rf -- "$TMP_ROOT"
    if [ "${#TMP_INSTALLS[@]}" -gt 0 ]; then
        local tmp
        for tmp in "${TMP_INSTALLS[@]}"; do
            rm -f -- "$tmp"
        done
    fi
}
trap cleanup EXIT

die() {
    echo "error: $*" >&2
    exit 1
}

sha256_of() {
    command -v sha256sum >/dev/null 2>&1 || die "sha256sum is required"
    local out
    out="$(sha256sum -- "$1")" || die "sha256sum failed for $1"
    printf '%s\n' "${out%% *}"
}

verify_sha256() {
    local path="$1" expected="$2" label="$3" actual
    [ -f "$path" ] || die "$label missing: $path"
    [ -n "$expected" ] || die "$label has no expected SHA-256 in manifest"
    actual="$(sha256_of "$path")" || return 1
    if [ "$actual" != "$expected" ]; then
        echo "error: SHA-256 mismatch for $label" >&2
        echo "  expected: $expected" >&2
        echo "  actual:   $actual" >&2
        return 1
    fi
    return 0
}

# Emit pipe-separated records from a model manifest:
#   source <kind> <url> <sha256> <commit>
#   file <name> <url> <archive-path> <sha256> <required> <compression> <download-sha256>
manifest_records() {
    awk '
    function unquote(v) {
        sub(/^[ \t]+/, "", v)
        sub(/[ \t]+$/, "", v)
        if (v ~ /^".*"$/ || v ~ /^'\''.*'\''$/) {
            v = substr(v, 2, length(v) - 2)
        }
        return v
    }
    function reset_file() {
        name = ""
        url = ""
        apath = ""
        sha = ""
        required = "true"
        compression = ""
        dsha = ""
    }
    function emit_file() {
        if (in_file) {
            printf "file|%s|%s|%s|%s|%s|%s|%s\n", name, url, apath, sha, required, compression, dsha
        }
    }
    BEGIN {
        in_file = 0
        section = ""
        kind = ""
        surl = ""
        ssha = ""
        scommit = ""
        reset_file()
    }
    /^[ \t]*#/ { next }
    /^[ \t]*\[\[files\]\][ \t]*$/ {
        if (in_file) {
            emit_file()
            reset_file()
        }
        in_file = 1
        section = "file"
        next
    }
    /^[ \t]*\[source\][ \t]*$/ {
        if (in_file) {
            emit_file()
            reset_file()
            in_file = 0
        }
        section = "source"
        next
    }
    /^[ \t]*\[package\][ \t]*$/ {
        if (in_file) {
            emit_file()
            reset_file()
            in_file = 0
        }
        section = "package"
        next
    }
    /^[ \t]*\[/ {
        if (in_file) {
            emit_file()
            reset_file()
            in_file = 0
        }
        section = "other"
        next
    }
    /^[ \t]*[A-Za-z0-9_-]+[ \t]*=/ {
        key = $0
        sub(/^[ \t]*/, "", key)
        val = key
        sub(/[ \t]*=.*/, "", key)
        sub(/^[A-Za-z0-9_-]+[ \t]*=[ \t]*/, "", val)
        sub(/[ \t]+#.*$/, "", val)
        val = unquote(val)
        if (section == "source") {
            if (key == "kind") kind = val
            else if (key == "url") surl = val
            else if (key == "sha256") ssha = val
            else if (key == "commit") scommit = val
        } else if (section == "file") {
            if (key == "name") name = val
            else if (key == "url") url = val
            else if (key == "archive-path") apath = val
            else if (key == "sha256") sha = val
            else if (key == "required") required = val
            else if (key == "compression") compression = val
            else if (key == "download-sha256") dsha = val
        }
    }
    END {
        if (in_file) emit_file()
        if (kind != "" || surl != "" || ssha != "" || scommit != "") {
            printf "source|%s|%s|%s|%s\n", kind, surl, ssha, scommit
        }
    }
    ' "$1"
}

# Parse a manifest once into a materialized records file and fail closed if the
# parser fails or yields no `file` records. Using a file (instead of process
# substitution) preserves parser exit status and lets callers count verified
# files before reporting success.
load_manifest_records() {
    local manifest="$1" out="$2" line record count=0
    command -v awk >/dev/null 2>&1 || die "awk is required to parse model manifests"
    manifest_records "$manifest" > "$out" || die "failed to parse manifest: $manifest"
    while IFS= read -r line; do
        record="${line%%|*}"
        if [ "$record" = "file" ]; then
            count=$((count + 1))
        fi
    done < "$out"
    [ "$count" -gt 0 ] || die "manifest has no file records: $manifest"
}

# Install a staged file atomically into its final destination and track the
# temporary path so an interrupt cannot leave stray files in the model tree.
install_staged_file() {
    local src="$1" dest="$2" tmp="${2}.tmp.$$"
    TMP_INSTALLS+=("$tmp")
    install -m 0644 "$src" "$tmp"
    mv -f -- "$tmp" "$dest"
}

download_verified() {
    local url="$1" dest="$2" expected="$3" label="$4"
    local tmp actual
    if [ -f "$dest" ] && verify_sha256 "$dest" "$expected" "$label (cached)"; then
        echo "cached: $label"
        return 0
    fi
    mkdir -p "$(dirname "$dest")"
    tmp="${dest}.part.$$"
    rm -f "$tmp"
    echo "fetching: $label"
    if ! curl -fsSL --retry 3 --retry-delay 1 --connect-timeout 20 -o "$tmp" "$url"; then
        rm -f "$tmp"
        die "download failed for $label: $url"
    fi
    actual="$(sha256_of "$tmp")" || { rm -f -- "$tmp"; die "failed to hash downloaded $label"; }
    if [ "$actual" != "$expected" ]; then
        rm -f -- "$tmp"
        echo "error: SHA-256 mismatch for downloaded $label" >&2
        echo "  expected: $expected" >&2
        echo "  actual:   $actual" >&2
        exit 1
    fi
    mv -f -- "$tmp" "$dest"
}

fetch_en_punctuation() {
    local manifest="$MODELS_DIR/en-punctuation/manifest.toml"
    local dir="$MODELS_DIR/en-punctuation"
    local record kind url sha commit name file_url apath fsha req comp dsha
    local records="$TMP_ROOT/en-punctuation.records"
    local archive base archive_path extracted stage verified
    [ -f "$manifest" ] || die "missing manifest: $manifest"
    mkdir -p "$dir"
    load_manifest_records "$manifest" "$records"

    if [ "$CHECK_ONLY" -eq 1 ]; then
        verified=0
        while IFS='|' read -r record name file_url apath fsha req comp dsha; do
            [ "$record" = "file" ] || continue
            [ -n "$name" ] && [ -n "$fsha" ] \
                || die "en-punctuation file record incomplete"
            verify_sha256 "$dir/$name" "$fsha" "en-punctuation/$name" \
                || die "en-punctuation/$name failed verification"
            verified=$((verified + 1))
        done < "$records"
        [ "$verified" -gt 0 ] || die "en-punctuation manifest verified no files"
        echo "ok: en-punctuation"
        return 0
    fi

    record="" kind="" url="" sha="" commit=""
    while IFS='|' read -r record kind url sha commit; do
        if [ "$record" = "source" ]; then
            break
        fi
        record=""
    done < "$records"
    [ "$record" = "source" ] || die "en-punctuation manifest has no [source] record"
    [ "$kind" = "tar.bz2" ] || die "unsupported en-punctuation archive kind: ${kind:-unset}"
    [ -n "$url" ] && [ -n "$sha" ] || die "en-punctuation source url/sha256 missing"

    base="$(basename "${url%%\?*}")"
    archive="$CACHE_DIR/en-punctuation/$base"
    download_verified "$url" "$archive" "$sha" "en-punctuation archive"
    mkdir -p "$TMP_ROOT/en" "$TMP_ROOT/en-stage"
    tar -xjf "$archive" -C "$TMP_ROOT/en"
    verified=0
    while IFS='|' read -r record name file_url apath fsha req comp dsha; do
        [ "$record" = "file" ] || continue
        [ -n "$name" ] && [ -n "$fsha" ] \
            || die "en-punctuation file record incomplete"
        archive_path="${apath:-$name}"
        extracted="$TMP_ROOT/en/${archive_path#./}"
        verify_sha256 "$extracted" "$fsha" "en-punctuation/$name" \
            || die "en-punctuation/$name failed verification"
        install -m 0644 "$extracted" "$TMP_ROOT/en-stage/$name"
        verified=$((verified + 1))
    done < "$records"
    [ "$verified" -gt 0 ] || die "en-punctuation manifest verified no files"
    while IFS='|' read -r record name file_url apath fsha req comp dsha; do
        [ "$record" = "file" ] || continue
        install_staged_file "$TMP_ROOT/en-stage/$name" "$dir/$name"
    done < "$records"
    echo "ok: en-punctuation"
}

fetch_fa_punctuation() {
    local manifest="$MODELS_DIR/fa-punctuation/manifest.toml"
    local dir="$MODELS_DIR/fa-punctuation"
    local record name url apath fsha req comp dsha base cached stage verified
    local records="$TMP_ROOT/fa-punctuation.records"
    [ -f "$manifest" ] || die "missing manifest: $manifest"
    [ -f "$dir/labels.json" ] || die "missing committed labels.json: $dir/labels.json"
    mkdir -p "$dir"
    load_manifest_records "$manifest" "$records"

    if [ "$CHECK_ONLY" -eq 1 ]; then
        verified=0
        while IFS='|' read -r record name url apath fsha req comp dsha; do
            [ "$record" = "file" ] || continue
            [ -n "$name" ] && [ -n "$fsha" ] \
                || die "fa-punctuation file record incomplete"
            verify_sha256 "$dir/$name" "$fsha" "fa-punctuation/$name" \
                || die "fa-punctuation/$name failed verification"
            verified=$((verified + 1))
        done < "$records"
        [ "$verified" -gt 0 ] || die "fa-punctuation manifest verified no files"
        echo "ok: fa-punctuation"
        return 0
    fi

    stage="$TMP_ROOT/fa-stage"
    mkdir -p "$stage"
    verified=0
    while IFS='|' read -r record name url apath fsha req comp dsha; do
        [ "$record" = "file" ] || continue
        [ -n "$name" ] && [ -n "$url" ] && [ -n "$fsha" ] \
            || die "fa-punctuation file record incomplete"
        base="$(basename "${url%%\?*}")"
        cached="$CACHE_DIR/fa-punctuation/$name"
        download_verified "$url" "$cached" "$fsha" "fa-punctuation/$name ($base)"
        install -m 0644 "$cached" "$stage/$name"
        verified=$((verified + 1))
    done < "$records"
    [ "$verified" -gt 0 ] || die "fa-punctuation manifest verified no files"
    while IFS='|' read -r record name url apath fsha req comp dsha; do
        [ "$record" = "file" ] || continue
        install_staged_file "$stage/$name" "$dir/$name"
    done < "$records"
    echo "ok: fa-punctuation"
}

tinyasr_source_dir() {
    # Shared precedence with Debian packaging: a fetched models/tinyasr tree
    # wins, then an explicit env override, then the standard local install.
    if [ -f "$MODELS_DIR/tinyasr/en-fa.tzf" ]; then
        printf '%s\n' "$MODELS_DIR/tinyasr"
    elif [ -n "${MG_ASR_TINYASR_MODEL_DIR:-}" ]; then
        printf '%s\n' "$MG_ASR_TINYASR_MODEL_DIR"
    elif [ -f "/usr/local/share/tinyasr/models/en-fa.tzf" ]; then
        printf '%s\n' "/usr/local/share/tinyasr/models"
    else
        printf '%s\n' "$MODELS_DIR/tinyasr"
    fi
}

fetch_tinyasr() {
    local manifest="$MODELS_DIR/tinyasr/manifest.toml"
    local dir="$MODELS_DIR/tinyasr"
    local record name url apath fsha req comp dsha base cached tmp stage verified
    local checked_dir records="$TMP_ROOT/tinyasr.records"
    [ -f "$manifest" ] || die "missing manifest: $manifest"
    load_manifest_records "$manifest" "$records"

    if [ "$CHECK_ONLY" -eq 1 ]; then
        checked_dir="$(tinyasr_source_dir)"
        verified=0
        while IFS='|' read -r record name url apath fsha req comp dsha; do
            [ "$record" = "file" ] || continue
            [ -n "$name" ] && [ -n "$fsha" ] \
                || die "tinyasr file record incomplete"
            verify_sha256 "$checked_dir/$name" "$fsha" "tinyasr/$name" \
                || die "tinyasr/$name failed verification"
            verified=$((verified + 1))
        done < "$records"
        [ "$verified" -gt 0 ] || die "tinyasr manifest verified no files"
        echo "ok: tinyasr ($checked_dir)"
        return 0
    fi

    stage="$TMP_ROOT/tinyasr-stage"
    mkdir -p "$dir" "$stage"
    verified=0
    while IFS='|' read -r record name url apath fsha req comp dsha; do
        [ "$record" = "file" ] || continue
        [ -n "$name" ] && [ -n "$url" ] && [ -n "$fsha" ] \
            || die "tinyasr file record incomplete"
        base="$(basename "${url%%\?*}")"
        cached="$CACHE_DIR/tinyasr/$base"
        if [ "$comp" = "gzip" ]; then
            [ -n "$dsha" ] || die "tinyasr/$name missing download-sha256"
            download_verified "$url" "$cached" "$dsha" "tinyasr/$name ($base)"
            tmp="$TMP_ROOT/tinyasr-$name"
            gzip -dc "$cached" > "$tmp"
        elif [ -z "$comp" ]; then
            download_verified "$url" "$cached" "$fsha" "tinyasr/$name ($base)"
            tmp="$cached"
        else
            die "unsupported tinyasr compression for $name: $comp"
        fi
        verify_sha256 "$tmp" "$fsha" "tinyasr/$name" \
            || die "tinyasr/$name failed verification"
        install -m 0644 "$tmp" "$stage/$name"
        verified=$((verified + 1))
    done < "$records"
    [ "$verified" -gt 0 ] || die "tinyasr manifest verified no files"
    while IFS='|' read -r record name url apath fsha req comp dsha; do
        [ "$record" = "file" ] || continue
        install_staged_file "$stage/$name" "$dir/$name"
    done < "$records"
    echo "ok: tinyasr"
}

if [ "$FETCH_TINYASR" -eq 1 ]; then fetch_tinyasr; fi
if [ "$FETCH_EN" -eq 1 ]; then fetch_en_punctuation; fi
if [ "$FETCH_FA" -eq 1 ]; then fetch_fa_punctuation; fi
exit 0
