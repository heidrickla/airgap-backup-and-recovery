//! HTTPS to a system that is being connected, tied to the one certificate the person accepted.
//!
//! Hypervisors sign their own certificates, so a list of authorities says nothing about them.
//! What counts is that the certificate is, byte for byte, the accepted one and that the other
//! side holds its key. A login is only ever sent over a connection that passed both checks.
use super::Res;
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

const CONNECT: Duration = Duration::from_secs(5);
/// How long one whole request may take.
const EXCHANGE: Duration = Duration::from_secs(60);
const LIMIT: usize = 32 << 20;

pub(crate) const CHANGED: &str = "The certificate at this address is not the one you accepted. If it was renewed, remove this system here and add it again. If not, something else is answering at its address.";

/// The certificate's SHA-256 as the page shows it, in hex.
pub(crate) fn fingerprint(der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, der)
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn pem(der: &[u8]) -> String {
    let body = crate::b2meta::base64(der);
    let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
    for line in body.as_bytes().chunks(64) {
        out.push_str(&String::from_utf8_lossy(line));
        out.push('\n');
    }
    out + "-----END CERTIFICATE-----\n"
}

/// Splits `address` into host and port. The registry's check of its form came first.
pub(crate) fn host_port(address: &str, default: u16) -> Res<(String, u16)> {
    let (host, port) = match address.strip_prefix('[') {
        Some(ip) => {
            let (ip, rest) = ip.split_once(']').ok_or("Invalid address.")?;
            (ip, rest.strip_prefix(':'))
        }
        None => match address.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (address, None),
        },
    };
    let port = port.map_or(Ok(default), str::parse);
    Ok((host.into(), port.map_err(|_| "Invalid port.")?))
}

/// Accepts one certificate, or with `None` any, and keeps what it saw.
#[derive(Debug)]
struct Pin {
    accepted: Option<String>,
    seen: Mutex<Option<Vec<u8>>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(end_entity.to_vec());
        match &self.accepted {
            Some(pin) if *pin != fingerprint(end_entity) => {
                Err(rustls::Error::General(CHANGED.into()))
            }
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    // A certificate is public. These two prove that the other side has the key for it.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub(crate) struct Client {
    host: String,
    port: u16,
    verifier: Arc<Pin>,
    config: Arc<ClientConfig>,
}

pub(crate) struct Reply {
    pub status: u16,
    /// The words after the status, where Proxmox puts its reason.
    pub reason: String,
    headers: Vec<(String, String)>,
    pub body: Zeroizing<Vec<u8>>,
}

impl Reply {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn text(&self) -> Res<&str> {
        std::str::from_utf8(&self.body).map_err(|_| "The answer is not readable text.".into())
    }
}

fn problem(e: &std::io::Error) -> String {
    let text = e.to_string();
    if text.contains(CHANGED) {
        return CHANGED.into();
    }
    match e.kind() {
        ErrorKind::ConnectionRefused => {
            "The system is there but does not accept the connection. Check the address and port.".into()
        }
        ErrorKind::TimedOut | ErrorKind::WouldBlock => {
            "The system does not answer. Check that it is on and that this backup server can reach it.".into()
        }
        _ if e.get_ref().is_some_and(|e| e.is::<rustls::Error>()) => {
            "The system answers, but not with an encrypted connection Airgap can use. Check the address and port.".into()
        }
        _ => "The connection to the system ended early. Try again.".into(),
    }
}

impl Client {
    /// `accepted` is the fingerprint to insist on. Without one, use it only to look.
    pub(crate) fn new(address: &str, default_port: u16, accepted: Option<&str>) -> Res<Self> {
        let (host, port) = host_port(address, default_port)?;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(Pin {
            accepted: accepted.map(str::to_owned),
            seen: Mutex::new(None),
            provider: provider.clone(),
        });
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|_| "Cannot prepare an encrypted connection.")?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_no_client_auth();
        Ok(Self {
            host,
            port,
            verifier,
            config: Arc::new(config),
        })
    }

