#!/usr/bin/env bash
# Build and run the Node.js outbound quiche + BoringSSL HTTP/3 client demo
# using the Emscripten + wasm-bindgen toolchain cached by worker-build.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$REPO/scripts/emscripten-env.sh"

EMSDK_DIR="$(find_worker_build_emsdk)" || {
  echo "error: Emscripten cache not found; run 'bash scripts/setup.sh' first." >&2
  exit 1
}
BINDGEN_DIR="$(find_worker_build_bindgen_dir)" || {
  echo "error: wasm-bindgen CLI not found; run 'bash scripts/setup.sh' first." >&2
  exit 1
}
NODE_BIN="$(find_node_24_plus "$EMSDK_DIR")" || {
  echo "error: Node >= 24 not found." >&2
  exit 1
}

REAL_EM_DIR="$EMSDK_DIR/upstream/emscripten"
SHIM_DIR="$(prepare_emscripten_shim "$REPO" "$REAL_EM_DIR")"
EM_VER="$(basename "$EMSDK_DIR" | sed 's/^emsdk-//')"
CACHE_ROOT="$(worker_build_cache_root)"

configure_boringssl_env "$REPO" "$REAL_EM_DIR"

export EM_CONFIG="$CACHE_ROOT/emscripten-$EM_VER.config"
export EMSCRIPTEN="$SHIM_DIR"
export EMCC_CFLAGS="-fwasm-exceptions -sWASM_LEGACY_EXCEPTIONS=0"
export BINARYEN_CORES="${BINARYEN_CORES:-1}"
export PATH="$SHIM_DIR:$BINDGEN_DIR:$PATH"
export CARGO_TARGET_WASM32_UNKNOWN_EMSCRIPTEN_LINKER="$SHIM_DIR/emcc"

SRC="$REPO/demos/quiche"
echo "==> cargo build -p quiche-demo --target wasm32-unknown-emscripten --release"
(cd "$SRC" && cargo build -p quiche-demo --target wasm32-unknown-emscripten --release)

OUT="$REPO/target/wasm32-unknown-emscripten/release"
cp "$SRC/run_quiche.mjs" "$OUT/"
echo "==> $NODE_BIN run_quiche.mjs"
(cd "$OUT" && "$NODE_BIN" run_quiche.mjs)
