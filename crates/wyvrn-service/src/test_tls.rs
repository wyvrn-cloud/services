//! For tests (the `test-tls` feature): services served over HTTPS at names under
//! `wyvrn.localhost`, as they are deployed, with a development CA that this
//! process alone trusts.
//!
//! - **The CA** is made once per process ([`dev_ca`]) and written to a file that
//!   `SSL_CERT_FILE` is then set to. reqwest checks certificates through
//!   rustls-platform-verifier, which on Linux reads that variable: from then on
//!   every HTTPS client in the process (did:web resolving, a DID host's fetches,
//!   a service holding its address) trusts that CA and nothing else. Nothing is
//!   installed anywhere. Call it before anything makes an HTTP client.
//! - **The names** are under `wyvrn.localhost` (`id.wyvrn.localhost`,
//!   `communities.wyvrn.localhost`). Every name under `.localhost` is the machine
//!   itself (RFC 6761; glibc's `myhostname`), at `::1`, so servers listen there. Not
//!   straight under `localhost`: a wildcard has to have two labels after it, for
//!   rustls as for browsers, so the certificate is for `*.wyvrn.localhost`.
//! - **Private hosts.** A `.localhost` name is a private host, which the
//!   did:web and did:webvh resolvers only fetch, and an agent only POSTs to, once
//!   the process allows it: [`dev_ca`] allows all three. did:webvh is then
//!   fetched over plain HTTP (didwebvh-rs's `AllowPrivate`), so every port answers
//!   plain HTTP as well as HTTPS, told apart by the first byte. did:web is always
//!   fetched over HTTPS here.
//! - **HTTP/1.1 only**, as a WebSocket upgrade needs.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::net::TcpListener;

/// What every test name is under.
pub const DOMAIN: &str = "wyvrn.localhost";

/// The development CA, and the one certificate it signs: for `*.wyvrn.localhost`.
pub struct DevCa {
    /// Its certificate, as `SSL_CERT_FILE` names it.
    pub pem_path: PathBuf,
    tls: Arc<rustls::ServerConfig>,
}

/// The process's CA, made the first time; `SSL_CERT_FILE` names it from then on.
pub fn dev_ca() -> &'static DevCa {
    static CA: OnceLock<DevCa> = OnceLock::new();
    CA.get_or_init(|| make().expect("a development CA"))
}

fn make() -> anyhow::Result<DevCa> {
    use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, KeyUsagePurpose};
    let mut ca = CertificateParams::new(Vec::<String>::new())?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.distinguished_name.push(DnType::CommonName, "Wyvrn tests (development only)");
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign, KeyUsagePurpose::DigitalSignature];
    let issuer = CertifiedIssuer::self_signed(ca, KeyPair::generate()?)?;

    let key = KeyPair::generate()?;
    let mut leaf = CertificateParams::new(vec![format!("*.{DOMAIN}"), DOMAIN.to_string()])?;
    leaf.distinguished_name.push(DnType::CommonName, format!("*.{DOMAIN}"));
    let certificate = leaf.signed_by(&key, &issuer)?;

    let pem_path = std::env::temp_dir().join(format!("wyvrn-dev-ca-{}.pem", std::process::id()));
    std::fs::write(&pem_path, issuer.pem())?;
    // (Edition 2021: setting it is safe, and it is set before any client reads it.)
    std::env::set_var("SSL_CERT_FILE", &pem_path);
    std::env::remove_var("SSL_CERT_DIR");
    // Every name here is the machine itself: did:web and did:webvh are fetched,
    // and agents POST, at private hosts in this process (LIB-2, LIB-4).
    didcomm_resolver_web::allow_private_hosts();
    didcomm_resolver_webvh::allow_private_hosts();
    didcomm_agent::allow_private_hosts();

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let chain = vec![certificate.der().clone(), CertificateDer::from(issuer.der().to_vec())];
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())))?;
    tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(DevCa { pem_path, tls: Arc::new(tls) })
}

/// Where a test service is reached.
#[derive(Debug, Clone)]
pub struct Place {
    /// `id.wyvrn.localhost`, say.
    pub name: String,
    pub port: u16,
}

impl Place {
    /// `https://id.wyvrn.localhost:<port>/`.
    pub fn url(&self) -> String {
        format!("https://{}:{}/", self.name, self.port)
    }

    /// The host part of its `did:web`, port included: `id.wyvrn.localhost%3A<port>`.
    pub fn did_web_host(&self) -> String {
        format!("{}%3A{}", self.name, self.port)
    }
}

/// A port of its own for `label` (`id` for `id.wyvrn.localhost`), before anything
/// is served there: what is to be served usually has to know its own address.
pub async fn bind(label: &str) -> anyhow::Result<(TcpListener, Place)> {
    dev_ca();
    let listener = TcpListener::bind("[::1]:0").await?;
    let port = listener.local_addr()?.port();
    Ok((listener, Place { name: format!("{label}.{DOMAIN}"), port }))
}

/// Serves `router` on `listener` for as long as the process runs: over HTTPS, and
/// over plain HTTP to whoever doesn't start a TLS handshake (a did:webvh resolver
/// at a `.localhost` name).
pub fn serve(listener: TcpListener, router: axum::Router) {
    let acceptor = tokio_rustls::TlsAcceptor::from(dev_ca().tls.clone());
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else { continue };
            let (acceptor, router) = (acceptor.clone(), router.clone());
            tokio::spawn(async move {
                let service = TowerToHyperService::new(router);
                let builder = Builder::new(TokioExecutor::new());
                // A TLS record starts with 22, a handshake.
                let mut first = [0u8; 1];
                if stream.peek(&mut first).await.unwrap_or(0) == 1 && first[0] == 0x16 {
                    let Ok(tls) = acceptor.accept(stream).await else { return };
                    let _ = builder.serve_connection_with_upgrades(TokioIo::new(tls), service).await;
                } else {
                    let _ = builder.serve_connection_with_upgrades(TokioIo::new(stream), service).await;
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_router_is_reached_over_https_at_its_name_with_the_development_ca_trusted() {
        let (listener, place) = bind("probe").await.unwrap();
        serve(listener, axum::Router::new().route("/", axum::routing::get(|| async { "here" })));
        let answer = reqwest::get(place.url()).await.unwrap().text().await.unwrap();
        assert_eq!(answer, "here");
        // And plainly, on the same port.
        let plain = reqwest::get(format!("http://{}:{}/", place.name, place.port)).await.unwrap().text().await.unwrap();
        assert_eq!(plain, "here");
        assert!(place.did_web_host().starts_with("probe.wyvrn.localhost%3A"));
    }
}
