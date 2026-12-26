//! One-time intake of a login the page asks for while an action runs.
//!
//! The root action listens on a socket of its own, `<action id>.sock`, that only the web
//! process's user can reach. It takes one answer that fits its question, or a stop, and removes
//! the socket. The web process passes the browser's bytes on without parsing or keeping them, so
//! a typed login is in no request file, approval record, argument, environment, log or result.
use crate::{
    paths::{GROUP, INTAKE},
    sys,
    timefmt::now,
    validate::id_ok,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Read, Write},
    net::Shutdown,
    os::{
        fd::AsRawFd,
        unix::{
            fs::{PermissionsExt, chown},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

type Res<T> = Result<T, String>;

/// The longest answer, all fields together.
pub const LIMIT: usize = 16 * 1024;
/// How long a question stays open. An answer counts only if all of it is here by then.
const WAIT: Duration = Duration::from_secs(180);
/// The longest one connection may keep others waiting.
const EXCHANGE: Duration = Duration::from_secs(10);

/// One typed value, wiped when dropped. Its Debug form and every error leave it out.
pub struct Secret(Zeroizing<String>);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[secret]")
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|s| Self(Zeroizing::new(s)))
    }
}

/// The answer to an `Ask`: exactly the fields it named, none of them empty.
#[derive(Debug)]
pub struct Secrets(BTreeMap<String, Secret>);

impl Secrets {
    #[cfg(test)]
    pub(crate) fn of(fields: &[(&str, &str)]) -> Self {
        let secret = |value: &str| Secret(Zeroizing::new(value.into()));
        Self(
            fields
                .iter()
                .map(|(name, value)| ((*name).into(), secret(value)))
                .collect(),
        )
    }

    pub fn get(&self, field: &str) -> Res<&Secret> {
        self.0
            .get(field)
            .ok_or_else(|| format!("The answer has no {field}."))
    }

    /// What the log and the result must not repeat. A user name is no secret, and hiding one
    /// like `root` or `admin` would tear holes in every sentence that has the word.
    pub(super) fn hidden(&self) -> impl Iterator<Item = &str> {
        self.0
            .iter()
            .filter(|(name, _)| *name != "username")
            .map(|(_, value)| value.expose())
    }
}

/// Why a question ended without an answer.
#[derive(Debug, PartialEq)]
pub enum Unanswered {
    /// Nobody answered in time.
    Late,
    /// The person pressed Stop.
    Stopped,
    Failed(String),
}

impl From<String> for Unanswered {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl From<Unanswered> for String {
    fn from(why: Unanswered) -> Self {
        match why {
            Unanswered::Late => {
                "Nothing was entered in time. Start again when you are ready.".into()
            }
            Unanswered::Stopped => "You stopped this. Start it again when you are ready.".into(),
            Unanswered::Failed(why) => why,
        }
    }
}

/// What the page asks the person for, published in the running action's result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    /// Names this question in its answer, so a late answer to an earlier one is not taken for
    /// it. Set by `receive`.
    #[serde(default)]
    pub id: String,
    pub prompt: String,
    pub fields: Vec<Field>,
    /// What answering accepts as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<Identity>,
    /// When the action stops waiting, in Unix seconds. Set by `receive`.
    #[serde(default)]
    pub until: i64,
}

/// Something the person has to recognize, such as the SSH key of a machine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub what: String,
    /// The answer has to repeat this exactly.
    pub fingerprint: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    /// The key in the answer's `fields`.
    pub name: String,
    /// What the page calls it.
    pub label: String,
    /// Takes several lines, like a private key. Such a value never goes to the credential store.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lines: bool,
}

impl Ask {
    pub fn new(prompt: &str, fields: &[(&str, &str)]) -> Self {
        Self {
            id: String::new(),
            prompt: prompt.into(),
            fields: fields
                .iter()
                .map(|(name, label)| Field {
                    name: (*name).into(),
                    label: (*label).into(),
                    lines: false,
                })
                .collect(),
            identity: None,
            until: 0,
        }
    }

    /// Makes the answer accept `fingerprint` too. There may then be no field to fill in.
    pub fn accepting(mut self, what: &str, fingerprint: &str) -> Self {
        self.identity = Some(Identity {
            what: what.into(),
            fingerprint: fingerprint.into(),
        });
        self
    }

    /// Lets the field `name` have several lines.
    pub fn with_lines(mut self, name: &str) -> Self {
        for field in &mut self.fields {
            field.lines |= field.name == name;
        }
        self
    }

