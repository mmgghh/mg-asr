#!/usr/bin/env bash
# Bootstrap Cargo's git cache for the pinned TinyASR dependency without
# downloading the upstream repository's large model blobs.
#
# The dkaraush/tinyasr repository is ~2 GB because it stores compressed model
# files under models/. Cargo normally clones the whole thing. Instead, this
# script creates Cargo's expected bare git database and a source-only sparse
# checkout using a depth-1, blob:none partial fetch of the exact pinned commit.
# It is idempotent: an already populated cache is verified and left untouched.

set -euo pipefail

REV="39021c5372df3d311c9968583c60331e03ab097b"
REPO_URL="https://github.com/dkaraush/tinyasr"
CARGO_HOME_DIR="${CARGO_HOME:-$HOME/.cargo}"
DB="$CARGO_HOME_DIR/git/db/tinyasr-6fa7f24e06d24eb0"
CO="$CARGO_HOME_DIR/git/checkouts/tinyasr-6fa7f24e06d24eb0/${REV:0:7}"

db_has_rev() {
    git -C "$DB" cat-file -e "${REV}^{commit}" 2>/dev/null
}

checkout_is_valid() {
    [ -d "$CO" ] \
        && [ -f "$CO/.cargo-ok" ] \
        && [ -f "$CO/Cargo.toml" ] \
        && [ -f "$CO/src/lib.rs" ] \
        && [ -f "$CO/include/tinyasr.h" ] \
        && [ "$(git -C "$CO" rev-parse HEAD 2>/dev/null || true)" = "$REV" ]
}

if db_has_rev && checkout_is_valid; then
    echo "tinyasr partial cache already present at $REV"
    exit 0
fi

mkdir -p "$(dirname "$DB")" "$(dirname "$CO")"

# 1. Bare database: fetch the exact commit with trees but no blobs.
if ! db_has_rev; then
    if [ ! -d "$DB" ]; then
        git init --quiet --bare "$DB"
    fi
    git -C "$DB" config remote.origin.url "$REPO_URL"
    git -C "$DB" config remote.origin.promisor true
    git -C "$DB" config remote.origin.partialclonefilter blob:none
    git -C "$DB" fetch --depth 1 --filter=blob:none origin \
        "+${REV}:refs/commit/${REV}"
    git -C "$DB" config core.repositoryformatversion 0
fi

if ! db_has_rev || [ "$(git -C "$DB" rev-parse "refs/commit/${REV}" 2>/dev/null || true)" != "$REV" ]; then
    echo "error: failed to fetch tinyasr commit $REV into $DB" >&2
    exit 1
fi

# 2. Source-only checkout at the path and HEAD Cargo expects.
if ! checkout_is_valid; then
    rm -rf "$CO"
    git init --quiet "$CO"
    git -C "$CO" remote add origin "$REPO_URL"
    git -C "$CO" config remote.origin.promisor true
    git -C "$CO" config remote.origin.partialclonefilter blob:none
    cp -a "$DB/objects/." "$CO/.git/objects/"
    if [ -f "$DB/shallow" ]; then
        cp "$DB/shallow" "$CO/.git/shallow"
    fi
    git -C "$CO" sparse-checkout init --cone
    git -C "$CO" sparse-checkout set src include
    git -C "$CO" checkout --quiet --detach "$REV"
    touch "$CO/.cargo-ok"
    git -C "$CO" config core.repositoryformatversion 0
fi

if ! checkout_is_valid; then
    echo "error: failed to create tinyasr checkout at $CO" >&2
    exit 1
fi

echo "tinyasr partial cache ready at $REV"
