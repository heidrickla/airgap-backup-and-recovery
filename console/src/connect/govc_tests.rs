use super::super::{Outcome, fake, tests::act_with};
use super::*;
use crate::testdir::TempDir;
use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair, KeyUsagePurpose,
};
use serde_json::json;

const PROGRAM: &[u8] = b"#!/bin/sh\necho govc\n";

/// The files of an archive as a release has them, each with its kind.
fn tarred(files: &[(&str, tar::EntryType, &[u8])]) -> Vec<u8> {
    let mut all = tar::Builder::new(Vec::new());
    for (name, kind, body) in files {
        let mut header = tar::Header::new_gnu();
        // Written as it is: the library refuses a name that leads out of a folder.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_entry_type(*kind);
        if !kind.is_file() {
            header.set_link_name("/etc/passwd").unwrap();
        }
        header.set_size(body.len() as u64);
        header.set_mode(0o4777);
        header.set_cksum();
        all.append(&header, *body).unwrap();
    }
    let mut gzip = sys::cmd("gzip")
        .unwrap()
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = gzip.stdin.take().unwrap();
    input.write_all(&all.into_inner().unwrap()).unwrap();
    drop(input);
    gzip.wait_with_output().unwrap().stdout
}

/// The entries of the real release, in its order.
fn release() -> Vec<u8> {
    tarred(&[
        ("CHANGELOG.md", tar::EntryType::Regular, b"changes"),
        ("LICENSE.txt", tar::EntryType::Regular, b"license"),
        ("README.md", tar::EntryType::Regular, b"read me"),
        ("govc", tar::EntryType::Regular, PROGRAM),
    ])
}

/// A server that sends `answer` for every address, and where to get govc from it.
struct Site {
    base: TempDir,
    server: fake::Server,
    source: Source,
}

fn test_issuer() -> CertifiedIssuer<'static, KeyPair> {
    let mut ca = CertificateParams::default();
    ca.distinguished_name
        .push(DnType::CommonName, "govc test CA");
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages.push(KeyUsagePurpose::KeyCertSign);
    CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap()
}

fn site(archive: &[u8], answer: Vec<u8>) -> Site {
    let base = TempDir::new("govc");
    // curl with upki needs an issuer for its revocation check. Trust only this site's CA.
    let issuer = test_issuer();
    let trust = base.join("trust.pem");
    fs::write(&trust, issuer.pem()).unwrap();

    let mut leaf = CertificateParams::new(vec!["localhost.localdomain".into()]).unwrap();
    // A redirect trusts two issuers with the same name.
    leaf.use_authority_key_identifier_extension = true;
    let key = KeyPair::generate().unwrap();
    let cert = leaf.signed_by(&key, &issuer).unwrap();
    let server = fake::Server::sending(cert.der().to_vec(), key.serialize_der(), move |_| {
        answer.clone()
    });
    let port = server.address.rsplit(':').next().unwrap();
    let source = Source {
        address: format!("https://localhost.localdomain:{port}/govc.tar.gz"),
        size: archive.len() as u64,
        sha256: https::fingerprint(archive),
        place: base.join("govc"),
        path: vec![base.0.clone()],
        curl: ["--noproxy", "*", "--cacert"]
            .map(String::from)
            .into_iter()
            .chain([trust.display().to_string(), "--resolve".into()])
            .chain([format!("localhost.localdomain:{port}:127.0.0.1")])
            .collect(),
    };
    Site {
        base,
        server,
        source,
    }
}

fn sent(body: &[u8]) -> Vec<u8> {
    let mut all = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    all.extend(body);
    all
}

fn serving(archive: &[u8]) -> Site {
    site(archive, sent(archive))
}

/// A release that nobody can reach.
pub(in super::super) fn unreachable(base: &Path) -> Source {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    Source {
        address: format!("https://{}/govc.tar.gz", listener.local_addr().unwrap()),
        size: 9,
        sha256: "00".repeat(32),
        place: base.join("govc"),
        path: vec![base.into()],
        curl: ["--noproxy", "*"].map(String::from).into(),
    }
}

impl Site {
    /// The result, and what the page showed meanwhile.
    fn ready(&self) -> (Res<()>, String) {
        let (outcome, _, _, base) = act_with("govc", json!({}), |ctx| {
            self.source.ready(ctx)?;
            Ok(Outcome::new("", json!({})))
        });
        let log = fs::read_dir(base.join("results"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "log"))
            .map(|p| fs::read_to_string(p).unwrap());
        (outcome.map(|_| ()), log.unwrap_or_default())
    }

    /// The refusal, after which nothing may be left at the place or beside it.
    fn refused(&self) -> String {
        let why = self.ready().0.unwrap_err();
        let left: Vec<_> = fs::read_dir(&self.base.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| name != "trust.pem")
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(
            why.contains(GOVC_ADDRESS) && why.contains(GOVC_PLACE),
            "{why}"
        );
        why
    }
}

#[test]
fn a_missing_govc_is_fetched_and_put_in_its_place() {
    let site = serving(&release());
    let (done, log) = site.ready();
    done.unwrap();
    assert_eq!(fs::read(&site.source.place).unwrap(), PROGRAM);
    let mode = fs::metadata(&site.source.place)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o755);
    // The page looks for this beginning.
    assert!(log.contains("Installing what this server needs"), "{log}");
    assert!(log.contains(&site.source.address), "{log}");
    assert_eq!(fs::read_dir(&site.base.0).unwrap().count(), 2);
    site.ready().0.unwrap();
    assert_eq!(site.server.asked().len(), 1);
}

