# rust-workers-quic

[![ci](https://github.com/danlapid/rust-workers-quic/actions/workflows/ci.yml/badge.svg)](https://github.com/danlapid/rust-workers-quic/actions/workflows/ci.yml)

**Plain Rust HTTP/3 (QUIC) servers running on Cloudflare Workers** over **`node:dgram`**
(Emscripten `-sNODERAWSOCKETS` + `worker-build --emscripten`), proven on **both** major Rust QUIC
stacks — **`quinn`** (`rustls` + `ring` + `h3`) and **`quiche`** (Cloudflare's QUIC/H3 +
`BoringSSL`).

Both servers are written as ordinary, portable Rust (`quinn::Endpoint::server` and
`tokio::net::UdpSocket` + `quiche`) that compile and run **natively** (`cargo run`) or on
**Cloudflare Workers** (`worker-build --emscripten`) with only a ~20-line
`#[cfg(target_os = "emscripten")]` `connect_udp` shim at the bottom of `main.rs`. Zero custom JS
socket adapters, zero `web-sys` streams, zero manual fork checkouts, and zero local patches.

```sh
$ curl --http3-only -k https://127.0.0.1:4433/
{"ok":true,"stack":"quinn","protocol":"HTTP/3","peer":"127.0.0.1:51182","path":"/"}

$ curl --http3-only -k https://127.0.0.1:4434/
{"ok":true,"stack":"quiche","protocol":"HTTP/3","peer":"127.0.0.1:50498","path":"/"}

$ curl --http3-only -k -X POST -d 'hello HTTP/3!' https://127.0.0.1:4434/echo
hello HTTP/3!
```

---

## Architecture

```
  HTTP/3 clients (curl --http3-only / browsers / QUIC clients)
     │  UDP datagrams (<= 1200B MTU)
     ▼
  Cloudflare Spectrum UDP (Worker origin) / workerd UDP listener
     │  connect_udp() -> Socket::from(socket).handle_as_node_connection()
     ▼
  node:dgram (bindSync / connectSync)  ◄── Emscripten -sNODERAWSOCKETS
     │
     ├── workers/quinn-h3  (standard quinn::Endpoint::server + h3 + rustls/ring, ~1.6 MB Wasm)
     └── workers/quiche-h3 (standard tokio::net::UdpSocket + quiche + BoringSSL, ~1.5 MB Wasm)
```

- **Regular Rust server code:** `run_server()` and `tls.rs` have zero `worker` imports — they use
  standard `quinn::Endpoint::server` / `tokio::net::UdpSocket::bind`, `println!`, and `std::fs`.
  Binding `0.0.0.0:0` on Workers automatically claims the declared UDP listener port in `node:dgram`.
- **Tiny Workers shim:** a ~20-line `#[cfg(target_os = "emscripten")]` `connect_udp` function spawns
  `run_server()` once on the ambient Tokio loop and hands each inbound flow to
  `Socket::from(socket).handle_as_node_connection()`.
- **Production TLS & MTU:** loads `TLS_CERT_PEM` / `TLS_KEY_PEM` from Worker secrets (or env vars
  natively, falling back to an ephemeral `rcgen` self-signed cert in dev) and caps QUIC datagrams to
  **1,200 bytes** (`discover_pmtu(false)`).
- **Production deployment guide:** see [`docs/deploy-prod.md`](docs/deploy-prod.md).

---

## Repo layout

| Path | What |
| --- | --- |
| `workers/moq-studio/` | **Browser MoQ Studio & Live Relay:** real-time Media over QUIC (WebTransport + HTTP/3 + QUIC Datagrams) with a Rust Wasm procedural A/V broadcaster, live browser webcam/screen/draw-pad fan-out relay, QUIC uni-stream waterfall, and protocol inspector. |
| `workers/quinn-h3/` | Standard Rust `quinn` + `h3` + `rustls` (`ring`) HTTP/3 server (native + Cloudflare Worker). |
| `workers/quiche-h3/` | Standard Rust `quiche` + `BoringSSL` HTTP/3 server (native + Cloudflare Worker). |
| `cmake/boringssl-emscripten.cmake` | BoringSSL `OPENSSL_NO_ASM` + Emscripten CMake toolchain wrapper. |
| `scripts/` | `build-quiche-worker.sh` + `emscripten-env.sh` (BoringSSL build env for `quiche-h3`), `test-worker-h3.sh`. |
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
# 1. One-time setup: install worker-build 0.9.0 and Wrangler
cargo install --locked --target "$(rustc -vV | sed -n 's/^host: //p')" worker-build --version 0.9.0
npm install

# 2. Build and test both HTTP/3 Workers end-to-end
npm run test:workers

# Or run interactively on Workers:
npm run dev:quinn    # HTTP/3 UDP :4433
npm run dev:quiche   # HTTP/3 UDP :4434

# Or run natively on your machine with standard Cargo:
(cd workers/quinn-h3 && cargo run --target $(rustc -vV | sed -n 's/^host: //p'))

# 3. Deploy to Cloudflare Workers (see docs/deploy-prod.md for TLS secrets & Spectrum UDP)
npm run deploy:quinn
npm run deploy:quiche
```

## License

MIT. See [`LICENSE`](LICENSE).
