# quiche + BoringSSL on `wasm32-unknown-emscripten`

`workers/quiche-h3` compiles Cloudflare's `quiche` and its bundled **BoringSSL** (`boring-sys`)
straight from crates.io to `wasm32-unknown-emscripten` with **zero source patches** and runs a
standard `tokio::net::UdpSocket` + `quiche` HTTP/3 server over `node:dgram`.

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

## Architecture (`workers/quiche-h3`)

- `run_server()` and `tls.rs` are plain, portable Rust with no `worker` imports — identical to a
  standard native `quiche` HTTP/3 server (and runnable directly with `cargo run`).
- A ~20-line `#[cfg(target_os = "emscripten")]` `connect_udp` shim spawns `run_server(0.0.0.0:0)`
  once on the ambient Tokio loop (claiming the declared UDP listener port via `node:dgram`) and
  delegates each inbound UDP flow via `Socket::from(socket).handle_as_node_connection()`.
- `tls.rs` writes `TLS_CERT_PEM` / `TLS_KEY_PEM` (or an ephemeral ECDSA P-256 cert generated
  directly via `boring`) to `/tmp` (Emscripten's in-memory FS on Workers) for BoringSSL, and caps
  QUIC UDP payloads to **1,200 bytes** (`discover_pmtu(false)`).
