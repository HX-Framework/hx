//! The laptop's key for code on a Mac: a P-256 key made inside the Secure
//! Enclave, which Macs with Apple silicon and Intel Macs with Apple's T2 chip
//! have.
//!
//! CryptoKit makes the key, through the Swift part in `laptop_key_macos.swift`
//! that build.rs compiles into hx. It hands back only the key's
//! `dataRepresentation`: the private key, encrypted by the Secure Enclave with
//! a key of its own that never leaves it. hx keeps those bytes in
//! `~/.let/hx/laptop-key/secure-enclave`. Only this Mac's Secure Enclave can
//! turn them back into a key it signs with, so a copy of the file opens
//! nothing on another machine, and the private key exists nowhere outside the
//! Secure Enclave.
//!
//! Why a file and not the keychain: a Secure Enclave key kept in the keychain
//! must live in the data-protection keychain, which serves only a program
//! whose code signature carries a keychain entitlement. hx's Mac build is a
//! plain command-line program with no such signature. The file needs no
//! entitlement, and nothing in it names the program that made it, so the key
//! lasts across restarts and new versions of hx.
//!
//! The key signs with no prompt once the Mac has been unlocked after a
//! restart, so git keeps working while the screen is locked, as when an agent
//! pushes during lunch. It never leaves this Mac: a backup or Migration
//! Assistant copies the file, and no other Secure Enclave can use it. On such
//! a Mac, opening the key says so, and `open(true)` sets the file aside and
//! makes a new key.
//!
//! The file logic is tested on every Unix with a software stand-in for the
//! Secure Enclave; the calls into the Secure Enclave exist only on a Mac.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::laptop_key::{p256_spki_der, LaptopKey};

/// The key's file in `~/.let/hx/laptop-key`: its `dataRepresentation`, as CryptoKit gives it.
const KEY_FILE: &str = "secure-enclave";
/// Where a key file this Mac's Secure Enclave cannot use goes when a new key replaces it.
const SET_ASIDE_FILE: &str = "secure-enclave.unusable";
/// Taken while a key is made, so that two git commands at once agree on one key.
const LOCK_FILE: &str = ".lock";
/// How long a git command waits for another hx that is making the key.
const LOCK_WAIT: Duration = Duration::from_secs(30);

const NO_SECURE_ENCLAVE: &str =
    "this Mac has no Secure Enclave hx can use (an Intel Mac without Apple's T2 chip, or a virtual machine), so it cannot keep a key for code";

/// What hx asks of the Secure Enclave: the Swift part on a Mac, a software
/// stand-in in the tests.
pub(crate) trait Enclave {
    /// Whether this Mac has a Secure Enclave hx can use.
    fn available(&self) -> bool;
    /// A new key: its `dataRepresentation`, and its public point (X9.63, 65 bytes).
    fn create(&self) -> Result<(Vec<u8>, Vec<u8>), String>;
    /// The public point of the key with this `dataRepresentation`.
    fn public_point(&self, key: &[u8]) -> Result<Vec<u8>, String>;
    /// A DER ECDSA signature over SHA-256 of `message`, by the key with this `dataRepresentation`.
    fn sign(&self, key: &[u8], message: &[u8]) -> Result<Vec<u8>, String>;
}

/// The key, as hx holds it: the bytes only the Secure Enclave can use, and the public key.
pub(crate) struct SecureEnclaveKey<E: Enclave> {
    enclave: E,
    key: Vec<u8>,
    public_der: Vec<u8>,
}

impl<E: Enclave> LaptopKey for SecureEnclaveKey<E> {
    fn chip(&self) -> &'static str {
        "secure-enclave"
    }

    fn public_key_der(&self) -> Result<Vec<u8>, String> {
        Ok(self.public_der.clone())
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        self.enclave.sign(&self.key, message).map_err(|why| format!("this Mac's Secure Enclave did not sign with the key for code: {}", why))
    }
}

/// This Mac's key for code, made in its Secure Enclave on first use when `create` is true.
#[cfg(target_os = "macos")]
pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String> {
    let key = open_in(swift::SecureEnclave, &crate::home::hx_dir().join("laptop-key"), create)?;
    Ok(Box::new(key))
}

/// Deletes this Mac's key for code; Ok when there is none. The file is the
/// only form the key has outside the Secure Enclave, which keeps nothing of
/// its own for it, so once the file is gone nothing can sign with the key.
#[cfg(target_os = "macos")]
pub fn delete() -> Result<(), String> {
    delete_in(&crate::home::hx_dir().join("laptop-key"))
}

