//! `hx git setup` (with `--remove`) and `hx git status`: Work Locally on this
//! laptop. Setup makes the laptop's key for code in its chip, registers its
//! public half with let.ai, and writes git's settings for the door: git asks
//! `hx git-credential` for a password there and asks nothing else, and every
//! commit made in a clone from the door carries the name and no-reply address
//! let.ai gave.
//!
//! ```ini
//! [credential "https://git.let.ai"]
//! 	helper =
//! 	helper = !hx git-credential
//! 	useHttpPath = true
//! [includeIf "hasconfig:remote.*.url:https://git.let.ai/**"]
//! 	path = ~/.config/hx/git-identity
//! ```
//!
//! The lines go into the person's global git settings through git itself
//! (`git config --global`), so git's own quoting, locking and choice of file
//! hold. Setup takes out any earlier copy first, so they are there once
//! however often it runs, and the lines it wrote for another door (a local
//! stack's door that moved), so they are there for one door. `--remove` has
//! let.ai revoke the key, deletes it from the chip, and takes the lines of
//! every door and the identity file out.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::commands::{flag, has_flag};
use crate::laptop_facts::{read_laptop_facts, LaptopFacts};
use crate::laptop_key::{delete_laptop_key, open_laptop_key, LaptopKey};
use crate::logger::say;
use crate::work_locally::{door_origin, read_saved, read_status, register_key, remove_key, remove_saved, write_saved, KeyRemoved, Lane, Saved, DOOR};

/// The identity file the includeIf names, as git expands it.
pub const IDENTITY_PATH: &str = "~/.config/hx/git-identity";
/// A local stack's identity, beside the one from let.ai.
pub const LOCAL_IDENTITY_PATH: &str = "~/.config/hx/git-identity-local";

/// `hasconfig:remote.*.url` in an includeIf came with git 2.36.
pub const GIT_FLOOR: (u32, u32) = (2, 36);

// ── git ─────────────────────────────────────────────────────────────────────

/// How hx runs git: the program, the folder it runs in (the home folder, so
/// no repository's own settings are read), and what every call adds to the
/// environment (a test points the global settings and the home at its own).
pub struct Git {
    pub program: String,
    pub dir: PathBuf,
    pub envs: Vec<(String, String)>,
}

impl Git {
    pub fn system() -> Git {
        Git { program: "git".to_string(), dir: crate::home::homedir().to_path_buf(), envs: Vec::new() }
    }

    fn run(&self, args: &[&str]) -> Result<Output, String> {
        let mut cmd = Command::new(&self.program);
        cmd.args(args).current_dir(&self.dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // git's messages in English, so a missing section reads the same everywhere.
        cmd.env("LC_ALL", "C").env("LANGUAGE", "");
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        cmd.output().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "git is not installed on this laptop.".to_string()
            } else {
                format!("could not run git: {}", e)
            }
        })
    }

    /// Run git; Err with git's own last line when it fails.
    fn ok(&self, args: &[&str]) -> Result<String, String> {
        let out = self.run(args)?;
        if !out.status.success() {
            return Err(git_failure(&out));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// git's version as (major, minor).
    pub fn version(&self) -> Result<(u32, u32), String> {
        let text = self.ok(&["--version"])?;
        parse_git_version(&text).ok_or_else(|| format!("could not read git's version from \"{}\".", text.trim()))
    }
}

fn git_failure(out: &Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    if last.is_empty() {
        format!("git failed ({}).", out.status)
    } else {
        format!("git failed: {}", last)
    }
}

/// `git version 2.47.1`, `git version 2.39.5 (Apple Git-154)` and
/// `git version 2.47.1.windows.1` alike.
pub fn parse_git_version(text: &str) -> Option<(u32, u32)> {
    let v = text.trim().strip_prefix("git version ")?;
    let mut parts = v.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

// ── The lines in git's settings ─────────────────────────────────────────────

/// The settings for one door: its address, the helper git runs there, and
/// the identity file commits in its clones read.
pub struct ConfigLines<'a> {
    pub door: &'a str,
    pub helper: &'a str,
    pub identity: &'a str,
}

fn credential_section(door: &str) -> String {
    format!("credential.{}", door)
}

fn identity_section(door: &str) -> String {
    format!("includeIf.hasconfig:remote.*.url:{}/**", door)
}

/// The helper line `hx git setup` writes: `!hx git-credential`, with
/// `--local` for a local stack.
pub fn helper_for(local: bool) -> String {
    format!("!{} git-credential{}", crate::bin_name(), if local { " --local" } else { "" })
}

/// The identity file `hx git setup` names: let.ai's, or a local stack's.
pub fn identity_for(local: bool) -> &'static str {
    if local {
        LOCAL_IDENTITY_PATH
    } else {
        IDENTITY_PATH
    }
}

/// Take one section out of the global settings. True when it was there.
fn remove_section(git: &Git, section: &str) -> Result<bool, String> {
    let out = git.run(&["config", "--global", "--remove-section", section])?;
    if out.status.success() {
        Ok(true)
    } else if String::from_utf8_lossy(&out.stderr).contains("no such section") {
        Ok(false)
    } else {
        Err(git_failure(&out))
    }
}

/// Take the door's sections out of the global settings. True when there was one.
pub fn remove_config(git: &Git, door: &str) -> Result<bool, String> {
    let mut removed = false;
    for section in [credential_section(door), identity_section(door)] {
        removed |= remove_section(git, &section)?;
    }
    Ok(removed)
}

/// The sections of the global settings that setup wrote for another door
/// with the same helper line, as (door, section): a `credential.<door>`
/// section that holds `lines.helper`, and an includeIf for `<door>/**` that
/// names `lines.identity`. A section the person wrote holds neither, and the
/// lines of the other connection (let.ai's or a local stack's) have a helper
/// line and an identity file of their own.
fn other_doors(git: &Git, lines: &ConfigLines) -> Result<Vec<(String, String)>, String> {
    let out = git.run(&["config", "--global", "--null", "--get-regexp", "^(credential|includeif)\\..+\\.(helper|path)$"])?;
    // 1: no such key, or no global settings at all.
    if !out.status.success() && out.status.code() != Some(1) {
        return Err(git_failure(&out));
    }
    let mut found: Vec<(String, String)> = Vec::new();
    // `key\nvalue\0` for each line; git writes the section's own name in lower case.
    for entry in out.stdout.split(|b| *b == 0) {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
        let credential = key.strip_prefix("credential.").and_then(|r| r.strip_suffix(".helper")).filter(|_| value == lines.helper);
        let identity = key.strip_prefix("includeif.hasconfig:remote.*.url:").and_then(|r| r.strip_suffix("/**.path")).filter(|_| value == lines.identity);
        let found_here = match (credential, identity) {
            (Some(door), _) => (door.to_string(), credential_section(door)),
            (_, Some(door)) => (door.to_string(), identity_section(door)),
            _ => continue,
        };
        if found_here.0 != lines.door && !found.contains(&found_here) {
            found.push(found_here);
        }
    }
    Ok(found)
}

