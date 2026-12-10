//! Work Locally's calls to let.ai: the laptop's key for code registered
//! (`POST /git/key`), a password for one git command (`POST /git/password`),
//! and what let.ai holds for this laptop (`GET /git/status`).
//!
//! Each call goes to the gateway `hx connect` saved, with its device token,
//! and carries `x-hx-git-signature`: base64url of the DER signature, by the
//! laptop's key, over SHA-256 of the exact bytes of the body sent.
//!
//! What `hx git setup` keeps on the disk is no secret: the key's id at
//! let.ai, the chip, the door's address and the gateway it registered with
//! (`~/.let/hx/git.json`; `git.local.json` for a local stack). A password is
//! never written anywhere.

use std::fs;
use std::path::PathBuf;

use crate::config::{read_config, read_local_config};
use crate::crypto::{base64url, random_bytes};
use crate::home::hx_dir;
use crate::json::{obj, Json};
use crate::laptop_key::LaptopKey;
use crate::net::{assert_secure_fetch_url, is_secure_fetch_url, request, NetError, Response};

/// The door git reaches customers' code through.
pub const DOOR: &str = "https://git.let.ai";

pub const SIGNATURE_HEADER: &str = "x-hx-git-signature";

/// git waits on a password request; a stuck one ends in half a minute.
const TIMEOUT_MS: u64 = 30_000;

// ── The lane ────────────────────────────────────────────────────────────────

/// The gateway and device token of one connection: `config.json`, or
/// `config.local.json` for a local stack (`--local`).
pub struct Lane {
    pub gateway: String,
    pub token: String,
    pub local: bool,
}

impl Lane {
    /// The connection `hx connect` (or `hx connect --local`) saved.
    pub fn read(local: bool) -> Result<Lane, String> {
        let name = crate::bin_name();
        let cfg = if local { read_local_config() } else { read_config() };
        match cfg {
            Some(c) if c.access_token.is_some() && !c.gateway_base_url.is_empty() => {
                Ok(Lane { gateway: c.gateway_base_url.clone(), token: c.access_token.clone().unwrap_or_default(), local })
            }
            _ if local => Err(format!("this laptop is not connected to a local stack. Run `{} connect --local` first.", name)),
            _ => Err(format!("this laptop is not connected to let.ai. Run `{} connect` first.", name)),
        }
    }
}

// ── What setup keeps ────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    pub key_id: String,
    pub chip: String,
    pub door: String,
    pub gateway: String,
}

pub fn saved_path(local: bool) -> PathBuf {
    hx_dir().join(if local { "git.local.json" } else { "git.json" })
}

pub fn read_saved(local: bool) -> Option<Saved> {
    let raw = fs::read_to_string(saved_path(local)).ok()?;
    let v = Json::parse(&raw).ok()?;
    Some(Saved {
        key_id: v.get_string("keyId").filter(|s| !s.is_empty())?,
        chip: v.get_string("chip").unwrap_or_default(),
        door: v.get_string("door").filter(|s| !s.is_empty())?,
        gateway: v.get_string("gateway").unwrap_or_default(),
    })
}

pub fn write_saved(local: bool, saved: &Saved) -> Result<(), String> {
    fs::create_dir_all(hx_dir()).map_err(|e| crate::fsutil::node_error(&e, "mkdir", hx_dir()))?;
    let body = obj(vec![
        ("keyId", Json::str(&saved.key_id)),
        ("chip", Json::str(&saved.chip)),
        ("door", Json::str(&saved.door)),
        ("gateway", Json::str(&saved.gateway)),
    ]);
    crate::fsutil::write_atomic_0600_node(&saved_path(local), body.stringify_pretty().as_bytes())
}

/// True when there was a file to remove.
pub fn remove_saved(local: bool) -> bool {
    fs::remove_file(saved_path(local)).is_ok()
}

// ── The door's address ──────────────────────────────────────────────────────

