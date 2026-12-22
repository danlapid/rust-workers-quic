# quiche + BoringSSL on `wasm32-unknown-emscripten`

`workers/quiche-h3` compiles Cloudflare's `quiche` and its bundled **BoringSSL** (`boring-sys`)
straight from crates.io to `wasm32-unknown-emscripten` with **zero source patches** and drives both
inbound and outbound HTTP/3 over standard `tokio::net::UdpSocket` (`node:dgram`).

## Build configuration

`scripts/emscripten-env.sh` and `scripts/build-quiche-worker.sh` supply the pieces that
`boring-sys`'s build script does not infer automatically:

- `cmake/boringssl-emscripten.cmake` sets `OPENSSL_NO_ASM=ON` and includes Emscripten's standard
  CMake toolchain file.
- `BINDGEN_EXTRA_CLANG_ARGS` supplies `-target wasm32-unknown-emscripten`, `-fvisibility=default`,
  and the Emscripten sysroot include paths to `libclang`.
- `-Clink-arg=-sDEFAULT_TO_CXX`: `worker-build --emscripten` passes `-fwasm-exceptions` in
  `EMCC_CFLAGS`, so BoringSSL's C++ sources reference `std::terminate()`; `-sDEFAULT_TO_CXX`
  links `libc++`/`libc++abi`.
- On macOS, `scripts/emscripten-env.sh` wraps `emcc`/`em++` in a direct Python launcher shim so
  `/bin/sh` is bypassed when `rustc` passes large `EXPORTED_FUNCTIONS` lists (>150 KB).

## Why `-fvisibility=default` is needed

Emscripten's clang defaults to hidden symbol visibility, and BoringSSL's `OPENSSL_EXPORT` macro
expands to empty on Emscripten. Without `-fvisibility=default`, `libclang` reports BoringSSL
symbols as hidden and `bindgen` omits them.

## Worker architecture (`workers/quiche-h3`)

- **Inbound HTTP/3 (`connect_udp`):** binds a standard `tokio::net::UdpSocket` (backed by
  `node:dgram` via Emscripten `-sNODERAWSOCKETS`) on the ambient Tokio event loop and routes each
  incoming client `(IP, port)` UDP flow into it via `Socket::from(socket).handle_as_node_connection()`.
  A standard `quiche` server loop demultiplexes active peers by 16-byte connection ID (`LOCAL_CONN_ID_LEN = 16`).
- **Outbound HTTP/3 (`GET /client`):** binds an ephemeral `tokio::net::UdpSocket::bind("0.0.0.0:0")`,
  connects to the target peer over `node:dgram` (`udp_egress`), and drives `quiche::connect` +
  `quiche::h3::Connection`.
- **TLS & MTU:** `workers/quiche-h3/src/tls.rs` writes `TLS_CERT_PEM` / `TLS_KEY_PEM` secrets (or an
  ephemeral `rcgen` self-signed cert in dev) to Emscripten's in-memory `/tmp` filesystem for
  BoringSSL. QUIC UDP payloads are capped to **1,200 bytes** (`discover_pmtu(false)`).
