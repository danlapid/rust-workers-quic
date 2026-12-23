//! TLS & QUIC server configuration for WebTransport / MoQ.
//!
//! Browsers using `WebTransport` with `serverCertificateHashes` require an ECDSA
//! P-256 certificate valid for <= 14 days. When `TLS_CERT_PEM` / `TLS_KEY_PEM`
//! are unset, we generate a 10-day ECDSA P-256 cert once per isolate and expose
//! its SHA-256 fingerprint so the browser UI connects with zero trust prompts.

use std::io::BufReader;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use base64::Engine;
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{ServerConfig, TransportConfig, VarInt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use sha2::{Digest, Sha256};

#[derive(Clone)]
pub struct TlsBundle {
    pub server_config: ServerConfig,
    pub cert_hash_b64: String,
    pub cert_hash_hex: String,
    pub self_signed: bool,
}

static CACHED: OnceLock<TlsBundle> = OnceLock::new();

pub fn get_or_init(pem: Option<(&str, &str)>) -> Result<TlsBundle> {
    if let Some(bundle) = CACHED.get() {
        return Ok(bundle.clone());
    }
    let bundle = build_bundle(pem)?;
    Ok(CACHED.get_or_init(|| bundle).clone())
}

#[allow(deprecated)]
fn build_bundle(pem: Option<(&str, &str)>) -> Result<TlsBundle> {
    let (certs, key, self_signed) = match pem {
        Some((cert_pem, key_pem)) => {
            let (c, k) = parse_pem(cert_pem, key_pem)?;
            (c, k, false)
        }
        None => {
            let (c, k) = generate_webtransport_cert()?;
            (c, k, true)
        }
    };

    let digest = Sha256::digest(certs[0].as_ref());
    let cert_hash_b64 = base64::engine::general_purpose::STANDARD.encode(digest);
    let cert_hash_hex = digest
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":");

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("TLS certificate/key mismatch")?;
    tls.alpn_protocols = vec![b"h3".to_vec()];
    tls.max_early_data_size = u32::MAX;

    let quic_crypto = QuicServerConfig::try_from(tls).context("QUIC server TLS config")?;
    let mut cfg = ServerConfig::with_crypto(Arc::new(quic_crypto));

    let mut transport = TransportConfig::default();
    // Cap MTU to 1200B so Spectrum UDP never fragments QUIC packets.
    transport.initial_mtu(1200);
    transport.mtu_discovery_config(None);
    transport.max_idle_timeout(Some(Duration::from_secs(60).try_into()?));
    transport.keep_alive_interval(Some(Duration::from_secs(10)));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(64));
    transport.max_concurrent_uni_streams(VarInt::from_u32(256));
    transport.datagram_receive_buffer_size(Some(65_536));
    transport.datagram_send_buffer_size(65_536);
    cfg.transport_config(Arc::new(transport));

    Ok(TlsBundle {
        server_config: cfg,
        cert_hash_b64,
        cert_hash_hex,
        self_signed,
    })
}

fn parse_pem(
    cert_pem: &str,
    key_pem: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let certs: Vec<_> = rustls_pemfile::certs(&mut BufReader::new(cert_pem.as_bytes()))
        .collect::<std::result::Result<_, _>>()
        .context("parse TLS_CERT_PEM")?;
    if certs.is_empty() {
        return Err(anyhow!("TLS_CERT_PEM contained no certificates"));
    }
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_pem.as_bytes()))
        .context("parse TLS_KEY_PEM")?
        .ok_or_else(|| anyhow!("TLS_KEY_PEM contained no private key"))?;
    Ok((certs, key))
}

/// Generate a <=14-day ECDSA P-256 self-signed cert compatible with browser
/// `new WebTransport(url, { serverCertificateHashes: [...] })`.
fn generate_webtransport_cert() -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let mut params = rcgen::CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])
    .context("rcgen params")?;

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let now = time::OffsetDateTime::from_unix_timestamp(now_secs)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::days(10);

    let key_pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .context("generate ECDSA P-256 key")?;
    let cert = params
        .self_signed(&key_pair)
        .context("self-sign WebTransport cert")?;
    let key = PrivateKeyDer::try_from(key_pair.serialize_der())
        .map_err(|e| anyhow!("invalid generated key: {e}"))?;
    Ok((vec![cert.der().clone()], key))
}
