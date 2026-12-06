//! The code checkpoint: beside a session's transcript, its code as it is on this machine, so a
//! fork of the session elsewhere starts from the same code. It holds the commits no remote of the
//! repository has, and one commit of the working tree: tracked changes and the untracked files
//! git does not ignore. Never an ignored file.
//!
//! The gateway asks for it. Its answer to a commit or a verify says `codeWanted` for a session
//! its owner attached to a goal there; only then does this run, for that session, at most every
//! 30 s, and it sends a checkpoint only when the repository's state changed since the last one.
//! A gateway that never asks never sees one.
//!
//! Nothing in the owner's checkout moves. Every git command runs with GIT_OPTIONAL_LOCKS=0, so no
//! status refreshes the index. The working tree's commit is made with an index of its own (a copy
//! of the checkout's) and an object folder of its own (GIT_OBJECT_DIRECTORY, with the checkout's
//! objects as an alternate), so neither the checkout's index nor its object store is written. The
//! bundle is made in a scratch bare repository standing on both, where the two refs it names live.
//! The scratch folder goes when the checkpoint is made.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::crypto::base64;
use crate::fsutil::now_ms;
use crate::home::{homedir, hx_dir};
use crate::json::{obj, Json};
use crate::mirror::sha1_hex;

/// The most bundle bytes a checkpoint carries. Over it, the checkpoint names its size and carries none.
pub const BUNDLE_CAP_BYTES: u64 = 8 * 1024 * 1024;
/// The most bytes of changed and untracked files hashed for the working tree's commit.
pub const FILES_CAP_BYTES: u64 = 64 * 1024 * 1024;
/// The most commits and files a checkpoint names; the counts beside them count them all.
pub const LIST_CAP: usize = 200;
/// A session's checkpoints are made at most this often.
pub const CHECK_EVERY_MS: f64 = 30_000.0;
/// One git command's deadline.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);
/// After a failed send, the next try waits this long.
const RETRY_AFTER_MS: f64 = 60_000.0;
/// A store that refuses checkpoints is asked again after this long.
const REFUSED_FOR_MS: f64 = 60.0 * 60_000.0;

// ── git ──────────────────────────────────────────────────────────────────────

struct GitOut {
    ok: bool,
    stdout: Vec<u8>,
    stderr: String,
}

impl GitOut {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

/// One git command in `dir`, with `envs` added, under a deadline. Never asks for a credential,
/// never takes an optional lock, and on Windows opens no console window.
fn git(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<GitOut, String> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: the windowless client must not flash a console per command.
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("git did not start: {}", e))?;
    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = o.read_to_end(&mut buf);
        }
        buf
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(e) = err.as_mut() {
            let _ = e.read_to_end(&mut buf);
        }
        buf
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                if started.elapsed() > GIT_TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("git {} took longer than {} s", args.first().copied().unwrap_or(""), GIT_TIMEOUT.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("git did not finish: {}", e)),
        }
    };
    let stdout = reader.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).trim().to_string();
    Ok(GitOut { ok: status.success(), stdout, stderr })
}

/// A git command that must succeed: its trimmed output, or git's own words.
fn git_ok(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, String> {
    let out = git(dir, args, envs)?;
    if !out.ok {
        let first = out.stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("").to_string();
        return Err(format!("git {}: {}", args.first().copied().unwrap_or(""), first));
    }
    Ok(out.text())
}

/// A path git printed relative to `dir`, made absolute.
fn absolute(dir: &Path, printed: &str) -> PathBuf {
    let p = Path::new(printed);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        dir.join(p)
    }
}

/// A remote's address with any user name or password taken out.
pub fn without_credential(remote: &str) -> String {
    if let Some(scheme_end) = remote.find("://") {
        let rest = &remote[scheme_end + 3..];
        let host_end = rest.find('/').unwrap_or(rest.len());
        if let Some(at) = rest[..host_end].rfind('@') {
            return format!("{}{}", &remote[..scheme_end + 3], &rest[at + 1..]);
        }
    }
    remote.to_string()
}

