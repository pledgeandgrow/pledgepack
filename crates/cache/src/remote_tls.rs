//! TLS trust for the remote cache (SECURITY-100 #51, ROADMAP goal 56).
//!
//! TLS alone does not stop a rogue or compromised CA from serving a valid
//! certificate for a self-hosted cache endpoint. Two optional controls:
//!
//! - `trustedCerts`: PEM files of the only CAs trusted for the endpoint. When
//!   set, the built-in web PKI roots are not used.
//! - `spkiPins`: `sha256/<base64>` hashes of SubjectPublicKeyInfo. After the
//!   normal chain validation, some certificate in the presented chain (leaf
//!   or intermediate) must match one pin, as in HPKP.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use sha2::{Digest, Sha256};

/// Parse one DER TLV; returns `(tag, content, rest)`.
fn der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&len0, rest) = rest.split_first()?;
    let (len, rest) = if len0 < 0x80 {
        (len0 as usize, rest)
    } else {
        let n = (len0 & 0x7f) as usize;
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let len = rest[..n]
            .iter()
            .fold(0usize, |acc, b| (acc << 8) | *b as usize);
        (len, &rest[n..])
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

/// The DER `SubjectPublicKeyInfo` (outer SEQUENCE included) of an X.509
/// certificate, found by walking `Certificate → tbsCertificate`.
pub fn spki_der(cert: &[u8]) -> Option<&[u8]> {
    const SEQUENCE: u8 = 0x30;
    let (tag, cert_body, _) = der_tlv(cert)?;
    if tag != SEQUENCE {
        return None;
    }
    let (tag, mut tbs, _) = der_tlv(cert_body)?;
    if tag != SEQUENCE {
        return None;
    }
    // [0] EXPLICIT version is optional.
    if tbs.first() == Some(&0xa0) {
        tbs = der_tlv(tbs)?.2;
    }
    // serialNumber, signature, issuer, validity, subject.
    for _ in 0..5 {
        tbs = der_tlv(tbs)?.2;
    }
    let (tag, content, rest) = der_tlv(tbs)?;
    if tag != SEQUENCE {
        return None;
    }
    let whole_len = tbs.len() - rest.len();
    debug_assert!(whole_len >= content.len());
    Some(&tbs[..whole_len])
}

/// `sha256/<base64>` pin of a certificate's SubjectPublicKeyInfo — the
/// format `openssl x509 -pubkey | openssl pkey -pubin -outform der |
/// openssl dgst -sha256 -binary | base64` produces after the prefix.
pub fn spki_pin(cert: &[u8]) -> Option<String> {
    let spki = spki_der(cert)?;
    Some(format!(
        "sha256/{}",
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(spki))
    ))
}

fn parse_pin(pin: &str) -> Result<[u8; 32]> {
    let b64 = pin
        .trim()
        .strip_prefix("sha256/")
        .with_context(|| format!("SPKI pin `{pin}` must start with `sha256/`"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .with_context(|| format!("SPKI pin `{pin}` is not base64"))?;
    <[u8; 32]>::try_from(bytes.as_slice())
        .map_err(|_| anyhow::anyhow!("SPKI pin `{pin}` is not a 32-byte SHA-256 hash"))
}

/// Server certificate verifier: web PKI validation against the configured
/// roots, then the SPKI pin check.
#[derive(Debug)]
struct PinnedVerifier {
    inner: Arc<WebPkiServerVerifier>,
    pins: Vec<[u8; 32]>,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        if self.pins.is_empty() {
            return Ok(verified);
        }
        let matches = std::iter::once(end_entity)
            .chain(intermediates)
            .filter_map(|c| spki_der(c.as_ref()))
            .any(|spki| {
                let h: [u8; 32] = Sha256::digest(spki).into();
                self.pins.contains(&h)
            });
        if matches {
            Ok(verified)
        } else {
            Err(rustls::Error::General(
                "remote cache certificate matches no cache.remote.spkiPins entry".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// A rustls client config for the remote cache, or `None` when neither
/// `trusted_certs` nor `spki_pins` is configured (reqwest's defaults apply).
/// A config that is set but unusable (unreadable PEM, malformed pin) is an
/// error: the cache must not silently fall back to weaker trust.
pub fn pinned_client_config(
    trusted_certs: &[String],
    spki_pins: &[String],
) -> Result<Option<rustls::ClientConfig>> {
    if trusted_certs.is_empty() && spki_pins.is_empty() {
        return Ok(None);
    }
    let pins = spki_pins
        .iter()
        .map(|p| parse_pin(p))
        .collect::<Result<Vec<_>>>()?;
    let mut roots = RootCertStore::empty();
    if trusted_certs.is_empty() {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    } else {
        for path in trusted_certs {
            let mut n = 0;
            for cert in CertificateDer::pem_file_iter(path)
                .with_context(|| format!("cannot read cache.remote.trustedCerts file {path}"))?
            {
                let cert = cert.with_context(|| format!("bad PEM in {path}"))?;
                roots
                    .add(cert)
                    .with_context(|| format!("unusable CA certificate in {path}"))?;
                n += 1;
            }
            if n == 0 {
                bail!("cache.remote.trustedCerts file {path} holds no certificate");
            }
        }
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .context("building the remote cache certificate verifier")?;
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedVerifier { inner, pins }))
        .with_no_client_auth();
    Ok(Some(config))
}

/// The client config for a remote cache with no `trustedCerts` or
/// `spkiPins`: the webpki roots with the ring provider. reqwest is built
/// without a crypto provider of its own (goal 148), so every client gets
/// an explicit config instead of relying on a process default.
pub fn default_client_config() -> Result<rustls::ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spki_of_a_generated_certificate_matches_its_key() {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let expected = rustls::pki_types::SubjectPublicKeyInfoDer::from_pem_slice(
            key.public_key_pem().as_bytes(),
        )
        .unwrap();
        assert_eq!(spki_der(cert.der()).unwrap(), expected.as_ref());
        let pin = spki_pin(cert.der()).unwrap();
        assert!(pin.starts_with("sha256/") && pin.len() == 7 + 44, "{pin}");
        assert_eq!(parse_pin(&pin).unwrap().len(), 32);
    }

    #[test]
    fn malformed_pins_and_missing_cert_files_are_errors() {
        assert!(pinned_client_config(&[], &[]).unwrap().is_none());
        assert!(pinned_client_config(&[], &["md5/abc".into()]).is_err());
        assert!(pinned_client_config(&[], &["sha256/!!!".into()]).is_err());
        assert!(pinned_client_config(&[], &["sha256/AAAA".into()]).is_err());
        assert!(pinned_client_config(&["/definitely/missing.pem".into()], &[]).is_err());
    }

    #[test]
    fn der_walker_never_panics_on_truncated_input() {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let der = cert.der().as_ref();
        for n in 0..der.len() {
            let _ = spki_der(&der[..n]);
        }
        assert!(spki_der(b"").is_none());
        assert!(spki_der(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]).is_none());
    }
}
