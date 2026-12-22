//! A TLS listener for axum: handshakes run in their own tasks so a slow client never holds up
//! the next connection, and finished streams are handed to axum through a channel.

use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

pub struct TlsListener {
    rx: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    addr: SocketAddr,
}

/// The wizard loads the proposed files through the same Rustls checks as the service.
pub(super) fn load(
    cert: &[u8],
    key: &[u8],
) -> Result<(TlsAcceptor, CertificateDer<'static>), String> {
    let certs: Vec<_> = CertificateDer::pem_slice_iter(cert)
        .collect::<Result<_, _>>()
        .map_err(|e| format!("Cannot read the HTTPS certificate chain: {e}"))?;
    let leaf = certs
        .first()
        .ok_or("No HTTPS certificate found. Choose a PEM certificate chain.")?
        .clone();
    let key = PrivateKeyDer::from_pem_slice(key)
        .map_err(|_| "Cannot read the private key. Choose an unencrypted PEM key.")?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| format!("Check that the private key matches the first certificate: {e}"))?;
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((TlsAcceptor::from(Arc::new(cfg)), leaf))
}

pub(super) fn installed() -> Result<TlsAcceptor, String> {
    use crate::paths::{TLS_CERT, TLS_KEY};
    let cert = std::fs::read(TLS_CERT).map_err(|e| format!("{TLS_CERT}: {e}"))?;
    let key =
        zeroize::Zeroizing::new(std::fs::read(TLS_KEY).map_err(|e| format!("{TLS_KEY}: {e}"))?);
    load(&cert, &key).map(|(acceptor, _)| acceptor)
}

impl TlsListener {
    pub async fn bind(listen: &str, acceptor: TlsAcceptor) -> Result<Self, String> {
        let tcp = TcpListener::bind(listen)
            .await
            .map_err(|e| format!("bind {listen}: {e}"))?;
        let addr = tcp.local_addr().map_err(|e| e.to_string())?;
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let Ok((sock, peer)) = tcp.accept().await else {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let acceptor = acceptor.clone();
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Ok(Ok(s)) =
                        tokio::time::timeout(Duration::from_secs(10), acceptor.accept(sock)).await
                    {
                        let _ = tx.send((s, peer)).await;
                    }
                });
            }
        });
        Ok(TlsListener { rx, addr })
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            if let Some(x) = self.rx.recv().await {
                return x;
            }
            std::future::pending::<()>().await;
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        Ok(self.addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;
    use rustls::crypto::{SupportedKxGroup, aws_lc_rs::kx_group};

    /// The group `acceptor` settles on with a client that offers `kx` in `version`.
    async fn negotiated(
        acceptor: &TlsAcceptor,
        root: &CertificateDer<'static>,
        kx: Vec<&'static dyn SupportedKxGroup>,
        version: &'static rustls::SupportedProtocolVersion,
    ) -> NamedGroup {
        let provider = rustls::crypto::CryptoProvider {
            kx_groups: kx,
            ..rustls::crypto::aws_lc_rs::default_provider()
        };
        let mut roots = rustls::RootCertStore::empty();
        roots.add(root.clone()).unwrap();
        let client = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let client = tokio_rustls::TlsConnector::from(Arc::new(client));
        let name = rustls_pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let (near, far) = tokio::io::duplex(1 << 16);
        let (served, _) =
            tokio::try_join!(acceptor.accept(near), client.connect(name, far)).unwrap();
        served
            .get_ref()
            .1
            .negotiated_key_exchange_group()
            .unwrap()
            .name()
    }

    #[tokio::test]
    async fn hybrid_key_exchange_comes_first_and_classical_browsers_still_connect() {
        let address = super::super::setup::Address::parse("https://127.0.0.1").unwrap();
        let (cert, key) = super::super::setup::https::generate(&address).unwrap();
        let (acceptor, _) = load(cert.as_bytes(), key.as_bytes()).unwrap();
        let chain = CertificateDer::pem_slice_iter(cert.as_bytes());
        let issuer = chain.last().unwrap().unwrap();
        let groups = acceptor.config().crypto_provider().kx_groups.clone();
        assert_eq!(groups[0].name(), NamedGroup::X25519MLKEM768);
        assert!(groups.iter().any(|g| g.name() == NamedGroup::X25519));

        let (tls12, tls13) = (&rustls::version::TLS12, &rustls::version::TLS13);
        assert_eq!(
            negotiated(&acceptor, &issuer, groups, tls13).await,
            NamedGroup::X25519MLKEM768
        );
        let x25519 = || vec![kx_group::X25519];
        assert_eq!(
            negotiated(&acceptor, &issuer, x25519(), tls13).await,
            NamedGroup::X25519
        );
        assert_eq!(
            negotiated(&acceptor, &issuer, x25519(), tls12).await,
            NamedGroup::X25519
        );
    }
}