    /// The certificate of the last connection.
    pub(crate) fn certificate(&self) -> Option<Vec<u8>> {
        self.verifier
            .seen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn connect(&self) -> Res<TcpStream> {
        let addresses = (self.host.as_str(), self.port).to_socket_addrs().map_err(
            |_| "That name is not known on the network. Check the spelling, or use the IP address.",
        )?;
        let mut last = "That name has no address. Use the IP address.".to_string();
        for address in addresses.take(4) {
            match TcpStream::connect_timeout(&address, CONNECT) {
                Ok(stream) => return Ok(stream),
                Err(e) => last = problem(&e),
            }
        }
        Err(last)
    }

    /// One request on a connection of its own.
    pub(crate) fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Res<Reply> {
        if !path.starts_with('/')
            || path.bytes().any(|b| b <= b' ' || b == 0x7f)
            || headers
                .iter()
                .any(|(n, v)| n.bytes().chain(v.bytes()).any(|b| b == b'\r' || b == b'\n'))
        {
            return Err("Invalid request.".into());
        }
        let name = ServerName::try_from(self.host.clone()).map_err(|_| "Invalid address.")?;
        let tcp = self.connect()?;
        let deadline = Instant::now() + EXCHANGE;
        tcp.set_read_timeout(Some(EXCHANGE))
            .and_then(|()| tcp.set_write_timeout(Some(EXCHANGE)))
            .map_err(|e| problem(&e))?;
        let tls = ClientConnection::new(self.config.clone(), name)
            .map_err(|_| "Cannot prepare an encrypted connection.")?;
        let mut tls = StreamOwned::new(tls, tcp);
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut head = Zeroizing::new(format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}:{}\r\nUser-Agent: airgap-console\r\nConnection: close\r\nContent-Length: {}\r\n",
            self.port,
            body.len()
        ));
        for (name, value) in headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        head.push_str("\r\n");
        tls.write_all(head.as_bytes())
            .and_then(|()| tls.write_all(body))
            .and_then(|()| tls.flush())
            .map_err(|e| problem(&e))?;
        read_reply(&mut tls, deadline)
    }
}

/// Takes one line off the front of what was read, reading more as needed.
struct Input<'a, R: Read> {
    from: &'a mut R,
    held: Zeroizing<Vec<u8>>,
    /// The other side said it is done.
    ended: bool,
    deadline: Instant,
}

impl<R: Read> Input<'_, R> {
    fn more(&mut self) -> Res<()> {
        if Instant::now() >= self.deadline {
            return Err(problem(&ErrorKind::TimedOut.into()));
        }
        let mut chunk = Zeroizing::new([0; 16 * 1024]);
        match self.from.read(&mut chunk[..]) {
            Ok(0) => self.ended = true,
            // Many servers close the connection without the TLS goodbye. The length of the
            // answer shows whether anything is missing.
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => self.ended = true,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(problem(&e)),
            Ok(n) => self.held.extend_from_slice(&chunk[..n]),
        }
        if self.held.len() > LIMIT {
            return Err("The answer is larger than Airgap accepts.".into());
        }
        Ok(())
    }

    fn line(&mut self) -> Res<String> {
        loop {
            if let Some(end) = self.held.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.held[..end]).into_owned();
                self.held.drain(..end + 2);
                return Ok(line);
            }
            if self.ended || self.held.len() > 64 * 1024 {
                return Err("The system answered in a way Airgap does not understand.".into());
            }
            self.more()?;
        }
    }

    fn exactly(&mut self, n: usize) -> Res<Vec<u8>> {
        if n > LIMIT {
            return Err("The answer is larger than Airgap accepts.".into());
        }
        while self.held.len() < n {
            if self.ended {
                return Err("The answer ended early. Try again.".into());
            }
            self.more()?;
        }
        Ok(self.held.drain(..n).collect())
    }
}

fn read_reply(from: &mut impl Read, deadline: Instant) -> Res<Reply> {
    let strange = || "The system answered in a way Airgap does not understand.".to_string();
    let mut input = Input {
        from,
        held: Zeroizing::default(),
        ended: false,
        deadline,
    };
    let status = input.line()?;
    let mut status = status
        .strip_prefix("HTTP/1.")
        .ok_or_else(strange)?
        .splitn(3, ' ')
        .skip(1);
    let code = status.next().and_then(|s| s.parse().ok());
    let reason = status.next().unwrap_or_default().to_owned();
    let status = code.ok_or_else(strange)?;
    let mut headers = Vec::new();
    loop {
        let line = input.line()?;
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').ok_or_else(strange)?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
        if headers.len() > 100 {
            return Err(strange());
        }
    }
    let mut reply = Reply {
        status,
        reason,
        headers,
        body: Zeroizing::default(),
    };
    let chunked = reply
        .header("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"));
    if chunked {
        loop {
            let line = input.line()?;
            let size = line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size, 16).map_err(|_| strange())?;
            if size == 0 {
                break;
            }
            let chunk = Zeroizing::new(input.exactly(size)?);
            reply.body.extend_from_slice(&chunk);
            if reply.body.len() > LIMIT {
                return Err("The answer is larger than Airgap accepts.".into());
            }
            input.line()?;
        }
    } else if let Some(length) = reply.header("content-length") {
        let length = length.parse().map_err(|_| strange())?;
        reply.body = Zeroizing::new(input.exactly(length)?);
    } else {
        while !input.ended {
            input.more()?;
        }
        reply.body = std::mem::take(&mut input.held);
    }
    Ok(reply)
}

