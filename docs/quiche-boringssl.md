# quiche + BoringSSL on `wasm32-unknown-emscripten`

Both the production Cloudflare Worker (`workers/quiche-h3`) and the Node.js outbound client demo
(`demos/quiche`) compile Cloudflare's `quiche` and its bundled **BoringSSL** (`boring-sys`)
straight from crates.io to `wasm32-unknown-emscripten` with **zero source patches**.

## Build configuration

`scripts/emscripten-env.sh` supplies the pieces that `boring-sys`'s build script does not infer
automatically:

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

## Production Worker architecture (`workers/quiche-h3`)

`quiche` is sans-I/O, making it a natural fit for Workers' inbound UDP `connect()` API:

- Each incoming client `(IP, port)` UDP flow triggers `#[event(connect(udp))]`.
- `workers/quiche-h3/src/udp.rs` wraps `worker_sys::Socket` in a cancel-safe datagram reader/writer
  that handles both raw `Uint8Array` chunks (`workerd >= 2026-12-16`) and `Datagram` objects.
- `workers/quiche-h3/src/tls.rs` writes `TLS_CERT_PEM` / `TLS_KEY_PEM` secrets (or an ephemeral
  `rcgen` self-signed cert in dev) to Emscripten's in-memory `/tmp` filesystem for BoringSSL.
- QUIC UDP payloads are capped to **1,200 bytes** (`discover_pmtu(false)`) so Spectrum UDP never
  drops fragmented packets.
