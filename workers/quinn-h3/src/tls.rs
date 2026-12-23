//! Standard `quinn` + `rustls` TLS & QUIC server configuration.

use std::io::BufReader;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{ServerConfig, TransportConfig, VarInt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

#[allow(deprecated)]
pub fn server_config(pem: Option<(&str, &str)>) -> Result<ServerConfig> {
    let (certs, key) = match pem {
        Some((cert_pem, key_pem)) => parse_pem(cert_pem, key_pem)?,
        None => generate_self_signed()?,
    };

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
    transport.initial_mtu(1200);
    transport.mtu_discovery_config(None);
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into()?));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(64));
    transport.max_concurrent_uni_streams(VarInt::from_u32(16));
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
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

fn generate_self_signed() -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let cert = rcgen::generate_simple_self_signed(["localhost".into(), "127.0.0.1".into()])
        .context("generate self-signed TLS cert")?;
    let key = PrivateKeyDer::try_from(cert.signing_key.serialize_der())
        .map_err(|e| anyhow!("invalid generated key: {e}"))?;
    Ok((vec![cert.cert.der().clone()], key))
}