    /// Asks for one field, `password`.
    pub fn password(name: &str) -> Self {
        Self::new(
            &format!("Enter the password for {name}."),
            &[("password", "Password")],
        )
    }
}

/// Where the sockets are and who may use them.
pub struct Place {
    directory: PathBuf,
    owner: u32,
    group: Option<u32>,
    /// The only user whose connection is answered.
    peer: Option<u32>,
}

impl Place {
    pub fn system() -> Self {
        Self {
            directory: INTAKE.into(),
            owner: 0,
            group: sys::gid_of(GROUP),
            peer: crate::inventory::uid_of(GROUP),
        }
    }

    #[cfg(test)]
    pub fn at(directory: PathBuf) -> Self {
        // SAFETY: neither call takes arguments or can fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Self {
            directory,
            owner: uid,
            group: Some(gid),
            peer: Some(uid),
        }
    }

    fn socket(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.sock"))
    }

    /// Removes the socket of an action that died while it waited.
    pub fn discard(&self, id: &str) {
        if id_ok(id) {
            let _ = fs::remove_file(self.socket(id));
        }
    }

    fn open(&self, id: &str) -> Res<Intake> {
        let failed = |e: std::io::Error| format!("Cannot prepare to receive the login: {e}");
        if !id_ok(id) {
            return Err("Cannot receive a login for an invalid action.".into());
        }
        let (Some(group), Some(peer)) = (self.group, self.peer) else {
            return Err("The Console service account has not been created. Run sudo airgap-console setup on the server.".into());
        };
        let parent = self.directory.parent().ok_or("Invalid intake folder.")?;
        sys::ensure_dir(&parent.to_string_lossy(), 0o755, self.owner, None)?;
        sys::ensure_dir(
            &self.directory.to_string_lossy(),
            0o750,
            self.owner,
            Some(group),
        )?;
        let path = self.socket(id);
        self.discard(id);
        // From here on every way out removes the socket.
        let intake = Intake {
            listener: UnixListener::bind(&path).map_err(failed)?,
            path,
            peer,
        };
        intake.listener.set_nonblocking(true).map_err(failed)?;
        chown(&intake.path, Some(self.owner), Some(group))
            .and_then(|()| fs::set_permissions(&intake.path, fs::Permissions::from_mode(0o660)))
            .map_err(failed)?;
        Ok(intake)
    }
}

struct Intake {
    listener: UnixListener,
    path: PathBuf,
    peer: u32,
}

impl Drop for Intake {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Opens the action's socket, calls `announce` with the question once an answer can arrive, and
/// waits for it. Operations call `Context::ask`, which publishes the question and keeps the
/// answer out of everything the action writes.
pub fn receive(
    place: &Place,
    id: &str,
    ask: Ask,
    announce: impl FnOnce(&Ask),
) -> Result<Secrets, Unanswered> {
    receive_within(place, id, ask, WAIT, announce)
}

pub(super) fn receive_within(
    place: &Place,
    id: &str,
    mut ask: Ask,
    wait: Duration,
    announce: impl FnOnce(&Ask),
) -> Result<Secrets, Unanswered> {
    let intake = place.open(id)?;
    let deadline = Instant::now() + wait;
    ask.until = now() + wait.as_secs() as i64;
    ask.id = crate::serve::random_hex(16);
    announce(&ask);
    loop {
        let mut stream = intake.accept(deadline)?;
        let answer = read(&mut stream, deadline).and_then(|bytes| parse(&bytes, &ask));
        let reply = Reply {
            accepted: answer.is_ok(),
            error: answer.as_ref().err().cloned(),
        };
        // The answer stands even if the browser has gone and cannot be told.
        let _ = serde_json::to_writer(&stream, &reply);
        // Anything else leaves the question open: a slip, or an answer to an earlier question,
        // must not cost the person this one.
        if let Ok(answer) = answer {
            return answer.ok_or(Unanswered::Stopped);
        }
    }
}

impl Intake {
    /// The next connection from the web process's user. Any other user is turned away.
    fn accept(&self, deadline: Instant) -> Result<UnixStream, Unanswered> {
        let failed = |e| Unanswered::Failed(format!("Cannot receive the login: {e}"));
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Unanswered::Late);
            }
            wait_readable(self.listener.as_raw_fd(), left);
            match self.listener.accept() {
                Ok((stream, _)) if peer_uid(&stream).is_ok_and(|uid| uid == self.peer) => {
                    stream.set_nonblocking(false).map_err(failed)?;
                    return Ok(stream);
                }
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::WouldBlock
                            | ErrorKind::Interrupted
                            | ErrorKind::ConnectionAborted
                    ) => {}
                Err(e) => return Err(failed(e)),
            }
        }
    }
}

