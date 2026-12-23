#!/usr/bin/env bash
# Build this repository's HEAD commit the way a downstream user does: as a git dependency of a
# crate outside the workspace. Checks made inside the workspace cannot catch problems such as
# `[patch.crates-io]` entries, which Cargo ignores when `cozo` is a dependency.
#
# Only committed changes are tested. Usage: scripts/check-downstream.sh
set -euo pipefail

repo="$(git rev-parse --show-toplevel)"
rev="$(git rev-parse HEAD)"
case "$repo" in
  /*) url="file://$repo" ;;
  *) url="file:///$repo" ;; # C:/... on Windows
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir "$work/src"
# Same versions as this repository, so that a new upstream release cannot break the check.
cp "$repo/Cargo.lock" "$work/Cargo.lock"

cat > "$work/Cargo.toml" <<EOF
[package]
name = "downstream-check"
version = "0.0.0"
edition = "2021"

[dependencies]
cozo = { git = "$url", rev = "$rev", default-features = false, features = ["storage-sqlite", "graph-algo", "rayon"] }
rayon = "1.12"

[workspace]
EOF

cat > "$work/src/main.rs" <<'EOF'
use cozo::{DbInstance, ScriptMutability};

fn main() {
    let path = std::env::args().nth(1).expect("database path");
    let db = DbInstance::new("sqlite", &path, "").expect("open");
    let run = |script: &str| {
        db.run_script(script, Default::default(), ScriptMutability::Mutable)
            .expect(script)
    };
    run(":create edge {a: Int, b: Int}");
    run("?[a, b] <- [[1, 2], [2, 3], [3, 1]] :put edge {a, b}");
    // Uses the vendored graph crates.
    let ranks = run("?[node, rank] <~ PageRank(*edge[a, b])");
    assert_eq!(ranks.rows.len(), 3);
    println!("downstream crate: ok");
}
EOF

cd "$work"
export CARGO_TARGET_DIR="${DOWNSTREAM_TARGET_DIR:-$work/target}"
cargo run --quiet -- "$work/check.sqlite"

failed=0
for crate in fxhash bincode atomic-polyfill heapless chrono-tz; do
  if grep -q "^name = \"$crate\"\$" Cargo.lock; then
    echo "FAIL: downstream users of cozo still get $crate:" >&2
    cargo tree --target all -i "$crate" >&2 || true
    failed=1
  else
    echo "ok: no $crate"
  fi
done
for crate in graph graph_builder fast2s swapvec; do
  if grep -A2 "^name = \"$crate\"\$" Cargo.lock | grep -q "git+file://"; then
    echo "ok: $crate is the vendored copy"
  else
    echo "FAIL: $crate is not the vendored copy" >&2
    failed=1
  fi
done
# RUSTSEC-2026-0186
if grep -A1 '^name = "memmap2"$' Cargo.lock | grep -q '^version = "0\.[0-8]\.'; then
  echo "FAIL: downstream users of cozo still get a memmap2 older than 0.9" >&2
  failed=1
else
  echo "ok: no memmap2 older than 0.9"
fi
exit "$failed"
