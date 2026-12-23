//! Standard `quiche` + BoringSSL server configuration.
//!
//! Uses `boring` (already linked by `quiche`) to generate an ephemeral
//! self-signed ECDSA P-256 cert when `TLS_CERT_PEM`/`TLS_KEY_PEM` are unset —
//! no second crypto library (`ring`/`rcgen`) needed.

use std::fs;

use anyhow::{Context, Result};
use boring::asn1::Asn1Time;
use boring::bn::BigNum;
use boring::ec::{EcGroup, EcKey};
use boring::hash::MessageDigest;
use boring::nid::Nid;
use boring::pkey::PKey;
use boring::x509::extension::SubjectAlternativeName;
use boring::x509::{X509Builder, X509NameBuilder};

const CERT_PATH: &str = "/tmp/quiche-cert.pem";
const KEY_PATH: &str = "/tmp/quiche-key.pem";

pub fn server_config(pem: Option<(&str, &str)>) -> Result<quiche::Config> {
    let (cert_pem, key_pem) = match pem {
        Some((c, k)) => (c.as_bytes().to_vec(), k.as_bytes().to_vec()),
        None => generate_self_signed_boring()?,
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

fn generate_self_signed_boring() -> Result<(Vec<u8>, Vec<u8>)> {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    let ec_key = EcKey::generate(&group)?;
    let pkey = PKey::from_ec_key(ec_key)?;

    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", "localhost")?;
    let name = name.build();

    let mut builder = X509Builder::new()?;
    builder.set_version(2)?;
    let serial = BigNum::from_u32(1)?.to_asn1_integer()?;
    builder.set_serial_number(&serial)?;
    builder.set_subject_name(&name)?;
    builder.set_issuer_name(&name)?;
    builder.set_pubkey(&pkey)?;
    builder.set_not_before(Asn1Time::days_from_now(0)?.as_ref())?;
    builder.set_not_after(Asn1Time::days_from_now(7)?.as_ref())?;

    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .ip("127.0.0.1")
        .build(&builder.x509v3_context(None, None))?;
    builder.append_extension(san)?;
    builder.sign(&pkey, MessageDigest::sha256())?;

    let cert_pem = builder.build().to_pem()?;
    let key_pem = pkey.private_key_to_pem_pkcs8()?;
    Ok((cert_pem, key_pem))
}