/// Why a system stopped answering as it did, if its address or certificate explains it.
pub(crate) fn trouble(address: &str, default_port: u16, accepted: &str) -> Option<String> {
    let client = Client::new(address, default_port, Some(accepted)).ok()?;
    client.request("GET", "/", &[], b"").err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connect::fake::{Server, identity};

    fn hello() -> Server {
        Server::start(|_| ("200 OK", "X-Kind: test\r\n".into(), "hello".into()))
    }

    #[test]
    fn a_login_goes_only_to_the_accepted_certificate() {
        let server = hello();
        let reply = server
            .client()
            .request("POST", "/x", &[("Cookie", "a=b")], b"login")
            .unwrap();
        assert_eq!((reply.status, reply.text().unwrap()), (200, "hello"));
        assert_eq!(reply.header("x-kind"), Some("test"));
        assert_eq!(server.asked()[0].body, "login");

        let other = "0a".repeat(32);
        let client = Client::new(&server.address, 1, Some(&other)).unwrap();
        let e = client.request("POST", "/x", &[], b"login").err().unwrap();
        assert_eq!(e, CHANGED);
        // Refused during the handshake: the second login never left.
        assert_eq!(server.asked().len(), 1);
        assert_eq!(
            trouble(&server.address, 1, &other).as_deref(),
            Some(CHANGED)
        );
        assert_eq!(trouble(&server.address, 1, &server.fingerprint()), None);
    }

    /// Anyone can copy a certificate. Only its owner has the key.
    #[test]
    fn a_copied_certificate_without_its_key_is_refused() {
        let real = hello();
        let key = identity().signing_key.serialize_der();
        let copy = Server::showing(real.der.clone(), key, |_| {
            ("200 OK", String::new(), String::new())
        });
        let result = copy.client().request("POST", "/x", &[], b"login");
        assert!(result.is_err());
        assert!(copy.asked().is_empty());
    }

    #[test]
    fn looking_accepts_any_certificate_and_reports_it() {
        let server = hello();
        let client = Client::new(&server.address, 1, None).unwrap();
        assert!(client.certificate().is_none());
        client.request("GET", "/", &[], b"").unwrap();
        assert_eq!(client.certificate().unwrap(), server.der);
    }

    fn answer(text: &str) -> Res<Reply> {
        let deadline = Instant::now() + Duration::from_secs(5);
        read_reply(&mut text.as_bytes(), deadline)
    }

    #[test]
    fn an_answer_is_whole_or_an_error() {
        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        assert_eq!(answer(chunked).unwrap().text().unwrap(), "abcde");
        let refused =
            answer("HTTP/1.1 403 Permission check failed (/, Sys.Audit)\r\n\r\n").unwrap();
        assert_eq!(refused.status, 403);
        assert_eq!(refused.reason, "Permission check failed (/, Sys.Audit)");
        for broken in [
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n",
            "HTTP/1.1 200 OK\r\nContent-Le",
            "SSH-2.0-OpenSSH_9.9\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999999\r\n\r\n",
        ] {
            assert!(answer(broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn nothing_typed_can_add_a_header_or_a_request() {
        let server = hello();
        let client = server.client();
        assert!(client.request("GET", "/a b", &[], b"").is_err());
        assert!(client.request("GET", "/a\r\nX: y", &[], b"").is_err());
        let header = [("Cookie", "a\r\nX: y")];
        assert!(client.request("GET", "/", &header, b"").is_err());
        assert!(server.asked().is_empty());
    }

    #[test]
    fn addresses_split_into_host_and_port() {
        let split = |a: &str| host_port(a, 443).unwrap();
        assert_eq!(split("vc.example"), ("vc.example".into(), 443));
        assert_eq!(split("192.0.2.1:8443"), ("192.0.2.1".into(), 8443));
        assert_eq!(split("[2001:db8::1]"), ("2001:db8::1".into(), 443));
        assert_eq!(split("[2001:db8::1]:8006"), ("2001:db8::1".into(), 8006));
    }

    #[test]
    fn a_certificate_is_written_as_other_programs_read_it() {
        use rustls_pki_types::pem::PemObject;
        let der = identity().cert.der().to_vec();
        let read = CertificateDer::from_pem_slice(pem(&der).as_bytes()).unwrap();
        assert_eq!(read.to_vec(), der);
    }
}