/// Waits until `fd` has something to read or `left` has passed.
pub(super) fn wait_readable(fd: i32, left: Duration) {
    let mut poll = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
    // SAFETY: `poll` points at one valid pollfd for the length of the call. The caller accepts
    // or reads next and handles every outcome there.
    unsafe { libc::poll(&mut poll, 1, ms) };
}

/// The user at the other end, as the kernel recorded it when the connection was made.
pub(super) fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut length = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the option value is one ucred, and `length` holds its size.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &mut length,
        )
    };
    if status == 0 {
        Ok(credentials.uid)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Reads to the end within `EXCHANGE` and before the question closes, into one buffer that is
/// wiped and never reallocated.
fn read(stream: &mut UnixStream, closes: Instant) -> Res<Zeroizing<Vec<u8>>> {
    let incomplete = "The login did not arrive completely. Try again.";
    let deadline = closes.min(Instant::now() + EXCHANGE);
    let mut buffer = Zeroizing::new(vec![0; LIMIT + 1]);
    let mut length = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
            return Err(incomplete.into());
        }
        match stream.read(&mut buffer[length..]) {
            Ok(0) => break,
            Ok(n) => length += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(incomplete.into()),
        }
        if length > LIMIT {
            return Err("The login is too long.".into());
        }
    }
    buffer.truncate(length);
    Ok(buffer)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    /// The `id` of the question it answers.
    question: String,
    #[serde(default)]
    fields: BTreeMap<String, Secret>,
    #[serde(default)]
    accept: Option<String>,
    #[serde(default)]
    cancel: bool,
}

/// What was typed, or None if the person wants to stop. serde_json's own error can quote the
/// input, so it is dropped.
fn parse(bytes: &[u8], ask: &Ask) -> Res<Option<Secrets>> {
    let answer: Answer =
        serde_json::from_slice(bytes).map_err(|_| "The login could not be read. Try again.")?;
    if answer.question != ask.id {
        return Err("This question is no longer open. Answer the one the page shows now.".into());
    }
    if answer.cancel {
        return Ok(None);
    }
    if answer.accept.as_ref() != ask.identity.as_ref().map(|i| &i.fingerprint) {
        return Err(match &ask.identity {
            Some(i) => format!("Compare the {} and accept it first.", i.what),
            None => "The answer accepts something that was not asked.".into(),
        });
    }
    let asked = |name: &String| ask.fields.iter().any(|f| f.name == *name);
    if !answer.fields.keys().all(asked) {
        return Err("The login has a field that was not asked for. Try again.".into());
    }
    for field in &ask.fields {
        let value = answer.fields.get(&field.name).map(Secret::expose);
        let fits = |v: &str| {
            crate::credentials::value_ok(v)
                || (field.lines && !v.trim().is_empty() && !v.contains('\0'))
        };
        if !value.is_some_and(fits) {
            let why = if field.lines {
                "is empty"
            } else {
                "is empty, too long or contains a line break"
            };
            return Err(format!("{} {why}. Try again.", field.label));
        }
    }
    Ok(Some(Secrets(answer.fields)))
}

#[derive(Serialize, Deserialize)]
struct Reply {
    accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// No action with this id is waiting, or it took another answer first.
    NotWaiting,
    Refused(String),
}

/// The web process's side: hands the browser's bytes to the waiting action, unread.
pub fn forward(id: &str, body: &[u8]) -> Result<(), Refusal> {
    forward_to(Path::new(INTAKE), 0, id, body)
}

