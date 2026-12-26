//! What Airgap asks vCenter and ESXi itself, where govc would need a password as an argument:
//! telling them apart, and making and removing an account of Airgap's own.
//!
//! The requests are the ones VMware's own tools send. vCenter keeps its accounts in a separate
//! service, single sign-on, which takes a short-lived token instead of the login.
use super::{Context, Res, https};
use crate::timefmt::now;
use roxmltree::{Document, Node};
use std::time::Duration;
use zeroize::Zeroizing;

pub(super) const PORT: u16 = 443;

/// Who may give rights to anyone can do everything. Only the Admin role has it by default.
const ADMINISTRATOR: &str = "Authorization.ModifyPermissions";

/// What copying a VM through a snapshot takes. vSphere adds the right to read by itself.
pub(crate) const PRIVILEGES: [&str; 3] = [
    "VApp.Export",
    "VirtualMachine.State.CreateSnapshot",
    "VirtualMachine.State.RemoveSnapshot",
];

/// What putting a copy back as a new machine takes, and reading the UEFI settings of one, which
/// VMware counts as working with files. That one also allows deleting files on a datastore;
/// there is no narrower one.
const RESTORE: [&str; 11] = [
    "Datastore.AllocateSpace",
    "Datastore.Browse",
    "Datastore.FileManagement",
    "Network.Assign",
    "Resource.AssignVMToPool",
    "VApp.Import",
    "VirtualMachine.Config.AddNewDisk",
    "VirtualMachine.Config.AdvancedConfig",
    "VirtualMachine.Config.EditDevice",
    "VirtualMachine.Config.Settings",
    "VirtualMachine.Inventory.Create",
];

const DESCRIPTION: &str = "Made by Airgap Backup to read virtual machines";
const WSSE: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
const WSU: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";
const TRUST: &str = "http://docs.oasis-open.org/ws-sx/ws-trust/200512";

/// Why a request failed. `kind` is vSphere's own name for the fault, for example `NoPermission`.
#[derive(Debug, Default)]
pub(super) struct Refused {
    pub kind: Option<String>,
    /// The privilege that was missing, by name.
    pub privilege: Option<String>,
    text: String,
}

impl From<String> for Refused {
    fn from(text: String) -> Self {
        Self {
            text,
            ..Self::default()
        }
    }
}

impl From<&str> for Refused {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Refused {
    fn is(&self, kind: &str) -> bool {
        self.kind.as_deref().is_some_and(|k| k.ends_with(kind))
    }

    pub(super) fn sentence(&self) -> String {
        if self.is("InvalidLogin") || self.is("InvalidCredentials") {
            return "The user name or password is wrong. On vCenter the user name includes its domain, for example name@vsphere.local.".into();
        }
        if self.is("RestrictedVersion") {
            return "This host has the free ESXi license, which lets no program make snapshots or accounts.".into();
        }
        if self.is("NoPermission") {
            return match &self.privilege {
                Some(p) => format!("The login lacks the privilege {p}."),
                None => "The login is not allowed to do that.".into(),
            };
        }
        if self.is("PasswordPolicyViolation") || self.is("InvalidPasswordPolicy") {
            return "Its password rules refuse the password Airgap made.".into();
        }
        match &self.kind {
            Some(kind) => format!("It answered {kind}."),
            None => self.text.clone(),
        }
    }
}

type Answer<T> = Result<T, Refused>;

#[derive(Clone, Debug, PartialEq)]
struct Reference {
    kind: String,
    id: String,
}

impl Reference {
    fn this(&self) -> String {
        self.tag("_this")
    }

    fn tag(&self, name: &str) -> String {
        format!(
            r#"<{name} type="{}">{}</{name}>"#,
            escape(&self.kind).as_str(),
            escape(&self.id).as_str()
        )
    }
}

/// What the server says about itself to anyone, and where its services are.
#[derive(Clone, Debug)]
pub(super) struct Content {
    /// `VirtualCenter` or `HostAgent`.
    pub api: String,
    pub name: String,
    /// vCenter's own identity.
    pub instance: Option<String>,
    root: Reference,
    session: Reference,
    authorization: Reference,
    accounts: Option<Reference>,
    settings: Option<Reference>,
    collector: Reference,
}

fn escape(text: &str) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(text.len() * 6));
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

fn child<'a>(node: Node<'a, 'a>, name: &str) -> Option<Node<'a, 'a>> {
    node.children().find(|n| n.tag_name().name() == name)
}

