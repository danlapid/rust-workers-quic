# Deploying to Production (Cloudflare Workers + Spectrum UDP)

Both `workers/quinn-h3` and `workers/quiche-h3` deploy to Cloudflare Workers and serve live
**HTTP/3 (QUIC)** traffic over **Cloudflare Spectrum UDP** Worker origins (and dial outbound HTTP/3
servers via `GET /client` once `udp_egress` is enabled for your Worker).

## How it works

- **Inbound UDP (`connect_udp` -> `node:dgram`):** Spectrum terminates the UDP socket at L4 and
  groups packets per client `(IP, port)` into a UDP flow dispatched to the Worker's `connect`
  handler (`compatibility_date >= "2026-12-16"` or `udp_ingress`). The Worker binds stock
  `quinn::Endpoint::server` / `tokio::net::UdpSocket` over Emscripten `-sNODERAWSOCKETS`
  (`node:dgram`) and routes each inbound flow via `Socket::from(socket).handle_as_node_connection()`.
- **Outbound UDP (`GET /client` -> `node:dgram`):** With `udp_egress` enabled, `quinn::Endpoint::client`
  and `tokio::net::UdpSocket::bind("0.0.0.0:0")` open outbound UDP flows directly via `node:dgram`.
- **QUIC + TLS 1.3 + HTTP/3 in Rust:** Spectrum UDP does not perform Edge TLS Termination — raw UDP
  datagrams reach the Worker, where `quinn` (`rustls` + `ring`) or `quiche` (`BoringSSL`) terminates
  QUIC, TLS 1.3 (ALPN `h3`), and HTTP/3 directly in WebAssembly.
- **MTU safety:** Spectrum drops fragmented UDP packets, so both Workers cap QUIC payloads to
  **1,200 bytes** and disable PMTU discovery above 1,200 bytes.
- **Note on Spectrum Edge ALPN:** Spectrum's `edge_alpn_protocols` applies to **TCP** apps with
  `tls: "flexible"` (e.g. if you also front a Worker with TCP HTTPS/HTTP/2 and advertise
  `Alt-Svc: h3=":443"`). For UDP/QUIC, ALPN `h3` is negotiated directly inside QUIC TLS 1.3 by the
  Worker.

## 1. Deploy the Worker

Choose `quinn` (`workers/quinn-h3`) or `quiche` (`workers/quiche-h3`):

```sh
# Deploy the quinn (rustls + ring + h3) HTTP/3 Worker
npm run deploy:quinn

# Or deploy the quiche (BoringSSL + quiche::h3) HTTP/3 Worker
npm run deploy:quiche
```

> Note: While `udp_egress` is still marked experimental in `workerd`, `wrangler.jsonc` includes
> `["udp_egress", "experimental"]` for local testing. Remove `"experimental"` once `udp_egress` is
> generally available.

## 2. Configure TLS certificate secrets

Because QUIC requires TLS 1.3 inside the Worker, upload a certificate chain and private key for your
Spectrum hostname (e.g. from Let's Encrypt or a CA trusted by your clients):

```sh
cd workers/quinn-h3   # or workers/quiche-h3
npx wrangler secret put TLS_CERT_PEM < fullchain.pem
npx wrangler secret put TLS_KEY_PEM  < privkey.pem
```

If `TLS_CERT_PEM` / `TLS_KEY_PEM` are not set, the Worker falls back to an ephemeral self-signed
ECDSA certificate generated via `rcgen` (useful for quick testing with `curl --http3-only -k`).

## 3. Attach a Spectrum UDP Worker-origin application

Look up the deployed Worker's immutable tag (32-character ID) and create a Spectrum UDP application
on your zone (Pro/Business zones include 1 UDP Worker-origin app on a single port; Enterprise zones
require the Spectrum Enterprise add-on):

```sh
# Look up the Worker's 32-character ID
cf workers get rust-workers-quic-quinn   # or rust-workers-quic-quiche

# Create a Spectrum UDP app targeting the Worker on port 443
# (Use --body so cf does not send default TCP-only flags like argo_smart_routing)
cf spectrum apps create \
  --zone <your-zone-id-or-domain> \
  --body '{
    "protocol": "udp/443",
    "dns": { "type": "CNAME", "name": "quic.<your-domain>" },
    "traffic_type": "worker",
    "origin_worker_id": "<worker-tag>"
  }'
```

Or via the Cloudflare API (`POST /zones/$ZONE_ID/spectrum/apps`):

```json
{
  "protocol": "udp/443",
  "dns": {
    "type": "CNAME",
    "name": "quic.example.com"
  },
  "traffic_type": "worker",
  "origin_worker_id": "<32-char-worker-tag>"
}
```

## 4. Verify live HTTP/3 in production

```sh
curl --http3-only https://quic.<your-domain>/
curl --http3-only https://quic.<your-domain>/health
curl --http3-only -X POST -d 'hello from prod HTTP/3!' https://quic.<your-domain>/echo
```

(Add `-k` if testing with the ephemeral self-signed certificate fallback.)
