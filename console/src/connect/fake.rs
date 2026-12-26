//! An HTTPS server for tests, with a certificate of its own and a list of what it was asked.
use rcgen::{CertifiedKey, KeyPair, generate_simple_self_signed};
use rustls::{
    ServerConfig, ServerConnection, StreamOwned,
    server::{ClientHello, ResolvesServerCert},
};
use rustls_pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};

/// One request as it arrived.
#[derive(Clone, Debug)]
pub(crate) struct Asked {
    /// `POST /sdk`
    pub line: String,
    pub head: String,
    pub body: String,
}

/// Status line after `HTTP/1.1 `, more header lines, body.
pub(crate) type Said = (&'static str, String, String);

pub(crate) struct Server {
    pub address: String,
    pub der: Vec<u8>,
    asked: Arc<Mutex<Vec<Asked>>>,
}

#[derive(Debug)]
struct Shown(Arc<rustls::sign::CertifiedKey>);

impl ResolvesServerCert for Shown {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
        Some(self.0.clone())
    }
}

pub(crate) fn identity() -> CertifiedKey<KeyPair> {
    generate_simple_self_signed(vec!["localhost.localdomain".to_string()]).unwrap()
}

impl Server {
    pub(crate) fn start(answer: impl Fn(&Asked) -> Said + Send + Sync + 'static) -> Self {
        let own = identity();
        let key = own.signing_key.serialize_der();
        Self::showing(own.cert.der().to_vec(), key, answer)
    }

    /// Shows `der` and signs with `key`, whether or not they belong together.
    pub(crate) fn showing(
        der: Vec<u8>,
        key: Vec<u8>,
        answer: impl Fn(&Asked) -> Said + Send + Sync + 'static,
    ) -> Self {
        Self::sending(der, key, move |asked| {
            let (status, headers, body) = answer(asked);
            let length = body.len();
            format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {length}\r\n\r\n{body}").into()
        })
    }

    /// Sends what `answer` returns as it is, status line and all.
    pub(crate) fn sending(
        der: Vec<u8>,
        key: Vec<u8>,
        answer: impl Fn(&Asked) -> Vec<u8> + Send + Sync + 'static,
    ) -> Self {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let signer = provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(key).into())
            .unwrap();
        let shown =
            rustls::sign::CertifiedKey::new(vec![CertificateDer::from(der.clone())], signer);
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Shown(Arc::new(shown))));
        let config = Arc::new(config);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let tls = ServerConnection::new(config.clone()).unwrap();
                let mut stream = StreamOwned::new(tls, stream);
                let Some(request) = read(&mut stream) else {
                    continue;
                };
                seen.lock().unwrap().push(request.clone());
                let _ = stream.write_all(&answer(&request));
                stream.conn.send_close_notify();
                let _ = stream.flush();
            }
        });
        Self {
            address,
            der,
            asked,
        }
    }

    pub(crate) fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    pub(crate) fn fingerprint(&self) -> String {
        super::https::fingerprint(&self.der)
    }

    pub(crate) fn client(&self) -> super::https::Client {
        super::https::Client::new(&self.address, 1, Some(&self.fingerprint())).unwrap()
    }
}

fn read(stream: &mut impl Read) -> Option<Asked> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let end = loop {
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break end;
        }
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => bytes.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    };
    let head = String::from_utf8_lossy(&bytes[..end]).into_owned();
    let length: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .map_or(Ok(0), str::parse)
        .ok()?;
    while bytes.len() < end + 4 + length {
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => bytes.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
    let line = head.lines().next()?;
    Some(Asked {
        line: line.trim_end_matches(" HTTP/1.1").into(),
        body: String::from_utf8_lossy(&bytes[end + 4..]).into_owned(),
        head,
    })
}
