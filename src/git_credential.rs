//! `hx git-credential get|store|erase`: the credential helper git runs at
//! the door. `hx git setup` names it in git's settings for the door alone,
//! with `useHttpPath`, so git says which repository it wants:
//!
//! ```text
//! protocol=https
//! host=git.let.ai
//! path=partners/acme/widgets.git
//! ```
//!
//! `get` asks let.ai for a password for that one repository, signed by the
//! laptop's key, and answers git:
//!
//! ```text
//! username=ada@example.com
//! password=wlp1_…
//! password_expiry_utc=1765353900
//! ```
//!
//! When let.ai first wants a person to press Allow, hx opens the Allow page
//! in the browser, prints its code on stderr, and asks again every `pollMs`
//! until the answer comes or `waitUntil` passes; git waits meanwhile. An ask
//! let.ai cannot answer during that wait (it answers 5xx, or cannot be
//! reached) is made again, a little later each time, until `waitUntil`; a
//! 4xx ends the wait with let.ai's words. The password lives only in git's
//! memory for that one command: hx writes it nowhere. `store` and `erase` do
//! nothing. An error is one line on stderr, which git shows, and `quit=1` on
//! stdout, so git asks nobody else for a password the door would refuse.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use crate::commands::has_flag;
use crate::laptop_facts::read_laptop_facts;
use crate::laptop_key::{open_laptop_key, LaptopKey};
use crate::work_locally::{ask_password, door_origin, read_saved, Lane, PasswordAnswer, Saved};

/// The longest hx waits for an Allow, whatever let.ai says.
const ALLOW_WAIT_CAP: Duration = Duration::from_secs(15 * 60);
const POLL_MIN_MS: u64 = 100;
const POLL_MAX_MS: u64 = 10_000;

// ── git's side of the protocol ──────────────────────────────────────────────

#[derive(Debug, Default, PartialEq)]
pub struct Request {
    pub protocol: Option<String>,
    pub host: Option<String>,
    pub path: Option<String>,
}

/// git's description: `key=value` lines, up to a blank line or the end.
/// What hx does not use (`username`, `wwwauth[]`, `capability[]`, …) is
/// skipped; a `url` stands for its parts.
pub fn parse_request(text: &str) -> Request {
    let mut r = Request::default();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            break;
        }
        let (k, v) = match line.split_once('=') {
            Some(x) => x,
            None => continue,
        };
        match k {
            "protocol" => r.protocol = Some(v.to_string()),
            "host" => r.host = Some(v.to_string()),
            "path" => r.path = Some(v.to_string()),
            "url" => {
                if let Some((scheme, rest)) = v.split_once("://") {
                    let (host, path) = match rest.find('/') {
                        Some(i) => (&rest[..i], Some(rest[i + 1..].to_string())),
                        None => (rest, None),
                    };
                    r.protocol = Some(scheme.to_string());
                    r.host = Some(host.rsplit('@').next().unwrap_or(host).to_string());
                    r.path = path.filter(|p| !p.is_empty());
                }
            }
            _ => {}
        }
    }
    r
}

/// The repository a path names, as let.ai takes it: `partners/acme/widgets`
/// from `partners/acme/widgets.git`, and from a Git LFS address below it.
pub fn repository_path(path: &str) -> Option<String> {
    let p = path.trim_matches('/');
    let p = match p.find(".git/") {
        Some(i) => &p[..i],
        None => p.strip_suffix(".git").unwrap_or(p),
    };
    let p = match p.find("/info/lfs") {
        Some(i) => &p[..i],
        None => p,
    };
    let p = p.trim_matches('/');
    if p.is_empty() || p.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
        return None;
    }
    Some(p.to_string())
}

/// Whether git asks about the door setup saved: the same scheme, host and port.
pub fn for_door(request: &Request, door: &str) -> bool {
    match (&request.protocol, &request.host) {
        (Some(p), Some(h)) => door_origin(&format!("{}://{}", p, h)).as_deref() == Some(door),
        _ => false,
    }
}

#[derive(Debug, PartialEq)]
pub struct Answer {
    pub username: String,
    pub password: String,
    pub expiry_utc: Option<i64>,
}

impl Answer {
    /// The lines git reads. A value git could read as more than one line is refused.
    pub fn to_protocol(&self) -> Result<String, String> {
        for (what, v) in [("user name", &self.username), ("password", &self.password)] {
            if v.is_empty() || v.contains(['\n', '\r', '\0']) {
                return Err(format!("let.ai sent a {} git cannot take.", what));
            }
        }
        let mut out = format!("username={}\npassword={}\n", self.username, self.password);
        if let Some(e) = self.expiry_utc {
            out.push_str(&format!("password_expiry_utc={}\n", e));
        }
        Ok(out)
    }
}

// ── The password ────────────────────────────────────────────────────────────

pub struct Asker<'a> {
    pub lane: &'a Lane,
    pub saved: &'a Saved,
    pub key: &'a dyn LaptopKey,
    pub facts_json: String,
    /// Opens the Allow page; false when no browser could be started.
    pub open_browser: &'a dyn Fn(&str) -> bool,
}

