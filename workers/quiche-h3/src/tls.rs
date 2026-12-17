//! TLS certificate management and `quiche::Config` construction.
//!
//! Writes PEM material to Emscripten's in-memory `/tmp` filesystem once per
//! isolate so BoringSSL's PEM file loaders work without touching real disk.

use std::cell::RefCell;
use std::fs;

use anyhow::{Context, Result};
use worker::Env;

const CERT_PATH: &str = "/tmp/quiche-cert.pem";
const KEY_PATH: &str = "/tmp/quiche-key.pem";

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

thread_local! {
    static INITIALIZED_MODE: RefCell<Option<CertMode>> = const { RefCell::new(None) };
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

pub fn build_quiche_config(env: &Env) -> Result<(quiche::Config, CertMode)> {
    let mode = ensure_cert_files(env)?;

    let mut config =
        quiche::Config::new(quiche::PROTOCOL_VERSION).context("quiche::Config::new")?;
    config
        .load_cert_chain_from_pem_file(CERT_PATH)
        .context("load TLS cert chain")?;
    config
        .load_priv_key_from_pem_file(KEY_PATH)
        .context("load TLS private key")?;
    config
        .set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
        .context("set h3 ALPN")?;

    // Spectrum UDP drops fragmented packets (> ~1500B Ethernet MTU), so cap QUIC
    // datagrams to 1200 bytes and disable PMTU discovery above 1200 bytes.
    config.set_max_idle_timeout(30_000);
    config.set_max_recv_udp_payload_size(1200);
    config.set_max_send_udp_payload_size(1200);
    config.discover_pmtu(false);
    config.set_initial_max_data(10_000_000);
    config.set_initial_max_stream_data_bidi_local(1_000_000);
    config.set_initial_max_stream_data_bidi_remote(1_000_000);
    config.set_initial_max_stream_data_uni(1_000_000);
    config.set_initial_max_streams_bidi(64);
    config.set_initial_max_streams_uni(16);
    config.set_disable_active_migration(true);

    Ok((config, mode))
}

fn ensure_cert_files(env: &Env) -> Result<CertMode> {
    INITIALIZED_MODE.with(|slot| {
        if let Some(mode) = *slot.borrow() {
            return Ok(mode);
        }

        let (cert_pem, key_pem, mode) = match (
            read_env_string(env, "TLS_CERT_PEM"),
            read_env_string(env, "TLS_KEY_PEM"),
        ) {
            (Some(cert), Some(key)) => (cert, key, CertMode::Configured),
            _ => {
                let hostname = read_env_string(env, "TLS_HOSTNAME");
                let mut sans = vec!["localhost".to_string(), "127.0.0.1".to_string()];
                if let Some(host) = hostname {
                    if !sans.iter().any(|s| s == &host) {
                        sans.push(host);
                    }
                }
                let certified = rcgen::generate_simple_self_signed(sans)
                    .context("generate self-signed TLS certificate")?;
                (
                    certified.cert.pem(),
                    certified.signing_key.serialize_pem(),
                    CertMode::EphemeralSelfSigned,
                )
            }
        };

        let _ = fs::create_dir_all("/tmp");
        fs::write(CERT_PATH, cert_pem).context("write cert PEM to /tmp")?;
        fs::write(KEY_PATH, key_pem).context("write key PEM to /tmp")?;

        *slot.borrow_mut() = Some(mode);
        Ok(mode)
    })
}

fn read_env_string(env: &Env, name: &str) -> Option<String> {
    env.secret(name)
        .or_else(|_| env.var(name))
        .ok()
        .map(|v| v.to_string())
        .filter(|s| !s.trim().is_empty())
}
