//! Proxmox VE's own interface: signing in, making and removing Airgap's limited access, and
//! reading what is there.
use super::{Res, https};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(crate) const PORT: u16 = 8006;
/// Seeing machines, nodes and storage. None of these can change anything.
pub(super) const PRIVILEGES: &str = "VM.Audit,Sys.Audit,Datastore.Audit";
/// Reading every machine's settings may take this long, then the rest is left for next time.
const SETTINGS: Duration = Duration::from_secs(60);

enum Auth {
    None,
    Ticket {
        cookie: Zeroizing<String>,
        csrf: Zeroizing<String>,
    },
    Token(Zeroizing<String>),
}

pub(crate) struct Api {
    http: https::Client,
    auth: Auth,
}

/// Why Proxmox refused, with its status and the privilege it missed, if it named one.
#[derive(Debug)]
pub(crate) struct Refused {
    pub status: u16,
    pub privilege: Option<String>,
    text: String,
}

impl From<String> for Refused {
    fn from(text: String) -> Self {
        Self {
            status: 0,
            privilege: None,
            text,
        }
    }
}

impl Refused {
    pub(crate) fn sentence(&self) -> String {
        match (self.status, &self.privilege) {
            (0, _) => self.text.clone(),
            (_, Some(p)) => format!("The login lacks the privilege {p}."),
            (401, None) => "Proxmox did not accept the login.".into(),
            (403, None) => "The login is not allowed to do that.".into(),
            (status, None) => format!("Proxmox answered with an error ({status})."),
        }
    }
}

impl From<Refused> for String {
    fn from(e: Refused) -> Self {
        e.sentence()
    }
}

type Answer<T> = Result<T, Refused>;