/// `scheme://host[:port]` of a door address, lowercased, without a trailing
/// slash; None for anything else, or for http to a host that is not this
/// machine.
pub fn door_origin(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return None;
    }
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', ' ']) {
        return None;
    }
    let origin = format!("{}://{}", scheme, rest.to_ascii_lowercase());
    if !is_secure_fetch_url(&origin) {
        return None;
    }
    Some(origin)
}

// ── Signed calls ────────────────────────────────────────────────────────────

/// The time let.ai compares with its clock, to the second.
pub fn iso_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// 16 random bytes, base64url.
pub fn nonce() -> String {
    base64url(&random_bytes(16))
}

/// A call to let.ai that brought no answer hx can use: what to tell the
/// person, in one line, and whether the same call a moment later may bring
/// one, because let.ai could not be reached or answered 5xx.
#[derive(Debug, PartialEq)]
pub struct CallError {
    pub message: String,
    pub transient: bool,
}

impl CallError {
    fn lasting(message: String) -> CallError {
        CallError { message, transient: false }
    }
}

impl From<CallError> for String {
    fn from(e: CallError) -> String {
        e.message
    }
}

/// One call signed by the laptop's key over exactly the bytes it sends.
fn signed_call(lane: &Lane, key: &dyn LaptopKey, label: &str, method: &str, path: &str, body: &[u8]) -> Result<Response, CallError> {
    assert_secure_fetch_url(&lane.gateway, label).map_err(|e| CallError::lasting(e.message()))?;
    let signature = key.sign(body).map_err(CallError::lasting)?;
    let mut headers: Vec<(&str, String)> = vec![("authorization", format!("Bearer {}", lane.token)), (SIGNATURE_HEADER, base64url(&signature))];
    let sent: Option<&[u8]> = if method == "GET" {
        None
    } else {
        headers.push(("content-type", "application/json".to_string()));
        Some(body)
    };
    request(label, method, &format!("{}{}", lane.gateway, path), &headers, sent, TIMEOUT_MS).map_err(|e| CallError { message: unreachable(&e), transient: true })
}

fn unreachable(e: &NetError) -> String {
    format!("could not reach let.ai: {}", e.message())
}

/// let.ai's own sentence in a refusal: `message`, else `error` (the
/// workbench api's name for it), when it reads as a sentence for a person. A
/// bare code (`invalid or revoked token`) or a parser's text is not one.
fn said_sentence(res: &Response) -> Option<String> {
    let body = Json::parse(&res.text()).ok()?;
    ["message", "error"].iter().filter_map(|k| body.get_string(k)).map(|m| one_line(&m)).find(|m| m.len() > 1 && m.ends_with('.'))
}

/// The error a non-2xx answer stands for, in one line.
fn refusal(res: &Response) -> String {
    let name = crate::bin_name();
    if let Some(words) = said_sentence(res) {
        return words;
    }
    match res.status {
        401 | 403 => format!("let.ai no longer knows this laptop's connection. Run `{} connect`, then `{} git setup`.", name, name),
        404 => "this let.ai does not offer Work Locally yet.".to_string(),
        _ if res.status_text.is_empty() => format!("let.ai answered {}.", res.status),
        _ => format!("let.ai answered {} {}.", res.status, res.status_text),
    }
}

