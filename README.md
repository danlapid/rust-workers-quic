# rust-workers-quic

[![ci](https://github.com/danlapid/rust-workers-quic/actions/workflows/ci.yml/badge.svg)](https://github.com/danlapid/rust-workers-quic/actions/workflows/ci.yml)

**Rust HTTP/3 (QUIC) servers *and* clients running directly on Cloudflare Workers** over
**`node:dgram`** (Emscripten `-sNODERAWSOCKETS` + `worker-build --emscripten`), proven on **both**
major Rust QUIC stacks — **`quinn`** (`rustls` + `ring` + `h3`) and **`quiche`** (Cloudflare's
QUIC/H3 + `BoringSSL`).

Zero custom JS socket wrappers, zero `web-sys` stream bridges, zero manual fork checkouts, and zero
local source patches: stock `quinn::Endpoint::{server,client}` and `tokio::net::UdpSocket` talk
straight to Workers' `node:dgram` compatibility layer for both inbound and outbound UDP.

```sh
# Inbound HTTP/3 server over node:dgram
$ curl --http3-only -k https://127.0.0.1:4433/
{"ok":true,"stack":"quinn","tls":"rustls+ring","transport":"node:dgram","protocol":"HTTP/3","cert_mode":"ephemeral-self-signed","peer":"127.0.0.1:51182","path":"/","message":"Hello from HTTP/3 on Cloudflare Workers (quinn + node:dgram)!"}

$ curl --http3-only -k https://127.0.0.1:4434/
{"ok":true,"stack":"quiche","tls":"BoringSSL","transport":"node:dgram","protocol":"HTTP/3","cert_mode":"ephemeral-self-signed","peer":"127.0.0.1:50498","path":"/","message":"Hello from HTTP/3 on Cloudflare Workers (quiche + BoringSSL + node:dgram)!"}

# Outbound HTTP/3 client directly from a Worker (GET /client -> cloudflare-quic.com)
$ curl http://127.0.0.1:8787/client
{"ok":true,"stack":"quinn","tls":"rustls+ring","transport":"node:dgram","target":"https://cloudflare-quic.com/","peer":"104.18.27.14:443","alpn":"h3","status":200,"body_bytes":125959,"rtt_ms":81.0,"preview":"<!DOCTYPE html>"}

$ curl http://127.0.0.1:8788/client
{"ok":true,"stack":"quiche","tls":"BoringSSL","transport":"node:dgram","target":"https://cloudflare-quic.com/","peer":"104.18.27.14:443","status":200,"server":"cloudflare","body_bytes":125959,"preview":"<!DOCTYPE html>"}
```

---

## Architecture

```
  Inbound HTTP/3 clients (curl --http3-only / browsers / Workers)
     │  UDP datagrams (<= 1200B MTU)
     ▼
  Cloudflare Spectrum UDP (Worker origin) / workerd UDP listener
     │  connect_udp() -> Socket::from(socket).handle_as_node_connection()
     ▼
  node:dgram (bindSync / connectSync)  ◄── Emscripten -sNODERAWSOCKETS
     │
     ├── workers/quinn-h3  (stock quinn::Endpoint::{server,client} + h3 + rustls/ring)
     └── workers/quiche-h3 (stock tokio::net::UdpSocket + quiche + BoringSSL)
     │
     ▼  GET /client -> outbound UDP (udp_egress) -> any HTTP/3 server
```

- **Stock Rust networking via `node:dgram`:** Emscripten's `-sNODERAWSOCKETS` (`libsockfs_node.js`)
  automatically detects `node:dgram`'s synchronous `bindSync` / `connectSync` in `workerd` (enabled
  by `udp_egress`), routing POSIX UDP syscalls straight through `node:dgram`:
  - **Inbound HTTP/3 (`connect_udp`):** Each Worker binds a standard `quinn::Endpoint::server` or
    `tokio::net::UdpSocket` on the ambient Tokio event loop and forwards inbound UDP flows via
    `Socket::from(socket).handle_as_node_connection()` (`cloudflare:node`).
  - **Outbound HTTP/3 (`GET /client`):** Each Worker dials any HTTP/3 server directly from
    `#[event(fetch)]` via `quinn::Endpoint::client` or `tokio::net::UdpSocket` + `quiche::connect`,
    including public internet targets (`cloudflare-quic.com`) and Worker-to-Worker HTTP/3.
- **Zero manual fork checkouts or source patches:** builds on stable Rust (`1.100.1`), `worker` /
  `worker-build` `0.9.0`, `wasm-bindgen` `0.2.130`, and `worker-build`'s auto-provisioned Emscripten
  SDK.
- **Production TLS & MTU:** loads `TLS_CERT_PEM` / `TLS_KEY_PEM` from Worker secrets (falling back
  to an ephemeral `rcgen` self-signed cert in dev) and caps QUIC datagrams to **1,200 bytes**
  (`discover_pmtu(false)`) to avoid UDP fragmentation on Spectrum.
- **Production deployment guide:** see [`docs/deploy-prod.md`](docs/deploy-prod.md).

---

## Repo layout

| Path | What |
| --- | --- |
| `workers/quinn-h3/` | **Cloudflare Worker:** inbound HTTP/3 server + outbound `/client` using stock `quinn` + `h3` + `rustls` (`ring`) over `node:dgram`. |
| `workers/quiche-h3/` | **Cloudflare Worker:** inbound HTTP/3 server + outbound `/client` using stock `tokio::net::UdpSocket` + `quiche` + `BoringSSL` over `node:dgram`. |
| `cmake/boringssl-emscripten.cmake` | BoringSSL `OPENSSL_NO_ASM` + Emscripten CMake toolchain wrapper. |
| `scripts/` | `setup.sh`, `test-worker-h3.sh`, `build-quiche-worker.sh`, `emscripten-env.sh`. |
| `docs/deploy-prod.md` | Deploying to Cloudflare Workers + Spectrum UDP + TLS secrets. |
| `docs/quiche-boringssl.md` | Compiling `quiche` + BoringSSL to `wasm32-unknown-emscripten`. |
| `docs/branch-map.md` | Exact toolchain versions and remaining Cargo git patches. |

---

## Quickstart

Prereqs: Rust (`rustup` installs `1.100.1` + `wasm32-unknown-emscripten` from `rust-toolchain.toml`),
Node.js >= 22, Python 3, `cmake` + `llvm` (for BoringSSL in `quiche`), HTTP/3-enabled `curl`
(on macOS: `brew install llvm cmake curl`), and a `workerd` build with `node:dgram` (`udp_egress`)
support.

```sh
# 1. One-time setup: installs worker-build 0.9.0, Wrangler, and caches Emscripten
bash scripts/setup.sh

# 2. Build and test both HTTP/3 Workers end-to-end (inbound + concurrent + outbound /client)
npm run test:workers

# Or run interactively:
npm run dev:quinn    # HTTP :8787 (incl. GET /client), HTTP/3 UDP :4433
npm run dev:quiche   # HTTP :8788 (incl. GET /client), HTTP/3 UDP :4434

# 3. Deploy to Cloudflare Workers (see docs/deploy-prod.md for TLS secrets & Spectrum UDP)
npm run deploy:quinn
npm run deploy:quiche
```

## License

MIT. See [`LICENSE`](LICENSE).