/// Take out what `other_doors` found. Returns the doors where git asked hx
/// for a password until now, each once.
fn remove_sections(git: &Git, sections: Vec<(String, String)>) -> Result<Vec<String>, String> {
    let mut asked: Vec<String> = Vec::new();
    for (door, section) in sections {
        if remove_section(git, &section)? && section.starts_with("credential.") && !asked.contains(&door) {
            asked.push(door);
        }
    }
    Ok(asked)
}

/// Write the door's lines once: any earlier copy goes first, so the sections
/// also come last in the file, after any helper set for every address. The
/// lines setup wrote with the same helper for any other door go too, so git
/// asks hx at one door for each connection. Returns the other doors where
/// git asked hx until now.
pub fn write_config(git: &Git, lines: &ConfigLines) -> Result<Vec<String>, String> {
    remove_config(git, lines.door)?;
    let others = remove_sections(git, other_doors(git, lines)?)?;
    let credential = credential_section(lines.door);
    let helper = format!("{}.helper", credential);
    git.ok(&["config", "--global", "--add", &helper, ""])?;
    git.ok(&["config", "--global", "--add", &helper, lines.helper])?;
    git.ok(&["config", "--global", &format!("{}.useHttpPath", credential), "true"])?;
    git.ok(&["config", "--global", &format!("{}.path", identity_section(lines.door)), lines.identity])?;
    Ok(others)
}

/// The identity file the door's includeIf names, as git expands its `~`;
/// None when the global settings have no such line.
pub fn identity_file(git: &Git, door: &str) -> Result<Option<PathBuf>, String> {
    let out = git.run(&["config", "--global", "--type=path", "--get", &format!("{}.path", identity_section(door))])?;
    if !out.status.success() {
        // 1: no such key.
        return if out.status.code() == Some(1) { Ok(None) } else { Err(git_failure(&out)) };
    }
    let path = String::from_utf8_lossy(&out.stdout).trim_end_matches(['\r', '\n']).to_string();
    Ok(if path.is_empty() { None } else { Some(PathBuf::from(path)) })
}

/// The identity file: the name and the no-reply address, written by git so
/// any name is quoted as git reads it back.
pub fn write_identity(git: &Git, path: &Path, name: &str, email: &str) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| crate::fsutil::node_error(&e, "mkdir", dir))?;
    }
    let _ = fs::remove_file(path);
    let file = path.to_string_lossy().into_owned();
    git.ok(&["config", "--file", &file, "user.name", name])?;
    git.ok(&["config", "--file", &file, "user.email", email])?;
    Ok(())
}

/// The helpers git runs for the door, in the order it runs them: every
/// `credential.helper` that applies there, read in git's own order, an empty
/// one clearing the list as git does.
pub fn helpers_for(git: &Git, door: &str) -> Result<Vec<String>, String> {
    let out = git.run(&["config", "--get-regexp", "^credential\\..*helper$"])?;
    if !out.status.success() && out.status.code() != Some(1) {
        return Err(git_failure(&out));
    }
    let mut helpers: Vec<String> = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let (key, value) = match line.split_once(' ') {
            Some((k, v)) => (k, v),
            None => (line, ""),
        };
        let lower = key.to_ascii_lowercase();
        let applies = if lower == "credential.helper" {
            true
        } else {
            match lower.strip_prefix("credential.").and_then(|r| r.strip_suffix(".helper")) {
                Some(url) => url_covers(url, door),
                None => false,
            }
        };
        if !applies {
            continue;
        }
        if value.is_empty() {
            helpers.clear();
        } else {
            helpers.push(value.to_string());
        }
    }
    Ok(helpers)
}

/// Whether a `credential.<url>` section applies to the door's address: the
/// same scheme and host, a host pattern git would match, or a path under it.
fn url_covers(url: &str, door: &str) -> bool {
    let url = url.trim_end_matches('/').to_ascii_lowercase();
    let door = door.to_ascii_lowercase();
    if url == door || url.starts_with(&format!("{}/", door)) {
        return true;
    }
    if !url.contains("://") {
        // `credential.git.let.ai.helper`: a host alone.
        return door.split_once("://").map(|(_, host)| host == url).unwrap_or(false);
    }
    // `credential.https://*.let.ai.helper`: one label of a wildcard per `*`.
    match (url.split_once("://"), door.split_once("://")) {
        (Some((us, uh)), Some((ds, dh))) if us == ds => {
            let uh = uh.split('/').next().unwrap_or("");
            let ul: Vec<&str> = uh.split('.').collect();
            let dl: Vec<&str> = dh.split('.').collect();
            uh.contains('*') && ul.len() == dl.len() && ul.iter().zip(dl.iter()).all(|(u, d)| *u == "*" || u == d)
        }
        _ => false,
    }
}

// ── What setup says ─────────────────────────────────────────────────────────

/// Where the key lives, in words.
pub fn chip_place(chip: &str) -> &'static str {
    match chip {
        "secure-enclave" => "this Mac's Secure Enclave",
        "tpm2" => "this laptop's TPM 2.0 chip",
        _ => "this laptop's chip",
    }
}

fn os_words(facts: &LaptopFacts) -> String {
    let named = |label: &str, version: &str| if version.is_empty() { label.to_string() } else { format!("{} {}", label, version) };
    match facts.os {
        "macos" => named("macOS", &facts.version),
        "windows" => match facts.edition.as_deref().filter(|e| !e.is_empty()) {
            // `11 24H2` and `Pro` read as `Windows 11 Pro 24H2`.
            Some(e) => match facts.version.split_once(' ') {
                Some((major, release)) => format!("Windows {} {} {}", major, e, release),
                None => named(&format!("Windows {}", facts.version).trim_end().to_string(), e),
            },
            None => named("Windows", &facts.version),
        },
        _ => match facts.distro.as_deref().filter(|d| !d.is_empty()) {
            Some(d) => named(&distro_name(d), facts.distro_version.as_deref().unwrap_or("")),
            None => named("Linux", &facts.version),
        },
    }
}

