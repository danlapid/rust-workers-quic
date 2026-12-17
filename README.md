# rust-workers-quic

[![ci](https://github.com/danlapid/rust-workers-quic/actions/workflows/ci.yml/badge.svg)](https://github.com/danlapid/rust-workers-quic/actions/workflows/ci.yml)

**Production-ready HTTP/3 (QUIC) servers running in Rust on Cloudflare Workers** (compiled to
`wasm32-unknown-emscripten` via `worker-build --emscripten` over [Cloudflare Workers Inbound UDP](https://developers.cloudflare.com/changelog/post/2026-12-16-inbound-udp/)),
proven on **both** major Rust QUIC stacks — **`quinn`** (`rustls` + `ring` + `h3`) and
**`quiche`** (Cloudflare's QUIC/H3 + `BoringSSL`) — alongside updated Node.js outbound HTTP/3
client demos.

```sh
$ curl --http3-only -k https://127.0.0.1:4433/
{"ok":true,"stack":"quinn","tls":"rustls+ring","protocol":"HTTP/3","cert_mode":"ephemeral-self-signed","peer":"127.0.0.1:51182","path":"/","message":"Hello from HTTP/3 on Cloudflare Workers (quinn)!"}

$ curl --http3-only -k https://127.0.0.1:4434/
{"ok":true,"stack":"quiche","tls":"BoringSSL","protocol":"HTTP/3","cert_mode":"ephemeral-self-signed","peer":"127.0.0.1:50498","path":"/","message":"Hello from HTTP/3 on Cloudflare Workers (quiche + BoringSSL)!"}
```

---

## Architecture

### Production Cloudflare Workers (Inbound UDP -> QUIC / HTTP/3)

```
  HTTP/3 client (curl --http3-only / browser / QUIC client)
     │  UDP datagrams (<= 1200B MTU)
     ▼
  Cloudflare Spectrum UDP (Worker origin) / wrangler dev local UDP trigger
     │  #[event(connect(udp))] — one invocation per client (IP, port) flow
     ▼
  workers/quinn-h3  (quinn + h3 + rustls/ring, ~1.7 MB Wasm)
  workers/quiche-h3 (quiche + BoringSSL, ~1.7 MB Wasm)
     │  wasm32-unknown-emscripten + worker-build --emscripten + Tokio LocalEventLoop
     ▼
  HTTP/3 responses: GET /, GET /health, POST /echo
```

- **Zero manual fork checkouts or source patches:** builds on stable Rust (`1.100.1`), `worker` /
  `worker-build` `0.9.0`, `wasm-bindgen` `0.2.130`, and `worker-build`'s auto-provisioned Emscripten
  SDK.
- **Both QUIC stacks on Workers:**
  - [`workers/quinn-h3/`](workers/quinn-h3/) implements `quinn::AsyncUdpSocket` over the Workers
    inbound UDP stream and runs `h3::server` on Workers' `experimental_tokio` `LocalEventLoop`.
  - [`workers/quiche-h3/`](workers/quiche-h3/) drives Cloudflare's sans-I/O `quiche` + `BoringSSL`
    directly over the Workers inbound UDP stream.
- **Production TLS & MTU:** loads `TLS_CERT_PEM` / `TLS_KEY_PEM` from Worker secrets (falling back
  to an ephemeral `rcgen` self-signed cert in dev) and caps QUIC datagrams to **1,200 bytes**
  (`discover_pmtu(false)`) to avoid UDP fragmentation on Spectrum.
- **Production deployment guide:** see [`docs/deploy-prod.md`](docs/deploy-prod.md).

### Node.js Outbound HTTP/3 Client Demos

Workers currently exposes inbound UDP (`connect()`) while `node:dgram` remains a stub (no outbound
UDP). The original Node.js outbound HTTP/3 client demos (`demos/quinn_h3/` and `demos/quiche/`)
remain in the repo, updated to the same modern Emscripten + `wasm-bindgen 0.2.130` toolchain with
zero cloned forks or patches.

---

## Repo layout

| Path | What |
| --- | --- |
| `workers/quinn-h3/` | **Production Cloudflare Worker:** HTTP/3 server over inbound UDP using `quinn` + `h3` + `rustls` (`ring`). |
| `workers/quiche-h3/` | **Production Cloudflare Worker:** HTTP/3 server over inbound UDP using `quiche` + `BoringSSL`. |
| `demos/quinn_h3/` | Node.js outbound HTTP/3 GET demo (`quinn` + `h3` -> `cloudflare-quic.com`). |
| `demos/quiche/` | Node.js outbound HTTP/3 GET demo (`quiche` + `BoringSSL` -> `cloudflare-quic.com`). |
| `cmake/boringssl-emscripten.cmake` | BoringSSL `OPENSSL_NO_ASM` + Emscripten CMake toolchain wrapper. |
| `scripts/` | `setup.sh`, `test-worker-h3.sh`, `build-quiche-worker.sh`, `run-quinn_h3.sh`, `run-quiche.sh`. |
| `docs/deploy-prod.md` | Deploying to Cloudflare Workers + Spectrum UDP + TLS secrets. |
| `docs/quiche-boringssl.md` | Compiling `quiche` + BoringSSL to `wasm32-unknown-emscripten`. |
| `docs/branch-map.md` | Exact toolchain versions and remaining Cargo git patches. |

---

## Quickstart

Prereqs: Rust (`rustup` installs `1.100.1` + `wasm32-unknown-emscripten` from `rust-toolchain.toml`),
Node.js >= 22, Python 3, `cmake` + `llvm` (for BoringSSL in `quiche`), and HTTP/3-enabled `curl`
(on macOS: `brew install llvm cmake curl`).

```sh
# 1. One-time setup: installs worker-build 0.9.0, Wrangler, and caches Emscripten
bash scripts/setup.sh

# 2. Build and test both HTTP/3 Workers end-to-end via wrangler dev + HTTP/3 curl
npm run test:workers

# Or run interactively:
npm run dev:quinn    # HTTP :8787, HTTP/3 UDP :4433
npm run dev:quiche   # HTTP :8788, HTTP/3 UDP :4434

# 3. Deploy to Cloudflare Workers (see docs/deploy-prod.md for TLS secrets & Spectrum UDP)
npm run deploy:quinn
npm run deploy:quiche
```

To run the Node.js outbound HTTP/3 client demos:

```sh
bash scripts/run-quinn_h3.sh
bash scripts/run-quiche.sh
```

## License

MIT. See [`LICENSE`](LICENSE).