/// Deletes the key kept in `dir`, and one set aside there, under the lock a
/// key is made under.
pub(crate) fn delete_in(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let _lock = DirLock::take(dir)?;
    for name in [KEY_FILE, SET_ASIDE_FILE] {
        let path = dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot delete the key for code, {}: {}", shown(&path), e)),
        }
    }
    Ok(())
}

/// What a read of the key file found.
enum Found {
    Usable { key: Vec<u8>, public_der: Vec<u8> },
    Missing,
    Unusable(String),
    Failed(String),
}

/// The key kept in `dir`, made there when `create` is true and there is none
/// this Secure Enclave can use.
pub(crate) fn open_in<E: Enclave>(enclave: E, dir: &Path, create: bool) -> Result<SecureEnclaveKey<E>, String> {
    if !enclave.available() {
        return Err(NO_SECURE_ENCLAVE.to_string());
    }
    let path = dir.join(KEY_FILE);
    match read_key(&enclave, &path) {
        Found::Usable { key, public_der } => return Ok(SecureEnclaveKey { enclave, key, public_der }),
        Found::Failed(why) => return Err(why),
        Found::Missing if !create => return Err(no_key_yet()),
        Found::Unusable(why) if !create => return Err(unusable(&path, &why)),
        Found::Missing | Found::Unusable(_) => {}
    }
    make_dir(dir)?;
    let _lock = DirLock::take(dir)?;
    // Another hx may have made the key while this one waited for the lock.
    match read_key(&enclave, &path) {
        Found::Usable { key, public_der } => return Ok(SecureEnclaveKey { enclave, key, public_der }),
        Found::Failed(why) => return Err(why),
        Found::Missing => {}
        Found::Unusable(_) => {
            let aside = dir.join(SET_ASIDE_FILE);
            fs::rename(&path, &aside).map_err(|e| format!("cannot set aside the key for code this Mac cannot use, {}: {}", shown(&path), e))?;
        }
    }
    let (key, point) = enclave.create().map_err(|why| format!("this Mac's Secure Enclave did not make a key for code: {}", why))?;
    let public_der = p256_spki_der(&point)?;
    write_key(&path, &key)?;
    Ok(SecureEnclaveKey { enclave, key, public_der })
}

fn read_key<E: Enclave>(enclave: &E, path: &Path) -> Found {
    let key = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Found::Missing,
        Err(e) => return Found::Failed(format!("cannot read the key for code, {}: {}", shown(path), e)),
    };
    // One more try after a refusal, so that a passing hiccup never reads as a key gone for good.
    let point = match enclave.public_point(&key) {
        Ok(point) => point,
        Err(_) => {
            std::thread::sleep(Duration::from_millis(200));
            match enclave.public_point(&key) {
                Ok(point) => point,
                Err(why) => return Found::Unusable(why),
            }
        }
    };
    match p256_spki_der(&point) {
        Ok(public_der) => Found::Usable { key, public_der },
        Err(why) => Found::Unusable(why),
    }
}

fn no_key_yet() -> String {
    format!("this Mac has no key for code yet: `{} git setup` makes one in its Secure Enclave", crate::bin_name())
}

fn unusable(path: &Path, why: &str) -> String {
    format!(
        "this Mac's Secure Enclave cannot use the key for code in {} ({}): it was made on another Mac, or this Mac was erased since. `{} git setup` makes a new one",
        shown(path),
        why,
        crate::bin_name()
    )
}

fn shown(path: &Path) -> String {
    crate::pathnorm::collapse_home(&path.to_string_lossy())
}

/// `~/.let/hx/laptop-key`, readable by its owner only.
fn make_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {}", shown(dir), e))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| format!("cannot limit {} to its owner: {}", shown(dir), e))
}

/// Writes the key's file whole, then renames it into place: a reader sees
/// the key or no key, never part of one.
fn write_key(path: &Path, key: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let written = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        file.write_all(key)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    written.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot keep the key for code in {}: {}", shown(path), e)
    })
}

/// An exclusive `flock` on `<dir>/.lock`, held until it drops.
struct DirLock {
    _file: fs::File,
}