fn distro_name(id: &str) -> String {
    match id {
        "ubuntu" => "Ubuntu".to_string(),
        "debian" => "Debian".to_string(),
        "fedora" => "Fedora".to_string(),
        "rhel" => "Red Hat Enterprise Linux".to_string(),
        "arch" => "Arch Linux".to_string(),
        "opensuse-leap" => "openSUSE Leap".to_string(),
        "opensuse-tumbleweed" => "openSUSE Tumbleweed".to_string(),
        "linuxmint" => "Linux Mint".to_string(),
        "pop" => "Pop!_OS".to_string(),
        other => {
            let mut c = other.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => String::new(),
            }
        }
    }
}

/// The laptop's checks in one line: `disk encrypted (FileVault), macOS 15.2`.
pub fn checks_words(facts: &LaptopFacts) -> String {
    let disk = match (facts.disk_encrypted, facts.encryption.as_deref()) {
        (Some(true), Some(e)) if !e.is_empty() => format!("disk encrypted ({})", e),
        (Some(true), _) => "disk encrypted".to_string(),
        (Some(false), _) => "disk not encrypted".to_string(),
        (None, _) => "disk encryption unknown".to_string(),
    };
    format!("{}, {}", disk, os_words(facts))
}

/// What fails the checks hx reads itself, and what to do about it; None
/// when the laptop passes. let.ai checks the system's version.
pub fn failed_check(facts: &LaptopFacts) -> Option<String> {
    let name = crate::bin_name();
    match facts.disk_encrypted {
        Some(true) => None,
        Some(false) => {
            let fix = match facts.os {
                "macos" => "Turn on FileVault".to_string(),
                "windows" => "Turn on BitLocker for the system drive".to_string(),
                _ => "Put the system disk on LUKS".to_string(),
            };
            Some(format!("this laptop's disk is not encrypted, so it cannot hold customers' code. {}, then run `{} git setup` again.", fix, name))
        }
        None => Some(format!("{} cannot tell whether this laptop's disk is encrypted, so it cannot hold customers' code.", name)),
    }
}

// ── hx git setup ────────────────────────────────────────────────────────────

/// Everything setup does past reading the laptop: the checks, the key at
/// let.ai, git's lines and the identity file. Returns what to keep and the
/// three lines to say; the caller keeps it.
pub fn setup_laptop(git: &Git, lane: &Lane, key: &dyn LaptopKey, facts: &LaptopFacts, door: &str) -> Result<(Saved, Vec<String>), String> {
    if let Some(why) = failed_check(facts) {
        return Err(why);
    }
    let registered = register_key(lane, key, &facts.to_json())?;
    let others = write_config(git, &ConfigLines { door, helper: &helper_for(lane.local), identity: identity_for(lane.local) })?;
    let file = identity_file(git, door)?.ok_or("git did not keep the identity line.")?;
    write_identity(git, &file, &registered.name, &registered.email)?;
    let saved = Saved { key_id: registered.key_id, chip: key.chip().to_string(), door: door.to_string(), gateway: lane.gateway.clone() };
    let mut lines = vec![
        format!("The key for code is in {}.", chip_place(key.chip())),
        format!("This laptop: {}.", checks_words(facts)),
        format!("git asks {} for its password at {} from now on.", crate::bin_name(), door),
    ];
    lines.extend(others.iter().map(|other| format!("git no longer asks {} for a password at {}.", crate::bin_name(), other)));
    Ok((saved, lines))
}

/// The door of a command: `--door <url>`, else what setup saved, else
/// git.let.ai. A local stack's door has no default.
fn door_for(args: &[String], local: bool) -> Result<String, String> {
    let name = crate::bin_name();
    if let Some(d) = flag(args, "door") {
        return door_origin(&d).ok_or_else(|| format!("--door takes an address like https://git.let.ai (http only to this machine), not \"{}\".", d));
    }
    if let Some(saved) = read_saved(local) {
        return Ok(saved.door);
    }
    if local {
        return Err(format!("say where the local stack's door is: `{} git setup --local --door http://localhost:<port>`.", name));
    }
    Ok(DOOR.to_string())
}

fn require_git(git: &Git) -> Result<(), String> {
    let (major, minor) = git.version()?;
    if (major, minor) < GIT_FLOOR {
        return Err(format!("git {}.{} is too old for Work Locally; it needs git {}.{} or newer.", major, minor, GIT_FLOOR.0, GIT_FLOOR.1));
    }
    Ok(())
}

fn cmd_setup(name: &str, args: &[String]) -> Result<i32, String> {
    let local = has_flag(args, "local");
    if has_flag(args, "remove") {
        return cmd_remove(args, local);
    }
    let lane = Lane::read(local)?;
    let door = door_for(args, local)?;
    let git = Git::system();
    require_git(&git)?;
    let key = open_laptop_key(true)?;
    let facts = read_laptop_facts();
    let (saved, lines) = setup_laptop(&git, &lane, key.as_ref(), &facts, &door)?;
    write_saved(local, &saved)?;
    for line in lines {
        say(&line);
    }
    let others: Vec<String> = helpers_for(&git, &door).unwrap_or_default().into_iter().filter(|h| *h != helper_for(local)).collect();
    if !others.is_empty() {
        say(&format!("git also asks {} there, which may keep the password. Take it out of git's settings, then run `{} git setup` again.", others.join(", "), name));
    }
    Ok(0)
}

// ── hx git setup --remove ───────────────────────────────────────────────────

/// Take the door's lines and the identity file out, and the lines setup
/// wrote with the same helper for any other door. Returns whether the door
/// had anything to take, and the other doors where git asked hx until now.
pub fn remove_laptop(git: &Git, lines: &ConfigLines) -> Result<(bool, Vec<String>), String> {
    let others = other_doors(git, lines)?;
    // The identity files the includeIfs name, read while they are there.
    let identity = identity_file(git, lines.door).ok().flatten();
    let mut other_files: Vec<PathBuf> = Vec::new();
    for (door, _) in &others {
        if let Some(p) = identity_file(git, door).ok().flatten() {
            other_files.push(p);
        }
    }
    let removed = remove_config(git, lines.door)?;
    let gone = remove_sections(git, others)?;
    let had_identity = match identity {
        Some(p) => fs::remove_file(&p).is_ok(),
        None => false,
    };
    for p in other_files {
        let _ = fs::remove_file(&p);
    }
    Ok((removed || had_identity, gone))
}