fn text<'a>(node: Node<'a, 'a>, name: &str) -> Option<&'a str> {
    child(node, name)?
        .text()
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn reference(node: Node, name: &str) -> Option<Reference> {
    let found = child(node, name)?;
    Some(Reference {
        kind: found.attribute("type")?.into(),
        id: found.text()?.trim().into(),
    })
}

fn fault(document: &Document) -> Refused {
    let find = |name: &str| document.descendants().find(|n| n.tag_name().name() == name);
    let detail = find("detail").and_then(|d| d.children().find(Node::is_element));
    let kind = detail.map(|d| {
        let typed = d
            .attributes()
            .find(|a| a.name() == "type")
            .map(|a| a.value().rsplit(':').next().unwrap_or_default());
        typed
            .unwrap_or_else(|| d.tag_name().name().trim_end_matches("Fault"))
            .to_owned()
    });
    // The token service sends no detail, only a code.
    let kind = kind.or_else(|| {
        let code = find("faultcode")?.text()?;
        (code.ends_with("FailedAuthentication")).then(|| "InvalidLogin".to_owned())
    });
    // An unknown word from the other side goes no further than letters.
    let word = |s: &str| {
        s.len() <= 80
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
    };
    Refused {
        kind: kind.filter(|k| word(k)),
        privilege: detail
            .and_then(|d| text(d, "privilegeId"))
            .filter(|p| word(p))
            .map(str::to_owned),
        text: "The system refused the request.".into(),
    }
}

/// Runs `read` on the answer, which borrows from the text.
fn parse<T>(reply: &https::Reply, read: impl FnOnce(Node) -> Option<T>) -> Answer<T> {
    let strange = "The system answered in a way Airgap does not understand.";
    let document = Document::parse(reply.text()?).map_err(|_| strange)?;
    let body = document
        .descendants()
        .find(|n| n.tag_name().name() == "Body")
        .ok_or(strange)?;
    if child(body, "Fault").is_some() || reply.status >= 400 {
        return Err(fault(&document));
    }
    let answer = body.children().find(Node::is_element).ok_or(strange)?;
    read(answer).ok_or_else(|| strange.into())
}

fn envelope(header: &str, body: &str) -> Zeroizing<String> {
    let header = if header.is_empty() {
        Zeroizing::default()
    } else {
        Zeroizing::new(format!("<Header>{header}</Header>"))
    };
    Zeroizing::new(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Envelope xmlns="http://schemas.xmlsoap.org/soap/envelope/">{}<Body>{body}</Body></Envelope>"#,
        header.as_str()
    ))
}

/// One service and the session with it. The session ends with the value.
struct Service<'a> {
    http: &'a https::Client,
    path: String,
    namespace: &'static str,
    action: &'static str,
    cookie: Option<Zeroizing<String>>,
    session: Option<Reference>,
}

impl Service<'_> {
    fn send(&mut self, header: &str, method: &str, body: &str) -> Answer<https::Reply> {
        let request = envelope(
            header,
            &Zeroizing::new(format!(
                r#"<{method} xmlns="{}">{body}</{method}>"#,
                self.namespace
            )),
        );
        let mut headers = vec![
            ("Content-Type", "text/xml; charset=\"utf-8\""),
            ("SOAPAction", self.action),
        ];
        if let Some(cookie) = &self.cookie {
            headers.push(("Cookie", cookie));
        }
        let reply = self
            .http
            .request("POST", &self.path, &headers, request.as_bytes())?;
        if let Some(cookie) = reply.header("set-cookie") {
            let pair = cookie.split(';').next().unwrap_or_default();
            self.cookie = Some(Zeroizing::new(pair.into()));
        }
        Ok(reply)
    }

    fn call<T>(
        &mut self,
        method: &str,
        body: &str,
        read: impl FnOnce(Node) -> Option<T>,
    ) -> Answer<T> {
        parse(&self.send("", method, body)?, read)
    }

    fn done(&mut self, method: &str, body: &str) -> Answer<()> {
        self.call(method, body, |_| Some(()))
    }
}

impl Drop for Service<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = self.done("Logout", &session.this());
        }
    }
}

fn vim(http: &https::Client) -> Service<'_> {
    Service {
        http,
        path: "/sdk".into(),
        namespace: "urn:vim25",
        action: "urn:vim25/6.5",
        cookie: None,
        session: None,
    }
}

/// Asks who is there. Anyone may, without signing in.
pub(super) fn content(http: &https::Client) -> Res<Content> {
    let this = r#"<_this type="ServiceInstance">ServiceInstance</_this>"#;
    vim(http)
        .call("RetrieveServiceContent", this, |answer| {
            let all = child(answer, "returnval")?;
            let about = child(all, "about")?;
            Some(Content {
                api: text(about, "apiType")?.into(),
                name: text(about, "fullName")
                    .or_else(|| text(about, "name"))?
                    .into(),
                instance: text(about, "instanceUuid").map(str::to_owned),
                root: reference(all, "rootFolder")?,
                session: reference(all, "sessionManager")?,
                authorization: reference(all, "authorizationManager")?,
                accounts: reference(all, "accountManager"),
                settings: reference(all, "setting"),
                collector: reference(all, "propertyCollector")?,
            })
        })
        .map_err(|e| e.sentence())
}

/// A signed-in administrator's or service's view of vCenter or an ESXi host.
pub(super) struct Api<'a> {
    http: &'a https::Client,
    vim: Service<'a>,
    pub content: Content,
    /// The name of this session, for questions about it.
    key: Option<Zeroizing<String>>,
}

/// An account Airgap made. Its password is known only here and then in the store.
pub(super) struct Made {
    pub username: String,
    pub password: Zeroizing<String>,
    /// After how many days vCenter stops accepting the password, if it told.
    pub expires: Option<u32>,
}