/// The commits a bundle stands on: its header's `-<sha>` lines.
fn bundle_prerequisites(bundle: &[u8]) -> Vec<String> {
    let end = bundle.windows(2).position(|w| w == b"\n\n").unwrap_or(bundle.len());
    String::from_utf8_lossy(&bundle[..end])
        .lines()
        .filter_map(|l| l.strip_prefix('-'))
        .map(|l| l.chars().take(40).collect::<String>())
        .filter(|s| s.len() == 40)
        .collect()
}

/// A folder of its own for one checkpoint, gone when this goes out of scope.
struct Scratch(PathBuf);

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

impl Scratch {
    fn new() -> Result<Scratch, String> {
        let root = hx_dir().join("code-tmp");
        let dir = root.join(format!("{}-{}-{}", std::process::id(), now_ms() as u64, SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&dir).map_err(|e| format!("scratch folder: {}", e))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// ── the checkpoint ───────────────────────────────────────────────────────────

/// What reading a session's folder gave.
pub enum Made {
    /// Nothing to send: not a repository, no commit yet, or no remote to compare with.
    Nothing(&'static str),
    /// The checkpoint, and the state it was read from: the same state sends nothing new.
    Checkpoint { fingerprint: String, body: Json, summary: String },
}

/// `934 B`, `12.3 KB`, `2.4 MB`, for the log.
fn megabytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// The bytes of the files `git status` names as changed in the working tree or untracked.
fn changed_file_bytes(top: &Path, status_z: &[u8]) -> u64 {
    let mut total = 0u64;
    let mut entries = status_z.split(|b| *b == 0).peekable();
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let (x, y) = (entry[0], entry[1]);
        // A rename or copy carries its old path as the next entry.
        if x == b'R' || x == b'C' {
            entries.next();
        }
        let worktree_changed = y != b' ' || (x == b'?' && y == b'?');
        if !worktree_changed || y == b'D' {
            continue;
        }
        let path = String::from_utf8_lossy(&entry[3..]).to_string();
        if let Ok(meta) = fs::symlink_metadata(top.join(&path)) {
            if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

/// Read the repository around `cwd` without moving anything in it, and make its checkpoint.
pub fn make_checkpoint(cwd: &Path, at: &str) -> Result<Made, String> {
    if !cwd.is_dir() {
        return Ok(Made::Nothing("the session's folder is not on this machine"));
    }
    let top_out = git(cwd, &["rev-parse", "--show-toplevel"], &[])?;
    if !top_out.ok {
        return Ok(Made::Nothing("the session's folder is not in a git repository"));
    }
    let top = PathBuf::from(top_out.text());
    let head_out = git(&top, &["rev-parse", "--verify", "-q", "HEAD^{commit}"], &[])?;
    if !head_out.ok {
        return Ok(Made::Nothing("the repository has no commit yet"));
    }
    let head = head_out.text();
    let branch = git(&top, &["symbolic-ref", "-q", "--short", "HEAD"], &[])?;
    let branch = if branch.ok && !branch.text().is_empty() { Some(branch.text()) } else { None };
    let upstream = git(&top, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{upstream}"], &[])?;
    let upstream = if upstream.ok && !upstream.text().is_empty() { Some(upstream.text()) } else { None };
    let remote_name = branch
        .as_ref()
        .and_then(|b| git(&top, &["config", "--get", &format!("branch.{}.remote", b)], &[]).ok().filter(|o| o.ok).map(|o| o.text()))
        .unwrap_or_else(|| "origin".to_string());
    let remote = git(&top, &["remote", "get-url", &remote_name], &[])?;
    let remote = if remote.ok && !remote.text().is_empty() { Some(without_credential(&remote.text())) } else { None };
    let mut remotes: Vec<String> = git_ok(&top, &["for-each-ref", "--format=%(objectname)", "refs/remotes/"], &[])?
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| l.len() == 40)
        .collect();
    remotes.sort();
    remotes.dedup();
    if remotes.is_empty() {
        return Ok(Made::Nothing("the repository has no remote to compare with"));
    }
    let objects = absolute(&top, &git_ok(&top, &["rev-parse", "--git-path", "objects"], &[])?);
    let index = absolute(&top, &git_ok(&top, &["rev-parse", "--git-path", "index"], &[])?);

    // What the working tree changed, measured before anything of it is hashed.
    let status = git(&top, &["status", "--porcelain=v1", "-z", "--untracked-files=all", "--no-renames"], &[])?;
    if !status.ok {
        return Err(format!("git status: {}", status.stderr));
    }
    let file_bytes = changed_file_bytes(&top, &status.stdout);
    let base_fields = |fingerprint_extra: &str| -> String { sha1_hex(&format!("{}\n{}\n{}\n{}", head, branch.clone().unwrap_or_default(), remotes.join(","), fingerprint_extra)) };
    if file_bytes > FILES_CAP_BYTES {
        let body = checkpoint_body(at, &remote, &branch, &head, &upstream, &[], &[], 0, None, &head, None, 0, Some((file_bytes, FILES_CAP_BYTES)));
        return Ok(Made::Checkpoint {
            fingerprint: base_fields(&format!("over:{}", sha1_hex(&String::from_utf8_lossy(&status.stdout)))),
            body,
            summary: format!("changes of {} are over the {} a checkpoint reads: sent without its code", megabytes(file_bytes), megabytes(FILES_CAP_BYTES)),
        });
    }

    let scratch = Scratch::new()?;
    let repo = scratch.0.join("repo.git");
    let repo_s = repo.to_string_lossy().to_string();
    git_ok(&scratch.0, &["init", "-q", "--bare", &repo_s], &[])?;
    let repo_objects = repo.join("objects");
    fs::create_dir_all(repo_objects.join("info")).map_err(|e| format!("scratch repository: {}", e))?;
    fs::write(repo_objects.join("info").join("alternates"), format!("{}\n", objects.to_string_lossy())).map_err(|e| format!("scratch repository: {}", e))?;
    let own_index = scratch.0.join("index");
    if index.is_file() {
        fs::copy(&index, &own_index).map_err(|e| format!("index copy: {}", e))?;
    }
    let own_index_s = own_index.to_string_lossy().to_string();
    let repo_objects_s = repo_objects.to_string_lossy().to_string();
    let objects_s = objects.to_string_lossy().to_string();
    let wt_env: Vec<(&str, &str)> = vec![("GIT_INDEX_FILE", own_index_s.as_str()), ("GIT_OBJECT_DIRECTORY", repo_objects_s.as_str()), ("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects_s.as_str())];
    git_ok(&top, &["add", "-A"], &wt_env)?;
    let tree = git_ok(&top, &["write-tree"], &wt_env)?;
    let head_tree = git_ok(&top, &["rev-parse", "HEAD^{tree}"], &[])?;
    let changes = if tree != head_tree {
        let message = format!("Changes not committed, as of {}", at);
        let mut env = wt_env.clone();
        env.push(("GIT_AUTHOR_DATE", at));
        env.push(("GIT_COMMITTER_DATE", at));
        let made = git(&top, &["commit-tree", &tree, "-p", &head, "-m", &message], &env)?;
        let made = if made.ok {
            made
        } else {
            // No identity in git's settings: the machine's user names the commit.
            let user = std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "session".to_string());
            let email = format!("{}@localhost", user);
            env.extend([("GIT_AUTHOR_NAME", user.as_str()), ("GIT_AUTHOR_EMAIL", email.as_str()), ("GIT_COMMITTER_NAME", user.as_str()), ("GIT_COMMITTER_EMAIL", email.as_str())]);
            let retried = git(&top, &["commit-tree", &tree, "-p", &head, "-m", &message], &env)?;
            if !retried.ok {
                return Err(format!("git commit-tree: {}", retried.stderr));
            }
            retried
        };
        Some(made.text())
    } else {
        None
    };
    let in_repo = |args: &[&str]| -> Result<String, String> {
        let mut full: Vec<&str> = vec!["--git-dir", repo_s.as_str()];
        full.extend_from_slice(args);
        git_ok(&scratch.0, &full, &[])
    };
    in_repo(&["update-ref", "refs/hx/head", &head])?;
    if let Some(c) = &changes {
        in_repo(&["update-ref", "refs/hx/changes", c])?;
    }
    let tip = changes.clone().unwrap_or_else(|| head.clone());
    let mut not: Vec<&str> = vec!["--not"];
    not.extend(remotes.iter().map(|s| s.as_str()));

    let with_not = |front: &[&str]| -> Vec<String> { front.iter().map(|s| s.to_string()).chain(not.iter().map(|s| s.to_string())).collect() };
    let run_with_not = |front: &[&str]| -> Result<String, String> {
        let args = with_not(front);
        let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        in_repo(&refs)
    };
    let own: u64 = run_with_not(&["rev-list", "--count", &tip])?.parse().unwrap_or(0);
    let commit_count: u64 = run_with_not(&["rev-list", "--count", &head])?.parse().unwrap_or(0);
    let commits: Vec<(String, String)> = run_with_not(&["log", "--reverse", "--format=%H%x00%s", &head])?
        .lines()
        .filter_map(|l| {
            let mut parts = l.splitn(2, '\0');
            Some((parts.next()?.to_string(), parts.next().unwrap_or("").to_string()))
        })
        .take(LIST_CAP)
        .collect();
    let mut files: Vec<(String, String)> = Vec::new();
    let mut file_total = 0usize;
    if let Some(c) = &changes {
        let out = git(&scratch.0, &["--git-dir", &repo_s, "diff-tree", "-r", "--no-commit-id", "--name-status", "-z", &head, c], &[])?;
        let mut parts = out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty());
        while let Some(status) = parts.next() {
            let Some(path) = parts.next() else { break };
            file_total += 1;
            if files.len() < LIST_CAP {
                files.push((String::from_utf8_lossy(path).to_string(), String::from_utf8_lossy(status).to_string()));
            }
        }
    }

    let fingerprint = base_fields(&tree);
    let mut bundle: Option<String> = None;
    let mut base: Vec<String> = Vec::new();
    let mut bytes = 0u64;
    let mut over: Option<(u64, u64)> = None;
    if own > 0 {
        let file = scratch.0.join("code.bundle");
        let file_s = file.to_string_lossy().to_string();
        let mut front: Vec<&str> = vec!["bundle", "create", "-q", file_s.as_str(), "refs/hx/head"];
        if changes.is_some() {
            front.push("refs/hx/changes");
        }
        run_with_not(&front)?;
        let data = fs::read(&file).map_err(|e| format!("bundle: {}", e))?;
        bytes = data.len() as u64;
        if bytes > BUNDLE_CAP_BYTES {
            over = Some((bytes, BUNDLE_CAP_BYTES));
        } else {
            base = bundle_prerequisites(&data);
            bundle = Some(base64(&data));
        }
    }
    let changes_field = changes.as_ref().map(|c| (c.clone(), files.clone(), file_total));
    let body = checkpoint_body(at, &remote, &branch, &head, &upstream, &base, &commits, commit_count, changes_field, &tip, bundle, bytes, over);
    let summary = match over {
        Some((b, cap)) => format!("{} over the {} cap: sent without its code", megabytes(b), megabytes(cap)),
        None => format!(
            "{} commit{} not pushed, {} changed file{} ({})",
            commit_count,
            if commit_count == 1 { "" } else { "s" },
            file_total,
            if file_total == 1 { "" } else { "s" },
            if bytes > 0 { megabytes(bytes) } else { "nothing of its own".to_string() }
        ),
    };
    Ok(Made::Checkpoint { fingerprint, body, summary })
}

/// The checkpoint as the gateway takes it (the let.ai side's `codeCheckpointSchema`, v1).
#[allow(clippy::too_many_arguments)]
fn checkpoint_body(
    at: &str,
    remote: &Option<String>,
    branch: &Option<String>,
    head: &str,
    upstream: &Option<String>,
    base: &[String],
    commits: &[(String, String)],
    commit_count: u64,
    changes: Option<(String, Vec<(String, String)>, usize)>,
    tip: &str,
    bundle: Option<String>,
    bytes: u64,
    over: Option<(u64, u64)>,
) -> Json {
    obj(vec![
        ("v", Json::num(1.0)),
        ("at", Json::str(at)),
        ("remote", Json::opt_str(remote.as_deref())),
        ("branch", Json::opt_str(branch.as_deref())),
        ("head", Json::str(head)),
        ("upstream", Json::opt_str(upstream.as_deref())),
        ("base", Json::Arr(base.iter().map(|s| Json::str(s)).collect())),
        ("commits", Json::Arr(commits.iter().map(|(s, subject)| obj(vec![("sha", Json::str(s)), ("subject", Json::str(&subject.chars().take(1000).collect::<String>()))])).collect())),
        ("commitCount", Json::num(commit_count as f64)),
        (
            "changes",
            match changes {
                Some((sha, files, total)) => obj(vec![
                    ("sha", Json::str(&sha)),
                    ("files", Json::Arr(files.iter().map(|(p, st)| obj(vec![("path", Json::str(p)), ("status", Json::str(st))])).collect())),
                    ("total", Json::num(total as f64)),
                ]),
                None => Json::Null,
            },
        ),
        ("tip", Json::str(tip)),
        ("bundle", match bundle {
            Some(b) => Json::str(&b),
            None => Json::Null,
        }),
        ("bytes", Json::num(bytes as f64)),
        ("over", match over {
            Some((b, cap)) => obj(vec![("bytes", Json::num(b as f64)), ("cap", Json::num(cap as f64))]),
            None => Json::Null,
        }),
    ])
}

/// The session's folder, as its transcript's newest lines name it (`cwd`), read from the end of
/// the file: a session may change folders, and the newest is the one its code is in.
pub fn cwd_of_transcript(path: &str) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(256 * 1024);
    use std::io::Seek;
    f.seek(std::io::SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    for line in text.rsplit('\n') {
        if !line.contains("\"cwd\"") {
            continue;
        }
        if let Ok(v) = Json::parse(line) {
            if let Some(cwd) = v.get_string("cwd").filter(|c| !c.is_empty()) {
                return Some(cwd);
            }
        }
    }
    None
}

/// A folder as the file state keeps it (`~/…` collapsed), made whole.
pub fn expand_home(cwd: &str) -> String {
    if cwd == "~" {
        return homedir().to_string_lossy().to_string();
    }
    match cwd.strip_prefix("~/").or_else(|| cwd.strip_prefix("~\\")) {
        Some(rest) => homedir().join(rest).to_string_lossy().to_string(),
        None => cwd.to_string(),
    }
}

// ── who asked, and when the next one is due ──────────────────────────────────

#[derive(Clone)]
struct Wanted {
    family: String,
    session_id: String,
    cwd: String,
    /// Asked for again since the last checkpoint was read.
    owed: bool,
    /// Not before this time.
    not_before_ms: f64,
    /// The state the last checkpoint sent was read from.
    sent: Option<String>,
}

/// The sessions the gateway asked a checkpoint of, one worker sending them.
pub struct CodeQueue {
    items: Mutex<HashMap<String, Wanted>>,
    cv: Condvar,
}

impl Default for CodeQueue {
    fn default() -> Self {
        CodeQueue { items: Mutex::new(HashMap::new()), cv: Condvar::new() }
    }
}

impl CodeQueue {
    /// The gateway asked for this session's code: read it once its next turn comes.
    pub fn want(&self, family: &str, session_id: &str, cwd: &str) {
        let key = format!("{}:{}", family, session_id);
        let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
        let entry = items.entry(key).or_insert_with(|| Wanted {
            family: family.to_string(),
            session_id: session_id.to_string(),
            cwd: cwd.to_string(),
            owed: false,
            not_before_ms: 0.0,
            sent: None,
        });
        entry.cwd = cwd.to_string();
        entry.owed = true;
        drop(items);
        self.cv.notify_one();
    }

    /// The next session whose turn has come, waiting at most `wait` for one.
    fn next_due(&self, wait: Duration) -> Option<Wanted> {
        let deadline = Instant::now() + wait;
        let mut items = self.items.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let now = now_ms();
            let soonest = items.values().filter(|w| w.owed).map(|w| w.not_before_ms).fold(f64::INFINITY, f64::min);
            if let Some(w) = items.values_mut().find(|w| w.owed && w.not_before_ms <= now) {
                w.owed = false;
                w.not_before_ms = now + CHECK_EVERY_MS;
                return Some(w.clone());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let until_due = if soonest.is_finite() { Duration::from_millis((soonest - now).max(1.0) as u64) } else { left };
            items = self.cv.wait_timeout(items, until_due.min(left)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    fn record_sent(&self, key: &str, fingerprint: &str) {
        if let Some(w) = self.items.lock().unwrap_or_else(|e| e.into_inner()).get_mut(key) {
            w.sent = Some(fingerprint.to_string());
        }
    }

    /// Try again later: the send failed, or the store refused it.
    fn retry_after(&self, key: &str, ms: f64) {
        if let Some(w) = self.items.lock().unwrap_or_else(|e| e.into_inner()).get_mut(key) {
            w.owed = true;
            w.not_before_ms = now_ms() + ms;
        }
    }

    /// The gateway no longer wants this session's code (detached, deleted): forget it.
    fn forget(&self, key: &str) {
        self.items.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    }
}

fn short_id(sid: &str) -> String {
    sid.chars().take(8).collect()
}

/// One session's turn: read its code, and send it when its state changed since the last one sent.
fn run_one(ctx: &crate::watch::Ctx, w: &Wanted) {
    let key = format!("{}:{}", w.family, w.session_id);
    let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let made = match make_checkpoint(Path::new(&w.cwd), &at) {
        Ok(m) => m,
        Err(e) => {
            ctx.log(&format!("  [code] {}…: {}", short_id(&w.session_id), e));
            ctx.code.retry_after(&key, RETRY_AFTER_MS);
            return;
        }
    };
    let (fingerprint, body, summary) = match made {
        Made::Nothing(why) => {
            // Said once per reason, not at every turn the gateway asks again.
            let marker = format!("nothing:{}", why);
            if w.sent.as_deref() != Some(marker.as_str()) {
                ctx.code.record_sent(&key, &marker);
                ctx.log(&format!("  [code] {}… has no code to send: {}", short_id(&w.session_id), why));
            }
            return;
        }
        Made::Checkpoint { fingerprint, body, summary } => (fingerprint, body, summary),
    };
    if w.sent.as_deref() == Some(fingerprint.as_str()) {
        return;
    }
    match ctx.gw.upload_code(&w.family, &w.session_id, body) {
        Ok(()) => {
            ctx.code.record_sent(&key, &fingerprint);
            ctx.log(&format!("  [code] {}… {}", short_id(&w.session_id), summary));
        }
        Err(e) => {
            let status = e.http().map(|h| h.status).unwrap_or(0);
            match status {
                // Detached from its goal, or deleted: not wanted any more.
                404 | 409 | 410 => ctx.code.forget(&key),
                // The session's store does not keep checkpoints.
                422 => {
                    ctx.log(&format!("  [code] {}…: its store does not keep code checkpoints; asking again in an hour", short_id(&w.session_id)));
                    ctx.code.retry_after(&key, REFUSED_FOR_MS);
                }
                _ => {
                    ctx.log(&format!("  [code] {}…: {}", short_id(&w.session_id), e.message()));
                    ctx.code.retry_after(&key, RETRY_AFTER_MS);
                }
            }
        }
    }
}

/// The daemon's one checkpoint worker: it sends the sessions the gateway asked for, one at a
/// time, so a large repository never holds up a transcript's upload.
pub fn spawn_worker(ctx: Arc<crate::watch::Ctx>) {
    let _ = std::thread::Builder::new().name("hx-code".to_string()).spawn(move || loop {
        if let Some(w) = ctx.code.next_due(Duration::from_secs(5)) {
            run_one(&ctx, &w);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn sh(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .env("GIT_AUTHOR_NAME", "Ana")
            .env("GIT_AUTHOR_EMAIL", "ana@example.com")
            .env("GIT_COMMITTER_NAME", "Ana")
            .env("GIT_COMMITTER_EMAIL", "ana@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {:?}: {}", args, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hx2-code-{}-{}-{}", name, std::process::id(), SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A repository with one pushed commit, one commit not pushed, and changes not committed.
    fn session_repo() -> (PathBuf, PathBuf) {
        let root = temp("repo");
        let upstream = root.join("upstream.git");
        sh(&root, &["init", "-q", "--bare", "-b", "main", upstream.to_str().unwrap()]);
        let work = root.join("work");
        sh(&root, &["clone", "-q", upstream.to_str().unwrap(), work.to_str().unwrap()]);
        sh(&work, &["config", "user.name", "Ana"]);
        sh(&work, &["config", "user.email", "ana@example.com"]);
        fs::write(work.join("README"), "Hello World!\n").unwrap();
        fs::write(work.join(".gitignore"), ".env\n").unwrap();
        sh(&work, &["add", "-A"]);
        sh(&work, &["commit", "-q", "-m", "First"]);
        sh(&work, &["push", "-q", "origin", "HEAD:main"]);
        sh(&work, &["checkout", "-q", "-b", "feature/greeting"]);
        fs::write(work.join("plan.md"), "Add a Spanish greeting.\n").unwrap();
        sh(&work, &["add", "plan.md"]);
        sh(&work, &["commit", "-q", "-m", "Add the plan"]);
        fs::write(work.join("README"), "Hello World!\nHola Mundo!\n").unwrap();
        fs::write(work.join("greet.txt"), "hola\n").unwrap();
        fs::write(work.join(".env"), "KEY=never-leaves\n").unwrap();
        (root, work)
    }

    #[test]
    fn a_checkpoint_carries_the_commit_not_pushed_and_the_changes_and_moves_nothing() {
        let (root, work) = session_repo();
        let index_before = fs::read(work.join(".git/index")).unwrap();
        let objects_before = sh(&work, &["count-objects", "-v"]);
        let made = make_checkpoint(&work.join("."), "2026-12-05T10:20:00.000Z").unwrap();
        let Made::Checkpoint { body, .. } = made else { panic!("no checkpoint") };
        // Nothing in the checkout moved: its index, its objects.
        assert_eq!(fs::read(work.join(".git/index")).unwrap(), index_before);
        assert_eq!(sh(&work, &["count-objects", "-v"]), objects_before);
        assert_eq!(body.get_string("branch").as_deref(), Some("feature/greeting"));
        assert_eq!(body.get_f64("commitCount"), Some(1.0));
        let commits = body.get("commits").and_then(|c| c.as_arr()).unwrap();
        assert_eq!(commits[0].get_string("subject").as_deref(), Some("Add the plan"));
        let changes = body.get("changes").unwrap();
        let files: Vec<String> = changes.get("files").and_then(|f| f.as_arr()).unwrap().iter().filter_map(|f| f.get_string("path")).collect();
        assert_eq!(files, vec!["README".to_string(), "greet.txt".to_string()]);
        // The bundle fetches into the repository, which has what it stands on.
        let bundle = crate::crypto::base64_decode(&body.get_string("bundle").unwrap()).unwrap();
        let file = root.join("code.bundle");
        fs::write(&file, &bundle).unwrap();
        let upstream = root.join("upstream.git");
        sh(&upstream, &["fetch", "-q", file.to_str().unwrap(), "refs/hx/*:refs/hx/*"]);
        let tip = body.get_string("tip").unwrap();
        assert_eq!(sh(&upstream, &["rev-parse", "refs/hx/changes"]), tip);
        assert_eq!(sh(&upstream, &["show", &format!("{}:README", tip)]), "Hello World!\nHola Mundo!");
        assert_eq!(sh(&upstream, &["show", &format!("{}:greet.txt", tip)]), "hola");
        // Never an ignored file.
        assert!(!sh(&upstream, &["ls-tree", "-r", "--name-only", &tip]).contains(".env"));
        assert_eq!(body.get("base").and_then(|b| b.as_arr()).map(|b| b.len()), Some(1));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_state_gives_the_same_fingerprint_and_a_change_a_new_one() {
        let (root, work) = session_repo();
        let fp = |at: &str| match make_checkpoint(&work, at).unwrap() {
            Made::Checkpoint { fingerprint, .. } => fingerprint,
            Made::Nothing(why) => panic!("{}", why),
        };
        let a = fp("2026-12-05T10:20:00.000Z");
        assert_eq!(fp("2026-12-05T10:21:00.000Z"), a);
        fs::write(work.join("greet.txt"), "hola, mundo\n").unwrap();
        assert_ne!(fp("2026-12-05T10:22:00.000Z"), a);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_pushed_and_clean_session_sends_its_head_with_no_bundle() {
        let (root, work) = session_repo();
        fs::remove_file(work.join("greet.txt")).unwrap();
        sh(&work, &["checkout", "-q", "--", "README"]);
        sh(&work, &["push", "-q", "-u", "origin", "feature/greeting"]);
        let Made::Checkpoint { body, .. } = make_checkpoint(&work, "2026-12-05T10:20:00.000Z").unwrap() else { panic!() };
        assert!(body.get("bundle").unwrap().is_null());
        assert!(body.get("changes").unwrap().is_null());
        assert_eq!(body.get_f64("commitCount"), Some(0.0));
        assert_eq!(body.get_string("tip"), body.get_string("head"));
        assert_eq!(body.get_string("upstream").as_deref(), Some("origin/feature/greeting"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nothing_for_a_folder_that_is_no_repository_or_has_no_remote() {
        let plain = temp("plain");
        assert!(matches!(make_checkpoint(&plain, "2026-12-05T10:20:00.000Z").unwrap(), Made::Nothing(_)));
        sh(&plain, &["init", "-q"]);
        fs::write(plain.join("a"), "a").unwrap();
        sh(&plain, &["add", "a"]);
        sh(&plain, &["commit", "-q", "-m", "a"]);
        assert!(matches!(make_checkpoint(&plain, "2026-12-05T10:20:00.000Z").unwrap(), Made::Nothing(_)));
        let _ = fs::remove_dir_all(&plain);
    }

    #[test]
    fn a_remote_keeps_no_credential() {
        assert_eq!(without_credential("https://x-access-token:ghs_abc@github.com/acme/shop.git"), "https://github.com/acme/shop.git");
        assert_eq!(without_credential("git@github.com:acme/shop.git"), "git@github.com:acme/shop.git");
        assert_eq!(without_credential("https://github.com/acme/shop.git"), "https://github.com/acme/shop.git");
    }

    #[test]
    fn the_queue_asks_once_per_turn_and_waits_between_turns() {
        let q = CodeQueue::default();
        q.want("claude-cli", "s1", "/tmp/x");
        let first = q.next_due(Duration::from_millis(50)).expect("due at once");
        assert_eq!(first.session_id, "s1");
        // Asked again at once: its next turn waits CHECK_EVERY_MS.
        q.want("claude-cli", "s1", "/tmp/x");
        assert!(q.next_due(Duration::from_millis(50)).is_none());
        q.forget("claude-cli:s1");
        assert!(q.next_due(Duration::from_millis(10)).is_none());
    }

    #[test]
    fn the_folder_is_the_transcripts_newest() {
        let dir = temp("transcript");
        let path = dir.join("s.jsonl");
        let mut f = fs::File::create(&path).unwrap();
        writeln!(f, "{{\"type\":\"user\",\"cwd\":\"/a\"}}").unwrap();
        writeln!(f, "{{\"type\":\"assistant\",\"cwd\":\"/b\"}}").unwrap();
        writeln!(f, "{{\"type\":\"summary\"}}").unwrap();
        assert_eq!(cwd_of_transcript(path.to_str().unwrap()).as_deref(), Some("/b"));
        assert_eq!(expand_home("~/work"), homedir().join("work").to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
    }
}
