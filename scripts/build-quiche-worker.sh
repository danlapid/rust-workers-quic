#!/usr/bin/env bash
# Build workers/quiche-h3 with worker-build --emscripten --release, configuring
# BoringSSL's Emscripten CMake toolchain and libclang bindgen environment.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$REPO/scripts/emscripten-env.sh"

WORKER_DIR="$REPO/workers/quiche-h3"

if ! EMSDK_DIR="$(find_worker_build_emsdk)"; then
  echo "==> Provisioning worker-build Emscripten cache via quinn-h3 first..."
  (cd "$REPO/workers/quinn-h3" && worker-build --emscripten --release >/dev/null)
  EMSDK_DIR="$(find_worker_build_emsdk)" || {
    echo "error: could not locate worker-build's Emscripten cache; set EMSDK=/path/to/emsdk" >&2
    exit 1
  }
fi
REAL_EM_DIR="$EMSDK_DIR/upstream/emscripten"
SHIM_DIR="$(prepare_emscripten_shim "$REPO" "$REAL_EM_DIR")"

configure_boringssl_env "$REPO" "$REAL_EM_DIR"

export EMSDK="$EMSDK_DIR"
export EMSCRIPTEN="$SHIM_DIR"
# BoringSSL's C++ objects compiled under worker-build's `-fwasm-exceptions`
# reference `std::terminate()`; link libc++/libc++abi via -sDEFAULT_TO_CXX.
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-Clink-arg=-sDEFAULT_TO_CXX"

cd "$WORKER_DIR"
exec worker-build --emscripten --release "$@"