/// `--remove`, in its order: let.ai revokes the key setup registered, the
/// key leaves the chip (unless git still uses it at `other_door`, set up
/// beside this one), then git's lines and the identity file go, at
/// `config.door` and at any other door setup wrote them for with the same
/// helper. When let.ai cannot be told, the key is deleted all the same.
/// Returns the lines to say, and whether the chip refused to delete the key.
pub fn remove_everything(
    git: &Git,
    config: &ConfigLines,
    lane: Result<&Lane, &str>,
    saved: Option<&Saved>,
    other_door: Option<&str>,
    delete_key: &dyn Fn() -> Result<(), String>,
) -> Result<(Vec<String>, bool), String> {
    let door = config.door;
    let mut lines = Vec::new();
    let mut failed = false;
    if let Some(s) = saved {
        let told = match lane {
            Ok(l) => remove_key(l, &s.key_id),
            Err(why) => Err(why.to_string()),
        };
        lines.push(match told {
            Ok(KeyRemoved::Revoked) => "let.ai revoked this laptop's key and ended its Allows.".to_string(),
            // let.ai holds no such key for this connection: nothing stays listed there.
            Ok(KeyRemoved::NotHeld(words)) => format!("let.ai answered: {}", words),
            Err(why) => format!("{} This laptop's key stays listed at let.ai until someone presses Disconnect in Settings \u{203a} Devices.", why),
        });
    }
    let place = chip_place(saved.map(|s| s.chip.as_str()).unwrap_or(""));
    match other_door {
        Some(other) => lines.push(format!("The key for code stays in {}: git still uses it at {}.", place, other)),
        None => match delete_key() {
            Ok(()) if saved.is_some() => lines.push(format!("The key for code is deleted from {}.", place)),
            Ok(()) => {}
            Err(e) => {
                failed = true;
                lines.push(format!("The key for code could not be deleted from {}: {}", place, e));
            }
        },
    }
    let (removed, others) = remove_laptop(git, config)?;
    lines.push(if removed || saved.is_some() {
        format!("git no longer asks {} for a password at {}.", crate::bin_name(), door)
    } else {
        format!("Work Locally was not set up for {} on this laptop.", door)
    });
    lines.extend(others.iter().map(|other| format!("git no longer asks {} for a password at {}.", crate::bin_name(), other)));
    Ok((lines, failed))
}

fn cmd_remove(args: &[String], local: bool) -> Result<i32, String> {
    let door = door_for(args, local)?;
    let git = Git::system();
    let saved = read_saved(local);
    let lane = Lane::read(local);
    let lane = match &lane {
        Ok(l) => Ok(l),
        Err(_) => Err("This laptop is not connected to let.ai."),
    };
    let other_door = read_saved(!local).map(|s| s.door);
    let helper = helper_for(local);
    let config = ConfigLines { door: &door, helper: &helper, identity: identity_for(local) };
    let (lines, failed) = remove_everything(&git, &config, lane, saved.as_ref(), other_door.as_deref(), &delete_laptop_key)?;
    remove_saved(local);
    for line in lines {
        say(&line);
    }
    Ok(if failed { 1 } else { 0 })
}

// ── hx git status ───────────────────────────────────────────────────────────

/// An Allow's end in the laptop's own time: `21:05` today, else the date too.
pub fn until_words(until: &str, now: chrono::DateTime<chrono::Local>) -> String {
    match chrono::DateTime::parse_from_rfc3339(until) {
        Ok(t) => {
            let local = t.with_timezone(&chrono::Local);
            if local.date_naive() == now.date_naive() {
                local.format("%H:%M").to_string()
            } else {
                local.format("%Y-%m-%d %H:%M").to_string()
            }
        }
        Err(_) => until.to_string(),
    }
}

fn cmd_status(name: &str, args: &[String]) -> Result<i32, String> {
    let local = has_flag(args, "local");
    let saved = match read_saved(local) {
        Some(s) => s,
        None => {
            say(&format!("Work Locally is not set up on this laptop. Run `{} git setup{}`.", name, if local { " --local --door <address>" } else { "" }));
            return Ok(0);
        }
    };
    let git = Git::system();
    let mut rows: Vec<(String, String)> = Vec::new();
    let key = open_laptop_key(false);
    rows.push((
        "Key for code".to_string(),
        match &key {
            Ok(k) => format!("in {}", chip_place(k.chip())),
            Err(e) => e.clone(),
        },
    ));
    rows.push(("This laptop".to_string(), checks_words(&read_laptop_facts())));
    let helpers = helpers_for(&git, &saved.door).unwrap_or_default();
    rows.push((
        "git".to_string(),
        if helpers == vec![helper_for(local)] {
            format!("asks {} for its password at {}", name, saved.door)
        } else if helpers.contains(&helper_for(local)) {
            format!("asks {} and also {} at {}", name, helpers.iter().filter(|h| **h != helper_for(local)).cloned().collect::<Vec<_>>().join(", "), saved.door)
        } else {
            format!("does not ask {} at {}. Run `{} git setup`", name, saved.door, name)
        },
    ));
    let answer = match (&key, Lane::read(local)) {
        (Ok(k), Ok(lane)) => read_status(&lane, k.as_ref()).map(Some),
        (_, Err(e)) => Err(e),
        (Err(_), _) => Ok(None),
    };
    match answer {
        Ok(Some(status)) => {
            rows.push((
                "At let.ai".to_string(),
                match status.keys.iter().find(|k| k.key_id == saved.key_id) {
                    Some(k) => format!("the key in {} is registered", chip_place(&k.chip)),
                    None => format!("the key is not registered. Run `{} git setup`", name),
                },
            ));
            let now = chrono::Local::now();
            if status.allows.is_empty() {
                rows.push(("Allowed today".to_string(), "nothing yet".to_string()));
            }
            for (i, allow) in status.allows.iter().enumerate() {
                rows.push((if i == 0 { "Allowed today" } else { "" }.to_string(), format!("{}, until {}", allow.path, until_words(&allow.until, now))));
            }
        }
        Ok(None) => {}
        Err(e) => rows.push(("At let.ai".to_string(), e)),
    }
    crate::commands::print_status_table(&rows, None);
    Ok(0)
}

// ── hx git ──────────────────────────────────────────────────────────────────