/// The names of what Airgap makes there, the same for one connection every time, so that a
/// repeated or late removal finds them.
pub(super) fn account_name(tag: &str) -> String {
    format!("airgap-{tag}")
}

pub(super) fn role_name(tag: &str) -> String {
    format!("Airgap backup {tag}")
}

fn setting(vim: &mut Service, settings: &Reference, name: &str) -> Answer<String> {
    let body = format!("{}<name>{name}</name>", settings.this());
    vim.call("QueryOptions", &body, |answer| {
        text(child(answer, "returnval")?, "value").map(str::to_owned)
    })
}

/// The path of a service's address. Its host is not used: a login goes nowhere but to the
/// system whose certificate the person accepted.
fn path_of(url: &str) -> Option<String> {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = &rest[rest.find('/')?..];
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
    (path.len() <= 256 && path.bytes().all(plain)).then(|| path.to_owned())
}

fn stamp(t: i64) -> String {
    let s = crate::timefmt::stamp(t);
    // 20261225T111906
    format!(
        "{}-{}-{}T{}:{}:{}.000Z",
        &s[..4],
        &s[4..6],
        &s[6..8],
        &s[9..11],
        &s[11..13],
        &s[13..15]
    )
}

fn security(inner: &str) -> Zeroizing<String> {
    let t = now();
    Zeroizing::new(format!(
        r#"<wsse:Security xmlns:wsse="{WSSE}" xmlns:wsu="{WSU}"><wsu:Timestamp wsu:Id="_airgap"><wsu:Created>{}</wsu:Created><wsu:Expires>{}</wsu:Expires></wsu:Timestamp>{inner}</wsse:Security>"#,
        stamp(t),
        stamp(t + 60)
    ))
}

/// Trades the login for a token that single sign-on accepts for the next few minutes.
fn token(
    http: &https::Client,
    path: &str,
    user: &str,
    password: &str,
) -> Answer<Zeroizing<String>> {
    let login = Zeroizing::new(format!(
        "<wsse:UsernameToken><wsse:Username>{}</wsse:Username><wsse:Password>{}</wsse:Password></wsse:UsernameToken>",
        escape(user).as_str(),
        escape(password).as_str()
    ));
    let t = now();
    let body = format!(
        r#"<RequestSecurityToken xmlns="{TRUST}"><TokenType>urn:oasis:names:tc:SAML:2.0:assertion</TokenType><RequestType>{TRUST}/Issue</RequestType><Lifetime><Created xmlns="{WSU}">{}</Created><Expires xmlns="{WSU}">{}</Expires></Lifetime><Renewing Allow="false" OK="false"></Renewing><KeyType>{TRUST}/Bearer</KeyType><SignatureAlgorithm>http://www.w3.org/2001/04/xmldsig-more#rsa-sha256</SignatureAlgorithm></RequestSecurityToken>"#,
        stamp(t),
        stamp(t + 300)
    );
    let request = envelope(&security(&login), &body);
    let action = format!("\"{TRUST}/RST/Issue\"");
    let reply = http.request(
        "POST",
        path,
        &[
            ("Content-Type", "text/xml; charset=\"utf-8\""),
            ("SOAPAction", &action),
        ],
        request.as_bytes(),
    )?;
    let whole = reply.text()?;
    // The token is signed, so it is passed on as it came, not written anew.
    parse(&reply, |answer| {
        let assertion = answer
            .descendants()
            .find(|n| n.tag_name().name() == "Assertion")?;
        Some(Zeroizing::new(whole[assertion.range()].to_owned()))
    })
}

/// A password that passes the default rules of vCenter (at most 20 characters, four kinds) and
/// of ESXi, which does not count a capital at the start or a digit at the end.
fn new_password() -> Res<Zeroizing<String>> {
    use ring::rand::{SecureRandom, SystemRandom};
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const ALL: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789-_.!";
    let random = SystemRandom::new();
    let pick = |from: &[u8]| -> Res<char> {
        let mut byte = [0];
        loop {
            random.fill(&mut byte).map_err(|_| "No random numbers")?;
            // Only a whole multiple of the set gives every character the same chance.
            if usize::from(byte[0]) < 256 / from.len() * from.len() {
                return Ok(from[usize::from(byte[0]) % from.len()] as char);
            }
        }
    };
    loop {
        let mut word = Zeroizing::new(String::with_capacity(20));
        word.push(pick(LOWER)?);
        for _ in 0..18 {
            word.push(pick(ALL)?);
        }
        word.push(pick(LOWER)?);
        let bytes = word.as_bytes();
        let has = |kind: fn(&u8) -> bool| bytes.iter().any(kind);
        if has(u8::is_ascii_uppercase)
            && has(u8::is_ascii_digit)
            && has(|b| b"-_.!".contains(b))
            && !bytes.windows(2).any(|w| w[0] == w[1])
        {
            return Ok(word);
        }
    }
}