/// When hx stops waiting for an Allow: let.ai's `waitUntil`, at most
/// `ALLOW_WAIT_CAP` after the first ask.
fn allow_deadline(wait_until: &str, started: Instant) -> Instant {
    let cap = started + ALLOW_WAIT_CAP;
    match chrono::DateTime::parse_from_rfc3339(wait_until) {
        Ok(t) => {
            let left = t.with_timezone(&chrono::Utc) - chrono::Utc::now();
            let left = left.to_std().unwrap_or(Duration::ZERO);
            (Instant::now() + left).min(cap)
        }
        Err(_) => cap,
    }
}

/// How long hx waits before it asks again after `failed` asks in a row that
/// let.ai could not answer: the poll interval, doubled for each failed ask
/// after the first, at most `POLL_MAX_MS`.
fn retry_delay(poll: Duration, failed: u32) -> Duration {
    poll.saturating_mul(1 << failed.saturating_sub(1).min(16)).min(Duration::from_millis(POLL_MAX_MS))
}

/// `get`: a password for the repository git names, or None when git asks
/// about another address.
pub fn get(asker: &Asker, request: &Request, err: &mut dyn Write) -> Result<Option<Answer>, String> {
    if !for_door(request, &asker.saved.door) {
        return Ok(None);
    }
    let name = crate::bin_name();
    let path = request
        .path
        .as_deref()
        .and_then(repository_path)
        .ok_or_else(|| format!("git did not say which repository it wants. Run `{} git setup` again.", name))?;
    let started = Instant::now();
    let mut told: Option<String> = None;
    // Once let.ai wants an Allow: when hx stops waiting, and how often it asks.
    let mut waiting: Option<(Instant, Duration)> = None;
    let mut failed: u32 = 0;
    loop {
        let answer = match ask_password(asker.lane, asker.key, &asker.saved.key_id, &path, &asker.facts_json) {
            Ok(answer) => answer,
            Err(e) => {
                // While hx waits for an Allow, a let.ai that could not answer
                // (a restart, a dropped connection) is asked again, a little
                // later each time, until the wait ends. Anything else, and
                // any failure before the wait, ends git's command at once.
                let (until, poll) = match waiting {
                    Some(w) if e.transient => w,
                    _ => return Err(e.message),
                };
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(e.message);
                }
                failed += 1;
                std::thread::sleep(retry_delay(poll, failed).min(left));
                continue;
            }
        };
        failed = 0;
        match answer {
            PasswordAnswer::Ok { username, password, expires_at } => {
                let expiry_utc = chrono::DateTime::parse_from_rfc3339(&expires_at).ok().map(|t| t.timestamp());
                return Ok(Some(Answer { username, password, expiry_utc }));
            }
            PasswordAnswer::Refused { message } => return Err(message),
            PasswordAnswer::Allow { url, code, poll_ms, wait_until } => {
                if told.as_deref() != Some(code.as_str()) {
                    let opened = (asker.open_browser)(&url);
                    let _ = writeln!(err, "{}: allow this laptop in your browser. Code {}", name, code);
                    if !opened {
                        let _ = writeln!(err, "{}: open {} to allow it.", name, url);
                    }
                    let _ = err.flush();
                    told = Some(code);
                }
                let until = allow_deadline(&wait_until, started);
                let poll = Duration::from_millis(poll_ms.clamp(POLL_MIN_MS, POLL_MAX_MS));
                waiting = Some((until, poll));
                let now = Instant::now();
                if now >= until {
                    return Err("nobody pressed Allow in time. Run the git command again to ask once more.".to_string());
                }
                std::thread::sleep(poll.min(until - now));
            }
        }
    }
}

/// Write git's answer, or the error line and `quit=1`. Returns the exit code.
pub fn finish(result: Result<Option<Answer>, String>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match result.and_then(|a| a.map(|a| a.to_protocol()).transpose()) {
        Ok(Some(text)) => {
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
            0
        }
        Ok(None) => 0,
        Err(e) => {
            let _ = writeln!(err, "{}: {}", crate::bin_name(), e);
            let _ = err.flush();
            let _ = out.write_all(b"quit=1\n");
            let _ = out.flush();
            1
        }
    }
}

/// Opens the Allow page, unless this Linux has no screen to show it on.
fn open_allow_page(url: &str) -> bool {
    if cfg!(target_os = "linux") && !crate::connect::is_wsl() {
        let shown = |k: &str| std::env::var(k).map(|v| !v.is_empty()).unwrap_or(false);
        if !shown("DISPLAY") && !shown("WAYLAND_DISPLAY") {
            return false;
        }
    }
    crate::connect::open_browser(url)
}