/// A message from let.ai as one line on a terminal: no control characters.
pub fn one_line(text: &str) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The JSON of a 2xx answer. A 5xx is let.ai failing for a moment (a
/// restart, the proxy in front of it), so the call may be made again; a 4xx
/// is let.ai's answer.
fn answer_json(res: &Response) -> Result<Json, CallError> {
    if !res.ok() {
        return Err(CallError { message: refusal(res), transient: (500..600).contains(&res.status) });
    }
    Json::parse(&res.text()).map_err(|_| CallError::lasting("let.ai's answer is not JSON.".to_string()))
}

fn laptop_value(facts_json: &str) -> Result<Json, String> {
    Json::parse(facts_json).map_err(|_| "hx could not describe this laptop.".to_string())
}

// ── POST /git/key ───────────────────────────────────────────────────────────

/// What let.ai answers when it takes the key: its id, and the name and
/// no-reply address commits made in a clone from the door carry.
#[derive(Debug, PartialEq)]
pub struct Registered {
    pub key_id: String,
    pub name: String,
    pub email: String,
}

/// The request body of `POST /git/key`; the new key signs it.
pub fn key_body(key: &dyn LaptopKey, facts_json: &str) -> Result<String, String> {
    let der = key.public_key_der()?;
    Ok(obj(vec![("publicKey", Json::str(&base64url(&der))), ("chip", Json::str(key.chip())), ("laptop", laptop_value(facts_json)?)]).stringify())
}

pub fn register_key(lane: &Lane, key: &dyn LaptopKey, facts_json: &str) -> Result<Registered, String> {
    let body = key_body(key, facts_json)?;
    let res = signed_call(lane, key, "git key", "POST", "/git/key", body.as_bytes())?;
    let answer = answer_json(&res)?;
    let key_id = answer.get_string("keyId").filter(|s| !s.is_empty()).ok_or("let.ai did not say which key it took.")?;
    let identity = answer.get("identity");
    let pick = |k: &str| identity.and_then(|i| i.get_string(k)).map(|s| one_line(&s)).filter(|s| !s.is_empty());
    let name = pick("name").ok_or("let.ai did not say whose name commits carry.")?;
    let email = pick("email").ok_or("let.ai did not say which address commits carry.")?;
    Ok(Registered { key_id, name, email })
}

// ── POST /git/key/remove ────────────────────────────────────────────────────

/// What `POST /git/key/remove` came to.
#[derive(Debug, PartialEq)]
pub enum KeyRemoved {
    /// let.ai revoked the key and ended its Allows.
    Revoked,
    /// let.ai holds no such key for this laptop's connection, so nothing was
    /// left to revoke there: its own sentence.
    NotHeld(String),
}

/// `POST /git/key/remove`: let.ai revokes the key and ends its Allows. It
/// carries the device's bearer alone, with no signature, since the key may
/// already be gone. A 404 with let.ai's own sentence says it holds no such
/// key for this connection; a 404 without one is a let.ai with no such
/// route. Err is one sentence on why let.ai was not told.
pub fn remove_key(lane: &Lane, key_id: &str) -> Result<KeyRemoved, String> {
    assert_secure_fetch_url(&lane.gateway, "git key remove").map_err(|e| e.message())?;
    let body = obj(vec![("keyId", Json::str(key_id))]).stringify();
    let headers: Vec<(&str, String)> = vec![("authorization", format!("Bearer {}", lane.token)), ("content-type", "application/json".to_string())];
    let res = request("git key remove", "POST", &format!("{}/git/key/remove", lane.gateway), &headers, Some(body.as_bytes()), TIMEOUT_MS)
        .map_err(|_| "let.ai did not answer.".to_string())?;
    if !res.ok() {
        return match said_sentence(&res) {
            Some(words) if res.status == 404 => Ok(KeyRemoved::NotHeld(words)),
            Some(words) => Err(format!("let.ai answered: {}", words)),
            None if res.status == 401 || res.status == 403 => Err("let.ai no longer knows this laptop's connection.".to_string()),
            None if res.status == 404 => Err("This let.ai cannot revoke a key yet.".to_string()),
            None => Err(format!("let.ai answered {}.", res.status)),
        };
    }
    match Json::parse(&res.text()).ok().and_then(|b| b.get("revoked").and_then(|v| v.as_bool())) {
        Some(true) => Ok(KeyRemoved::Revoked),
        _ => Err("let.ai did not say it revoked the key.".to_string()),
    }
}

// ── POST /git/password ──────────────────────────────────────────────────────

#[derive(Debug, PartialEq)]
pub enum PasswordAnswer {
    /// A password for this repository, good until `expires_at`.
    Ok { username: String, password: String, expires_at: String },
    /// A person has to press Allow on `url` first; ask again every `poll_ms`
    /// until `wait_until`.
    Allow { url: String, code: String, poll_ms: u64, wait_until: String },
    /// No: `message` says why, and what to fix.
    Refused { message: String },
}

/// The request body of `POST /git/password`, with a fresh time and nonce.
pub fn password_body(key_id: &str, path: &str, time: &str, nonce: &str, facts_json: &str) -> Result<String, String> {
    Ok(obj(vec![
        ("keyId", Json::str(key_id)),
        ("path", Json::str(path)),
        ("time", Json::str(time)),
        ("nonce", Json::str(nonce)),
        ("laptop", laptop_value(facts_json)?),
    ])
    .stringify())
}

/// One ask for a password. An Err says whether the same ask a moment later
/// may be answered (`CallError::transient`).
pub fn ask_password(lane: &Lane, key: &dyn LaptopKey, key_id: &str, path: &str, facts_json: &str) -> Result<PasswordAnswer, CallError> {
    let body = password_body(key_id, path, &iso_now(), &nonce(), facts_json).map_err(CallError::lasting)?;
    let res = signed_call(lane, key, "git password", "POST", "/git/password", body.as_bytes())?;
    parse_password_answer(&answer_json(&res)?).map_err(CallError::lasting)
}

pub fn parse_password_answer(answer: &Json) -> Result<PasswordAnswer, String> {
    let text = |k: &str| answer.get_string(k).unwrap_or_default();
    match answer.get_string("state").as_deref() {
        Some("ok") => Ok(PasswordAnswer::Ok { username: text("username"), password: text("password"), expires_at: text("expiresAt") }),
        Some("allow") => Ok(PasswordAnswer::Allow {
            url: text("url"),
            code: one_line(&text("code")),
            poll_ms: answer.get_f64("pollMs").filter(|v| v.is_finite() && *v > 0.0).map(|v| v as u64).unwrap_or(1500),
            wait_until: text("waitUntil"),
        }),
        Some("refused") => {
            let message = one_line(&text("message"));
            Ok(PasswordAnswer::Refused { message: if message.is_empty() { "let.ai refused this laptop a password.".to_string() } else { message } })
        }
        _ => Err(format!("let.ai answered in a way this {} does not understand. Run `{} update`.", crate::bin_name(), crate::bin_name())),
    }
}

// ── GET /git/status ─────────────────────────────────────────────────────────

#[derive(Debug)]
pub struct StatusKey {
    pub key_id: String,
    pub chip: String,
}

#[derive(Debug, PartialEq)]
pub struct StatusAllow {
    pub path: String,
    pub until: String,
}

#[derive(Debug)]
pub struct Status {
    pub keys: Vec<StatusKey>,
    pub allows: Vec<StatusAllow>,
}

pub fn read_status(lane: &Lane, key: &dyn LaptopKey) -> Result<Status, String> {
    let res = signed_call(lane, key, "git status", "GET", "/git/status", b"")?;
    Ok(parse_status(&answer_json(&res)?))
}

pub fn parse_status(answer: &Json) -> Status {
    let list = |k: &str| answer.get(k).and_then(|v| v.as_arr()).cloned().unwrap_or_default();
    let keys = list("keys")
        .iter()
        .map(|k| StatusKey { key_id: k.get_string("keyId").unwrap_or_default(), chip: k.get_string("chip").unwrap_or_default() })
        .collect();
    let allows = list("allows").iter().map(|a| StatusAllow { path: one_line(&a.get_string("path").unwrap_or_default()), until: a.get_string("until").unwrap_or_default() }).collect();
    Status { keys, allows }
}

/// A let.ai for tests, on a thread of its own: it checks every request's
/// device token and signature, records it, and answers what the test says.
#[cfg(test)]
pub mod stand_in {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::{Arc, Mutex};

    use crate::json::Json;
    use crate::laptop_key::test_key::verifies;
    use crate::laptop_key::P256_SPKI_PREFIX;

    pub struct Seen {
        pub method: String,
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
        /// The signature holds over the body's exact bytes: by the key in the
        /// body (`publicKey`, as `POST /git/key` sends it), else by the test's key.
        pub signed: bool,
    }

    impl Seen {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
        }

        pub fn json(&self) -> Json {
            Json::parse(&String::from_utf8_lossy(&self.body)).unwrap_or(Json::Null)
        }
    }

    pub struct LetAi {
        pub url: String,
        pub seen: Arc<Mutex<Vec<Seen>>>,
    }

    fn read_request(stream: &TcpStream) -> Option<(String, String, Vec<(String, String)>, Vec<u8>)> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = Vec::new();
        let mut length = 0usize;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).ok()? == 0 {
                return None;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
                if k == "content-length" {
                    length = v.parse().unwrap_or(0);
                }
                headers.push((k, v));
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).ok()?;
        Some((method, path, headers, body))
    }

    fn signed(headers: &[(String, String)], body: &[u8], point: Option<&[u8]>) -> bool {
        let sig = match headers.iter().find(|(k, _)| k == super::SIGNATURE_HEADER).and_then(|(_, v)| crate::crypto::base64_decode(v)) {
            Some(s) => s,
            None => return false,
        };
        let in_body = Json::parse(&String::from_utf8_lossy(body)).ok().and_then(|b| b.get_string("publicKey")).and_then(|k| crate::crypto::base64_decode(&k));
        let key = match &in_body {
            Some(der) if der.len() == 91 && der[..26] == P256_SPKI_PREFIX => der[26..].to_vec(),
            Some(_) => return false,
            None => match point {
                Some(p) => p.to_vec(),
                None => return false,
            },
        };
        verifies(&key, body, &sig)
    }

    /// Start one. `point` is the test key's public point, for requests that
    /// carry no key of their own; `answer` gets each request and how many came
    /// before it, and returns the status and the JSON body to send. Status 0
    /// closes the connection with no answer, as a network that drops does.
    pub fn start<F>(token: &str, point: Option<Vec<u8>>, answer: F) -> LetAi
    where
        F: Fn(&Seen, usize) -> (u16, String) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://127.0.0.1:{}", listener.local_addr().expect("addr").port());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let bearer = format!("Bearer {}", token);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = match stream {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let (method, path, headers, body) = match read_request(&stream) {
                    Some(r) => r,
                    None => continue,
                };
                let ok = signed(&headers, &body, point.as_deref());
                let request = Seen { method, path, headers, body, signed: ok };
                let (status, reply) = if request.header("authorization") != Some(bearer.as_str()) {
                    (401, "{\"error\":\"unauthorized\"}".to_string())
                } else {
                    let before = record.lock().unwrap().len();
                    answer(&request, before)
                };
                record.lock().unwrap().push(request);
                if status == 0 {
                    continue;
                }
                let head = format!("HTTP/1.1 {} Answer\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", status, reply.len());
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
        LetAi { url, seen }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_door_is_an_origin_over_https_or_over_http_to_this_machine() {
        assert_eq!(door_origin("https://git.let.ai").as_deref(), Some("https://git.let.ai"));
        assert_eq!(door_origin("https://Git.Let.AI/").as_deref(), Some("https://git.let.ai"));
        assert_eq!(door_origin("http://localhost:8787").as_deref(), Some("http://localhost:8787"));
        assert_eq!(door_origin("http://127.0.0.1:8787/").as_deref(), Some("http://127.0.0.1:8787"));
        assert_eq!(door_origin("http://git.let.ai"), None, "cleartext only to this machine");
        assert_eq!(door_origin("https://git.let.ai/partners"), None, "an origin, not a path");
        assert_eq!(door_origin("https://user@git.let.ai"), None);
        assert_eq!(door_origin("git.let.ai"), None);
        assert_eq!(door_origin("ssh://git.let.ai"), None);
    }

    #[test]
    fn a_password_request_carries_the_interface_fields_in_order() {
        let body = password_body("k1", "partners/acme/widgets", "2026-12-10T08:05:00Z", "AAAAAAAAAAAAAAAAAAAAAA", "{\"name\":\"x\",\"os\":\"linux\"}").unwrap();
        assert_eq!(body, "{\"keyId\":\"k1\",\"path\":\"partners/acme/widgets\",\"time\":\"2026-12-10T08:05:00Z\",\"nonce\":\"AAAAAAAAAAAAAAAAAAAAAA\",\"laptop\":{\"name\":\"x\",\"os\":\"linux\"}}");
    }

    #[test]
    fn a_nonce_is_sixteen_random_bytes_in_base64url() {
        let a = nonce();
        assert_eq!(a.len(), 22);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(a, nonce());
    }

    #[test]
    fn the_time_is_utc_to_the_second() {
        let t = iso_now();
        assert_eq!(t.len(), 20);
        assert!(t.ends_with('Z'));
        assert!(chrono::DateTime::parse_from_rfc3339(&t).is_ok());
    }

    #[test]
    fn the_three_password_answers_are_read() {
        let ok = Json::parse("{\"state\":\"ok\",\"username\":\"ada@example.com\",\"password\":\"wlp1_x.y\",\"expiresAt\":\"2026-12-10T08:10:00Z\"}").unwrap();
        assert_eq!(
            parse_password_answer(&ok).unwrap(),
            PasswordAnswer::Ok { username: "ada@example.com".into(), password: "wlp1_x.y".into(), expires_at: "2026-12-10T08:10:00Z".into() }
        );
        let allow = Json::parse("{\"state\":\"allow\",\"url\":\"https://example.com/a\",\"code\":\"WDJB-MJHT\",\"pollMs\":1500,\"waitUntil\":\"2026-12-10T08:15:00Z\"}").unwrap();
        assert_eq!(
            parse_password_answer(&allow).unwrap(),
            PasswordAnswer::Allow { url: "https://example.com/a".into(), code: "WDJB-MJHT".into(), poll_ms: 1500, wait_until: "2026-12-10T08:15:00Z".into() }
        );
        let refused = Json::parse("{\"state\":\"refused\",\"message\":\"This laptop's disk is not encrypted.\\nTurn on FileVault.\"}").unwrap();
        assert_eq!(parse_password_answer(&refused).unwrap(), PasswordAnswer::Refused { message: "This laptop's disk is not encrypted. Turn on FileVault.".into() });
        assert!(parse_password_answer(&Json::parse("{\"state\":\"later\"}").unwrap()).is_err());
    }

    #[test]
    fn a_status_lists_keys_and_allows() {
        let answer = Json::parse(
            "{\"keys\":[{\"keyId\":\"k1\",\"chip\":\"tpm2\",\"laptop\":{\"os\":\"linux\"}}],\"allows\":[{\"path\":\"partners/acme/widgets\",\"until\":\"2026-12-10T20:05:00Z\"}]}",
        )
        .unwrap();
        let status = parse_status(&answer);
        assert_eq!(status.keys.len(), 1);
        assert_eq!(status.keys[0].key_id, "k1");
        assert_eq!(status.keys[0].chip, "tpm2");
        assert_eq!(status.allows, vec![StatusAllow { path: "partners/acme/widgets".into(), until: "2026-12-10T20:05:00Z".into() }]);
        let empty = parse_status(&Json::parse("{}").unwrap());
        assert!(empty.keys.is_empty() && empty.allows.is_empty());
    }

    fn answer(status: u16, body: &str) -> Response {
        Response { status, status_text: String::new(), headers: Vec::new(), body: body.as_bytes().to_vec() }
    }

    #[test]
    fn a_refusal_says_let_ais_sentence_or_what_its_status_means() {
        // The device bearer's own codes: the connection ended.
        assert_eq!(refusal(&answer(401, "{\"error\":\"invalid or revoked token\"}")), "let.ai no longer knows this laptop's connection. Run `hx connect`, then `hx git setup`.");
        // A sentence for a person, as `error` or as `message`.
        assert_eq!(refusal(&answer(401, "{\"error\":\"The request is not signed by this laptop's key for code.\"}")), "The request is not signed by this laptop's key for code.");
        assert_eq!(
            refusal(&answer(503, "{\"error\":\"let.ai could not read your account just now. Run hx git setup again.\",\"code\":\"identity_unavailable\"}")),
            "let.ai could not read your account just now. Run hx git setup again."
        );
        assert_eq!(refusal(&answer(409, "{\"message\":\"This key is already another laptop's key for code.\"}")), "This key is already another laptop's key for code.");
        // A route this let.ai does not have, as its web framework answers it.
        assert_eq!(refusal(&answer(404, "{\"message\":\"Route POST:/api/hx-gateway/git/key not found\",\"error\":\"Not Found\",\"statusCode\":404}")), "this let.ai does not offer Work Locally yet.");
        // A parser's text is no sentence.
        assert_eq!(refusal(&answer(400, "{\"error\":\"[{\\\"code\\\":\\\"too_small\\\"}]\"}")), "let.ai answered 400.");
        assert_eq!(refusal(&answer(502, "<html>bad gateway</html>")), "let.ai answered 502.");
    }

    #[test]
    fn a_5xx_is_worth_asking_again_and_a_4xx_is_let_ais_answer() {
        // let.ai failing for a moment: in the words a refusal says, and worth asking again.
        assert_eq!(answer_json(&answer(500, "{}")).unwrap_err(), CallError { message: "let.ai answered 500.".into(), transient: true });
        assert_eq!(
            answer_json(&answer(503, "{\"error\":\"let.ai could not read your account just now. Run hx git setup again.\"}")).unwrap_err(),
            CallError { message: "let.ai could not read your account just now. Run hx git setup again.".into(), transient: true }
        );
        assert!(answer_json(&answer(502, "<html>bad gateway</html>")).unwrap_err().transient);
        // A 4xx is let.ai's answer, and so is a 2xx hx cannot read.
        assert!(!answer_json(&answer(401, "{\"error\":\"invalid or revoked token\"}")).unwrap_err().transient);
        assert!(!answer_json(&answer(404, "{}")).unwrap_err().transient);
        assert_eq!(answer_json(&answer(200, "<html>")).unwrap_err(), CallError { message: "let.ai's answer is not JSON.".into(), transient: false });
    }

    #[test]
    fn an_ask_that_reaches_no_let_ai_is_worth_asking_again() {
        let key = crate::laptop_key::test_key::TestKey::generate();
        // A port nothing listens on.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
        };
        let lane = Lane { gateway: closed, token: "t".into(), local: false };
        let e = ask_password(&lane, &key, "k1", "partners/acme/widgets", "{\"os\":\"linux\"}").unwrap_err();
        assert!(e.transient && e.message.starts_with("could not reach let.ai: "), "{:?}", e);
        // A gateway hx will not call (plain http to another machine) fails the same way every time.
        let lane = Lane { gateway: "http://git.example.com".into(), token: "t".into(), local: false };
        assert!(!ask_password(&lane, &key, "k1", "partners/acme/widgets", "{\"os\":\"linux\"}").unwrap_err().transient);
    }

    #[test]
    fn a_message_from_let_ai_is_one_line() {
        assert_eq!(one_line("a\nb\r\n c\u{1b}[31m"), "a b c [31m");
    }
}