/// Why an account could not be made, and what of it is still there.
pub(super) struct NotMade {
    pub why: Refused,
    pub left: Vec<String>,
}

/// Where vCenter keeps its accounts, signed in as the administrator.
struct SignOn<'a> {
    service: Service<'a>,
    principals: Reference,
    policy: Option<Reference>,
    domain: String,
}

impl<'a> Api<'a> {
    /// Signs in. The login is checked by this alone.
    pub(super) fn open(
        http: &'a https::Client,
        content: &Content,
        user: &str,
        password: &str,
    ) -> Answer<Self> {
        let mut vim = vim(http);
        let body = Zeroizing::new(format!(
            "{}<userName>{}</userName><password>{}</password>",
            content.session.this(),
            escape(user).as_str(),
            escape(password).as_str()
        ));
        let key = vim.call("Login", &body, |answer| {
            let session = child(answer, "returnval");
            Some(session.and_then(|s| Some(Zeroizing::new(text(s, "key")?.to_owned()))))
        })?;
        vim.session = Some(content.session.clone());
        Ok(Self {
            http,
            vim,
            content: content.clone(),
            key,
        })
    }

    /// Whether this login may change permissions at the top of the inventory, as an
    /// administrator may, whatever its name.
    pub(super) fn is_administrator(&mut self) -> Answer<bool> {
        let key = self.key.as_ref().ok_or("It did not name the session.")?;
        let body = Zeroizing::new(format!(
            "{}{}<sessionId>{}</sessionId><privId>{ADMINISTRATOR}</privId>",
            self.content.authorization.this(),
            self.content.root.tag("entity"),
            escape(key).as_str()
        ));
        let answer = self.vim.call("HasPrivilegeOnEntities", &body, |answer| {
            let found = child(child(answer, "returnval")?, "privAvailability")?;
            match (text(found, "privId")?, text(found, "isGranted")?) {
                (ADMINISTRATOR, "true" | "1") => Some(true),
                (ADMINISTRATOR, "false" | "0") => Some(false),
                _ => None,
            }
        });
        match answer {
            // Every role includes the right to look. A login without it there has no role there.
            Err(e)
                if e.is("NoPermission")
                    && ["System.Read", "System.View"]
                        .contains(&e.privilege.as_deref().unwrap_or_default()) =>
            {
                Ok(false)
            }
            answer => answer,
        }
    }