fn forward_to(directory: &Path, owner: u32, id: &str, body: &[u8]) -> Result<(), Refusal> {
    if !id_ok(id) {
        return Err(Refusal::NotWaiting);
    }
    let mut stream = UnixStream::connect(directory.join(format!("{id}.sock")))
        .map_err(|_| Refusal::NotWaiting)?;
    if !peer_uid(&stream).is_ok_and(|uid| uid == owner) {
        return Err(Refusal::NotWaiting);
    }
    stream
        .set_write_timeout(Some(EXCHANGE))
        .and_then(|()| stream.set_read_timeout(Some(EXCHANGE)))
        .map_err(|_| Refusal::NotWaiting)?;
    // An answer over the limit is refused before all of it is read, and a question that closed
    // meanwhile does not reply at all. Either way the reply says how it ended.
    let _ = stream
        .write_all(body)
        .and_then(|()| stream.shutdown(Shutdown::Write));
    let mut reply = Vec::new();
    let _ = stream.take(4096).read_to_end(&mut reply);
    match serde_json::from_slice::<Reply>(&reply) {
        Ok(Reply { accepted: true, .. }) => Ok(()),
        Ok(Reply { error, .. }) => Err(Refusal::Refused(
            error.unwrap_or_else(|| "The login was refused.".into()),
        )),
        Err(_) => Err(Refusal::NotWaiting),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use serde_json::json;
    use std::{os::unix::fs::MetadataExt, thread::JoinHandle};

    pub const ID: &str = "20261225T010203-abcdef";
    pub const MARKER: &str = "MARKER-7f3a\"\\ é";

    pub fn answer(question: &str, value: &str) -> Vec<u8> {
        body(json!({"question": question, "fields": {"password": value}}))
    }

    fn body(answer: serde_json::Value) -> Vec<u8> {
        serde_json::to_vec(&answer).unwrap()
    }

    pub fn place(tag: &str) -> (TempDir, Place) {
        let base = TempDir::short(tag);
        let place = Place::at(base.join("run/secret"));
        (base, place)
    }

    pub fn send(place: &Place, body: Vec<u8>) -> JoinHandle<Result<(), Refusal>> {
        let (directory, owner) = (place.directory.clone(), place.owner);
        std::thread::spawn(move || forward_to(&directory, owner, ID, &body))
    }

    /// What a sender sends, made from the id of the question.
    type Sent = Box<dyn Fn(&str) -> Vec<u8> + Send>;

    /// Sends each answer in turn, made from the question's id, and returns how the question ended
    /// and what every sender was told.
    fn exchange(
        place: &Place,
        ask: Ask,
        wait: Duration,
        answers: Vec<Sent>,
    ) -> (Result<Secrets, Unanswered>, Vec<Result<(), Refusal>>) {
        let mut sender = None;
        let got = receive_within(place, ID, ask, wait, |ask| {
            let (directory, owner, id) = (place.directory.clone(), place.owner, ask.id.clone());
            sender = Some(std::thread::spawn(move || {
                answers
                    .iter()
                    .map(|answer| forward_to(&directory, owner, ID, &answer(&id)))
                    .collect()
            }));
        });
        (got, sender.unwrap().join().unwrap())
    }

    const LONG: Duration = Duration::from_secs(20);

    /// `root` is part of too many sentences and paths to cut out of them.
    #[test]
    fn a_user_name_is_not_hidden() {
        let ask = Ask::new(
            "lab",
            &[("username", "User name"), ("password", "Password")],
        );
        let body = br#"{"question":"","fields":{"username":"root","password":"MARKER"}}"#;
        let typed = parse(body, &ask).unwrap().unwrap();
        assert_eq!(typed.hidden().collect::<Vec<_>>(), ["MARKER"]);
    }

    #[test]
    fn one_answer_is_taken_and_the_socket_is_gone() {
        let (_base, place) = place("secret-once");
        let mut seen = None;
        let mut sender = None;
        let got = receive(&place, ID, Ask::password("lab"), |ask| {
            let m = fs::symlink_metadata(place.socket(ID)).unwrap();
            assert_eq!(m.mode() & 0o7777, 0o660);
            let folder = fs::metadata(&place.directory).unwrap();
            assert_eq!(folder.mode() & 0o7777, 0o750);
            seen = Some(ask.clone());
            sender = Some(send(&place, answer(&ask.id, MARKER)));
        })
        .unwrap();
        assert_eq!(sender.unwrap().join().unwrap(), Ok(()));
        assert_eq!(got.get("password").unwrap().expose(), MARKER);
        assert!(got.get("other").is_err());
        assert!(!format!("{got:?}").contains("MARKER"));
        let ask = seen.unwrap();
        assert!((1..=180).contains(&(ask.until - now())));
        assert!(!place.socket(ID).exists());
        assert_eq!(
            send(&place, answer(&ask.id, "again")).join().unwrap(),
            Err(Refusal::NotWaiting)
        );
    }

    /// A slip costs nothing: the same question takes the answer that follows.
    #[test]
    fn a_refused_answer_is_not_repeated_and_leaves_the_question_open() {
        let (_base, place) = place("secret-malformed");
        let mut answers: Vec<Sent> = vec![
            Box::new(|_| Vec::new()),
            Box::new(|_| br#""MARKER-7f3a""#.to_vec()),
            Box::new(|_| body(json!({"fields": {"password": "MARKER-7f3a"}}))),
            Box::new(|_| answer("0123456789abcdef", "MARKER-7f3a")),
            Box::new(|_| body(json!({"question": "", "cancel": true}))),
            Box::new(|id| answer(id, &"MARKER-7f3a".repeat(LIMIT))),
        ];
        for fields in [
            json!("MARKER-7f3a"),
            json!({"password": ["MARKER-7f3a"]}),
            json!({"password": "x", "MARKER-7f3a": "y"}),
            json!({}),
            json!({"password": ""}),
            json!({"password": "MARKER-7f3a\nsecond"}),
            json!({"password": "MARKER-7f3a".repeat(1000)}),
        ] {
            answers.push(Box::new(move |id| {
                body(json!({"question": id, "fields": fields}))
            }));
        }
        answers.push(Box::new(|id| {
            body(json!({"question": id, "fields": {"password": "x"}, "MARKER-7f3a": 1}))
        }));
        answers.push(Box::new(|id| {
            body(json!({"question": id, "fields": {"password": "x"}, "accept": "MARKER-7f3a"}))
        }));
        answers.push(Box::new(|id| answer(id, "right")));
        let (got, mut sent) = exchange(&place, Ask::password("lab"), LONG, answers);
        assert_eq!(got.unwrap().get("password").unwrap().expose(), "right");
        assert_eq!(sent.pop(), Some(Ok(())));
        for told in sent {
            let Err(Refusal::Refused(why)) = told else {
                panic!("{told:?}");
            };
            assert!(!why.contains("MARKER"), "{why}");
        }
    }

    /// The deadline covers the whole answer, not only its first byte.
    #[test]
    fn an_answer_that_is_not_complete_in_time_does_not_count() {
        let (_base, place) = place("secret-partial");
        let mut client = None;
        let started = Instant::now();
        let got = receive_within(
            &place,
            ID,
            Ask::password("lab"),
            Duration::from_millis(400),
            |ask| {
                let mut stream = UnixStream::connect(place.socket(ID)).unwrap();
                stream.write_all(&answer(&ask.id, MARKER)).unwrap();
                // Not shut down: more may follow, so this is no whole answer.
                client = Some(stream);
            },
        );
        assert_eq!(got.unwrap_err(), Unanswered::Late);
        assert!(started.elapsed() < EXCHANGE / 2);
    }

    #[test]
    fn a_stop_ends_the_question_and_is_not_taken_for_silence() {
        let (_base, place) = place("secret-stop");
        let stop = |id: &str| body(json!({"question": id, "cancel": true}));
        let (got, sent) = exchange(&place, Ask::password("lab"), LONG, vec![Box::new(stop)]);
        assert_eq!(got.unwrap_err(), Unanswered::Stopped);
        assert_eq!(sent, [Ok(())]);
        assert!(!place.socket(ID).exists());
    }

    #[test]
    fn an_identity_is_accepted_only_by_repeating_it() {
        let (_base, place) = place("secret-accept");
        let accept = |value: serde_json::Value| -> Sent {
            Box::new(move |id| body(json!({"question": id, "accept": value})))
        };
        let ask = Ask::new("Is this it?", &[]).accepting("SSH key of lab", "SHA256:right");
        let answers = vec![
            accept(json!(null)),
            accept(json!("SHA256:other")),
            accept(json!("SHA256:right")),
        ];
        let (got, sent) = exchange(&place, ask, LONG, answers);
        assert_eq!(got.unwrap().hidden().count(), 0);
        let refused = Err(Refusal::Refused(
            "Compare the SSH key of lab and accept it first.".into(),
        ));
        assert_eq!(sent, [refused.clone(), refused, Ok(())]);
    }

    /// Two windows of the same person: the first whole answer wins, and the other is told that
    /// nothing waits for it.
    #[test]
    fn of_two_answers_one_is_taken() {
        let (_base, place) = place("secret-race");
        let mut senders = Vec::new();
        let got = receive_within(&place, ID, Ask::password("lab"), LONG, |ask| {
            for value in ["one", "two"] {
                senders.push((value, send(&place, answer(&ask.id, value))));
            }
            // Both are connected before either is read.
            std::thread::sleep(Duration::from_millis(200));
        })
        .unwrap();
        let taken = got.get("password").unwrap().expose();
        for (value, sender) in senders {
            let told = sender.join().unwrap();
            if value == taken {
                assert_eq!(told, Ok(()));
            } else {
                assert_eq!(told, Err(Refusal::NotWaiting));
            }
        }
    }

    #[test]
    fn every_question_has_an_id_of_its_own() {
        let (_base, place) = place("secret-id-each");
        let mut seen = Vec::new();
        for _ in 0..2 {
            let _ = receive_within(&place, ID, Ask::password("lab"), Duration::ZERO, |ask| {
                seen.push(ask.id.clone());
            });
        }
        assert!(seen[0].len() == 32 && seen[0] != seen[1], "{seen:?}");
    }

    #[test]
    fn only_a_field_that_may_have_several_lines_gets_them() {
        let ask = Ask::new("Sign in", &[("key", "Key"), ("password", "Password")]);
        let answer = |key: &str, password: &str| {
            serde_json::to_vec(&json!({"question":"","fields":{"key":key,"password":password}}))
                .unwrap()
        };
        assert!(parse(&answer("a\nb", "x"), &ask).is_err());
        let ask = ask.with_lines("key");
        assert_eq!(
            parse(&answer("a\nb", "x"), &ask)
                .unwrap()
                .unwrap()
                .get("key")
                .unwrap()
                .expose(),
            "a\nb"
        );
        for (key, password) in [("a\nb", "x\ny"), (" \n", "x"), ("a\0b", "x")] {
            assert!(
                parse(&answer(key, password), &ask).is_err(),
                "{key:?} {password:?}"
            );
        }
    }

    #[test]
    fn an_answer_over_the_limit_is_refused() {
        let (_base, place) = place("secret-large");
        // Valid JSON apart from its size, so only the limit can refuse it.
        let sized = |size: usize| -> Sent {
            Box::new(move |id| {
                let mut body = answer(id, "x");
                body.resize(size, b' ');
                body
            })
        };
        let answers = vec![sized(LIMIT + 1), sized(LIMIT)];
        let (got, sent) = exchange(&place, Ask::password("lab"), LONG, answers);
        assert_eq!(got.unwrap().get("password").unwrap().expose(), "x");
        let refused = Err(Refusal::Refused("The login is too long.".into()));
        assert_eq!(sent, [refused, Ok(())]);
    }

    #[test]
    fn waiting_ends_at_the_limit() {
        let (_base, place) = place("secret-timeout");
        let e = receive_within(
            &place,
            ID,
            Ask::password("lab"),
            Duration::from_millis(50),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(e, Unanswered::Late);
        assert!(!place.socket(ID).exists());
    }

    /// Another user's connection is dropped unread and does not use up the answer.
    #[test]
    fn only_the_web_process_user_is_answered() {
        let (_base, mut place) = place("secret-peer");
        place.peer = Some(place.owner + 1);
        let mut sender = None;
        let got = receive_within(
            &place,
            ID,
            Ask::password("lab"),
            Duration::from_millis(500),
            |ask| sender = Some(send(&place, answer(&ask.id, MARKER))),
        );
        assert_eq!(got.unwrap_err(), Unanswered::Late);
        assert_eq!(sender.unwrap().join().unwrap(), Err(Refusal::NotWaiting));
    }

    /// The web process gives a login only to a socket root made.
    #[test]
    fn a_login_is_only_given_to_the_owner_of_the_intake() {
        let (_base, place) = place("secret-owner");
        let got = receive_within(
            &place,
            ID,
            Ask::password("lab"),
            Duration::from_millis(300),
            |ask| {
                let body = answer(&ask.id, MARKER);
                assert_eq!(
                    forward_to(&place.directory, place.owner + 1, ID, &body),
                    Err(Refusal::NotWaiting)
                );
            },
        );
        assert!(got.is_err());
    }

    #[test]
    fn an_id_cannot_leave_the_folder() {
        let (_base, place) = place("secret-id");
        for id in ["", "../x", "20261225T010203-abcdeg"] {
            assert!(place.open(id).is_err());
            assert_eq!(
                forward_to(&place.directory, place.owner, id, b"x"),
                Err(Refusal::NotWaiting)
            );
        }
        // What a killed action left does not stop the clean-up or a new start.
        place.open(ID).map(std::mem::forget).unwrap();
        assert!(place.socket(ID).exists());
        place.discard(ID);
        assert!(!place.socket(ID).exists());
        place.discard(ID);
    }
}