fn encode(value: &str, out: &mut String) {
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

/// `value` as one part of a path or form.
pub(super) fn part(value: &str) -> String {
    let mut out = String::new();
    encode(value, &mut out);
    out
}

/// `Permission check failed (/access, User.Modify)`, with one or several names.
fn missing_privilege(reason: &str) -> Option<String> {
    let names = reason
        .split_once("Permission check failed (")?
        .1
        .split_once(')')?
        .0
        .split_once(',')?
        .1
        .trim();
    let word = |b: u8| b.is_ascii_alphanumeric() || b".| ,".contains(&b);
    (!names.is_empty() && names.len() <= 120 && names.bytes().all(word))
        .then(|| names.replace('|', " or "))
}

/// The user name as Proxmox knows it. Linux users are what people mean without a realm.
pub(super) fn full_user(user: &str) -> String {
    if user.contains('@') {
        user.into()
    } else {
        format!("{user}@pam")
    }
}

pub(crate) fn user_name(tag: &str) -> String {
    format!("airgap-{tag}@pve")
}

pub(crate) fn role_name(tag: &str) -> String {
    format!("AirgapAudit-{tag}")
}

/// The token that `make_token` makes.
pub(super) fn token_id(tag: &str, entered: &str) -> String {
    format!("{entered}!airgap-{tag}")
}

/// What Airgap signs in with from now on.
#[derive(Debug)]
pub(super) struct Made {
    /// `user@realm!token`
    pub id: String,
    pub secret: Zeroizing<String>,
}

/// Why something could not be made, and what of it is still there.
pub(super) struct NotMade {
    pub why: Refused,
    pub left: Vec<String>,
}

impl Api {
    /// The start page names the product, and Proxmox's other servers use the same port.
    pub(super) fn answers(http: &https::Client) -> Res<bool> {
        let page = http.request("GET", "/", &[], b"")?;
        Ok(page.status == 200
            && String::from_utf8_lossy(&page.body).contains("Proxmox Virtual Environment"))
    }

    pub(crate) fn with_token(http: https::Client, id: &str, secret: &str) -> Self {
        let token = Zeroizing::new(format!("PVEAPIToken={id}={secret}"));
        Self {
            http,
            auth: Auth::Token(token),
        }
    }

    pub(super) fn sign_in(http: https::Client, user: &str, password: &str) -> Answer<Self> {
        let mut api = Self {
            http,
            auth: Auth::None,
        };
        let data = api
            .call(
                "POST",
                "/access/ticket",
                &[("username", user), ("password", password)],
            )
            .map_err(|e| match e.status {
                401 => Refused {
                    text: "Proxmox did not accept the user name or password. A user name can include its realm, for example root@pam.".into(),
                    status: 0,
                    privilege: None,
                },
                _ => e,
            })?;
        if data["NeedTFA"].as_u64() == Some(1) || data["NeedTFA"] == true {
            return Err("This login also asks for a second factor, which Airgap cannot give. Use a login without one.".to_string().into());
        }
        let field = |name: &str| {
            data[name]
                .as_str()
                .filter(|v| !v.is_empty() && !v.contains(char::is_whitespace))
                .map(|v| Zeroizing::new(v.to_owned()))
                .ok_or("Proxmox answered in a way Airgap does not understand.".to_string())
        };
        let ticket = field("ticket")?;
        api.auth = Auth::Ticket {
            cookie: Zeroizing::new(format!("PVEAuthCookie={}", part(&ticket))),
            csrf: field("CSRFPreventionToken")?,
        };
        Ok(api)
    }

    pub(super) fn call(&self, method: &str, path: &str, form: &[(&str, &str)]) -> Answer<Value> {
        let mut body = Zeroizing::new(String::new());
        for (name, value) in form {
            if !body.is_empty() {
                body.push('&');
            }
            encode(name, &mut body);
            body.push('=');
            encode(value, &mut body);
        }
        let mut headers = vec![("Content-Type", "application/x-www-form-urlencoded")];
        match &self.auth {
            Auth::None => {}
            Auth::Ticket { cookie, csrf } => {
                headers.push(("Cookie", cookie));
                headers.push(("CSRFPreventionToken", csrf));
            }
            Auth::Token(token) => headers.push(("Authorization", token)),
        }
        let path = format!("/api2/json{path}");
        let reply = self
            .http
            .request(method, &path, &headers, body.as_bytes())?;
        let document: Option<Value> = serde_json::from_slice(&reply.body).ok();
        if reply.status != 200 {
            let message = document
                .as_ref()
                .and_then(|d| d["message"].as_str())
                .unwrap_or_default();
            return Err(Refused {
                status: reply.status,
                privilege: missing_privilege(&reply.reason).or_else(|| missing_privilege(message)),
                text: String::new(),
            });
        }
        document.map(|mut d| d["data"].take()).ok_or_else(|| {
            "Proxmox answered in a way Airgap does not understand."
                .to_string()
                .into()
        })
    }

    pub(super) fn get(&self, path: &str) -> Answer<Value> {
        self.call("GET", path, &[])
    }

    /// Whether this login may change permissions on `/`, as an administrator may, whatever its
    /// name.
    pub(super) fn is_administrator(&self) -> Answer<bool> {
        let strange = || "Proxmox answered in a way Airgap does not understand.".to_string();
        let all = self.get("/access/permissions?path=%2F")?;
        let all = all.as_object().ok_or_else(strange)?;
        match all.get("/") {
            // The value only says whether the privilege goes for the paths below too.
            Some(held) => Ok(held
                .as_object()
                .ok_or_else(strange)?
                .contains_key("Permissions.Modify")),
            None if all.is_empty() => Ok(false),
            None => Err(strange().into()),
        }
    }

    /// Makes a user that can only look, with a token to sign in with. A step that fails takes
    /// back the ones before it.
    pub(super) fn make_user(&self, tag: &str) -> Result<Made, NotMade> {
        let role = role_name(tag);
        let role = [("roleid", role.as_str()), ("privs", PRIVILEGES)];
        let begun = self.call("POST", "/access/roles", &role);
        // Refused at the first step, so there is nothing to take back.
        let refused = begun.as_ref().is_err_and(|why| why.status != 0);
        begun.and_then(|_| self.user(tag)).map_err(|why| NotMade {
            why,
            left: if refused {
                vec![]
            } else {
                self.remove_user(tag)
            },
        })
    }

    /// Makes a token that can do what the login `entered` can, whose password is not kept. Its
    /// name is `token_id`.
    pub(super) fn make_token(&self, tag: &str, entered: &str) -> Result<Made, NotMade> {
        let id = token_id(tag, entered);
        let path = format!("/access/users/{}/token/airgap-{tag}", part(entered));
        let made = self
            .call("POST", &path, &[("privsep", "0")])
            .and_then(|data| token_value(&data));
        match made {
            Ok(secret) => Ok(Made { id, secret }),
            // It may be there although its reply did not arrive or makes no sense.
            Err(why) => Err(NotMade {
                left: if self.remove_token(&id) {
                    vec![]
                } else {
                    vec![format!("the token {id}")]
                },
                why,
            }),
        }
    }

    fn user(&self, tag: &str) -> Answer<Made> {
        let (user, role) = (user_name(tag), role_name(tag));
        self.call(
            "POST",
            "/access/users",
            &[
                ("userid", &user),
                ("comment", "Made by Airgap Backup to see virtual machines"),
            ],
        )?;
        self.call(
            "PUT",
            "/access/acl",
            &[
                ("path", "/"),
                ("roles", &role),
                ("users", &user),
                ("propagate", "1"),
            ],
        )?;
        let path = format!("/access/users/{}/token/airgap", part(&user));
        let data = self.call("POST", &path, &[("privsep", "0")])?;
        Ok(Made {
            id: format!("{user}!airgap"),
            secret: token_value(&data)?,
        })
    }

    /// Takes Airgap's user and role off and names what is still there. The user's token and
    /// permissions go with it.
    pub(super) fn remove_user(&self, tag: &str) -> Vec<String> {
        let (user, role) = (user_name(tag), role_name(tag));
        let _ = self.call("DELETE", &format!("/access/users/{}", part(&user)), &[]);
        let _ = self.call("DELETE", &format!("/access/roles/{}", part(&role)), &[]);
        // Asking for the lists tells a removed one from one that could not be removed.
        let still = |path: &str, field: &str, name: &str| match self.get(path) {
            Ok(list) => list
                .as_array()
                .is_none_or(|rows| rows.iter().any(|r| r[field] == name)),
            Err(_) => true,
        };
        let mut left = Vec::new();
        if still("/access/users", "userid", &user) {
            left.push(format!("the user {user}"));
        }
        if still("/access/roles", "roleid", &role) {
            left.push(format!("the role {role}"));
        }
        left
    }

    /// Takes a token off the login it was made on. Returns whether it is gone.
    pub(super) fn remove_token(&self, id: &str) -> bool {
        let Some((user, token)) = id.split_once('!') else {
            return false;
        };
        let list = format!("/access/users/{}/token", part(user));
        let removed = self.call("DELETE", &format!("{list}/{}", part(token)), &[]);
        // One that was never made cannot be removed, and is not in the list either.
        removed.is_ok()
            || self.get(&list).is_ok_and(|all| {
                all.as_array()
                    .is_some_and(|rows| rows.iter().all(|r| r["tokenid"] != token))
            })
    }

    /// Nodes and machines, in the form the inventory reads from a Proxmox node over SSH, and
    /// the settings of each machine it could read.
    pub(crate) fn inventory(&self) -> Answer<Inventory> {
        let status = self.get("/cluster/status")?;
        let rows = |v: &Value| v.as_array().cloned().unwrap_or_default();
        let members: Vec<_> = rows(&status)
            .into_iter()
            .filter(|r| r["type"] == "node")
            .collect();
        let mut ids: Vec<_> = rows(&status)
            .iter()
            .filter_map(|r| r["cluster-id"].as_str().map(str::to_owned))
            .collect();
        ids.dedup();
        if ids.len() > 1 {
            return Err("The Proxmox nodes do not agree on their cluster."
                .to_string()
                .into());
        }
        let resources: Vec<_> = rows(&self.get("/cluster/resources")?)
            .into_iter()
            .filter(|r| ["node", "qemu", "lxc"].iter().any(|t| r["type"] == *t))
            .collect();
        let start = Instant::now();
        let mut settings = Vec::new();
        for r in &resources {
            let (Some(kind), Some(node), Some(id)) =
                (r["type"].as_str(), r["node"].as_str(), r["vmid"].as_u64())
            else {
                continue;
            };
            if start.elapsed() > SETTINGS {
                break;
            }
            let path = format!("/nodes/{}/{kind}/{id}/config", part(node));
            settings.push((format!("{kind}:{id}"), self.get(&path)));
        }
        Ok(Inventory {
            standalone: ids.is_empty() && members.len() == 1,
            document: json!({"cluster_id":ids.pop(),"members":members,"resources":resources}),
            settings,
        })
    }

    /// The node and storage that restored machines go to: one that takes the disks of both
    /// kinds of machine if there is one, with the most free space.
    pub(super) fn restore_place(&self, nodes: &[String]) -> Option<(String, String)> {
        let mut best: Option<((bool, u64), String, String)> = None;
        for node in nodes {
            let Ok(list) = self.get(&format!("/nodes/{}/storage?enabled=1", part(node))) else {
                continue;
            };
            for s in list.as_array().into_iter().flatten() {
                let content = s["content"].as_str().unwrap_or_default();
                let takes = |kind: &str| content.split(',').any(|c| c == kind);
                let (Some(name), Some(room)) = (s["storage"].as_str(), s["avail"].as_u64()) else {
                    continue;
                };
                if s["active"].as_u64() != Some(1) || !takes("images") {
                    continue;
                }
                let rank = (takes("rootdir"), room);
                if best.as_ref().is_none_or(|(b, ..)| rank > *b) {
                    best = Some((rank, node.clone(), name.into()));
                }
            }
        }
        best.map(|(_, node, storage)| (node, storage))
    }
}

fn token_value(data: &Value) -> Answer<Zeroizing<String>> {
    data["value"]
        .as_str()
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_graphic()))
        .map(|v| Zeroizing::new(v.to_owned()))
        .ok_or_else(|| {
            "Proxmox answered in a way Airgap does not understand."
                .to_string()
                .into()
        })
}