    fn sign_on(&mut self, user: &str, password: &str) -> Answer<SignOn<'a>> {
        let settings = self
            .content
            .settings
            .clone()
            .ok_or("vCenter does not say where it keeps its accounts.")?;
        let tokens = setting(&mut self.vim, &settings, "config.vpxd.sso.sts.uri")?;
        let admin = setting(&mut self.vim, &settings, "config.vpxd.sso.admin.uri")?;
        let unclear = "vCenter does not say where it keeps its accounts.";
        let tokens = path_of(&tokens).ok_or(unclear)?;
        let admin = path_of(&admin).ok_or(unclear)?;
        let domain = admin
            .rsplit('/')
            .next()
            .filter(|d| d.contains('.'))
            .ok_or(unclear)?
            .to_owned();
        let token = token(self.http, &tokens, user, password)?;
        let mut service = Service {
            http: self.http,
            path: admin,
            namespace: "urn:sso",
            action: "urn:sso/version2",
            // As VMware's own tools do. Single sign-on replaces it when it opens its session.
            cookie: self.vim.cookie.clone(),
            session: None,
        };
        let this = r#"<_this type="SsoAdminServiceInstance">SsoAdminServiceInstance</_this>"#;
        let (session, principals, policy) =
            service.call("SsoAdminServiceInstance", this, |answer| {
                let all = child(answer, "returnval")?;
                Some((
                    reference(all, "sessionManager")?,
                    reference(all, "principalManagementService")?,
                    reference(all, "passwordPolicyService"),
                ))
            })?;
        let reply = service.send(&security(&token), "Login", &session.this())?;
        parse(&reply, |_| Some(()))?;
        service.session = Some(session);
        Ok(SignOn {
            service,
            principals,
            policy,
            domain,
        })
    }

    fn role(&mut self, tag: &str) -> Answer<String> {
        let mut body = format!(
            "{}<name>{}</name>",
            self.content.authorization.this(),
            role_name(tag)
        );
        for privilege in PRIVILEGES.iter().chain(&RESTORE) {
            body.push_str(&format!("<privIds>{privilege}</privIds>"));
        }
        self.vim.call("AddAuthorizationRole", &body, |answer| {
            text(answer, "returnval").map(str::to_owned)
        })
    }

    fn allow(&mut self, principal: &str, role: &str) -> Answer<()> {
        let body = format!(
            "{}{}<permission><principal>{}</principal><group>false</group><roleId>{role}</roleId><propagate>true</propagate></permission>",
            self.content.authorization.this(),
            self.content.root.tag("entity"),
            escape(principal).as_str()
        );
        // A new account takes vCenter a moment to notice.
        let mut left = 5;
        loop {
            match self.vim.done("SetEntityPermissions", &body) {
                Err(e) if e.is("UserNotFound") && left > 0 => {
                    left -= 1;
                    std::thread::sleep(Duration::from_secs(2));
                }
                other => return other,
            }
        }
    }

    /// Makes an account that can copy machines and put copies back, and proves that it can sign
    /// in. A step that fails takes back the ones before it and names what is still there.
    pub(super) fn make_account(
        &mut self,
        ctx: &mut Context,
        tag: &str,
        user: &str,
        password: &str,
    ) -> Result<Made, NotMade> {
        let mut begun = false;
        self.make(ctx, tag, user, password, &mut begun)
            .map_err(|why| NotMade {
                why,
                left: if begun {
                    self.remove_account(tag, user, password)
                } else {
                    vec![]
                },
            })
    }

    /// `begun` is set once anything may be there: also when the answer got lost, but not when
    /// the first step was refused.
    fn make(
        &mut self,
        ctx: &mut Context,
        tag: &str,
        user: &str,
        password: &str,
        begun: &mut bool,
    ) -> Answer<Made> {
        let mut first = |created: Answer<()>| {
            *begun = !matches!(&created, Err(why) if why.kind.is_some());
            created
        };
        let made = new_password()?;
        ctx.remember(&made);
        let name = account_name(tag);
        let (principal, username, expires) = if let Some(accounts) = self.content.accounts.clone() {
            let body = Zeroizing::new(format!(
                r#"{}<user xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:type="HostAccountSpec"><id>{name}</id><password>{}</password><description>{DESCRIPTION}</description></user>"#,
                accounts.this(),
                escape(&made).as_str()
            ));
            first(self.vim.done("CreateUser", &body))?;
            (name.clone(), name, None)
        } else {
            let mut sso = self.sign_on(user, password)?;
            let body = Zeroizing::new(format!(
                "{}<userName>{name}</userName><userDetails><description>{DESCRIPTION}</description></userDetails><password>{}</password>",
                sso.principals.this(),
                escape(&made).as_str()
            ));
            first(sso.service.done("CreateLocalPersonUser", &body))?;
            let expires = sso.policy.clone().and_then(|policy| {
                let days = sso
                    .service
                    .call("GetLocalPasswordPolicy", &policy.this(), |answer| {
                        text(child(answer, "returnval")?, "passwordLifetimeDays")?
                            .parse()
                            .ok()
                    });
                days.ok().filter(|d| (1..9999).contains(d))
            });
            (
                format!("{}\\{name}", sso.domain),
                format!("{name}@{}", sso.domain),
                expires,
            )
        };
        let role = self.role(tag)?;
        if !role.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err("The system answered in a way Airgap does not understand.".into());
        }
        self.allow(&principal, &role)?;
        Api::open(self.http, &self.content, &username, &made)
            .map_err(|_| "The account it made cannot sign in.")?;
        Ok(Made {
            username,
            password: made,
            expires,
        })
    }

    /// Takes the account and its role off again and names what is still there. What was never
    /// made, or is already gone, is not an error. The account and the role are kept in different
    /// places, so one that cannot be reached does not stop the other.
    pub(super) fn remove_account(&mut self, tag: &str, user: &str, password: &str) -> Vec<String> {
        let mut left = Vec::new();
        let name = account_name(tag);
        let gone = |r: Answer<()>| match r {
            Ok(()) => true,
            Err(e) => [
                "NotFound",
                "NotFoundFault",
                "InvalidPrincipal",
                "UserNotFound",
            ]
            .iter()
            .any(|kind| e.is(kind)),
        };
        let accounts = self.content.accounts.clone();
        let mut sso = match &accounts {
            Some(_) => None,
            None => self.sign_on(user, password).ok(),
        };
        let principal = match (&accounts, &sso) {
            (Some(_), _) => Some(name.clone()),
            (None, Some(sso)) => Some(format!("{}\\{name}", sso.domain)),
            (None, None) => None,
        };
        let authorization = self.content.authorization.this();
        if let Some(principal) = principal {
            let permission = format!(
                "{authorization}{}<user>{}</user><isGroup>false</isGroup>",
                self.content.root.tag("entity"),
                escape(&principal).as_str()
            );
            let _ = self.vim.done("RemoveEntityPermission", &permission);
        }
        // The role goes with its permissions, so that none is left for a name that is gone.
        let role = role_name(tag);
        let role_gone = match self.role_id(&role) {
            Ok(None) => true,
            Ok(Some(id)) => {
                let body =
                    format!("{authorization}<roleId>{id}</roleId><failIfUsed>false</failIfUsed>");
                gone(self.vim.done("RemoveAuthorizationRole", &body))
            }
            Err(_) => false,
        };
        if !role_gone {
            left.push(format!("the role \"{role}\""));
        }
        let user_gone = match (&accounts, &mut sso) {
            (Some(accounts), _) => {
                let body = format!("{}<userName>{name}</userName>", accounts.this());
                gone(self.vim.done("RemoveUser", &body))
            }
            (None, Some(sso)) => {
                let body = format!(
                    "{}<principalName>{name}</principalName>",
                    sso.principals.this()
                );
                gone(sso.service.done("DeleteLocalPrincipal", &body))
            }
            (None, None) => false,
        };
        if !user_gone {
            left.push(format!("the user {name}"));
        }
        left
    }

    fn role_id(&mut self, name: &str) -> Answer<Option<String>> {
        let manager = self.content.authorization.clone();
        let body = format!(
            r#"{}<specSet><propSet><type>AuthorizationManager</type><pathSet>roleList</pathSet></propSet><objectSet>{}<skip>false</skip></objectSet></specSet><options></options>"#,
            self.content.collector.this(),
            manager.tag("obj")
        );
        self.vim.call("RetrievePropertiesEx", &body, |answer| {
            Some(
                answer
                    .descendants()
                    .filter(|n| n.tag_name().name() == "AuthorizationRole")
                    .find(|r| text(*r, "name") == Some(name))
                    .and_then(|r| text(r, "roleId"))
                    .filter(|id| id.bytes().all(|b| b.is_ascii_digit() || b == b'-'))
                    .map(str::to_owned),
            )
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::connect::{
        fake::{Asked, Said, Server},
        tests::act,
    };
    use serde_json::json;

    const SECRET: &str = "MARKER<&>\"'1";

    fn body(inner: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?><soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soapenv:Body>{inner}</soapenv:Body></soapenv:Envelope>"#
        )
    }

    fn refuse(kind: &str, more: &str) -> Said {
        let fault = format!(
            r#"<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring>MARKER text from the server</faultstring><detail><{kind}Fault xmlns="urn:vim25" xsi:type="{kind}">{more}</{kind}Fault></detail></soapenv:Fault>"#
        );
        ("500 Internal Server Error", String::new(), body(&fault))
    }

    /// The first thing asked for in a SOAP body.
    fn method(asked: &Asked) -> String {
        let body = asked.body.split_once("<Body><").unwrap().1;
        body.split([' ', '>']).next().unwrap().into()
    }

    /// Answers as vCenter or ESXi does, in the forms recorded from VMware's simulator. `refused`
    /// names the methods that are not allowed. The login is an administrator's unless `limited` is
    /// among them, or `blind` for one that may not even look at the top of the inventory.
    pub(crate) fn vmware(vcenter: bool, refused: &'static [&'static str]) -> Server {
        Server::start(move |asked| {
            // Looking tries every kind of system at once, so other questions arrive here too.
            if !asked.line.starts_with("POST ") {
                return ("404 Not Found", String::new(), String::new());
            }
            let method = method(asked);
            if refused.contains(&method.as_str()) {
                return refuse(
                    "NoPermission",
                    "<privilegeId>Authorization.ModifyRoles</privilegeId>",
                );
            }
            let inner = match method.as_str() {
                "HasPrivilegeOnEntities" if refused.contains(&"blind") => {
                    return refuse("NoPermission", "<privilegeId>System.Read</privilegeId>");
                }
                "HasPrivilegeOnEntities" => {
                    let top = if vcenter { "group-d1" } else { "ha-folder-root" };
                    let about = format!(r#"<entity type="Folder">{top}</entity><sessionId>52-key</sessionId><privId>Authorization.ModifyPermissions</privId>"#);
                    if !asked.body.contains(&about) {
                        return refuse("InvalidArgument", "");
                    }
                    let granted = !refused.contains(&"limited");
                    format!(r#"<entity type="Folder">{top}</entity><privAvailability><privId>Authorization.ModifyPermissions</privId><isGranted>{granted}</isGranted></privAvailability>"#)
                }
                "RetrieveServiceContent" if vcenter => r#"<rootFolder type="Folder">group-d1</rootFolder><propertyCollector type="PropertyCollector">propertyCollector</propertyCollector><about><name>VMware vCenter Server</name><fullName>VMware vCenter Server 8.0.3</fullName><apiType>VirtualCenter</apiType><instanceUuid>dbed6e0c-bd88-4ef6-b594-21283e1c677f</instanceUuid></about><setting type="OptionManager">VpxSettings</setting><sessionManager type="SessionManager">SessionManager</sessionManager><authorizationManager type="AuthorizationManager">AuthorizationManager</authorizationManager>"#.to_string(),
                "RetrieveServiceContent" => r#"<rootFolder type="Folder">ha-folder-root</rootFolder><propertyCollector type="PropertyCollector">ha-property-collector</propertyCollector><about><name>VMware ESXi</name><fullName>VMware ESXi 8.0.3</fullName><apiType>HostAgent</apiType></about><setting type="OptionManager">HostAgentSettings</setting><sessionManager type="SessionManager">ha-sessionmgr</sessionManager><authorizationManager type="AuthorizationManager">ha-authmgr</authorizationManager><accountManager type="HostLocalAccountManager">ha-localacctmgr</accountManager>"#.to_string(),
                "QueryOptions" => {
                    let service = if asked.body.contains("sso.sts.uri") {
                        "sts/STSService"
                    } else {
                        "sso-adminserver/sdk"
                    };
                    // Another host name than the one connected to must make no difference.
                    format!("<key>x</key><value xsi:type=\"xsd:string\" xmlns:xsd=\"x\">https://elsewhere.example/{service}/vsphere.local</value>")
                }
                "RequestSecurityToken" => {
                    return ("200 OK", String::new(), body(r#"<RequestSecurityTokenResponseCollection xmlns="t"><RequestSecurityTokenResponse><RequestedSecurityToken><saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_1"><saml2:Issuer>a &amp; b</saml2:Issuer></saml2:Assertion></RequestedSecurityToken></RequestSecurityTokenResponse></RequestSecurityTokenResponseCollection>"#));
                }
                "SsoAdminServiceInstance" => r#"<sessionManager type="SsoSessionManager">ssoSessionManager</sessionManager><principalManagementService type="SsoAdminPrincipalManagementService">principalManagementService</principalManagementService><passwordPolicyService type="SsoAdminPasswordPolicyService">passwordPolicyService</passwordPolicyService>"#.to_string(),
                "GetLocalPasswordPolicy" => "<passwordLifetimeDays>90</passwordLifetimeDays>".to_string(),
                "AddAuthorizationRole" => return ("200 OK", String::new(), body("<R><returnval>7</returnval></R>")),
                "RetrievePropertiesEx" => r#"<objects><propSet><name>roleList</name><val><AuthorizationRole><roleId>-1</roleId><name>Admin</name></AuthorizationRole><AuthorizationRole><roleId>7</roleId><name>Airgap backup 1a2b3c4d</name></AuthorizationRole></val></propSet></objects>"#.to_string(),
                "Login" => {
                    let user = asked.body.contains("<userName>admin@lab</userName><password>MARKER&lt;&amp;&gt;&quot;&apos;1<")
                        || asked.body.contains("<userName>airgap-1a2b3c4d")
                        || asked.body.contains("Assertion ");
                    if !user {
                        return refuse("InvalidLogin", "");
                    }
                    return ("200 OK", "Set-Cookie: vmware_soap_session=\"abc\"; HttpOnly\r\n".into(), body("<LoginResponse><returnval><key>52-key</key><userName>admin</userName></returnval></LoginResponse>"));
                }
                _ => return ("200 OK", String::new(), body("<Done/>")),
            };
            (
                "200 OK",
                String::new(),
                body(&format!("<R><returnval>{inner}</returnval></R>")),
            )
        })
    }

    fn make(server: &Server) -> Result<Made, (String, Vec<String>)> {
        let http = server.client();
        let content = content(&http).unwrap();
        let mut made = None;
        let (outcome, ..) = act("vsphere-make", "x", |ctx| {
            let mut api = Api::open(&http, &content, "admin@lab", SECRET).unwrap();
            made = Some(
                api.make_account(ctx, "1a2b3c4d", "admin@lab", SECRET)
                    .map_err(|e| (e.why.sentence(), e.left)),
            );
            Ok(super::super::Outcome::new("", json!({})))
        });
        outcome.unwrap();
        made.unwrap()
    }

    fn methods(server: &Server) -> Vec<String> {
        server.asked().iter().map(method).collect()
    }

    #[test]
    fn vcenter_gets_an_account_with_the_privileges_in_the_manual() {
        let server = vmware(true, &[]);
        let made = make(&server).unwrap();
        assert_eq!(made.username, "airgap-1a2b3c4d@vsphere.local");
        assert_eq!(made.expires, Some(90));
        assert_eq!(made.password.len(), 20);
        let all = server.asked();
        let one = |name: &str| all.iter().find(|a| method(a) == name).unwrap();
        let role = &one("AddAuthorizationRole").body;
        let privileges: Vec<_> = role
            .split("<privIds>")
            .skip(1)
            .map(|p| p.split('<').next().unwrap())
            .collect();
        assert_eq!(privileges, [&PRIVILEGES[..], &RESTORE[..]].concat());
        let manual = include_str!("../../../docs/INVENTORY.md");
        for privilege in privileges {
            assert!(
                manual.contains(privilege),
                "{privilege} is not in the manual"
            );
        }
        let permission = &one("SetEntityPermissions").body;
        assert!(permission.contains(r"<principal>vsphere.local\airgap-1a2b3c4d</principal>"));
        assert!(permission.contains("<roleId>7</roleId><propagate>true</propagate>"));
        // Each service at its own path, whatever host vCenter names.
        assert_eq!(
            one("RequestSecurityToken").line,
            "POST /sts/STSService/vsphere.local"
        );
        assert_eq!(
            one("CreateLocalPersonUser").line,
            "POST /sso-adminserver/sdk/vsphere.local"
        );
        // The signed token is passed on byte for byte.
        let signed = all.iter().any(|a| a.body.contains(r#"<saml2:Assertion xmlns:saml2="urn:oasis:names:tc:SAML:2.0:assertion" ID="_1"><saml2:Issuer>a &amp; b</saml2:Issuer></saml2:Assertion>"#));
        assert!(signed);
        assert!(
            one("CreateLocalPersonUser")
                .head
                .contains("Cookie: vmware_soap_session")
        );
        // Every session that was opened is closed.
        let count = |name: &str| methods(&server).iter().filter(|m| *m == name).count();
        assert_eq!(count("Login"), count("Logout"));
    }

    #[test]
    fn esxi_gets_a_local_account() {
        let server = vmware(false, &[]);
        let made = make(&server).unwrap();
        assert_eq!(
            (made.username.as_str(), made.expires),
            ("airgap-1a2b3c4d", None)
        );
        let asked = methods(&server);
        assert!(
            asked.contains(&"CreateUser".into()) && !asked.contains(&"RequestSecurityToken".into())
        );
    }

    /// A half-made account would stay on vCenter with nobody knowing.
    #[test]
    fn a_step_that_fails_takes_back_the_ones_before_it() {
        let server = vmware(true, &["SetEntityPermissions"]);
        let e = make(&server).err().unwrap();
        assert_eq!(
            e.0,
            "The login lacks the privilege Authorization.ModifyRoles."
        );
        assert!(e.1.is_empty(), "{:?}", e.1);
        let asked = methods(&server);
        let at = |name: &str| asked.iter().position(|m| m == name);
        assert!(at("RemoveAuthorizationRole") > at("SetEntityPermissions"));
        assert!(at("DeleteLocalPrincipal") > at("SetEntityPermissions"));
        let role = server
            .asked()
            .into_iter()
            .find(|a| method(a) == "RemoveAuthorizationRole");
        assert!(role.unwrap().body.contains("<roleId>7</roleId>"));
    }

    #[test]
    fn what_cannot_be_removed_is_named() {
        let left = |refused| {
            let server = vmware(true, refused);
            let http = server.client();
            let content = content(&http).unwrap();
            let mut api = Api::open(&http, &content, "admin@lab", SECRET).unwrap();
            api.remove_account("1a2b3c4d", "admin@lab", SECRET)
        };
        assert!(left(&[]).is_empty());
        assert_eq!(
            left(&["DeleteLocalPrincipal"]),
            ["the user airgap-1a2b3c4d"]
        );
        assert_eq!(
            left(&["RemoveAuthorizationRole"]),
            ["the role \"Airgap backup 1a2b3c4d\""]
        );
        // One step that cannot be done does not stop the next.
        assert_eq!(
            left(&["RequestSecurityToken"]),
            ["the user airgap-1a2b3c4d"]
        );
        assert_eq!(
            left(&["RetrievePropertiesEx"]),
            ["the role \"Airgap backup 1a2b3c4d\""]
        );
        // A login that may not even begin has nothing to take back.
        let server = vmware(true, &["CreateLocalPersonUser", "DeleteLocalPrincipal"]);
        assert!(make(&server).err().unwrap().1.is_empty());
        let server = vmware(true, &["SetEntityPermissions", "DeleteLocalPrincipal"]);
        let e = make(&server).err().unwrap();
        assert_eq!(e.1, ["the user airgap-1a2b3c4d"]);
    }

    #[test]
    fn vmware_says_whether_a_login_is_an_administrator() {
        for vcenter in [true, false] {
            let says = |refused| {
                let server = vmware(vcenter, refused);
                let http = server.client();
                let content = content(&http).unwrap();
                let mut api = Api::open(&http, &content, "admin@lab", SECRET).unwrap();
                api.is_administrator().ok()
            };
            assert_eq!(says(&[]), Some(true));
            assert_eq!(says(&["limited"]), Some(false));
            assert_eq!(says(&["blind"]), Some(false));
            // Refused for another reason, which says nothing about the login.
            assert_eq!(says(&["HasPrivilegeOnEntities"]), None);
        }
    }

    #[test]
    fn a_wrong_password_says_so_and_repeats_nothing_from_the_server() {
        let server = vmware(true, &[]);
        let http = server.client();
        let content = content(&http).unwrap();
        let e = Api::open(&http, &content, "admin@lab", "wrong")
            .err()
            .unwrap();
        assert!(e.sentence().contains("wrong") && e.sentence().contains("vsphere.local"));
        assert!(!format!("{e:?}").contains("MARKER"));
    }

    #[test]
    fn made_passwords_pass_the_default_rules() {
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..200 {
            let p = new_password().unwrap();
            let inside = &p[1..19];
            assert_eq!(p.len(), 20);
            assert!(inside.chars().any(|c| c.is_ascii_uppercase()));
            assert!(inside.chars().any(|c| c.is_ascii_digit()));
            assert!(inside.chars().any(|c| c.is_ascii_punctuation()));
            assert!(p.as_bytes().windows(2).all(|w| w[0] != w[1]));
            assert!(seen.insert(p.to_string()));
        }
    }

    #[test]
    fn a_service_address_gives_only_its_path() {
        assert_eq!(
            path_of("https://x.example/sts/STSService/lab.local").unwrap(),
            "/sts/STSService/lab.local"
        );
        for bad in [
            "",
            "https://x.example",
            "https://x/a b",
            "https://x/a\r\nHost: y",
            "https://x/a?b",
        ] {
            assert_eq!(path_of(bad), None, "{bad}");
        }
    }
}
