# AGENTS.md

Context and working notes for anyone (human or AI agent) hacking on this repo.

## What this project is

Production-ready **Rust HTTP/3 (QUIC) servers on Cloudflare Workers**, compiled to
`wasm32-unknown-emscripten` via `worker-build --emscripten` and serving real HTTP/3 over
**Workers Inbound UDP (`#[event(connect(udp))]` + Spectrum UDP)** — proven on both **quinn**
(`rustls` + `ring` + `h3`, `workers/quinn-h3/`) and **quiche** (`BoringSSL` + `quiche::h3`,
`workers/quiche-h3/`).

The repo also keeps the updated Node.js outbound HTTP/3 client demos (`demos/quinn_h3/` and
`demos/quiche/`) running over Emscripten `-sNODERAWSOCKETS` (`node:dgram`), because Workers
currently supports inbound UDP only (`node:dgram` is still a stub in `workerd`).

## Repo layout

| Path | What |
| --- | --- |
| `workers/quinn-h3/` | Standalone Cargo workspace for the `quinn` + `h3` + `rustls`/`ring` HTTP/3 Worker (`worker-build --emscripten`, UDP `:4433` / HTTP `:8787` in dev). |
| `workers/quiche-h3/` | Standalone Cargo workspace for the `quiche` + `BoringSSL` HTTP/3 Worker (`scripts/build-quiche-worker.sh`, UDP `:4434` / HTTP `:8788` in dev). |
| `demos/quinn_h3/`, `demos/quiche/` | Root Cargo workspace members for Node.js outbound HTTP/3 GET demos against `cloudflare-quic.com`. |
| `scripts/emscripten-env.sh` | Shared discovery of `worker-build`'s cached Emscripten SDK, `wasm-bindgen-cli`, Node >= 24, `libclang`, and macOS Python `emcc` shim. |
| `scripts/test-worker-h3.sh` | End-to-end local verification using `wrangler dev` + `curl --http3-only -k`. |
| `docs/deploy-prod.md` | Production deployment guide (Worker deploy, TLS secrets, Spectrum UDP Worker origin). |
| `docs/branch-map.md` | Toolchain versions and remaining Cargo git patches. |
| `docs/quiche-boringssl.md` | BoringSSL CMake/bindgen/linker configuration for `wasm32-unknown-emscripten`. |

## Key technical notes

- **Inbound UDP framing:** `worker 0.9.0`'s `worker::UdpSocket` casts chunks to `worker_sys::Datagram`, while `workerd >= 2026-12-16` delivers raw `Uint8Array` chunks directly on `socket.readable` / `socket.writable`. Both Workers take `worker_sys::Socket` in `#[event(connect(udp))]` and support both `Uint8Array` and `Datagram` transparently.
- **Spectrum UDP MTU:** Spectrum drops fragmented UDP packets, so both Workers cap QUIC UDP payloads to `1200` bytes and disable PMTU discovery above `1200`.
- **TLS certificates:** Spectrum UDP does not terminate TLS. Both Workers load `TLS_CERT_PEM` / `TLS_KEY_PEM` from Worker secrets and fall back to an ephemeral `rcgen` self-signed ECDSA cert in dev.
- **BoringSSL linking on `worker-build --emscripten`:** `worker-build` passes `-fwasm-exceptions` in `EMCC_CFLAGS`, so BoringSSL C++ objects reference `std::terminate()`; `-Clink-arg=-sDEFAULT_TO_CXX` links `libc++`/`libc++abi`. On macOS, `scripts/emscripten-env.sh` provides a direct Python launcher shim for `emcc`/`em++` to avoid `/bin/sh` receiving `SIGKILL` on >150 KB `EXPORTED_FUNCTIONS` arg lists.
- **`quiche` version split:** `workers/quiche-h3` uses `quiche 0.30.1` (`boring-sys 5.7.2`, no `mio` needed). `demos/quiche` pins `quiche = "=0.29.3"` because `quiche 0.30.1` temporarily caps `libc < 0.2.190`, which conflicts with `mio 1.2.6` needed by `tokio::net::UdpSocket`.

## Conventions & safety

- **Never commit** `.work/`, `target/`, `build/`, `.wrangler/`, `node_modules/`, `*.pem`, `*.key`, `.dev.vars`, or generated `*.js`/`*.wasm`.
- **Keep everything public-safe**: no secrets, no private CA material, no internal infrastructure names, no non-public URLs, no account IDs or zone IDs.
- **Never** `git commit`, `push`, `rebase`, `reset --hard`, or deploy without explicit user approval.
