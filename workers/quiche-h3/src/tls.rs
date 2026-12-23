//! Standard `quiche` + BoringSSL server configuration.

use std::fs;

use anyhow::{Context, Result};

const CERT_PATH: &str = "/tmp/quiche-cert.pem";
const KEY_PATH: &str = "/tmp/quiche-key.pem";

pub fn server_config(pem: Option<(&str, &str)>) -> Result<quiche::Config> {
    let (cert_pem, key_pem) = match pem {
        Some((c, k)) => (c.to_string(), k.to_string()),
        None => {
            let cert = rcgen::generate_simple_self_signed(["localhost".into(), "127.0.0.1".into()])
                .context("generate self-signed TLS cert")?;
            (cert.cert.pem(), cert.signing_key.serialize_pem())
        }
    };

    let _ = fs::create_dir_all("/tmp");
    fs::write(CERT_PATH, cert_pem).context("write cert PEM")?;
    fs::write(KEY_PATH, key_pem).context("write key PEM")?;

    let mut cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).context("quiche::Config::new")?;
    cfg.load_cert_chain_from_pem_file(CERT_PATH)?;
    cfg.load_priv_key_from_pem_file(KEY_PATH)?;
    cfg.set_application_protos(quiche::h3::APPLICATION_PROTOCOL)?;
    cfg.set_max_idle_timeout(30_000);
    cfg.set_max_recv_udp_payload_size(1200);
    cfg.set_max_send_udp_payload_size(1200);
    cfg.discover_pmtu(false);
    cfg.set_initial_max_data(10_000_000);
    cfg.set_initial_max_stream_data_bidi_local(1_000_000);
    cfg.set_initial_max_stream_data_bidi_remote(1_000_000);
    cfg.set_initial_max_stream_data_uni(1_000_000);
    cfg.set_initial_max_streams_bidi(64);
    cfg.set_initial_max_streams_uni(16);
    cfg.set_disable_active_migration(true);
    Ok(cfg)
}
