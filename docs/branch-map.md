# Dependency Sources And Pins

With Rust `1.100.1` (`wasm32-unknown-emscripten`), `worker` / `worker-build` `0.9.0`,
`wasm-bindgen` `0.2.130`, `libc` `0.2.191`, and `socket2` `0.6.7` all shipped upstream,
no manual fork checkouts or local source patches remain.

## Toolchain

| Component | Version / Source | Provisioning | Notes |
| --- | --- | --- | --- |
| Rust | `1.100.1` (`wasm32-unknown-emscripten`) | `rust-toolchain.toml` | Stable Rust — no nightly required. |
| `worker-build` | `0.9.0` | `cargo install --locked worker-build --version 0.9.0` | Auto-provisions Emscripten (`emsdk`) and `wasm-bindgen-cli 0.2.130` into the `worker-build` cache. |
| Emscripten | Provisioned by `worker-build` (`6.0.10`+) | `worker-build --emscripten` cache | Includes upstream `-sWASM_BINDGEN`, `-sNODERAWSOCKETS`, `recvmmsg`, and epoll readiness listeners. |
| Wrangler / `workerd` | `wrangler ^4.175.0` | `npm install` | Local dev with `connect` UDP triggers (`compatibility_date: "2026-12-16"`). |

## Remaining Cargo Git Patches

| Crate | Source | Why |
| --- | --- | --- |
| `tokio` / `tokio-macros` | `guybedford/tokio` tag `1.53.1-cf.emscripten` | Host-driven `LocalEventLoop` runtime for `wasm32-unknown-emscripten` (`tokio-rs/tokio#8484`). |
| `mio` | `tokio-rs/mio` (`1.2.6`+) | Upstream Emscripten epoll backend (used by `demos/*` for `tokio::net::UdpSocket`). |
| `ring` | `guybedford/ring` branch `emscripten` | `getrandom`-backed `SystemRandom` + no-asm C fallback on Emscripten. |

## Key Registry Crates

| Crate | Version | Used by |
| --- | --- | --- |
| `worker` | `0.9.0` (`experimental_tokio`) | `workers/quinn-h3`, `workers/quiche-h3` |
| `wasm-bindgen` | `0.2.130` | All crates |
| `quinn` / `h3` / `h3-quinn` | `0.11.12` / `0.0.8` / `0.0.10` | `workers/quinn-h3`, `demos/quinn_h3` |
| `quiche` | `0.30.1` (Workers) / `0.29.3` (Node demo) | `workers/quiche-h3` uses `0.30.1` (`boring-sys 5.7.2`); `demos/quiche` pins `0.29.3` until `0.30.x` drops its temporary `libc < 0.2.190` cap needed by `mio 1.2.6`. |
| `rcgen` | `0.14.12` | Ephemeral self-signed dev TLS cert fallback when `TLS_CERT_PEM`/`TLS_KEY_PEM` secrets are unset. |