impl DirLock {
    fn take(dir: &Path) -> Result<DirLock, String> {
        let path: PathBuf = dir.join(LOCK_FILE);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("cannot open {}: {}", shown(&path), e))?;
        let started = Instant::now();
        loop {
            // SAFETY: flock on a descriptor this function owns for as long as the lock lives.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(DirLock { _file: file });
            }
            let e = std::io::Error::last_os_error();
            let busy = e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted;
            if !busy {
                return Err(format!("cannot lock {}: {}", shown(&path), e));
            }
            if started.elapsed() >= LOCK_WAIT {
                return Err(format!("another hx has held {} for {} s while making the key for code", shown(&path), LOCK_WAIT.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The Swift part, `laptop_key_macos.swift`. Each call answers 0 when done,
/// 1 when this Mac has no Secure Enclave, and 2 when it failed, with the
/// reason. Bytes it hands over come from malloc, and hx frees them.
#[cfg(target_os = "macos")]
mod swift {
    use std::ptr;

    use super::Enclave;

    extern "C" {
        fn hx_se_available() -> i32;
        fn hx_se_create(key: *mut *mut u8, key_len: *mut isize, point: *mut *mut u8, point_len: *mut isize, err: *mut *mut u8, err_len: *mut isize) -> i32;
        fn hx_se_public_point(key: *const u8, key_len: isize, point: *mut *mut u8, point_len: *mut isize, err: *mut *mut u8, err_len: *mut isize) -> i32;
        fn hx_se_sign(
            key: *const u8,
            key_len: isize,
            message: *const u8,
            message_len: isize,
            signature: *mut *mut u8,
            signature_len: *mut isize,
            err: *mut *mut u8,
            err_len: *mut isize,
        ) -> i32;
    }

    /// Bytes the Swift part handed over.
    struct Handed {
        ptr: *mut u8,
        len: isize,
    }

    impl Handed {
        fn new() -> Handed {
            Handed { ptr: ptr::null_mut(), len: 0 }
        }

        fn bytes(&self) -> Vec<u8> {
            if self.ptr.is_null() || self.len <= 0 {
                return Vec::new();
            }
            // SAFETY: the Swift part filled `len` bytes at `ptr`, and they live until drop.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len as usize).to_vec() }
        }
    }

    impl Drop for Handed {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: the Swift part allocated it with malloc and handed it to hx.
                unsafe { libc::free(self.ptr as *mut libc::c_void) };
            }
        }
    }

    fn answer(code: i32, out: Handed, err: Handed) -> Result<Vec<u8>, String> {
        match code {
            0 => Ok(out.bytes()),
            1 => Err(super::NO_SECURE_ENCLAVE.to_string()),
            _ => {
                let why = String::from_utf8_lossy(&err.bytes()).into_owned();
                Err(if why.is_empty() { format!("CryptoKit answered {}", code) } else { why })
            }
        }
    }

    /// This Mac's Secure Enclave, through CryptoKit.
    pub struct SecureEnclave;

    impl Enclave for SecureEnclave {
        fn available(&self) -> bool {
            // SAFETY: no arguments.
            unsafe { hx_se_available() == 1 }
        }

        fn create(&self) -> Result<(Vec<u8>, Vec<u8>), String> {
            let (mut key, mut point, mut err) = (Handed::new(), Handed::new(), Handed::new());
            // SAFETY: each pointer is to a Handed this function owns.
            let code = unsafe { hx_se_create(&mut key.ptr, &mut key.len, &mut point.ptr, &mut point.len, &mut err.ptr, &mut err.len) };
            let public_point = point.bytes();
            Ok((answer(code, key, err)?, public_point))
        }

        fn public_point(&self, key: &[u8]) -> Result<Vec<u8>, String> {
            let (mut point, mut err) = (Handed::new(), Handed::new());
            // SAFETY: `key` outlives the call; the out pointers are Handed this function owns.
            let code = unsafe { hx_se_public_point(key.as_ptr(), key.len() as isize, &mut point.ptr, &mut point.len, &mut err.ptr, &mut err.len) };
            answer(code, point, err)
        }

        fn sign(&self, key: &[u8], message: &[u8]) -> Result<Vec<u8>, String> {
            let (mut signature, mut err) = (Handed::new(), Handed::new());
            // SAFETY: `key` and `message` outlive the call; the out pointers are Handed this function owns.
            let code = unsafe {
                hx_se_sign(
                    key.as_ptr(),
                    key.len() as isize,
                    message.as_ptr(),
                    message.len() as isize,
                    &mut signature.ptr,
                    &mut signature.len,
                    &mut err.ptr,
                    &mut err.len,
                )
            };
            answer(code, signature, err)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

    use super::*;
    use crate::laptop_key::verify_signature;

    /// A software stand-in for a Mac's Secure Enclave, for tests only. Its
    /// `dataRepresentation` is a random name for a key it keeps in memory, so
    /// another stand-in, as another Mac, cannot use it.
    #[derive(Clone, Default)]
    struct FakeEnclave {
        keys: Arc<Mutex<HashMap<Vec<u8>, Vec<u8>>>>,
        made: Arc<AtomicUsize>,
        missing: bool,
        refusals: Arc<AtomicUsize>,
    }

    impl FakeEnclave {
        fn pair(&self, key: &[u8]) -> Result<EcdsaKeyPair, String> {
            if self.refusals.load(Ordering::SeqCst) > 0 {
                self.refusals.fetch_sub(1, Ordering::SeqCst);
                return Err("busy".to_string());
            }
            let keys = self.keys.lock().unwrap();
            let pkcs8 = keys.get(key).ok_or_else(|| "not a key of this Secure Enclave".to_string())?;
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &SystemRandom::new()).map_err(|_| "unreadable".to_string())
        }
    }

    impl Enclave for FakeEnclave {
        fn available(&self) -> bool {
            !self.missing
        }
        fn create(&self) -> Result<(Vec<u8>, Vec<u8>), String> {
            let rng = SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
            let name = crate::crypto::random_bytes(32);
            self.keys.lock().unwrap().insert(name.clone(), pkcs8.as_ref().to_vec());
            self.made.fetch_add(1, Ordering::SeqCst);
            Ok((name, pair.public_key().as_ref().to_vec()))
        }
        fn public_point(&self, key: &[u8]) -> Result<Vec<u8>, String> {
            Ok(self.pair(key)?.public_key().as_ref().to_vec())
        }
        fn sign(&self, key: &[u8], message: &[u8]) -> Result<Vec<u8>, String> {
            let signature = self.pair(key)?.sign(&SystemRandom::new(), message).map_err(|_| "no signature".to_string())?;
            Ok(signature.as_ref().to_vec())
        }
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("hx-laptop-key-{}-{}", name, crate::crypto::random_uuid()));
            fs::create_dir_all(&dir).unwrap();
            Scratch(dir.join("laptop-key"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Some(parent) = self.0.parent() {
                let _ = fs::remove_dir_all(parent);
            }
        }
    }

    fn signs_and_checks(key: &dyn LaptopKey, message: &[u8]) {
        let public = key.public_key_der().unwrap();
        let signature = key.sign(message).unwrap();
        verify_signature(&public, message, &signature).unwrap();
    }

    #[test]
    fn a_key_is_made_once_then_opened_from_its_file() {
        let dir = Scratch::new("made-once");
        let enclave = FakeEnclave::default();
        let err = open_in(enclave.clone(), &dir.0, false).err().unwrap();
        assert!(err.contains("no key for code yet"), "{}", err);
        assert!(!dir.0.exists(), "opening without making writes nothing");

        let made = open_in(enclave.clone(), &dir.0, true).unwrap();
        assert_eq!(made.chip(), "secure-enclave");
        signs_and_checks(&made, b"a request");
        let file = dir.0.join(KEY_FILE);
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::read(&file).unwrap(), made.key);

        for create in [false, true] {
            let opened = open_in(enclave.clone(), &dir.0, create).unwrap();
            assert_eq!(opened.public_key_der().unwrap(), made.public_key_der().unwrap());
            signs_and_checks(&opened, b"another request");
        }
        assert_eq!(enclave.made.load(Ordering::SeqCst), 1);
        let left: Vec<String> = fs::read_dir(&dir.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|n| n == KEY_FILE || n == LOCK_FILE), "{:?}", left);
    }

    #[test]
    fn a_mac_without_a_secure_enclave_gets_a_plain_reason_and_no_file() {
        let dir = Scratch::new("no-enclave");
        let enclave = FakeEnclave { missing: true, ..FakeEnclave::default() };
        for create in [false, true] {
            let err = open_in(enclave.clone(), &dir.0, create).err().unwrap();
            assert_eq!(err, NO_SECURE_ENCLAVE);
            assert!(err.contains("no Secure Enclave") && err.contains("T2"));
        }
        assert!(!dir.0.exists());
    }

    #[test]
    fn a_key_from_another_mac_is_refused_then_replaced_on_create() {
        let dir = Scratch::new("other-mac");
        let first_mac = FakeEnclave::default();
        let theirs = open_in(first_mac, &dir.0, true).unwrap().public_key_der().unwrap();

        let this_mac = FakeEnclave::default();
        let err = open_in(this_mac.clone(), &dir.0, false).err().unwrap();
        assert!(err.contains("cannot use the key for code") && err.contains("another Mac"), "{}", err);

        let mine = open_in(this_mac.clone(), &dir.0, true).unwrap();
        assert_ne!(mine.public_key_der().unwrap(), theirs);
        signs_and_checks(&mine, b"a request");
        assert!(dir.0.join(SET_ASIDE_FILE).exists(), "the unusable key is set aside, not destroyed");
        let again = open_in(this_mac, &dir.0, false).unwrap();
        assert_eq!(again.public_key_der().unwrap(), mine.public_key_der().unwrap());
    }

    #[test]
    fn a_passing_refusal_does_not_replace_the_key() {
        let dir = Scratch::new("hiccup");
        let enclave = FakeEnclave::default();
        let made = open_in(enclave.clone(), &dir.0, true).unwrap().public_key_der().unwrap();
        enclave.refusals.store(1, Ordering::SeqCst);
        let opened = open_in(enclave.clone(), &dir.0, true).unwrap();
        assert_eq!(opened.public_key_der().unwrap(), made);
        assert_eq!(enclave.made.load(Ordering::SeqCst), 1);
        assert!(!dir.0.join(SET_ASIDE_FILE).exists());
    }

    #[test]
    fn an_empty_or_cut_file_is_not_a_key() {
        let dir = Scratch::new("cut");
        let enclave = FakeEnclave::default();
        make_dir(&dir.0).unwrap();
        fs::write(dir.0.join(KEY_FILE), b"").unwrap();
        assert!(open_in(enclave.clone(), &dir.0, false).err().unwrap().contains("cannot use"));
        let made = open_in(enclave, &dir.0, true).unwrap();
        signs_and_checks(&made, b"a request");
    }

    #[test]
    fn a_deleted_key_is_gone_and_the_next_one_is_new() {
        let dir = Scratch::new("delete");
        let enclave = FakeEnclave::default();
        delete_in(&dir.0).unwrap();
        assert!(!dir.0.exists(), "deleting no key writes nothing");
        let first = open_in(enclave.clone(), &dir.0, true).unwrap().public_key_der().unwrap();
        fs::write(dir.0.join(SET_ASIDE_FILE), b"an old key").unwrap();
        delete_in(&dir.0).unwrap();
        assert!(!dir.0.join(KEY_FILE).exists() && !dir.0.join(SET_ASIDE_FILE).exists());
        assert!(open_in(enclave.clone(), &dir.0, false).err().unwrap().contains("no key for code yet"));
        delete_in(&dir.0).unwrap();
        let second = open_in(enclave, &dir.0, true).unwrap().public_key_der().unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn git_commands_at_once_agree_on_one_key() {
        let dir = Scratch::new("at-once");
        let enclave = FakeEnclave::default();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (enclave, dir) = (enclave.clone(), dir.0.clone());
                std::thread::spawn(move || open_in(enclave, &dir, true).unwrap().public_key_der().unwrap())
            })
            .collect();
        let keys: Vec<Vec<u8>> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(keys.iter().all(|k| *k == keys[0]));
        assert_eq!(enclave.made.load(Ordering::SeqCst), 1);
    }

