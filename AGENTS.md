# AGENTS.md

Context and working notes for anyone (human or AI agent) hacking on this repo.

## What this project is

**Plain Rust HTTP/3 (QUIC) servers running on Cloudflare Workers**, compiled to
`wasm32-unknown-emscripten` via `worker-build --emscripten` over **`workerd`'s `node:dgram`
compatibility layer** (`-sNODERAWSOCKETS`, `udp_egress`, and `cloudflare:node`'s
`handleAsNodeConnection`) — proven on both **quinn** (`rustls` + `ring` + `h3`, `workers/quinn-h3/`)
and **quiche** (`BoringSSL` + `quiche::h3`, `workers/quiche-h3/`).

Both crates are written as standard, portable Rust HTTP/3 servers (`run_server()` + `tls.rs` have no
`worker` imports and compile natively via `cargo run`), with only a ~20-line
`#[cfg(target_os = "emscripten")]` `connect_udp` shim at the bottom of `src/main.rs`.

## Repo layout

| Path | What |
| --- | --- |
| `workers/moq-studio/` | Browser-ready Media over QUIC (MoQ) Studio & Live Relay over `h3-webtransport` + `quinn` + `node:dgram` (HTTP UI `:8789`, WebTransport/HTTP3 UDP `:4435`). |
| `workers/quinn-h3/` | Standalone Cargo workspace for the `quinn` + `h3` + `rustls`/`ring` HTTP/3 server (`worker-build --emscripten`, UDP `:4433` in dev). |
| `workers/quiche-h3/` | Standalone Cargo workspace for the `quiche` + `BoringSSL` HTTP/3 server (`scripts/build-quiche-worker.sh`, UDP `:4434` in dev). |
| `scripts/emscripten-env.sh` | Shared discovery of `worker-build`'s cached Emscripten SDK, `libclang`, and macOS Python `emcc` shim for BoringSSL. |
| `scripts/build-quiche-worker.sh` | Builds `workers/quiche-h3` with BoringSSL CMake/bindgen env and `-Clink-arg=-sDEFAULT_TO_CXX`. |
| `scripts/test-worker-h3.sh` | End-to-end local verification using `wrangler dev` + `curl --http3-only -k`. |
| `docs/deploy-prod.md` | Production deployment guide (Worker deploy, TLS secrets, Spectrum UDP Worker origin). |
| `docs/branch-map.md` | Toolchain versions and remaining Cargo git patches. |
| `docs/quiche-boringssl.md` | BoringSSL CMake/bindgen/linker configuration for `wasm32-unknown-emscripten`. |

## Key technical notes

- **`connect_udp` shim:** `worker-build` routes `r.protocol === "udp"` to the wasm export named `connect_udp` (`connect` is TCP-only). The ~20-line `#[cfg(target_os = "emscripten")]` block spawns `run_server(0.0.0.0:0, pem)` once on the ambient Tokio loop (port `0` claims the declared UDP listener port via `node:dgram`), yields once so the socket binds, and delegates each flow via `Socket::from(socket).handle_as_node_connection().await`.
- **Compatibility flags:** `wrangler.jsonc` sets `compatibility_date = "2026-12-16"` (enables `nodejs_compat` and `udp_ingress` by default) plus `compatibility_flags = ["udp_egress", "experimental"]` for functional `node:dgram` (`bindSync`/`connectSync`).
- **Spectrum UDP MTU:** Spectrum drops fragmented UDP packets, so both servers cap QUIC UDP payloads to `1200` bytes and disable PMTU discovery above `1200`.
- **TLS certificates:** Spectrum UDP does not terminate TLS. Both servers load `TLS_CERT_PEM` / `TLS_KEY_PEM` from Worker secrets (or env vars natively) and fall back to an ephemeral `rcgen` self-signed ECDSA cert in dev.
- **BoringSSL linking on `worker-build --emscripten`:** `worker-build` passes `-fwasm-exceptions` in `EMCC_CFLAGS`, so BoringSSL C++ objects reference `std::terminate()`; `-Clink-arg=-sDEFAULT_TO_CXX` links `libc++`/`libc++abi`. On macOS, `scripts/emscripten-env.sh` provides a direct Python launcher shim for `emcc`/`em++` to avoid `/bin/sh` receiving `SIGKILL` on >150 KB `EXPORTED_FUNCTIONS` arg lists.
- **`quiche` version pin:** `workers/quiche-h3` pins `quiche = "=0.29.3"` because `quiche 0.30.x` currently caps `libc < 0.2.190`, which conflicts with `mio 1.2.6`'s Emscripten epoll bindings required by `tokio::net::UdpSocket`.

## Conventions & safety

- **Never commit** `.work/`, `target/`, `build/`, `.wrangler/`, `node_modules/`, `*.pem`, `*.key`, `.dev.vars`, or generated `*.js`/`*.wasm`.
- **Keep everything public-safe**: no secrets, no private CA material, no internal infrastructure names, no non-public URLs, no account IDs or zone IDs.
- **Never** `git commit`, `push`, `rebase`, `reset --hard`, or deploy without explicit user approval.