fn git_help(name: &str) {
    say(&format!("{} git — Work Locally: git reaches customers' code at {} with this laptop's key", name, DOOR));
    say("");
    say("  setup      Make the key in this laptop's chip, register it with let.ai,");
    say(&format!("             and let git ask {} for a password at {}", name, DOOR));
    say("             --remove  let.ai revokes the key, it leaves the chip, and git's");
    say("                       lines and the identity file go");
    say("  status     The key and its chip, this laptop's checks, today's Allows");
    say("");
    say("  --local    setup/status: against the local stack (`connect --local`),");
    say("             whose door --door names (http://localhost:<port>)");
}

/// `hx git setup [--remove] [--local] [--door <url>]` and `hx git status [--local]`.
pub fn cmd_git(name: &str, args: &[String]) -> Result<i32, String> {
    match args.get(2).map(|s| s.as_str()) {
        Some("setup") => cmd_setup(name, args),
        Some("status") => cmd_status(name, args),
        None | Some("help") | Some("--help") | Some("-h") => {
            git_help(name);
            Ok(0)
        }
        Some(other) => {
            say(&format!("unknown command: git {}", other));
            say(&format!("run `{} git help` for the full list.", name));
            std::process::exit(64);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::laptop_key::test_key::TestKey;
    use crate::work_locally::stand_in;

    /// A folder of the test's own, with git's global settings and home in it.
    pub struct Sandbox {
        pub root: PathBuf,
        pub git: Git,
    }

    impl Sandbox {
        pub fn new(name: &str) -> Sandbox {
            let root = std::env::temp_dir().join(format!("hx-git-{}-{}", name, crate::crypto::random_uuid()));
            let home = root.join("home");
            fs::create_dir_all(&home).unwrap();
            let s = |p: &Path| p.to_string_lossy().into_owned();
            let envs = vec![
                ("HOME".to_string(), s(&home)),
                ("XDG_CONFIG_HOME".to_string(), s(&home.join(".config"))),
                ("GIT_CONFIG_GLOBAL".to_string(), s(&home.join(".gitconfig"))),
                ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
            ];
            Sandbox { root, git: Git { program: "git".to_string(), dir: home, envs } }
        }

        pub fn home(&self) -> PathBuf {
            self.root.join("home")
        }

        pub fn global_config(&self) -> String {
            fs::read_to_string(self.home().join(".gitconfig")).unwrap_or_default()
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// git on this machine, new enough for the includeIf; None (and a note)
    /// where a runner has none.
    pub fn usable_git() -> Option<(u32, u32)> {
        match Git::system().version() {
            Ok(v) if v >= GIT_FLOOR => Some(v),
            Ok(v) => {
                eprintln!("git {}.{} is older than {}.{}: skipped", v.0, v.1, GIT_FLOOR.0, GIT_FLOOR.1);
                None
            }
            Err(e) => {
                eprintln!("{}: skipped", e);
                None
            }
        }
    }

    pub fn facts(encrypted: Option<bool>) -> LaptopFacts {
        LaptopFacts {
            name: "Test laptop".to_string(),
            os: "macos",
            version: "15.2".to_string(),
            build: Some("24C101".to_string()),
            edition: None,
            distro: None,
            distro_version: None,
            disk_encrypted: encrypted,
            encryption: encrypted.filter(|e| *e).map(|_| "FileVault".to_string()),
        }
    }

    const DOC_LINES: &str = "[credential \"https://git.let.ai\"]\n\thelper = \n\thelper = !hx git-credential\n\tuseHttpPath = true\n[includeIf \"hasconfig:remote.*.url:https://git.let.ai/**\"]\n\tpath = ~/.config/hx/git-identity\n";

    /// The lines of the doc comment: let.ai's door, its helper, its identity file.
    fn doc() -> ConfigLines<'static> {
        ConfigLines { door: DOOR, helper: "!hx git-credential", identity: IDENTITY_PATH }
    }

    fn doc_lines(git: &Git) -> Result<(), String> {
        write_config(git, &doc()).map(|_| ())
    }

    #[test]
    fn git_versions_are_read_from_every_build() {
        assert_eq!(parse_git_version("git version 2.47.1\n"), Some((2, 47)));
        assert_eq!(parse_git_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(parse_git_version("git version 2.47.1.windows.1"), Some((2, 47)));
        assert_eq!(parse_git_version("hub version 2.14"), None);
        assert!((2, 35) < GIT_FLOOR && (2, 36) >= GIT_FLOOR && (3, 0) > GIT_FLOOR);
    }

    #[test]
    fn setup_writes_the_doc_lines_once_however_often_it_runs() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("lines");
        doc_lines(&sb.git).unwrap();
        assert_eq!(sb.global_config(), DOC_LINES);
        doc_lines(&sb.git).unwrap();
        doc_lines(&sb.git).unwrap();
        assert_eq!(sb.global_config(), DOC_LINES);
        assert_eq!(helpers_for(&sb.git, DOOR).unwrap(), vec!["!hx git-credential".to_string()]);
    }

    #[test]
    fn setup_keeps_the_persons_own_settings_and_puts_its_lines_last() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("own");
        fs::write(sb.home().join(".gitconfig"), "[user]\n\tname = Ada\n").unwrap();
        doc_lines(&sb.git).unwrap();
        // A helper for every address, added after setup ran.
        sb.git.ok(&["config", "--global", "--add", "credential.helper", "store"]).unwrap();
        assert_eq!(helpers_for(&sb.git, DOOR).unwrap(), vec!["!hx git-credential".to_string(), "store".to_string()]);
        // Setup again: the lines move after it, and git asks hx alone.
        doc_lines(&sb.git).unwrap();
        assert_eq!(sb.global_config(), format!("[user]\n\tname = Ada\n[credential]\n\thelper = store\n{}", DOC_LINES));
        assert_eq!(helpers_for(&sb.git, DOOR).unwrap(), vec!["!hx git-credential".to_string()]);
        assert_eq!(helpers_for(&sb.git, "https://github.com").unwrap(), vec!["store".to_string()], "other addresses keep their helper");
    }

    #[test]
    fn remove_takes_the_lines_and_the_identity_file_out() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove");
        fs::write(sb.home().join(".gitconfig"), "[user]\n\tname = Ada\n").unwrap();
        doc_lines(&sb.git).unwrap();
        let file = identity_file(&sb.git, DOOR).unwrap().expect("the identity line");
        assert_eq!(file, sb.home().join(".config").join("hx").join("git-identity"));
        write_identity(&sb.git, &file, "Ada Lovelace", "ada.lovelace@noreply.example.com").unwrap();
        assert!(file.exists());
        assert_eq!(remove_laptop(&sb.git, &doc()).unwrap(), (true, vec![]));
        assert_eq!(sb.global_config(), "[user]\n\tname = Ada\n");
        assert!(!file.exists());
        // Nothing left: a second remove says so and changes nothing.
        assert_eq!(remove_laptop(&sb.git, &doc()).unwrap(), (false, vec![]));
        assert_eq!(sb.global_config(), "[user]\n\tname = Ada\n");
    }

    /// The lines and the identity file, as setup leaves them.
    fn set_up(sb: &Sandbox) -> PathBuf {
        doc_lines(&sb.git).unwrap();
        let file = identity_file(&sb.git, DOOR).unwrap().unwrap();
        write_identity(&sb.git, &file, "Ada Lovelace", "ada.lovelace@noreply.example.com").unwrap();
        file
    }

    fn saved_at(gateway: &str) -> Saved {
        Saved { key_id: "key-7".into(), chip: "secure-enclave".into(), door: DOOR.into(), gateway: gateway.into() }
    }

    #[test]
    fn remove_has_let_ai_revoke_the_key_then_deletes_it_then_takes_the_lines_out() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove-all");
        let file = set_up(&sb);
        let letai = stand_in::start("device-token", None, |_, _| (200, "{\"revoked\":true}".to_string()));
        let lane = Lane { gateway: letai.url.clone(), token: "device-token".into(), local: false };
        let order = std::cell::RefCell::new(Vec::new());
        let delete = || {
            // The key leaves the chip after let.ai was told, and before git's lines go.
            order.borrow_mut().push((letai.seen.lock().unwrap().len(), sb.global_config().contains("git-credential")));
            Ok(())
        };
        let (lines, failed) = remove_everything(&sb.git, &doc(), Ok(&lane), Some(&saved_at(&letai.url)), None, &delete).unwrap();
        assert_eq!(
            lines,
            vec![
                "let.ai revoked this laptop's key and ended its Allows.",
                "The key for code is deleted from this Mac's Secure Enclave.",
                "git no longer asks hx for a password at https://git.let.ai.",
            ]
        );
        assert!(!failed);
        assert_eq!(order.into_inner(), vec![(1, true)]);
        let seen = letai.seen.lock().unwrap();
        assert_eq!((seen[0].method.as_str(), seen[0].path.as_str()), ("POST", "/git/key/remove"));
        assert_eq!(String::from_utf8_lossy(&seen[0].body), "{\"keyId\":\"key-7\"}");
        assert_eq!(seen[0].header("authorization"), Some("Bearer device-token"));
        assert_eq!(seen[0].header("x-hx-git-signature"), None, "the bearer alone: the key may be gone");
        assert_eq!(sb.global_config(), "");
        assert!(!file.exists());
    }

    #[test]
    fn remove_deletes_the_key_even_when_let_ai_cannot_be_told() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove-offline");
        set_up(&sb);
        // A port nothing listens on.
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://127.0.0.1:{}", l.local_addr().unwrap().port())
        };
        let lane = Lane { gateway: closed.clone(), token: "device-token".into(), local: false };
        let deleted = std::cell::Cell::new(false);
        let delete = || {
            deleted.set(true);
            Ok(())
        };
        let (lines, failed) = remove_everything(&sb.git, &doc(), Ok(&lane), Some(&saved_at(&closed)), None, &delete).unwrap();
        assert_eq!(lines[0], "let.ai did not answer. This laptop's key stays listed at let.ai until someone presses Disconnect in Settings \u{203a} Devices.");
        assert!(deleted.get() && !failed);
        assert_eq!(sb.global_config(), "");
        // Not connected at all: the same, in its own words.
        set_up(&sb);
        let (lines, _) = remove_everything(&sb.git, &doc(), Err("This laptop is not connected to let.ai."), Some(&saved_at(&closed)), None, &delete).unwrap();
        assert!(lines[0].starts_with("This laptop is not connected to let.ai. This laptop's key stays listed"), "{}", lines[0]);
        // A let.ai with no such route answers 404 in no words of its own: it was not told either.
        set_up(&sb);
        let old = stand_in::start("device-token", None, |_, _| {
            (404, "{\"message\":\"Route POST:/api/hx-gateway/git/key/remove not found\",\"error\":\"Not Found\",\"statusCode\":404}".to_string())
        });
        let lane = Lane { gateway: old.url.clone(), token: "device-token".into(), local: false };
        let (lines, _) = remove_everything(&sb.git, &doc(), Ok(&lane), Some(&saved_at(&old.url)), None, &delete).unwrap();
        assert_eq!(lines[0], "This let.ai cannot revoke a key yet. This laptop's key stays listed at let.ai until someone presses Disconnect in Settings \u{203a} Devices.");
    }

    #[test]
    fn remove_shows_let_ai_s_own_words_when_it_holds_no_such_key() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove-not-held");
        set_up(&sb);
        // let.ai answered, so nothing stays listed there: its sentence stands alone.
        let letai = stand_in::start("device-token", None, |_, _| (404, "{\"error\":\"This laptop has no such key for code on let.ai.\"}".to_string()));
        let lane = Lane { gateway: letai.url.clone(), token: "device-token".into(), local: false };
        let deleted = std::cell::Cell::new(false);
        let delete = || {
            deleted.set(true);
            Ok(())
        };
        let (lines, failed) = remove_everything(&sb.git, &doc(), Ok(&lane), Some(&saved_at(&letai.url)), None, &delete).unwrap();
        assert_eq!(
            lines,
            vec![
                "let.ai answered: This laptop has no such key for code on let.ai.",
                "The key for code is deleted from this Mac's Secure Enclave.",
                "git no longer asks hx for a password at https://git.let.ai.",
            ]
        );
        assert!(deleted.get() && !failed);
        assert_eq!(sb.global_config(), "");
    }

    #[test]
    fn remove_keeps_the_key_git_still_uses_elsewhere_and_says_when_the_chip_refuses() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove-keep");
        set_up(&sb);
        let letai = stand_in::start("t", None, |_, _| (200, "{\"revoked\":true}".to_string()));
        let lane = Lane { gateway: letai.url.clone(), token: "t".into(), local: false };
        let never = || -> Result<(), String> { panic!("the key another setup uses was deleted") };
        let (lines, _) = remove_everything(&sb.git, &doc(), Ok(&lane), Some(&saved_at(&letai.url)), Some("http://localhost:8787"), &never).unwrap();
        assert_eq!(lines[1], "The key for code stays in this Mac's Secure Enclave: git still uses it at http://localhost:8787.");
        set_up(&sb);
        let refuses = || -> Result<(), String> { Err("the Secure Enclave refused".to_string()) };
        let (lines, failed) = remove_everything(&sb.git, &doc(), Ok(&lane), Some(&saved_at(&letai.url)), None, &refuses).unwrap();
        assert!(failed);
        assert_eq!(lines[1], "The key for code could not be deleted from this Mac's Secure Enclave: the Secure Enclave refused");
        assert_eq!(sb.global_config(), "", "git's lines go all the same");
    }

    #[test]
    fn remove_with_nothing_set_up_says_so() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove-nothing");
        let ok = || Ok(());
        let (lines, failed) = remove_everything(&sb.git, &doc(), Err("unused"), None, None, &ok).unwrap();
        assert_eq!(lines, vec!["Work Locally was not set up for https://git.let.ai on this laptop."]);
        assert!(!failed);
    }

    #[test]
    fn the_identity_file_holds_any_name_as_git_reads_it() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("identity");
        let file = sb.home().join(".config").join("hx").join("git-identity");
        let name = "Zoë \"Z\" O'Brien; #1 \\ tester";
        write_identity(&sb.git, &file, name, "zoe@noreply.example.com").unwrap();
        let read = |key: &str| sb.git.ok(&["config", "--file", &file.to_string_lossy(), key]).unwrap().trim_end().to_string();
        assert_eq!(read("user.name"), name);
        assert_eq!(read("user.email"), "zoe@noreply.example.com");
    }

    #[test]
    fn helpers_follow_gits_order_and_resets() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("helpers");
        fs::write(
            sb.home().join(".gitconfig"),
            "[credential]\n\thelper = osxkeychain\n[credential \"https://git.let.ai\"]\n\thelper =\n\thelper = !hx git-credential\n[credential \"https://*.let.ai\"]\n\thelper = cache\n[credential \"git.let.ai\"]\n\thelper = store\n",
        )
        .unwrap();
        assert_eq!(helpers_for(&sb.git, DOOR).unwrap(), vec!["!hx git-credential", "cache", "store"]);
        assert_eq!(helpers_for(&sb.git, "https://github.com").unwrap(), vec!["osxkeychain"]);
    }

    #[test]
    fn setup_refuses_a_laptop_that_fails_a_check_before_it_tells_let_ai() {
        let key = TestKey::generate();
        let lane = Lane { gateway: "http://127.0.0.1:9".to_string(), token: "t".to_string(), local: false };
        let git = Git { program: "git-that-is-not-run".to_string(), dir: std::env::temp_dir(), envs: vec![] };
        let unencrypted = setup_laptop(&git, &lane, &key, &facts(Some(false)), DOOR).unwrap_err();
        assert_eq!(unencrypted, "this laptop's disk is not encrypted, so it cannot hold customers' code. Turn on FileVault, then run `hx git setup` again.");
        let unknown = setup_laptop(&git, &lane, &key, &facts(None), DOOR).unwrap_err();
        assert_eq!(unknown, "hx cannot tell whether this laptop's disk is encrypted, so it cannot hold customers' code.");
    }

    #[test]
    fn setup_registers_the_key_signed_by_itself_and_writes_git_settings() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("setup");
        let key = TestKey::generate();
        let letai = stand_in::start("device-token", None, |seen, _| {
            assert_eq!(seen.path, "/git/key");
            (200, "{\"keyId\":\"key-7\",\"identity\":{\"name\":\"Ada Lovelace\",\"email\":\"ada.lovelace@noreply.example.com\"}}".to_string())
        });
        let lane = Lane { gateway: letai.url.clone(), token: "device-token".to_string(), local: false };
        let (saved, lines) = setup_laptop(&sb.git, &lane, &key, &facts(Some(true)), DOOR).unwrap();
        assert_eq!(saved, Saved { key_id: "key-7".into(), chip: "tpm2".into(), door: DOOR.into(), gateway: letai.url.clone() });
        assert_eq!(
            lines,
            vec![
                "The key for code is in this laptop's TPM 2.0 chip.",
                "This laptop: disk encrypted (FileVault), macOS 15.2.",
                "git asks hx for its password at https://git.let.ai from now on.",
            ]
        );
        let seen = letai.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].signed, "signed by the new key over the body's bytes");
        assert_eq!(seen[0].header("authorization"), Some("Bearer device-token"));
        let body = crate::json::Json::parse(&String::from_utf8_lossy(&seen[0].body)).unwrap();
        assert_eq!(body.get_string("chip").as_deref(), Some("tpm2"));
        assert_eq!(body.get("laptop").and_then(|l| l.get_string("encryption")).as_deref(), Some("FileVault"));
        assert_eq!(sb.global_config(), DOC_LINES);
        let file = sb.home().join(".config").join("hx").join("git-identity");
        let identity = fs::read_to_string(file).unwrap();
        assert_eq!(identity, "[user]\n\tname = Ada Lovelace\n\temail = ada.lovelace@noreply.example.com\n");
    }

    #[test]
    fn a_local_stack_gets_its_own_helper_line_and_identity() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("local");
        let key = TestKey::generate();
        let letai = stand_in::start("t", None, |_, _| (200, "{\"keyId\":\"k\",\"identity\":{\"name\":\"Dev\",\"email\":\"dev@noreply.example.com\"}}".to_string()));
        let lane = Lane { gateway: letai.url.clone(), token: "t".to_string(), local: true };
        setup_laptop(&sb.git, &lane, &key, &facts(Some(true)), "http://localhost:8787").unwrap();
        assert_eq!(
            sb.global_config(),
            "[credential \"http://localhost:8787\"]\n\thelper = \n\thelper = !hx git-credential --local\n\tuseHttpPath = true\n[includeIf \"hasconfig:remote.*.url:http://localhost:8787/**\"]\n\tpath = ~/.config/hx/git-identity-local\n"
        );
    }

    /// The lines setup writes at a door, with its helper and identity file.
    fn written(door: &str, helper: &str, identity: &str) -> String {
        format!("[credential \"{d}\"]\n\thelper = \n\thelper = {h}\n\tuseHttpPath = true\n[includeIf \"hasconfig:remote.*.url:{d}/**\"]\n\tpath = {i}\n", d = door, h = helper, i = identity)
    }

    /// A local stack's lines at a door.
    fn local_lines(door: &str) -> String {
        written(door, "!hx git-credential --local", LOCAL_IDENTITY_PATH)
    }

    /// The person's own settings, which hx never takes out: a helper for
    /// another address, and an includeIf of their own.
    const OWN: &str = "[user]\n\tname = Ada\n[credential \"https://github.com\"]\n\thelper = osxkeychain\n[includeIf \"hasconfig:remote.*.url:https://github.com/**\"]\n\tpath = ~/.config/git/work\n";

    #[test]
    fn setup_at_a_new_door_takes_out_the_lines_it_wrote_for_the_old_one() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("move");
        assert_eq!(written(DOOR, "!hx git-credential", IDENTITY_PATH), DOC_LINES);
        // let.ai's door, and a local stack's door as an earlier setup left it,
        // with an includeIf whose credential section is already gone.
        let orphan = "[includeIf \"hasconfig:remote.*.url:http://localhost:8786/**\"]\n\tpath = ~/.config/hx/git-identity-local\n";
        fs::write(sb.home().join(".gitconfig"), format!("{}{}{}{}", OWN, DOC_LINES, local_lines("http://localhost:8787"), orphan)).unwrap();
        let key = TestKey::generate();
        let letai = stand_in::start("t", None, |_, _| (200, "{\"keyId\":\"k\",\"identity\":{\"name\":\"Dev\",\"email\":\"dev@noreply.example.com\"}}".to_string()));
        let lane = Lane { gateway: letai.url.clone(), token: "t".to_string(), local: true };
        let (_, lines) = setup_laptop(&sb.git, &lane, &key, &facts(Some(true)), "http://localhost:8788").unwrap();
        assert_eq!(
            lines,
            vec![
                "The key for code is in this laptop's TPM 2.0 chip.",
                "This laptop: disk encrypted (FileVault), macOS 15.2.",
                "git asks hx for its password at http://localhost:8788 from now on.",
                "git no longer asks hx for a password at http://localhost:8787.",
            ]
        );
        // The local stack's lines are there for its new door alone; let.ai's door and the person's own stay.
        assert_eq!(sb.global_config(), format!("{}{}{}", OWN, DOC_LINES, local_lines("http://localhost:8788")));
        // Setup again at the same door has nothing else to take out.
        let (_, lines) = setup_laptop(&sb.git, &lane, &key, &facts(Some(true)), "http://localhost:8788").unwrap();
        assert_eq!(lines.len(), 3);
        // let.ai's own door moves the same way, and leaves the local stack's lines.
        let moved = ConfigLines { door: "https://git.example.com", helper: "!hx git-credential", identity: IDENTITY_PATH };
        assert_eq!(write_config(&sb.git, &moved).unwrap(), vec![DOOR.to_string()]);
        assert_eq!(
            sb.global_config(),
            format!("{}{}{}", OWN, local_lines("http://localhost:8788"), written("https://git.example.com", "!hx git-credential", IDENTITY_PATH))
        );
    }

    #[test]
    fn remove_takes_out_the_lines_of_every_door_setup_wrote() {
        if usable_git().is_none() {
            return;
        }
        let sb = Sandbox::new("remove-doors");
        // As an earlier hx left it after setup at two doors of a local stack in turn, beside let.ai's.
        fs::write(sb.home().join(".gitconfig"), format!("{}{}{}{}", OWN, DOC_LINES, local_lines("http://localhost:8787"), local_lines("http://localhost:8788"))).unwrap();
        let hx_config = sb.home().join(".config").join("hx");
        fs::create_dir_all(&hx_config).unwrap();
        fs::write(hx_config.join("git-identity"), "[user]\n\tname = Ada\n").unwrap();
        fs::write(hx_config.join("git-identity-local"), "[user]\n\tname = Dev\n").unwrap();
        let letai = stand_in::start("t", None, |_, _| (200, "{\"revoked\":true}".to_string()));
        let lane = Lane { gateway: letai.url.clone(), token: "t".into(), local: true };
        let saved = Saved { key_id: "key-8".into(), chip: "secure-enclave".into(), door: "http://localhost:8788".into(), gateway: letai.url.clone() };
        let local = ConfigLines { door: "http://localhost:8788", helper: "!hx git-credential --local", identity: LOCAL_IDENTITY_PATH };
        let keep = || -> Result<(), String> { panic!("the key let.ai's door still uses was deleted") };
        let (lines, failed) = remove_everything(&sb.git, &local, Ok(&lane), Some(&saved), Some(DOOR), &keep).unwrap();
        assert_eq!(
            lines,
            vec![
                "let.ai revoked this laptop's key and ended its Allows.",
                "The key for code stays in this Mac's Secure Enclave: git still uses it at https://git.let.ai.",
                "git no longer asks hx for a password at http://localhost:8788.",
                "git no longer asks hx for a password at http://localhost:8787.",
            ]
        );
        assert!(!failed);
        // let.ai's door, its identity file and the person's own settings stay.
        assert_eq!(sb.global_config(), format!("{}{}", OWN, DOC_LINES));
        assert!(hx_config.join("git-identity").exists());
        assert!(!hx_config.join("git-identity-local").exists());
    }

    #[test]
    fn an_allow_ends_in_the_laptops_own_time() {
        let now = chrono::Local::now();
        let later = (now + chrono::Duration::minutes(1)).with_timezone(&chrono::Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let words = until_words(&later, now);
        // Today: the time alone (or the date too, a minute before midnight).
        assert!(words.len() == 5 || words.len() == 16, "{}", words);
        assert_eq!(until_words("2001-02-03T04:05:00Z", now).len(), 16);
        assert_eq!(until_words("soon", now), "soon");
    }

    #[test]
    fn the_checks_read_as_words_on_every_system() {
        let mut f = facts(Some(true));
        assert_eq!(checks_words(&f), "disk encrypted (FileVault), macOS 15.2");
        f.os = "windows";
        f.version = "11 24H2".to_string();
        f.encryption = Some("BitLocker".to_string());
        assert_eq!(checks_words(&f), "disk encrypted (BitLocker), Windows 11 24H2");
        f.edition = Some("Pro".to_string());
        assert_eq!(checks_words(&f), "disk encrypted (BitLocker), Windows 11 Pro 24H2");
        f.edition = None;
        f.os = "linux";
        f.distro = Some("ubuntu".to_string());
        f.distro_version = Some("24.04".to_string());
        f.encryption = Some("LUKS".to_string());
        assert_eq!(checks_words(&f), "disk encrypted (LUKS), Ubuntu 24.04");
        f.disk_encrypted = None;
        assert_eq!(checks_words(&f), "disk encryption unknown, Ubuntu 24.04");
    }
}
