# Dependency Sources And Pins

With Rust `1.100.1` (`wasm32-unknown-emscripten`), `worker` / `worker-build` `0.9.0`,
`wasm-bindgen` `0.2.130`, `libc` `0.2.192`, `socket2` `0.6.5`, and `workerd`'s functional
`node:dgram` compatibility layer (`udp_egress`), no manual fork checkouts, JS socket adapters, or
local source patches remain.

## Toolchain

| Component | Version / Source | Provisioning | Notes |
| --- | --- | --- | --- |
| Rust | `1.100.1` (`wasm32-unknown-emscripten`) | `rust-toolchain.toml` | Stable Rust — no nightly required. |
| `worker-build` | `0.9.0` | `cargo install --locked worker-build --version 0.9.0` | Auto-provisions Emscripten (`emsdk`) and `wasm-bindgen-cli 0.2.130` into the `worker-build` cache. |
| Emscripten | Provisioned by `worker-build` (`6.0.10`+) | `worker-build --emscripten` cache | Includes upstream `-sWASM_BINDGEN`, `-sNODERAWSOCKETS` (`node:dgram` `bindSync`/`connectSync`), `recvmmsg`, and epoll readiness listeners. |
| Wrangler / `workerd` | `wrangler ^4.175.0` + `workerd` with `node:dgram` (`udp_egress`) | `npm install` | Local dev with `connect` UDP triggers (`compatibility_date: "2026-12-16"`) and `udp_egress`. |

## Remaining Cargo Git Patches

| Crate | Source | Why |
| --- | --- | --- |
| `tokio` / `tokio-macros` | `guybedford/tokio` tag `1.53.1-cf.emscripten` | Upstream `tokio 1.55.0` shipped `EventLoop`/`LocalEventLoop` (`tokio-rs/tokio#8479`) under `tokio::runtime::event_loop`, while crates.io `wasm-bindgen-futures 0.4.80` still imports `tokio::runtime::LocalEventLoop`; drop once `wasm-bindgen-futures > 0.4.80` publishes. |
| `ring` | `guybedford/ring` branch `emscripten` | `getrandom`-backed `SystemRandom` + no-asm C fallback on Emscripten. |

## Key Registry Crates

| Crate | Version | Used by |
| --- | --- | --- |
| `worker` | `0.9.0` (`experimental_tokio`) | All Workers |
| `wasm-bindgen` / `wasm-bindgen-futures` | `0.2.130` / `0.4.80` | All Workers |
| `mio` | `1.2.6` | Upstream Emscripten epoll backend (now on crates.io). |
| `quinn` / `h3` / `h3-quinn` | `0.11.12` / `0.0.8`–`0.0.9` / `0.0.10`–`0.0.12` | `workers/quinn-h3`, `workers/moq-studio` |
| `h3-webtransport` / `h3-datagram` | `0.1.3` / `0.0.3` | `workers/moq-studio` |
| `quiche` | `=0.29.3` | `workers/quiche-h3` (pinned until `quiche 0.30.x` drops its `libc < 0.2.190` cap needed by `mio 1.2.6`). |
| `rcgen` | `0.14.12` | Ephemeral self-signed dev TLS cert fallback in `workers/quinn-h3` and `workers/moq-studio` (`workers/quiche-h3` generates its dev cert directly via `boring`). |