    /// The real Secure Enclave. Where the Mac has none, such as GitHub's Intel
    /// runner, this test only says it skipped; `hx doctor laptop-key` makes the
    /// same check on any Mac.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_secure_enclave_makes_a_key_that_signs_and_lasts() {
        if !swift::SecureEnclave.available() {
            eprintln!("skipped: this Mac has no Secure Enclave (an Intel Mac without Apple's T2 chip, or a virtual machine without one); `hx doctor laptop-key` makes this check on a Mac that has one");
            return;
        }
        let dir = Scratch::new("secure-enclave");
        let made = open_in(swift::SecureEnclave, &dir.0, true).unwrap();
        assert_eq!(made.public_key_der().unwrap().len(), 91);
        signs_and_checks(&made, b"a request");
        let again = open_in(swift::SecureEnclave, &dir.0, false).unwrap();
        assert_eq!(again.public_key_der().unwrap(), made.public_key_der().unwrap());
        signs_and_checks(&again, b"");
        signs_and_checks(&again, &vec![7u8; 1 << 20]);
        delete_in(&dir.0).unwrap();
        assert!(open_in(swift::SecureEnclave, &dir.0, false).is_err());
        eprintln!("this Mac's Secure Enclave made a key; it signed, signed again when opened from its file, and was deleted");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_secure_enclave_refuses_bytes_that_are_not_its_key() {
        let not_a_key = b"not a key of this Secure Enclave";
        let err = swift::SecureEnclave.public_point(not_a_key).unwrap_err();
        assert!(!err.is_empty());
        let err = swift::SecureEnclave.sign(not_a_key, b"a request").unwrap_err();
        assert!(!err.is_empty());
        if !swift::SecureEnclave.available() {
            assert_eq!(open(true).err().unwrap(), NO_SECURE_ENCLAVE);
        }
    }
}
