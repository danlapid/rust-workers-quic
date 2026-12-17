#!/usr/bin/env bash
# Build and run the Node.js outbound quinn HTTP/3 client demo using the
# Emscripten + wasm-bindgen toolchain cached by worker-build.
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
EM_VER="$(basename "$EMSDK_DIR" | sed 's/^emsdk-//')"
CACHE_ROOT="$(worker_build_cache_root)"
export EM_CONFIG="$CACHE_ROOT/emscripten-$EM_VER.config"
export EMCC_CFLAGS="-fwasm-exceptions -sWASM_LEGACY_EXCEPTIONS=0"
export BINARYEN_CORES="${BINARYEN_CORES:-1}"
export PATH="$REAL_EM_DIR:$BINDGEN_DIR:$PATH"
export CARGO_TARGET_WASM32_UNKNOWN_EMSCRIPTEN_LINKER="$REAL_EM_DIR/emcc"

SRC="$REPO/demos/quinn_h3"
echo "==> cargo build -p quic-demo --target wasm32-unknown-emscripten --release"
(cd "$SRC" && cargo build -p quic-demo --target wasm32-unknown-emscripten --release)

OUT="$REPO/target/wasm32-unknown-emscripten/release"
cp "$SRC/run_quic.mjs" "$OUT/"
echo "==> $NODE_BIN run_quic.mjs"
(cd "$OUT" && "$NODE_BIN" run_quic.mjs)