#[test]
fn the_step_names_the_real_size() {
    let source = Source::published();
    assert_eq!(source.size / 1_000_000, 18);
    assert_eq!(source.sha256.len(), 64);
    assert!(source.curl.is_empty() && source.address.starts_with("https://github.com/"));
}

#[test]
fn a_govc_that_is_there_is_never_replaced() {
    let site = serving(&release());
    crate::testdir::stub(&site.source.place, "own");
    site.ready().0.unwrap();
    assert_eq!(fs::read(&site.source.place).unwrap(), b"own");
    // One that does not run stays as well, and so does a link to nothing.
    fs::set_permissions(&site.source.place, Permissions::from_mode(0o644)).unwrap();
    let why = site.ready().0.unwrap_err();
    assert!(why.contains("does not replace it"), "{why}");
    assert_eq!(fs::read(&site.source.place).unwrap(), b"own");
    fs::remove_file(&site.source.place).unwrap();
    std::os::unix::fs::symlink("/nowhere", &site.source.place).unwrap();
    assert!(site.ready().0.is_err());
    assert!(site.source.place.is_symlink());
    assert!(site.server.asked().is_empty());
}

#[test]
fn one_that_appears_during_the_download_is_not_replaced() {
    let site = serving(&release());
    crate::testdir::stub(&site.source.place, "own");
    site.source.install().unwrap();
    assert_eq!(fs::read(&site.source.place).unwrap(), b"own");
}

#[test]
fn an_untrusted_server_cannot_supply_govc() {
    let archive = release();
    let site = serving(&archive);
    fs::write(site.base.join("trust.pem"), test_issuer().pem()).unwrap();
    let why = site.refused();
    assert!(why.contains("(60)"), "{why}");
    assert!(site.server.asked().is_empty());
}

#[test]
fn another_file_than_the_known_one_is_refused() {
    let archive = release();
    let mut other = archive.clone();
    // The time in gzip's header: it still unpacks.
    other[4] ^= 1;
    let why = site(&archive, sent(&other)).refused();
    assert!(why.contains("checksum"), "{why}");
}

#[test]
fn a_file_larger_than_the_known_one_is_cut_off() {
    let archive = release();
    let mut longer = archive.clone();
    longer.resize(archive.len() + (4 << 20), 0);
    let why = site(&archive, sent(&longer)).refused();
    assert!(why.contains("exceeded") || why.contains("larger"), "{why}");
    // Without a length only counting shows it.
    let mut endless = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
    endless.extend(&longer);
    let mut site = site(&archive, endless);
    let slow = ["--max-filesize", "0", "--limit-rate", "100k"];
    site.source.curl.extend(slow.map(String::from));
    let started = std::time::Instant::now();
    let why = site.refused();
    assert!(why.contains("larger"), "{why}");
    // All of it would take 40 seconds.
    assert!(started.elapsed().as_secs() < 20, "read to the end");
}

#[test]
fn a_redirect_is_followed_only_over_https() {
    let archive = release();
    let there = serving(&archive);
    let away = |to: &str| {
        format!("HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\r\n").into_bytes()
    };
    let mut first = site(&archive, away(&there.source.address));
    let trust = fs::read_to_string(there.base.join("trust.pem")).unwrap();
    let own = first.base.join("trust.pem");
    fs::write(&own, fs::read_to_string(&own).unwrap() + &trust).unwrap();
    first.source.curl.extend(there.source.curl[4..].to_vec());
    first.ready().0.unwrap();
    assert_eq!(there.server.asked().len(), 1);

    let plain = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/govc.tar.gz", plain.local_addr().unwrap());
    let reply = sent(&archive);
    std::thread::spawn(move || {
        let (mut stream, _) = plain.accept().unwrap();
        let _ = stream.read(&mut [0; 4096]);
        let _ = stream.write_all(&reply);
    });
    let why = site(&archive, away(&address)).refused();
    assert!(why.to_lowercase().contains("protocol"), "{why}");
}

#[test]
fn only_the_regular_file_govc_is_taken_and_no_name_is_a_path() {
    use tar::EntryType::{Regular, Symlink};
    for files in [
        &[("govc", Symlink, &b""[..])][..],
        &[
            ("../govc", Regular, PROGRAM),
            ("bin/govc", Regular, PROGRAM),
        ],
        &[("/govc", Regular, PROGRAM)],
        &[("govc", Regular, b"")],
    ] {
        let why = serving(&tarred(files)).refused();
        assert!(why.contains("no complete govc"), "{why}");
    }
    let site = serving(&tarred(&[
        ("../out", Regular, b"other"),
        ("govc", Symlink, b""),
        ("govc", Regular, PROGRAM),
    ]));
    site.ready().0.unwrap();
    assert_eq!(fs::read(&site.source.place).unwrap(), PROGRAM);
    assert!(!site.base.parent().unwrap().join("out").exists());
}

#[test]
fn a_server_without_internet_reads_the_address_and_the_place() {
    let base = TempDir::new("govc-offline");
    let site = Site {
        source: unreachable(&base),
        server: fake::Server::start(|_| unreachable!()),
        base,
    };
    site.refused();
}