pub(crate) struct Inventory {
    pub document: Value,
    /// One node that is in no cluster, and so may have no identity to give.
    pub standalone: bool,
    /// `qemu:100` and its settings.
    pub settings: Vec<(String, Answer<Value>)>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::connect::fake::{Asked, Said, Server};

    pub(crate) const UID: &str = "abcdefghij0123456789";

    fn data(value: &Value) -> Said {
        let body = json!({"data":value}).to_string();
        ("200 OK", "Server: pve-api-daemon/3.0\r\n".into(), body)
    }

    /// Answers as a Proxmox VE server does. `refused` lists the starts of request lines that the
    /// login may not send. The login is an administrator's unless `limited` is among them, or
    /// `blind` for one without any right on `/`.
    pub(crate) fn proxmox(refused: &'static [&'static str]) -> Server {
        Server::start(move |asked: &Asked| {
            let line = asked.line.replace("/api2/json", "");
            let broken = |r: &&str| r.strip_prefix("500 ").is_some_and(|r| line.starts_with(r));
            if refused.iter().any(broken) {
                return ("500 got no worker upid", String::new(), String::new());
            }
            if refused.iter().any(|r| line.starts_with(r)) {
                return (
                    "403 Permission check failed (/access, User.Modify)",
                    String::new(),
                    "{\"data\":null}".into(),
                );
            }
            let signed = asked
                .head
                .contains("Authorization: PVEAPIToken=airgap-1a2b3c4d@pve!airgap=0d6c1f2e")
                || (asked
                    .head
                    .contains("Cookie: PVEAuthCookie=PVE%3Aroot%40pam%3A1%2B")
                    && asked.head.contains("CSRFPreventionToken: 65:abc"));
            match line.as_str() {
                "GET /" => {
                    return (
                        "200 OK",
                        String::new(),
                        "<title>pve1 - Proxmox Virtual Environment</title>".into(),
                    );
                }
                "POST /access/ticket"
                    if asked.body == "username=root%40pam&password=MARKER%26%3D%20%2B" =>
                {
                    return data(
                        &json!({"ticket":"PVE:root@pam:1+","CSRFPreventionToken":"65:abc","username":"root@pam"}),
                    );
                }
                "POST /access/ticket" if asked.body.starts_with("username=tfa") => {
                    return data(
                        &json!({"ticket":"PVE:!tfa!","CSRFPreventionToken":"65:abc","NeedTFA":1}),
                    );
                }
                _ if !signed => {
                    return ("401 authentication failure", String::new(), String::new());
                }
                _ => {}
            }
            match line.as_str() {
                "GET /access/permissions?path=%2F" if refused.contains(&"blind") => {
                    data(&json!({}))
                }
                "GET /access/permissions?path=%2F" if refused.contains(&"limited") => {
                    data(&json!({"/":{"VM.Audit":1,"User.Modify":1}}))
                }
                "GET /access/permissions?path=%2F" if refused.contains(&"strange") => {
                    data(&json!({"/vms":{"VM.Audit":1}}))
                }
                "GET /access/permissions?path=%2F" => {
                    data(&json!({"/":{"VM.Audit":1,"Permissions.Modify":0}}))
                }
                l if l.starts_with("POST /access/users/") => {
                    data(&json!({"value":"0d6c1f2e-0000-4000-8000-000000000000"}))
                }
                "GET /access/users/root%40pam/token" if refused.contains(&"DELETE") => {
                    data(&json!([{"tokenid":"airgap-1a2b3c4d"}])) // gitleaks:allow
                }
                "GET /access/users/root%40pam/token" => data(&json!([])),
                "GET /access/users" if !refused.is_empty() => {
                    data(&json!([{"userid":"root@pam"},{"userid":"airgap-1a2b3c4d@pve"}]))
                }
                "GET /access/users" => data(&json!([{"userid":"root@pam"}])),
                "GET /access/roles" => data(&json!([{"roleid":"PVEAuditor"}])),
                "GET /cluster/status" => data(
                    &json!([{"type":"node","name":"pve1","id":"node/pve1","ip":"192.0.2.1","nodeid":0,"local":1,"online":1,"level":""}]),
                ),
                "GET /cluster/resources" => data(&json!([
                    {"type":"node","node":"pve1","id":"node/pve1","status":"online","maxcpu":4,"maxmem":1},
                    {"type":"storage","node":"pve1","storage":"local"},
                    {"type":"qemu","node":"pve1","vmid":100,"name":"web","status":"running","maxcpu":2,"maxmem":1024,"maxdisk":2048,"uid":UID},
                    {"type":"qemu","node":"pve1","vmid":101,"name":"gpu","status":"stopped","maxcpu":2,"maxmem":1024,"maxdisk":2048,"uid":"bbcdefghij0123456789"},
                    {"type":"lxc","node":"pve1","vmid":102,"name":"dns","status":"running","maxcpu":1,"maxmem":1024,"maxdisk":2048,"uid":"cbcdefghij0123456789"}
                ])),
                "GET /nodes/pve1/qemu/100/config" => {
                    data(&json!({"scsi0":"local-lvm:vm-100-disk-0,size=2G","digest":"x"}))
                }
                "GET /nodes/pve1/qemu/101/config" => {
                    data(&json!({"hostpci0":"0000:01:00.0","scsi0":"local-lvm:vm-101-disk-0"}))
                }
                "GET /nodes/pve1/lxc/102/config" => {
                    data(&json!({"rootfs":"local-lvm:vm-102-disk-0,size=2G"}))
                }
                "GET /nodes/pve1/storage?enabled=1" => data(&json!([
                    {"storage":"local","content":"iso,backup","active":1,"avail":900},
                    {"storage":"big","content":"images","active":1,"avail":800},
                    {"storage":"off","content":"images,rootdir","active":0,"avail":990},
                    {"storage":"local-lvm","content":"rootdir,images","active":1,"avail":500}
                ])),
                _ => data(&Value::Null),
            }
        })
    }

    pub(crate) const PASSWORD: &str = "MARKER&= +";

    fn admin(server: &Server) -> Api {
        Api::sign_in(server.client(), "root@pam", PASSWORD).unwrap()
    }

    fn lines(server: &Server) -> Vec<String> {
        server.asked().into_iter().map(|a| a.line).collect()
    }

    #[test]
    fn airgap_gets_a_user_that_can_only_look() {
        let server = proxmox(&[]);
        let made = admin(&server).make_user("1a2b3c4d").ok().unwrap();
        assert_eq!(made.id, "airgap-1a2b3c4d@pve!airgap");
        let bodies: Vec<_> = server.asked().into_iter().map(|a| a.body).collect();
        assert!(bodies.contains(
            &"roleid=AirgapAudit-1a2b3c4d&privs=VM.Audit%2CSys.Audit%2CDatastore.Audit".into()
        ));
        assert!(bodies.contains(
            &"path=%2F&roles=AirgapAudit-1a2b3c4d&users=airgap-1a2b3c4d%40pve&propagate=1".into()
        ));
        // The password went out once, to sign in.
        assert_eq!(bodies.iter().filter(|b| b.contains("MARKER")).count(), 1);
        let api = Api::with_token(server.client(), &made.id, &made.secret);
        assert_eq!(api.get("/cluster/status").unwrap()[0]["name"], "pve1");
    }

    #[test]
    fn a_token_on_the_entered_login_is_not_its_password() {
        let server = proxmox(&[]);
        let made = admin(&server)
            .make_token("1a2b3c4d", "root@pam")
            .ok()
            .unwrap();
        assert_eq!(made.id, "root@pam!airgap-1a2b3c4d");
        assert_ne!(*made.secret, PASSWORD);
        let line = "POST /api2/json/access/users/root%40pam/token/airgap-1a2b3c4d";
        assert!(lines(&server).contains(&line.into()));
    }

    #[test]
    fn a_step_that_fails_takes_back_the_ones_before_it() {
        let server = proxmox(&["PUT /access/acl"]);
        let e = admin(&server).make_user("1a2b3c4d").err().unwrap();
        assert_eq!(
            e.why.sentence(),
            "The login lacks the privilege User.Modify."
        );
        // The list still has the user.
        assert_eq!(e.left, ["the user airgap-1a2b3c4d@pve"]);
        let lines = lines(&server);
        assert!(lines.contains(&"DELETE /api2/json/access/users/airgap-1a2b3c4d%40pve".into()));
        assert!(lines.contains(&"DELETE /api2/json/access/roles/AirgapAudit-1a2b3c4d".into()));
    }

    #[test]
    fn a_token_whose_reply_is_lost_is_taken_back_or_named() {
        let left = |refused| {
            let server = proxmox(refused);
            let made = admin(&server).make_token("1a2b3c4d", "root@pam");
            let line = "DELETE /api2/json/access/users/root%40pam/token/airgap-1a2b3c4d";
            assert!(lines(&server).contains(&line.into()));
            made.err().unwrap().left
        };
        assert!(left(&["500 POST /access/users/root"]).is_empty());
        assert_eq!(
            left(&["500 POST /access/users/root", "DELETE"]),
            ["the token root@pam!airgap-1a2b3c4d"]
        );
    }

    #[test]
    fn what_cannot_be_removed_is_named() {
        assert!(admin(&proxmox(&[])).remove_user("1a2b3c4d").is_empty());
        assert_eq!(
            admin(&proxmox(&["DELETE"])).remove_user("1a2b3c4d"),
            ["the user airgap-1a2b3c4d@pve"]
        );
        let blind = admin(&proxmox(&["GET /access"])).remove_user("1a2b3c4d");
        assert_eq!(blind.len(), 2, "{blind:?}");
    }

    #[test]
    fn proxmox_says_whether_a_login_is_an_administrator() {
        let says = |refused| admin(&proxmox(refused)).is_administrator().ok();
        assert_eq!(says(&[]), Some(true));
        assert_eq!(says(&["limited"]), Some(false));
        assert_eq!(says(&["blind"]), Some(false));
        assert_eq!(says(&["strange"]), None);
        assert_eq!(says(&["GET /access/permissions"]), None);
    }

    #[test]
    fn a_login_that_cannot_work_says_why() {
        let server = proxmox(&[]);
        let e = |user: &str, password: &str| {
            let r = Api::sign_in(server.client(), user, password);
            r.err().unwrap().sentence()
        };
        assert!(e("root@pam", "MARKER").contains("user name or password"));
        assert!(!e("root@pam", "MARKER").contains("MARKER"));
        assert!(e("tfa@pam", "x").contains("second factor"));
    }

    #[test]
    fn the_inventory_is_complete_and_says_when_a_node_stands_alone() {
        let server = proxmox(&[]);
        let read = admin(&server).inventory().unwrap();
        assert!(read.standalone);
        assert_eq!(read.document["cluster_id"], Value::Null);
        assert_eq!(read.document["resources"].as_array().unwrap().len(), 4);
        assert_eq!(read.settings.len(), 3);
    }

    #[test]
    fn restores_go_to_a_working_storage_that_takes_both_kinds() {
        let place = admin(&proxmox(&[])).restore_place(&["pve1".into()]);
        assert_eq!(place, Some(("pve1".into(), "local-lvm".into())));
    }

    #[test]
    fn a_refusal_names_only_the_privilege() {
        let p = |s: &str| missing_privilege(s);
        assert_eq!(
            p("Permission check failed (/, Sys.Audit)").as_deref(),
            Some("Sys.Audit")
        );
        assert_eq!(
            p("Permission check failed (/vms/1, VM.Audit|VM.Backup)").as_deref(),
            Some("VM.Audit or VM.Backup")
        );
        assert_eq!(p("Permission check failed (/, <b>)"), None);
        assert_eq!(p("no such user"), None);
    }
}
