# AGENTS.md

Context and working notes for anyone (human or AI agent) hacking on this repo.

## What this project is

**Rust HTTP/3 (QUIC) servers and clients on Cloudflare Workers**, compiled to
`wasm32-unknown-emscripten` via `worker-build --emscripten` and using **`workerd`'s `node:dgram`
compatibility layer** (`-sNODERAWSOCKETS`, `udp_egress`, and `cloudflare:node`'s
`handleAsNodeConnection`) — proven on both **quinn** (`rustls` + `ring` + `h3`, `workers/quinn-h3/`)
and **quiche** (`BoringSSL` + `quiche::h3`, `workers/quiche-h3/`).

Each Worker serves:
- **Inbound HTTP/3** (`GET /`, `GET /health`, `POST /echo`, `404`) via `connect_udp` ->
  `Socket::from(socket).handle_as_node_connection()` into stock `quinn::Endpoint::server` /
  `tokio::net::UdpSocket::bind`.
- **Outbound HTTP/3** (`GET /client?host=...&port=...&path=...&ip=...`) from `#[event(fetch)]`
  using stock `quinn::Endpoint::client` / `tokio::net::UdpSocket::bind("0.0.0.0:0")`.

## Repo layout

| Path | What |
| --- | --- |
| `workers/quinn-h3/` | Standalone Cargo workspace for the `quinn` + `h3` + `rustls`/`ring` HTTP/3 Worker (`worker-build --emscripten`, UDP `:4433` / HTTP `:8787` in dev). |
| `workers/quiche-h3/` | Standalone Cargo workspace for the `quiche` + `BoringSSL` HTTP/3 Worker (`scripts/build-quiche-worker.sh`, UDP `:4434` / HTTP `:8788` in dev). |
| `scripts/emscripten-env.sh` | Shared discovery of `worker-build`'s cached Emscripten SDK, `libclang`, and macOS Python `emcc` shim for BoringSSL. |
| `scripts/build-quiche-worker.sh` | Builds `workers/quiche-h3` with BoringSSL CMake/bindgen env and `-Clink-arg=-sDEFAULT_TO_CXX`. |
| `scripts/test-worker-h3.sh` | End-to-end local verification using `wrangler dev` + `curl --http3-only -k` (inbound, concurrent, and outbound `/client`). |
| `docs/deploy-prod.md` | Production deployment guide (Worker deploy, TLS secrets, Spectrum UDP Worker origin). |
| `docs/branch-map.md` | Toolchain versions and remaining Cargo git patches. |
| `docs/quiche-boringssl.md` | BoringSSL CMake/bindgen/linker configuration for `wasm32-unknown-emscripten`. |

## Key technical notes

- **`connect_udp` on the ambient event loop:** `worker-build` routes `r.protocol === "udp"` to the wasm export named `connect_udp` (while `connect` is TCP-only). Exporting `#[wasm_bindgen(experimental_tokio)] pub async fn connect_udp(...)` keeps the bound `node:dgram` socket on the ambient Tokio event loop (matching `workers-rs/examples/emscripten-incoming-tcp`) and delegates each inbound flow via `Socket::from(socket).handle_as_node_connection().await`.
- **Compatibility flags:** `wrangler.jsonc` sets `compatibility_date = "2026-12-16"` (which enables `nodejs_compat` and `udp_ingress` by default) plus `compatibility_flags = ["udp_egress", "experimental"]` for functional `node:dgram` (`bindSync`/`connectSync` + outbound UDP).
- **DNS resolution on `emsdk-6.0.10`:** `worker-build 0.9.0` caches `emsdk-6.0.10`, whose `getaddrinfo` does not yet perform async hostname lookups without `-sASYNCIFY`. `resolve_peer()` tries `tokio::net::lookup_host` first and falls back to Cloudflare DoH (`https://cloudflare-dns.com/dns-query`) or `?ip=` override.
- **Spectrum UDP MTU:** Spectrum drops fragmented UDP packets, so both Workers cap QUIC UDP payloads to `1200` bytes and disable PMTU discovery above `1200`.
- **TLS certificates:** Spectrum UDP does not terminate TLS. Both Workers load `TLS_CERT_PEM` / `TLS_KEY_PEM` from Worker secrets and fall back to an ephemeral `rcgen` self-signed ECDSA cert in dev.
- **BoringSSL linking on `worker-build --emscripten`:** `worker-build` passes `-fwasm-exceptions` in `EMCC_CFLAGS`, so BoringSSL C++ objects reference `std::terminate()`; `-Clink-arg=-sDEFAULT_TO_CXX` links `libc++`/`libc++abi`. On macOS, `scripts/emscripten-env.sh` provides a direct Python launcher shim for `emcc`/`em++` to avoid `/bin/sh` receiving `SIGKILL` on >150 KB `EXPORTED_FUNCTIONS` arg lists.
- **`quiche` version pin:** `workers/quiche-h3` pins `quiche = "=0.29.3"` because `quiche 0.30.x` currently caps `libc < 0.2.190`, which conflicts with `mio 1.2.6`'s Emscripten epoll bindings required by `tokio::net::UdpSocket`.

## Conventions & safety

- **Never commit** `.work/`, `target/`, `build/`, `.wrangler/`, `node_modules/`, `*.pem`, `*.key`, `.dev.vars`, or generated `*.js`/`*.wasm`.
- **Keep everything public-safe**: no secrets, no private CA material, no internal infrastructure names, no non-public URLs, no account IDs or zone IDs.
- **Never** `git commit`, `push`, `rebase`, `reset --hard`, or deploy without explicit user approval.