fn answer_git(local: bool, request: &Request, err: &mut dyn Write) -> Result<Option<Answer>, String> {
    let name = crate::bin_name();
    let saved = read_saved(local).ok_or_else(|| format!("Work Locally is not set up on this laptop. Run `{} git setup`.", name))?;
    if !for_door(request, &saved.door) {
        return Ok(None);
    }
    let lane = Lane::read(local)?;
    if !saved.gateway.is_empty() && saved.gateway != lane.gateway {
        return Err(format!("this laptop's key was registered with another let.ai. Run `{} git setup` again.", name));
    }
    let key = open_laptop_key(false)?;
    let facts = read_laptop_facts();
    let asker = Asker { lane: &lane, saved: &saved, key: key.as_ref(), facts_json: facts.to_json(), open_browser: &open_allow_page };
    get(&asker, request, err)
}

/// `hx git-credential [--local] get|store|erase`: git writes the request on
/// stdin; only `get` answers.
pub fn cmd_git_credential(_name: &str, args: &[String]) -> Result<i32, String> {
    let local = has_flag(args, "local");
    let op = args.iter().skip(2).filter(|a| !a.starts_with('-')).last().cloned().unwrap_or_default();
    let mut raw = Vec::new();
    let _ = std::io::stdin().lock().read_to_end(&mut raw);
    if op != "get" {
        return Ok(0);
    }
    let request = parse_request(&String::from_utf8_lossy(&raw));
    let stderr = std::io::stderr();
    let mut err = stderr.lock();
    let result = answer_git(local, &request, &mut err);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    Ok(finish(result, &mut out, &mut err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{base64, base64_decode, base64url, random_bytes};
    use crate::git_setup::tests::{usable_git, Sandbox};
    use crate::git_setup::{write_config, write_identity, ConfigLines, Git, IDENTITY_PATH};
    use crate::laptop_key::test_key::TestKey;
    use crate::work_locally::stand_in::{self, LetAi};
    use std::cell::RefCell;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    const DOOR: &str = "https://git.let.ai";

    fn in_secs(secs: i64) -> String {
        (chrono::Utc::now() + chrono::Duration::seconds(secs)).format("%Y-%m-%dT%H:%M:%SZ").to_string()
    }

    fn request(text: &str) -> Request {
        parse_request(text)
    }

    #[test]
    fn git_says_which_repository_it_wants() {
        let r = request("protocol=https\nhost=git.let.ai\npath=partners/acme/widgets.git\nwwwauth[]=Basic realm=\"door\"\ncapability[]=authtype\n");
        assert_eq!(r, Request { protocol: Some("https".into()), host: Some("git.let.ai".into()), path: Some("partners/acme/widgets.git".into()) });
        // A blank line ends it; Windows line ends read the same.
        let r = request("protocol=https\r\nhost=git.let.ai\r\n\r\npath=other\n");
        assert_eq!(r.path, None);
        assert_eq!(r.host.as_deref(), Some("git.let.ai"));
        let r = request("url=https://ada@git.let.ai/partners/acme/widgets.git\n");
        assert_eq!(r, Request { protocol: Some("https".into()), host: Some("git.let.ai".into()), path: Some("partners/acme/widgets.git".into()) });
    }

    #[test]
    fn a_path_names_one_repository() {
        assert_eq!(repository_path("partners/acme/widgets.git").as_deref(), Some("partners/acme/widgets"));
        assert_eq!(repository_path("/partners/acme/widgets/").as_deref(), Some("partners/acme/widgets"));
        assert_eq!(repository_path("partners/acme/widgets.git/info/lfs").as_deref(), Some("partners/acme/widgets"));
        assert_eq!(repository_path("partners/acme/widgets/info/lfs/objects/batch").as_deref(), Some("partners/acme/widgets"));
        assert_eq!(repository_path(""), None);
        assert_eq!(repository_path("partners/../widgets.git"), None);
        assert_eq!(repository_path("partners//widgets"), None);
    }

    #[test]
    fn only_the_door_setup_saved_is_answered() {
        let at = |p: &str, h: &str| Request { protocol: Some(p.into()), host: Some(h.into()), path: Some("a/b.git".into()) };
        assert!(for_door(&at("https", "git.let.ai"), DOOR));
        assert!(for_door(&at("https", "Git.Let.AI"), DOOR));
        assert!(!for_door(&at("https", "github.com"), DOOR));
        assert!(!for_door(&at("http", "git.let.ai"), DOOR));
        assert!(for_door(&at("http", "127.0.0.1:8787"), "http://127.0.0.1:8787"));
        assert!(!for_door(&at("http", "127.0.0.1:8788"), "http://127.0.0.1:8787"));
        assert!(!for_door(&Request::default(), DOOR));
    }

    #[test]
    fn the_answer_is_three_lines_and_never_more() {
        let a = Answer { username: "ada@example.com".into(), password: "wlp1_test".into(), expiry_utc: Some(1765353900) };
        assert_eq!(a.to_protocol().unwrap(), "username=ada@example.com\npassword=wlp1_test\npassword_expiry_utc=1765353900\n");
        let smuggled = Answer { username: "ada".into(), password: "x\nhost=elsewhere".into(), expiry_utc: None };
        assert!(smuggled.to_protocol().is_err());
        assert!(Answer { username: String::new(), password: "x".into(), expiry_utc: None }.to_protocol().is_err());
    }

    #[test]
    fn an_error_is_one_line_on_stderr_and_quit_on_stdout() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(finish(Err("This laptop's disk is not encrypted.".into()), &mut out, &mut err), 1);
        assert_eq!(String::from_utf8(out).unwrap(), "quit=1\n");
        assert_eq!(String::from_utf8(err).unwrap(), "hx: This laptop's disk is not encrypted.\n");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(finish(Ok(None), &mut out, &mut err), 0);
        assert!(out.is_empty() && err.is_empty());
    }

    // ── get, against a stand-in let.ai ──────────────────────────────────────

    struct Run {
        result: Result<Option<Answer>, String>,
        err: String,
        opened: Vec<String>,
    }

    fn run_get(letai: &LetAi, key: &TestKey, req: &str) -> Run {
        let lane = Lane { gateway: letai.url.clone(), token: "device-token".into(), local: false };
        let saved = Saved { key_id: "key-1".into(), chip: "tpm2".into(), door: DOOR.into(), gateway: letai.url.clone() };
        let opened = RefCell::new(Vec::new());
        let open = |url: &str| {
            opened.borrow_mut().push(url.to_string());
            true
        };
        let asker = Asker { lane: &lane, saved: &saved, key, facts_json: "{\"name\":\"Test laptop\",\"os\":\"linux\"}".into(), open_browser: &open };
        let mut err = Vec::new();
        let result = get(&asker, &request(req), &mut err);
        Run { result, err: String::from_utf8(err).unwrap(), opened: opened.into_inner() }
    }

    const WIDGETS: &str = "protocol=https\nhost=git.let.ai\npath=partners/acme/widgets.git\n";

    #[test]
    fn get_asks_let_ai_signed_over_the_exact_body_and_answers_git() {
        let key = TestKey::generate();
        let expires = in_secs(300);
        let reply = format!("{{\"state\":\"ok\",\"username\":\"ada@example.com\",\"password\":\"wlp1_test\",\"expiresAt\":\"{}\"}}", expires);
        let letai = stand_in::start("device-token", Some(key.public_point()), move |_, _| (200, reply.clone()));
        let run = run_get(&letai, &key, WIDGETS);
        let answer = run.result.unwrap().unwrap();
        assert_eq!(answer.username, "ada@example.com");
        assert_eq!(answer.password, "wlp1_test");
        assert_eq!(answer.expiry_utc, Some(chrono::DateTime::parse_from_rfc3339(&expires).unwrap().timestamp()));
        assert!(run.err.is_empty() && run.opened.is_empty());
        let seen = letai.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!((seen[0].method.as_str(), seen[0].path.as_str()), ("POST", "/git/password"));
        assert!(seen[0].signed, "the signature holds over the bytes let.ai received");
        let body = seen[0].json();
        assert_eq!(body.get_string("keyId").as_deref(), Some("key-1"));
        assert_eq!(body.get_string("path").as_deref(), Some("partners/acme/widgets"));
        assert_eq!(body.get("laptop").and_then(|l| l.get_string("os")).as_deref(), Some("linux"));
        let sent = chrono::DateTime::parse_from_rfc3339(&body.get_string("time").unwrap()).unwrap();
        assert!((chrono::Utc::now() - sent.with_timezone(&chrono::Utc)).num_seconds().abs() < 120);
        // A body changed by one byte no longer matches its signature.
        let sig = base64_decode(seen[0].header("x-hx-git-signature").unwrap()).unwrap();
        let mut changed = seen[0].body.clone();
        changed.push(b' ');
        assert!(!crate::laptop_key::test_key::verifies(&key.public_point(), &changed, &sig));
    }

    #[test]
    fn get_opens_the_allow_page_once_and_asks_again_with_a_new_time_and_nonce() {
        let key = TestKey::generate();
        let wait_until = in_secs(60);
        let letai = stand_in::start("device-token", Some(key.public_point()), move |_, before| {
            if before < 2 {
                (200, format!("{{\"state\":\"allow\",\"url\":\"https://example.com/allow/1\",\"code\":\"WDJB-MJHT\",\"pollMs\":100,\"waitUntil\":\"{}\"}}", wait_until))
            } else {
                (200, "{\"state\":\"ok\",\"username\":\"ada@example.com\",\"password\":\"wlp1_test\",\"expiresAt\":\"2026-12-10T08:10:00Z\"}".to_string())
            }
        });
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap().unwrap().password, "wlp1_test");
        assert_eq!(run.opened, vec!["https://example.com/allow/1".to_string()]);
        assert_eq!(run.err, "hx: allow this laptop in your browser. Code WDJB-MJHT\n");
        let seen = letai.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|s| s.signed));
        let nonces: std::collections::HashSet<String> = seen.iter().map(|s| s.json().get_string("nonce").unwrap()).collect();
        assert_eq!(nonces.len(), 3, "a new nonce for each ask");
    }

    #[test]
    fn get_gives_up_when_nobody_presses_allow_in_time() {
        let key = TestKey::generate();
        let wait_until = in_secs(1);
        let letai = stand_in::start("device-token", Some(key.public_point()), move |_, _| {
            (200, format!("{{\"state\":\"allow\",\"url\":\"https://example.com/allow/2\",\"code\":\"AAAA-BBBB\",\"pollMs\":100,\"waitUntil\":\"{}\"}}", wait_until))
        });
        let started = Instant::now();
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap_err(), "nobody pressed Allow in time. Run the git command again to ask once more.");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(letai.seen.lock().unwrap().len() >= 2);
    }

    #[test]
    fn get_stops_at_a_refusal_with_let_ais_words() {
        let key = TestKey::generate();
        let letai = stand_in::start("device-token", Some(key.public_point()), |_, _| {
            (200, "{\"state\":\"refused\",\"message\":\"This laptop's disk is not encrypted. Turn on FileVault, then run git again.\"}".to_string())
        });
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap_err(), "This laptop's disk is not encrypted. Turn on FileVault, then run git again.");
    }

    fn allow_until(wait_until: &str) -> (u16, String) {
        (200, format!("{{\"state\":\"allow\",\"url\":\"https://example.com/allow/3\",\"code\":\"CCCC-DDDD\",\"pollMs\":100,\"waitUntil\":\"{}\"}}", wait_until))
    }

    const OK: &str = "{\"state\":\"ok\",\"username\":\"ada@example.com\",\"password\":\"wlp1_test\",\"expiresAt\":\"2026-12-10T08:10:00Z\"}";

    #[test]
    fn get_asks_again_when_let_ai_cannot_answer_while_it_waits_for_allow() {
        let key = TestKey::generate();
        let wait_until = in_secs(60);
        let letai = stand_in::start("device-token", Some(key.public_point()), move |_, before| match before {
            0 => allow_until(&wait_until),
            // let.ai restarts: an error, a connection that drops, the proxy's own page.
            1 => (500, "{\"error\":\"Internal Server Error\"}".to_string()),
            2 => (0, String::new()),
            3 => (502, "<html>bad gateway</html>".to_string()),
            _ => (200, OK.to_string()),
        });
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap().unwrap().password, "wlp1_test");
        assert_eq!(run.opened, vec!["https://example.com/allow/3".to_string()], "the Allow page opens once");
        assert_eq!(run.err, "hx: allow this laptop in your browser. Code CCCC-DDDD\n");
        let seen = letai.seen.lock().unwrap();
        assert_eq!(seen.len(), 5);
        let nonces: std::collections::HashSet<String> = seen.iter().map(|s| s.json().get_string("nonce").unwrap()).collect();
        assert_eq!(nonces.len(), 5, "each ask again is signed anew");
    }

    #[test]
    fn get_ends_the_wait_at_a_4xx_with_let_ais_words() {
        let key = TestKey::generate();
        let wait_until = in_secs(60);
        // The device was disconnected while git waited.
        let letai = stand_in::start("device-token", Some(key.public_point()), move |_, before| match before {
            0 => allow_until(&wait_until),
            _ => (401, "{\"error\":\"invalid or revoked token\"}".to_string()),
        });
        let started = Instant::now();
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap_err(), "let.ai no longer knows this laptop's connection. Run `hx connect`, then `hx git setup`.");
        assert_eq!(letai.seen.lock().unwrap().len(), 2);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn get_gives_up_on_a_let_ai_that_stays_down_when_the_wait_ends() {
        let key = TestKey::generate();
        // At least a second from now: `in_secs` keeps whole seconds.
        let wait_until = in_secs(2);
        let letai = stand_in::start("device-token", Some(key.public_point()), move |_, before| match before {
            0 => allow_until(&wait_until),
            _ => (503, "{\"error\":\"let.ai is starting. Run git again in a minute.\"}".to_string()),
        });
        let started = Instant::now();
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap_err(), "let.ai is starting. Run git again in a minute.");
        assert!(started.elapsed() < Duration::from_secs(6));
        let asks = letai.seen.lock().unwrap().len();
        assert!((3..20).contains(&asks), "asked again, a little later each time: {} asks", asks);
    }

    #[test]
    fn get_ends_at_once_when_let_ai_cannot_answer_before_any_wait() {
        let key = TestKey::generate();
        let letai = stand_in::start("device-token", Some(key.public_point()), |_, _| (500, "{}".to_string()));
        let run = run_get(&letai, &key, WIDGETS);
        assert!(run.result.unwrap_err().starts_with("let.ai answered 500"));
        assert_eq!(letai.seen.lock().unwrap().len(), 1);
        assert!(run.opened.is_empty() && run.err.is_empty());
    }

    #[test]
    fn asking_again_slows_down_to_the_longest_poll() {
        let poll = Duration::from_millis(1500);
        assert_eq!(retry_delay(poll, 1), Duration::from_millis(1500));
        assert_eq!(retry_delay(poll, 2), Duration::from_millis(3000));
        assert_eq!(retry_delay(poll, 3), Duration::from_millis(6000));
        assert_eq!(retry_delay(poll, 4), Duration::from_millis(POLL_MAX_MS));
        assert_eq!(retry_delay(poll, u32::MAX), Duration::from_millis(POLL_MAX_MS));
        assert_eq!(retry_delay(Duration::from_millis(POLL_MIN_MS), 2), Duration::from_millis(2 * POLL_MIN_MS));
    }

    #[test]
    fn get_passes_on_other_addresses_and_needs_a_repository() {
        let key = TestKey::generate();
        let letai = stand_in::start("device-token", Some(key.public_point()), |_, _| (500, "{}".to_string()));
        assert_eq!(run_get(&letai, &key, "protocol=https\nhost=github.com\npath=a/b.git\n").result.unwrap(), None);
        let no_path = run_get(&letai, &key, "protocol=https\nhost=git.let.ai\n").result.unwrap_err();
        assert_eq!(no_path, "git did not say which repository it wants. Run `hx git setup` again.");
        assert!(letai.seen.lock().unwrap().is_empty(), "let.ai was not asked");
    }

    #[test]
    fn a_revoked_connection_says_what_to_run() {
        let key = TestKey::generate();
        let letai = stand_in::start("another-token", Some(key.public_point()), |_, _| (200, "{}".to_string()));
        let run = run_get(&letai, &key, WIDGETS);
        assert_eq!(run.result.unwrap_err(), "let.ai no longer knows this laptop's connection. Run `hx connect`, then `hx git setup`.");
    }

    // ── A real git clone, through a stand-in door ───────────────────────────
    //
    // git runs this test binary as its credential helper (the test key lives
    // only in a test build), through its own shell on every system: the
    // helper test below answers git, and the shell keeps only its lines.

    const CHILD: &str = "git_credential::tests::credential_helper_child";

    /// What git runs for a password in this test, in place of `!hx git-credential`.
    fn child_helper() -> String {
        let exe = std::env::current_exe().unwrap().to_string_lossy().replace('\\', "/");
        format!(
            "!f() {{ HX_TEST_GIT_OP=\"$1\" \"{}\" --exact {} --nocapture --test-threads=1 | while IFS= read -r l; do case \"$l\" in *hxcred:*) printf '%s\\n' \"${{l#*hxcred:}}\";; esac; done; }}; f",
            exe, CHILD
        )
    }

    /// git's credential helper, when git runs this binary as one; a plain
    /// test run passes it by.
    #[test]
    fn credential_helper_child() {
        let op = match std::env::var("HX_TEST_GIT_OP") {
            Ok(op) => op,
            Err(_) => return,
        };
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        let mut raw = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut raw);
        if op != "get" {
            return;
        }
        let key = TestKey::from_pkcs8(&base64_decode(&env("HX_TEST_KEY")).unwrap());
        let lane = Lane { gateway: env("HX_TEST_GATEWAY"), token: env("HX_TEST_TOKEN"), local: false };
        let saved = Saved { key_id: env("HX_TEST_KEY_ID"), chip: "tpm2".into(), door: env("HX_TEST_DOOR"), gateway: lane.gateway.clone() };
        let no_browser = |_: &str| false;
        let asker = Asker { lane: &lane, saved: &saved, key: &key, facts_json: crate::laptop_facts::read_laptop_facts().to_json(), open_browser: &no_browser };
        let mut err = std::io::stderr();
        let result = get(&asker, &parse_request(&String::from_utf8_lossy(&raw)), &mut err);
        let mut out = Vec::new();
        finish(result, &mut out, &mut err);
        for line in String::from_utf8_lossy(&out).lines() {
            println!("hxcred:{}", line);
        }
    }

    /// One request to the stand-in door, its body read whole.
    struct DoorRequest {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl DoorRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
        }
    }

    fn read_door_request(stream: &mut TcpStream) -> Option<DoorRequest> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let mut headers = Vec::new();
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
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        let mut req = DoorRequest { method, target, headers, body: Vec::new() };
        if req.header("expect").map(|e| e.eq_ignore_ascii_case("100-continue")).unwrap_or(false) {
            stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").ok()?;
        }
        if req.header("transfer-encoding").map(|t| t.eq_ignore_ascii_case("chunked")).unwrap_or(false) {
            loop {
                let mut size = String::new();
                reader.read_line(&mut size).ok()?;
                let n = usize::from_str_radix(size.trim().split(';').next()?, 16).ok()?;
                let mut chunk = vec![0u8; n + 2];
                reader.read_exact(&mut chunk).ok()?;
                if n == 0 {
                    break;
                }
                req.body.extend_from_slice(&chunk[..n]);
            }
        } else if let Some(n) = req.header("content-length").and_then(|v| v.parse::<usize>().ok()) {
            req.body = vec![0u8; n];
            reader.read_exact(&mut req.body).ok()?;
        }
        if req.header("content-encoding").map(|e| e.eq_ignore_ascii_case("gzip")).unwrap_or(false) {
            let mut plain = Vec::new();
            flate2::read::GzDecoder::new(&req.body[..]).read_to_end(&mut plain).ok()?;
            req.body = plain;
        }
        Some(req)
    }

    fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, &str)], body: &[u8]) {
        let mut head = format!("HTTP/1.1 {}\r\ncontent-length: {}\r\nconnection: close\r\n", status, body.len());
        for (k, v) in headers {
            head.push_str(&format!("{}: {}\r\n", k, v));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.flush();
    }

    fn upload_pack(git: &Git, repo: &Path, advertise: bool, input: &[u8]) -> Vec<u8> {
        let mut cmd = Command::new(&git.program);
        cmd.arg("upload-pack").arg("--stateless-rpc");
        if advertise {
            cmd.arg("--advertise-refs");
        }
        cmd.arg(repo).envs(git.envs.iter().map(|(k, v)| (k.as_str(), v.as_str()))).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn().expect("git upload-pack");
        let mut stdin = child.stdin.take().unwrap();
        let input = input.to_vec();
        let feeder = std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
        let out = child.wait_with_output().expect("git upload-pack's output");
        let _ = feeder.join();
        out.stdout
    }

    /// A door for tests: git's smart HTTP for the repositories under `repos`,
    /// for the one user name and password let.ai issued. It records each
    /// request's status and what it served.
    fn start_door(git: Git, repos: PathBuf, issued: Arc<Mutex<Option<(String, String)>>>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let events = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&events);
        let git = Arc::new(git);
        let repos = Arc::new(repos);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let (git, repos, issued, record) = (Arc::clone(&git), Arc::clone(&repos), Arc::clone(&issued), Arc::clone(&record));
                std::thread::spawn(move || serve_door(stream, &git, &repos, &issued, &record));
            }
        });
        (url, events)
    }

    fn serve_door(mut stream: TcpStream, git: &Git, repos: &Path, issued: &Mutex<Option<(String, String)>>, record: &Mutex<Vec<String>>) {
        let req = match read_door_request(&mut stream) {
            Some(r) => r,
            None => return,
        };
        let wanted = issued.lock().unwrap().clone().map(|(u, p)| format!("Basic {}", base64(format!("{}:{}", u, p).as_bytes())));
        if wanted.is_none() || req.header("authorization") != wanted.as_deref() {
            record.lock().unwrap().push("401".to_string());
            respond(&mut stream, "401 Unauthorized", &[("www-authenticate", "Basic realm=\"door\"")], b"a password, please\n");
            return;
        }
        let (path, query) = req.target.split_once('?').unwrap_or((req.target.as_str(), ""));
        let (repo, service) = match (req.method.as_str(), path.strip_suffix("/info/refs"), path.strip_suffix("/git-upload-pack")) {
            ("GET", Some(r), _) if query == "service=git-upload-pack" => (r, "refs"),
            ("POST", _, Some(r)) => (r, "pack"),
            _ => {
                record.lock().unwrap().push(format!("404 {} {}", req.method, req.target));
                respond(&mut stream, "404 Not Found", &[], b"");
                return;
            }
        };
        let dir = repos.join(repo.trim_start_matches('/'));
        record.lock().unwrap().push(format!("200 {} {}", service, repo));
        if service == "refs" {
            let mut body = b"001e# service=git-upload-pack\n0000".to_vec();
            body.extend(upload_pack(git, &dir, true, b""));
            respond(&mut stream, "200 OK", &[("content-type", "application/x-git-upload-pack-advertisement"), ("cache-control", "no-cache")], &body);
        } else {
            let body = upload_pack(git, &dir, false, &req.body);
            respond(&mut stream, "200 OK", &[("content-type", "application/x-git-upload-pack-result"), ("cache-control", "no-cache")], &body);
        }
    }

    /// Whether this git can clone over HTTP at all (a minimal build may lack it).
    fn git_speaks_http(git: &Git) -> bool {
        let out = Command::new(&git.program).arg("--exec-path").output();
        let dir = match out {
            Ok(o) if o.status.success() => PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()),
            _ => return false,
        };
        dir.join("git-remote-http").exists() || dir.join("git-remote-http.exe").exists()
    }

    fn git_ok(git: &Git, dir: &Path, args: &[&str]) -> String {
        let out = Command::new(&git.program).args(args).current_dir(dir).envs(git.envs.iter().map(|(k, v)| (k.as_str(), v.as_str()))).output().expect("git");
        assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn files_holding(dir: &Path, needle: &[u8], found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = entry.path();
            if p.is_dir() {
                files_holding(&p, needle, found);
            } else if let Ok(bytes) = fs::read(&p) {
                if bytes.windows(needle.len()).any(|w| w == needle) {
                    found.push(p);
                }
            }
        }
    }

    #[test]
    fn a_git_clone_through_the_door_gets_its_password_from_the_helper() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("clone");
        if !git_speaks_http(&sb.git) {
            eprintln!("this git has no HTTP transport: skipped");
            return;
        }
        let mut git = Git { program: sb.git.program.clone(), dir: sb.home(), envs: sb.git.envs.clone() };
        for (k, v) in [("GIT_TERMINAL_PROMPT", "0"), ("GIT_ASKPASS", ""), ("SSH_ASKPASS", ""), ("NO_PROXY", "127.0.0.1,localhost"), ("no_proxy", "127.0.0.1,localhost")] {
            git.envs.push((k.to_string(), v.to_string()));
        }

        // A repository with one commit, where the door serves it.
        let repos = sb.root.join("repos");
        let bare = repos.join("partners").join("test").join("widgets.git");
        fs::create_dir_all(&bare).unwrap();
        git_ok(&git, &bare, &["init", "--bare", "--quiet"]);
        git_ok(&git, &bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let src = sb.root.join("src");
        fs::create_dir_all(&src).unwrap();
        git_ok(&git, &src, &["init", "--quiet"]);
        fs::write(src.join("README.md"), "Widgets\n").unwrap();
        git_ok(&git, &src, &["add", "README.md"]);
        git_ok(&git, &src, &["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "--quiet", "-m", "First"]);
        git_ok(&git, &src, &["push", "--quiet", &bare.to_string_lossy(), "HEAD:refs/heads/main"]);

        // let.ai: Allow first, pressed while hx asks again; then a password.
        let key = TestKey::generate();
        let password = format!("wlp1_{}", base64url(&random_bytes(24)));
        let issued: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let hand_out = Arc::clone(&issued);
        let reply_password = password.clone();
        let letai = stand_in::start("device-token", Some(key.public_point()), move |seen, before| {
            if seen.path != "/git/password" {
                return (404, "{}".to_string());
            }
            if before < 2 {
                return (200, format!("{{\"state\":\"allow\",\"url\":\"http://127.0.0.1:9/allow\",\"code\":\"TEST-CODE\",\"pollMs\":100,\"waitUntil\":\"{}\"}}", in_secs(60)));
            }
            *hand_out.lock().unwrap() = Some(("ada@example.com".to_string(), reply_password.clone()));
            (200, format!("{{\"state\":\"ok\",\"username\":\"ada@example.com\",\"password\":\"{}\",\"expiresAt\":\"{}\"}}", reply_password, in_secs(300)))
        });
        let (door, events) = start_door(Git { program: git.program.clone(), dir: git.dir.clone(), envs: git.envs.clone() }, repos.clone(), Arc::clone(&issued));

        // git's settings as setup writes them, with this binary as the helper.
        write_config(&git, &ConfigLines { door: &door, helper: &child_helper(), identity: IDENTITY_PATH }).unwrap();
        let identity = crate::git_setup::identity_file(&git, &door).unwrap().unwrap();
        write_identity(&git, &identity, "Ada Lovelace", "ada.lovelace@noreply.example.com").unwrap();

        let clone = sb.root.join("clone");
        let out = Command::new(&git.program)
            .args(["clone", &format!("{}/partners/test/widgets.git", door), &clone.to_string_lossy()])
            .current_dir(&sb.root)
            .envs(git.envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .env("HX_TEST_GATEWAY", &letai.url)
            .env("HX_TEST_TOKEN", "device-token")
            .env("HX_TEST_KEY", base64url(key.pkcs8()))
            .env("HX_TEST_KEY_ID", "key-1")
            .env("HX_TEST_DOOR", &door)
            .output()
            .expect("git clone");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "git clone failed:\n{}", stderr);
        assert_eq!(fs::read_to_string(clone.join("README.md")).unwrap().replace("\r\n", "\n"), "Widgets\n");
        assert!(stderr.contains("hx: allow this laptop in your browser. Code TEST-CODE"), "{}", stderr);

        // let.ai: three signed asks for the one repository, each with its own nonce.
        let seen = letai.seen.lock().unwrap();
        assert_eq!(seen.len(), 3, "{:?}", seen.iter().map(|s| s.path.clone()).collect::<Vec<_>>());
        assert!(seen.iter().all(|s| s.signed));
        assert!(seen.iter().all(|s| s.json().get_string("path").as_deref() == Some("partners/test/widgets")));
        let nonces: std::collections::HashSet<String> = seen.iter().map(|s| s.json().get_string("nonce").unwrap()).collect();
        assert_eq!(nonces.len(), 3);

        // The door: asked once without a password, then served with it.
        let events = events.lock().unwrap().clone();
        assert_eq!(events.first().map(|e| e.as_str()), Some("401"), "{:?}", events);
        assert!(events.contains(&"200 refs /partners/test/widgets.git".to_string()), "{:?}", events);
        assert!(events.contains(&"200 pack /partners/test/widgets.git".to_string()), "{:?}", events);

        // A commit in the clone carries the identity let.ai gave.
        assert_eq!(git_ok(&git, &clone, &["config", "user.email"]).trim(), "ada.lovelace@noreply.example.com");
        assert_eq!(git_ok(&git, &clone, &["config", "user.name"]).trim(), "Ada Lovelace");

        // And nothing on the disk holds the password.
        let mut found = Vec::new();
        files_holding(&sb.root, password.as_bytes(), &mut found);
        assert!(found.is_empty(), "the password was written to {:?}", found);
    }
}
