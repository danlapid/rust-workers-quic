#!/usr/bin/env bash
# One-time setup: install worker-build, npm packages (Wrangler + workerd), and
# provision the cached Emscripten + wasm-bindgen toolchain.
#
# No manual fork checkouts or source patches are required.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORKER_BUILD_VERSION="0.9.0"

echo "==> Checking Rust toolchain (rust-toolchain.toml)"
rustc -V

echo "==> Checking worker-build $WORKER_BUILD_VERSION"
if [ "$(worker-build --version 2>/dev/null || true)" != "worker-build $WORKER_BUILD_VERSION" ]; then
  HOST="$(rustc -vV | sed -n 's/^host: //p')"
  cargo install --locked --target "$HOST" worker-build --version "$WORKER_BUILD_VERSION"
fi

echo "==> Installing Wrangler (npm)"
(cd "$REPO" && npm install --no-audit --no-fund)

echo "==> Provisioning Emscripten & wasm-bindgen cache via worker-build"
(cd "$REPO/workers/quinn-h3" && worker-build --emscripten --release)

echo ""
echo "Setup complete!"
echo "  Workers (local HTTP/3 over inbound UDP):"
echo "    npm run test:quinn       # build + test quinn HTTP/3 Worker via wrangler dev"
echo "    npm run test:quiche      # build + test quiche + BoringSSL HTTP/3 Worker"
echo "    npm run dev:quinn        # interactive wrangler dev (UDP :4433, HTTP :8787)"
echo "    npm run dev:quiche       # interactive wrangler dev (UDP :4434, HTTP :8788)"
echo "  Node.js outbound HTTP/3 client demos:"
echo "    bash scripts/run-quinn_h3.sh"
echo "    bash scripts/run-quiche.sh"
