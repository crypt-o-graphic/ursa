#!/usr/bin/env bash
# Builds the web reader into web/dist (or the directory given): the page, and its wasm core from
# crates/ursa-web. The gateway serves the result from URSA_WEB_DIR.
#
#   web/build.sh [out-dir]
#
# Needs the wasm32-unknown-unknown target and the wasm-bindgen CLI at the version Cargo.lock pins
# (WASM_BINDGEN names it if it isn't on PATH). The assets go in a directory named by their hash, so
# a new release is never mixed with a cached old one; the hash is printed, to publish with it.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
out="${1:-$root/web/dist}"
bindgen="${WASM_BINDGEN:-wasm-bindgen}"

want="$(awk '/^name = "wasm-bindgen"$/ { getline; gsub(/version = |"/, ""); print; exit }' "$root/Cargo.lock")"
have="$("$bindgen" --version 2>/dev/null | awk '{ print $2 }' || true)"
if [[ "$have" != "$want" ]]; then
  echo "needs wasm-bindgen $want (found: ${have:-none}): cargo install wasm-bindgen-cli --version $want --locked" >&2
  exit 1
fi

cargo build --release --locked -p ursa-web --target wasm32-unknown-unknown --manifest-path "$root/Cargo.toml"
target="${CARGO_TARGET_DIR:-$root/target}"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/assets"
"$bindgen" --target web --no-typescript --out-dir "$stage/assets/pkg" \
  "$target/wasm32-unknown-unknown/release/ursa_web.wasm"
cp "$root/web/src/reader.js" "$root/web/src/reader.css" "$root/web/src/icon.svg" "$stage/assets/"

hash="$(cd "$stage/assets" && find . -type f | LC_ALL=C sort | xargs cat | { sha256sum 2>/dev/null || shasum -a 256; } | cut -c1-16)"
rm -rf "$out"
mkdir -p "$out"
mv "$stage/assets" "$out/$hash"
sed "s#{{assets}}#/$hash#g" "$root/web/src/index.html" > "$out/index.html"
echo "reader $hash"
