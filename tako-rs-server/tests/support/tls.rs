use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivatePkcs8KeyDer;
use tako_rs_server::TlsCert;

/// A certificate for `localhost` and `127.0.0.1`, alone and with its key.
pub fn identity() -> (CertificateDer<'static>, TlsCert) {
  let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
  let identity =
    rcgen::generate_simple_self_signed(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
  let certificate = identity.cert.der().clone();
  let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
  let tls = TlsCert::der(vec![certificate.clone()], key.into());
  (certificate, tls)
}

/// A client that trusts only `certificate` and speaks only `protocol`.
pub fn client(certificate: CertificateDer<'static>, protocol: &[u8]) -> rustls::ClientConfig {
  let mut roots = rustls::RootCertStore::empty();
  roots.add(certificate).unwrap();
  let mut tls = rustls::ClientConfig::builder_with_provider(
    rustls::crypto::aws_lc_rs::default_provider().into(),
  )
  .with_safe_default_protocol_versions()
  .unwrap()
  .with_root_certificates(roots)
  .with_no_client_auth();
  tls.alpn_protocols = vec![protocol.to_vec()];
  tls
}
