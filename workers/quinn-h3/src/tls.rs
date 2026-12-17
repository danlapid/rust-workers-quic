//! TLS certificate loading and QUIC server configuration for quinn.
//!
//! In production, set `TLS_CERT_PEM` and `TLS_KEY_PEM` as Worker secrets
//! (`wrangler secret put TLS_CERT_PEM` / `wrangler secret put TLS_KEY_PEM`).
//! When unset (e.g. local `wrangler dev`), an ephemeral self-signed ECDSA
//! certificate is generated once per isolate using `rcgen`.

use std::cell::RefCell;
use std::io::BufReader;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use quinn::crypto::rustls::QuicServerConfig;
use quinn::{ServerConfig, TransportConfig, VarInt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use worker::Env;

#[derive(Clone, Copy, Debug)]
pub enum CertMode {
    Configured,
    EphemeralSelfSigned,
}

impl CertMode {
    pub fn as_str(self) -> &'static str {
        match self {
            CertMode::Configured => "configured",
            CertMode::EphemeralSelfSigned => "ephemeral-self-signed",
        }
    }
}

struct CachedConfig {
    mode: CertMode,
    server_config: ServerConfig,
}

thread_local! {
    static CACHED_CONFIG: RefCell<Option<CachedConfig>> = const { RefCell::new(None) };
}

pub fn load_server_config(env: &Env) -> Result<(ServerConfig, CertMode)> {
    CACHED_CONFIG.with(|slot| {
        if let Some(cached) = slot.borrow().as_ref() {
            return Ok((cached.server_config.clone(), cached.mode));
        }

        let (certs, key, mode) = match (read_env_string(env, "TLS_CERT_PEM"), read_env_string(env, "TLS_KEY_PEM")) {
            (Some(cert_pem), Some(key_pem)) => {
                let (certs, key) = parse_pem(&cert_pem, &key_pem)?;
                (certs, key, CertMode::Configured)
            }
            _ => {
                let hostname = read_env_string(env, "TLS_HOSTNAME");
                let (certs, key) = generate_self_signed(hostname.as_deref())?;
                (certs, key, CertMode::EphemeralSelfSigned)
            }
        };

        let server_config = build_server_config(certs, key)?;
        *slot.borrow_mut() = Some(CachedConfig {
            mode,
            server_config: server_config.clone(),
        });
        Ok((server_config, mode))
    })
}

pub fn cert_mode(env: &Env) -> CertMode {
    if read_env_string(env, "TLS_CERT_PEM").is_some()
        && read_env_string(env, "TLS_KEY_PEM").is_some()
    {
        CertMode::Configured
    } else {
        CertMode::EphemeralSelfSigned
    }
}

fn read_env_string(env: &Env, name: &str) -> Option<String> {
    env.secret(name)
        .or_else(|_| env.var(name))
        .ok()
        .map(|v| v.to_string())
        .filter(|s| !s.trim().is_empty())
}

fn parse_pem(
    cert_pem: &str,
    key_pem: &str,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let mut cert_reader = BufReader::new(cert_pem.as_bytes());
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<std::result::Result<_, _>>()
        .context("failed to parse TLS_CERT_PEM")?;
    if certs.is_empty() {
        return Err(anyhow!("TLS_CERT_PEM contained no certificates"));
    }

    let mut key_reader = BufReader::new(key_pem.as_bytes());
    let key = rustls_pemfile::private_key(&mut key_reader)
        .context("failed to parse TLS_KEY_PEM")?
        .ok_or_else(|| anyhow!("TLS_KEY_PEM contained no private key"))?;

    Ok((certs, key))
}

fn generate_self_signed(
    extra_hostname: Option<&str>,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
    if let Some(host) = extra_hostname {
        if !sans.iter().any(|s| s == host) {
            sans.push(host.to_string());
        }
    }
    let certified = rcgen::generate_simple_self_signed(sans)
        .context("failed to generate self-signed TLS certificate")?;
    let cert_der = certified.cert.der().clone();
    let key_der = PrivateKeyDer::try_from(certified.signing_key.serialize_der())
        .map_err(|e| anyhow!("invalid generated private key: {e}"))?;
    Ok((vec![cert_der], key_der))
}

#[allow(deprecated)]
fn build_server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<ServerConfig> {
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
    let mut server_config = ServerConfig::with_crypto(Arc::new(quic_crypto));

    // Spectrum UDP drops fragmented packets (> ~1500B Ethernet MTU), so cap QUIC
    // datagrams to 1200 bytes and disable PMTU discovery above 1200 bytes.
    let mut transport = TransportConfig::default();
    transport.initial_mtu(1200);
    transport.mtu_discovery_config(None);
    transport.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("valid idle timeout"),
    ));
    transport.max_concurrent_bidi_streams(VarInt::from_u32(64));
    transport.max_concurrent_uni_streams(VarInt::from_u32(16));
    server_config.transport_config(Arc::new(transport));

    Ok(server_config)
}
