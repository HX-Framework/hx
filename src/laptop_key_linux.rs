//! The laptop's key for code on Linux: a P-256 key made inside the laptop's
//! TPM 2.0 chip, which hx reaches through the kernel's resource manager,
//! `/dev/tpmrm0`.
//!
//! A TPM keeps almost nothing of its own. It holds a storage seed that never
//! leaves it, and from that seed and a fixed template it makes the same
//! storage key each time it is asked (TPM2_CreatePrimary under the owner
//! hierarchy, with the TCG's ECC P-256 storage key template). Under that
//! storage key the chip makes the key for code (TPM2_Create) and hands back
//! its private part wrapped: encrypted, and sealed against change, with keys
//! only the storage key yields. hx keeps the wrapped key and its public part
//! in `~/.let/hx/laptop-key/tpm2`, readable by its owner only. To sign, hx
//! hands the chip the file back (TPM2_Load), then the SHA-256 of the message
//! (TPM2_Sign), and flushes what it loaded when it is done
//! (TPM2_FlushContext).
//!
//! Only this chip can load the file: another chip has another storage seed,
//! and so does this one once it is cleared. The key's attributes, which the
//! chip checks at every load, say that the chip made the private key
//! (sensitiveDataOrigin) and can never hand it out (fixedTPM, fixedParent);
//! hx refuses a file whose key says otherwise. So a copy of hx's files opens
//! nothing on another machine.
//!
//! The key signs with no prompt: it has no password of its own, and it is
//! exempt from the chip's lockout after wrong passwords (noDA), so a lockout
//! another program caused never stops git. The file's mode, 0600, keeps the
//! laptop's other users from it.
//!
//! hx speaks the five TPM 2.0 commands it needs itself, in this file, rather
//! than through the TPM2 Software Stack (tpm2-tss), which the Rust bindings
//! wrap: those are C libraries a laptop may not have, and hx's Linux builds
//! link nothing but glibc 2.17 or older (release/check-binaries.py). No
//! secret crosses the line to the chip: the key has no password, the digest
//! and the signature are public, and the private part leaves the chip only
//! wrapped.
//!
//! The kernel opens `/dev/tpmrm0` to root alone unless a udev rule opens it
//! to a group, `tss` on most distributions. A person outside that group hears
//! which group to join, and how.

use std::ffi::CStr;
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};

use crate::laptop_key::LaptopKey;

/// The key's file in `~/.let/hx/laptop-key`.
const KEY_FILE: &str = "tpm2";
/// Where a key file this chip cannot load goes when a new key replaces it.
const SET_ASIDE_FILE: &str = "tpm2.unusable";
/// Taken while a key is made, so that two git commands at once agree on one key.
const LOCK_FILE: &str = ".lock";
/// How long a git command waits for another hx that is making the key.
const LOCK_WAIT: Duration = Duration::from_secs(30);
/// The first line of the key's file. Version 1 is the layout below and the
/// storage key's template, `storage_key_template`.
const FILE_HEADER: &[u8] = b"hx laptop key for code, TPM 2.0, version 1\n";

/// The longest reply hx reads; the kernel's own buffer for a TPM is as long.
const REPLY_MAX: usize = 4096;
/// How long hx asks again while the chip answers "busy, ask again".
const RETRY_FOR: Duration = Duration::from_secs(5);

// TPM 2.0 Part 2: the structure tags, command codes, handles and algorithms hx uses.
const TPM_ST_NO_SESSIONS: u16 = 0x8001;
const TPM_ST_SESSIONS: u16 = 0x8002;
const TPM_ST_HASHCHECK: u16 = 0x8024;

const TPM_CC_CREATE_PRIMARY: u32 = 0x0000_0131;
const TPM_CC_CREATE: u32 = 0x0000_0153;
const TPM_CC_LOAD: u32 = 0x0000_0157;
const TPM_CC_SIGN: u32 = 0x0000_015d;
const TPM_CC_FLUSH_CONTEXT: u32 = 0x0000_0165;

const TPM_RH_OWNER: u32 = 0x4000_0001;
const TPM_RH_NULL: u32 = 0x4000_0007;
const TPM_RS_PW: u32 = 0x4000_0009;

const TPM_ALG_AES: u16 = 0x0006;
const TPM_ALG_SHA256: u16 = 0x000b;
const TPM_ALG_NULL: u16 = 0x0010;
const TPM_ALG_ECDSA: u16 = 0x0018;
const TPM_ALG_ECC: u16 = 0x0023;
const TPM_ALG_CFB: u16 = 0x0043;
const TPM_ECC_NIST_P256: u16 = 0x0003;

// TPMA_OBJECT: what an object is and who may use it.
const FIXED_TPM: u32 = 1 << 1;
const FIXED_PARENT: u32 = 1 << 4;
const SENSITIVE_DATA_ORIGIN: u32 = 1 << 5;
const USER_WITH_AUTH: u32 = 1 << 6;
const NO_DA: u32 = 1 << 10;
const RESTRICTED: u32 = 1 << 16;
const DECRYPT: u32 = 1 << 17;
const SIGN_ENCRYPT: u32 = 1 << 18;

/// The storage key's, as the TCG's storage key templates have them.
const STORAGE_KEY_ATTRIBUTES: u32 = FIXED_TPM | FIXED_PARENT | SENSITIVE_DATA_ORIGIN | USER_WITH_AUTH | NO_DA | RESTRICTED | DECRYPT;
/// The key for code's: the chip made it and never hands it out, and it signs
/// any digest with no password and no lockout.
const KEY_ATTRIBUTES: u32 = FIXED_TPM | FIXED_PARENT | SENSITIVE_DATA_ORIGIN | USER_WITH_AUTH | NO_DA | SIGN_ENCRYPT;

// The response codes hx tells apart (TPM 2.0 Part 2, 6.6). A format-1 code
// below is the code's base: `rc_base` strips the handle, session or
// parameter it names.
const RC_INITIALIZE: u32 = 0x100;
const RC_FAILURE: u32 = 0x101;
const RC_ASYMMETRIC: u32 = 0x081;
const RC_ATTRIBUTES: u32 = 0x082;
const RC_VALUE: u32 = 0x084;
const RC_HIERARCHY: u32 = 0x085;
const RC_KEY_SIZE: u32 = 0x087;
const RC_HANDLE: u32 = 0x08b;
const RC_AUTH_FAIL: u32 = 0x08e;
const RC_SCHEME: u32 = 0x092;
const RC_SIZE: u32 = 0x095;
const RC_KEY: u32 = 0x09c;
const RC_INTEGRITY: u32 = 0x09f;
const RC_BAD_AUTH: u32 = 0x0a2;
const RC_BINDING: u32 = 0x0a5;
const RC_CURVE: u32 = 0x0a6;
const RC_OBJECT_MEMORY: u32 = 0x902;
const RC_YIELDED: u32 = 0x908;
const RC_CANCELED: u32 = 0x909;
const RC_TESTING: u32 = 0x90a;
const RC_LOCKOUT: u32 = 0x921;
const RC_RETRY: u32 = 0x922;

/// The DER before a P-256 public point in its SubjectPublicKeyInfo (RFC 5480):
/// SEQUENCE { SEQUENCE { id-ecPublicKey, prime256v1 }, BIT STRING { point } }.
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    0x03, 0x42, 0x00,
];

/// This laptop's key for code, made in its TPM 2.0 chip on first use when `create` is true.
pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String> {
    let key = open_in(Kernel::new(), &key_dir(), create)?;
    Ok(Box::new(key))
}

/// Deletes this laptop's key for code; Ok when there is none. The chip itself
/// holds nothing of the key, so deleting its one wrapped copy deletes the key
/// for good: no chip can make the same key again.
pub fn delete() -> Result<(), String> {
    delete_in(&key_dir())
}

/// `~/.let/hx/laptop-key`.
fn key_dir() -> PathBuf {
    crate::home::hx_dir().join("laptop-key")
}

// ---------------------------------------------------------------------------
// The line to the chip.

/// What carries TPM 2.0 commands to a chip and its replies back: the kernel's
/// device on a laptop, a software TPM's socket in the tests.
pub(crate) trait Transport {
    /// Sends one whole command and reads its whole reply.
    fn exchange(&mut self, command: &[u8]) -> io::Result<Vec<u8>>;
}

/// A chip hx opens a line to, as often as it needs one.
pub(crate) trait Chip {
    type Line: Transport;
    /// A new line to the chip; Err says why there is none, and what fixes it.
    fn connect(&self) -> Result<Self::Line, String>;
}

/// The laptop's chip, behind the kernel's resource manager: any number of
/// programs may use it at once, each sees only what it loaded, and the kernel
/// flushes that when the program closes the device.
pub(crate) struct Kernel {
    /// `/dev/tpmrm0`.
    device: PathBuf,
    /// `/sys/class/tpm`, where the kernel says which TPM it found.
    sys: PathBuf,
}

impl Kernel {
    fn new() -> Kernel {
        Kernel { device: PathBuf::from("/dev/tpmrm0"), sys: PathBuf::from("/sys/class/tpm") }
    }
}

impl Chip for Kernel {
    type Line = Device;

    fn connect(&self) -> Result<Device, String> {
        match fs::OpenOptions::new().read(true).write(true).open(&self.device) {
            Ok(file) => Ok(Device(file)),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(missing_reason(&self.device, &self.sys)),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(refused_reason(&self.device)),
            Err(e) => Err(format!("hx cannot open {}, this laptop's TPM 2.0 chip: {}", self.device.display(), e)),
        }
    }
}

/// `/dev/tpmrm0`, open.
pub(crate) struct Device(fs::File);

impl Transport for Device {
    fn exchange(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
        // The kernel takes a command in one write, and answers it in one read.
        loop {
            match self.0.write(command) {
                Ok(n) if n == command.len() => break,
                Ok(n) => return Err(io::Error::new(ErrorKind::WriteZero, format!("the kernel took {} bytes of a {}-byte command", n, command.len()))),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        read_reply(&mut self.0)
    }
}

/// Reads one reply, whose 10-byte header says how long it is.
fn read_reply(from: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut reply = vec![0u8; REPLY_MAX];
    let mut have = 0;
    loop {
        match from.read(&mut reply[have..]) {
            Ok(0) => return Err(io::Error::new(ErrorKind::UnexpectedEof, "the line to the chip closed before its reply ended")),
            Ok(n) => have += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if have >= 10 {
            let size = u32::from_be_bytes([reply[2], reply[3], reply[4], reply[5]]) as usize;
            if !(10..=REPLY_MAX).contains(&size) || have > size {
                return Err(io::Error::new(ErrorKind::InvalidData, format!("a reply of {} bytes says it has {}", have, size)));
            }
            if have == size {
                reply.truncate(size);
                return Ok(reply);
            }
        }
    }
}

/// Why a command to the chip failed.
#[derive(Debug)]
enum Failure {
    /// The line to the chip broke: the device or socket says why.
    Line(io::Error),
    /// The chip refused, with this response code.
    Refused(u32),
    /// The chip's reply does not read as the command's.
    Garbled(&'static str),
}

/// The reply is shorter than its fields.
#[derive(Debug, PartialEq)]
struct Short;

impl From<Short> for Failure {
    fn from(_: Short) -> Failure {
        Failure::Garbled("a reply shorter than its fields")
    }
}

/// Sends a command and returns its reply. While the chip answers that it is
/// busy and the same command should come again, it comes again.
fn call(line: &mut dyn Transport, command: &[u8]) -> Result<Vec<u8>, Failure> {
    let started = Instant::now();
    let mut pause = Duration::from_millis(10);
    loop {
        let reply = line.exchange(command).map_err(Failure::Line)?;
        if reply.len() < 10 {
            return Err(Failure::Garbled("a reply shorter than its header"));
        }
        let rc = u32::from_be_bytes([reply[6], reply[7], reply[8], reply[9]]);
        if rc == 0 {
            return Ok(reply);
        }
        if matches!(rc, RC_YIELDED | RC_CANCELED | RC_TESTING | RC_RETRY) && started.elapsed() < RETRY_FOR {
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(500));
            continue;
        }
        return Err(Failure::Refused(rc));
    }
}

// ---------------------------------------------------------------------------
// Commands and replies, as TPM 2.0 Part 2 lays them out: big-endian, and each
// sized field (a TPM2B) led by its length in two bytes.

struct Command(Vec<u8>);

impl Command {
    /// A command for `handles`. When `authorized`, the first handle is used
    /// with its empty password: one TPMS_AUTH_COMMAND for the password
    /// session, with an empty nonce, continueSession, and no password.
    fn new(code: u32, handles: &[u32], authorized: bool) -> Command {
        let mut command = Command(Vec::with_capacity(128));
        command.u16(if authorized { TPM_ST_SESSIONS } else { TPM_ST_NO_SESSIONS }).u32(0).u32(code);
        for &handle in handles {
            command.u32(handle);
        }
        if authorized {
            command.u32(9).u32(TPM_RS_PW).u16(0).u8(0x01).u16(0);
        }
        command
    }

    fn u8(&mut self, v: u8) -> &mut Command {
        self.0.push(v);
        self
    }

    fn u16(&mut self, v: u16) -> &mut Command {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    fn u32(&mut self, v: u32) -> &mut Command {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    fn sized(&mut self, bytes: &[u8]) -> &mut Command {
        self.u16(bytes.len() as u16);
        self.0.extend_from_slice(bytes);
        self
    }

    /// The command's bytes, its size filled in.
    fn bytes(mut self) -> Vec<u8> {
        let size = self.0.len() as u32;
        self.0[2..6].copy_from_slice(&size.to_be_bytes());
        self.0
    }
}

/// Fields read in order from a reply or a public area.
struct Fields<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Fields<'a> {
    fn new(bytes: &'a [u8]) -> Fields<'a> {
        Fields { bytes, at: 0 }
    }

    /// A reply's fields, after its 10-byte header.
    fn of_reply(reply: &'a [u8]) -> Fields<'a> {
        Fields { bytes: reply, at: 10 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Short> {
        let end = self.at.checked_add(n).filter(|&end| end <= self.bytes.len()).ok_or(Short)?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn u16(&mut self) -> Result<u16, Short> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, Short> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn sized(&mut self) -> Result<&'a [u8], Short> {
        let n = self.u16()? as usize;
        self.take(n)
    }

    fn done(&self) -> bool {
        self.at == self.bytes.len()
    }
}

/// The storage key's template: the TCG's ECC P-256 storage key (TPM 2.0
/// Provisioning Guidance, 7.5.1), with an empty unique field. The chip makes
/// the same key from it every time, so hx keeps nothing of it.
fn storage_key_template() -> Vec<u8> {
    let mut t = Command(Vec::with_capacity(26));
    t.u16(TPM_ALG_ECC).u16(TPM_ALG_SHA256).u32(STORAGE_KEY_ATTRIBUTES).sized(&[]);
    t.u16(TPM_ALG_AES).u16(128).u16(TPM_ALG_CFB); // symmetric: AES-128 in CFB mode, what wraps the keys under it
    t.u16(TPM_ALG_NULL).u16(TPM_ECC_NIST_P256).u16(TPM_ALG_NULL); // scheme, curve, KDF
    t.sized(&[]).sized(&[]); // unique: x, y
    t.0
}

/// The key for code's template: an ECDSA P-256 key over SHA-256.
fn key_template() -> Vec<u8> {
    let mut t = Command(Vec::with_capacity(24));
    t.u16(TPM_ALG_ECC).u16(TPM_ALG_SHA256).u32(KEY_ATTRIBUTES).sized(&[]);
    t.u16(TPM_ALG_NULL); // symmetric: none, as a signing key has
    t.u16(TPM_ALG_ECDSA).u16(TPM_ALG_SHA256).u16(TPM_ECC_NIST_P256).u16(TPM_ALG_NULL); // scheme, curve, KDF
    t.sized(&[]).sized(&[]); // unique: the chip fills in the public point
    t.0
}

/// TPM2_CreatePrimary under the owner hierarchy: the chip's storage key. Its handle.
fn create_storage_key(line: &mut dyn Transport) -> Result<u32, Failure> {
    let mut command = Command::new(TPM_CC_CREATE_PRIMARY, &[TPM_RH_OWNER], true);
    // inSensitive (no password, no data), inPublic, outsideInfo, creationPCR (none).
    command.sized(&[0, 0, 0, 0]).sized(&storage_key_template()).sized(&[]).u32(0);
    let reply = call(line, &command.bytes())?;
    Ok(Fields::of_reply(&reply).u32()?)
}

/// TPM2_Create under the storage key: a new key for code, its public area and
/// its private area wrapped by the storage key.
fn create_key(line: &mut dyn Transport, parent: u32) -> Result<Wrapped, Failure> {
    let mut command = Command::new(TPM_CC_CREATE, &[parent], true);
    command.sized(&[0, 0, 0, 0]).sized(&key_template()).sized(&[]).u32(0);
    let reply = call(line, &command.bytes())?;
    let mut fields = Fields::of_reply(&reply);
    fields.u32()?; // parameterSize
    let private = fields.sized()?.to_vec();
    let public = fields.sized()?.to_vec();
    Ok(Wrapped { public, private })
}

/// TPM2_Load under the storage key. The loaded key's handle.
fn load(line: &mut dyn Transport, parent: u32, wrapped: &Wrapped) -> Result<u32, Failure> {
    let mut command = Command::new(TPM_CC_LOAD, &[parent], true);
    command.sized(&wrapped.private).sized(&wrapped.public);
    let reply = call(line, &command.bytes())?;
    Ok(Fields::of_reply(&reply).u32()?)
}

/// TPM2_Sign: the ECDSA signature's r and s over a SHA-256 digest.
fn sign_digest(line: &mut dyn Transport, key: u32, digest: &[u8; 32]) -> Result<(Vec<u8>, Vec<u8>), Failure> {
    let mut command = Command::new(TPM_CC_SIGN, &[key], true);
    command.sized(digest).u16(TPM_ALG_ECDSA).u16(TPM_ALG_SHA256);
    // The validation ticket: none, as a key that is not restricted needs none.
    command.u16(TPM_ST_HASHCHECK).u32(TPM_RH_NULL).sized(&[]);
    let reply = call(line, &command.bytes())?;
    let mut fields = Fields::of_reply(&reply);
    fields.u32()?; // parameterSize
    if fields.u16()? != TPM_ALG_ECDSA || fields.u16()? != TPM_ALG_SHA256 {
        return Err(Failure::Garbled("a signature that is not ECDSA over SHA-256"));
    }
    let r = fields.sized()?.to_vec();
    let s = fields.sized()?.to_vec();
    Ok((r, s))
}

/// TPM2_FlushContext: the chip forgets a loaded object.
fn flush(line: &mut dyn Transport, handle: u32) -> Result<(), Failure> {
    let mut command = Command::new(TPM_CC_FLUSH_CONTEXT, &[], false);
    command.u32(handle);
    call(line, &command.bytes()).map(|_| ())
}

// ---------------------------------------------------------------------------
// Response codes, in words.

/// A response code without the handle, session or parameter it names.
fn rc_base(rc: u32) -> u32 {
    if rc & 0x080 != 0 {
        0x080 | (rc & 0x03f)
    } else {
        rc
    }
}

/// The parameter a format-1 code is about: 1 for the command's first, and so on.
fn rc_parameter(rc: u32) -> Option<u32> {
    if rc & 0x080 != 0 && rc & 0x040 != 0 {
        Some((rc >> 8) & 0xf)
    } else {
        None
    }
}

/// The code's name in TPM 2.0 Part 2, when hx knows it, and the code itself.
fn rc_text(rc: u32) -> String {
    let name = match rc_base(rc) {
        RC_INITIALIZE => "TPM_RC_INITIALIZE",
        RC_FAILURE => "TPM_RC_FAILURE",
        RC_ASYMMETRIC => "TPM_RC_ASYMMETRIC",
        RC_ATTRIBUTES => "TPM_RC_ATTRIBUTES",
        RC_VALUE => "TPM_RC_VALUE",
        RC_HIERARCHY => "TPM_RC_HIERARCHY",
        RC_KEY_SIZE => "TPM_RC_KEY_SIZE",
        RC_HANDLE => "TPM_RC_HANDLE",
        RC_AUTH_FAIL => "TPM_RC_AUTH_FAIL",
        RC_SCHEME => "TPM_RC_SCHEME",
        RC_SIZE => "TPM_RC_SIZE",
        RC_KEY => "TPM_RC_KEY",
        RC_INTEGRITY => "TPM_RC_INTEGRITY",
        RC_BAD_AUTH => "TPM_RC_BAD_AUTH",
        RC_BINDING => "TPM_RC_BINDING",
        RC_CURVE => "TPM_RC_CURVE",
        RC_OBJECT_MEMORY => "TPM_RC_OBJECT_MEMORY",
        RC_YIELDED => "TPM_RC_YIELDED",
        RC_CANCELED => "TPM_RC_CANCELED",
        RC_TESTING => "TPM_RC_TESTING",
        RC_LOCKOUT => "TPM_RC_LOCKOUT",
        RC_RETRY => "TPM_RC_RETRY",
        _ => return format!("response code 0x{:03x}", rc),
    };
    format!("{}, 0x{:03x}", name, rc)
}

/// A failure, in words: what hx tried to do, what the chip said, and what
/// fixes it when something does.
fn explain(failure: &Failure, doing: &str) -> String {
    match failure {
        Failure::Line(e) => format!("this laptop's TPM 2.0 chip did not answer when hx tried to {}: {}", doing, e),
        Failure::Garbled(what) => format!("this laptop's TPM 2.0 chip answered in a way hx cannot read when it tried to {} ({})", doing, what),
        Failure::Refused(rc) => {
            let fix = match rc_base(*rc) {
                RC_BAD_AUTH | RC_AUTH_FAIL => {
                    "; the chip's owner password is set, and hx keeps its key only in a chip without one: clearing it (tpm2_changeauth -c owner -p <the password>) fixes this"
                }
                RC_HIERARCHY => "; the chip's storage hierarchy is turned off: turn it on in the laptop's firmware settings",
                RC_ASYMMETRIC | RC_CURVE | RC_KEY_SIZE => "; the chip cannot make P-256 keys, which hx needs: a firmware update for the chip may add them",
                RC_FAILURE => "; the chip is in failure mode: restart the laptop",
                RC_LOCKOUT => "; the chip is locked after too many wrong passwords, and unlocks by itself after a while",
                _ => "",
            };
            format!("this laptop's TPM 2.0 chip refused to {} ({}){}", doing, rc_text(*rc), fix)
        }
    }
}

// ---------------------------------------------------------------------------
// The key.

/// The key as the chip hands it out: its public area (a TPMT_PUBLIC), and its
/// private area wrapped by the storage key (a TPM2B_PRIVATE's bytes).
#[derive(Clone, Debug, PartialEq)]
struct Wrapped {
    public: Vec<u8>,
    private: Vec<u8>,
}

impl Wrapped {
    /// The key's file: the header line, then the public and the private area, each led by its length.
    fn to_file(&self) -> Vec<u8> {
        let mut file = Command(FILE_HEADER.to_vec());
        file.sized(&self.public).sized(&self.private);
        file.0
    }

    fn from_file(bytes: &[u8]) -> Result<Wrapped, String> {
        let rest = bytes.strip_prefix(FILE_HEADER).ok_or_else(|| "it is not a key file hx wrote".to_string())?;
        let mut fields = Fields::new(rest);
        let (public, private) = match (fields.sized(), fields.sized()) {
            (Ok(public), Ok(private)) if !public.is_empty() && !private.is_empty() => (public.to_vec(), private.to_vec()),
            _ => return Err("the file ends early".to_string()),
        };
        if !fields.done() {
            return Err("the file has bytes after the key".to_string());
        }
        Ok(Wrapped { public, private })
    }
}

/// The public point of a key for code (0x04, then X and Y, 32 bytes each),
/// from its public area. Err when the area is not the one hx asks the chip
/// for: an ECDSA P-256 key over SHA-256 that the chip made and keeps.
fn key_point(public: &[u8]) -> Result<Vec<u8>, String> {
    let mut fields = Fields::new(public);
    let read = (|| -> Result<Option<Vec<u8>>, Short> {
        let ours = fields.u16()? == TPM_ALG_ECC
            && fields.u16()? == TPM_ALG_SHA256
            && fields.u32()? == KEY_ATTRIBUTES
            && fields.sized()?.is_empty()
            && fields.u16()? == TPM_ALG_NULL
            && fields.u16()? == TPM_ALG_ECDSA
            && fields.u16()? == TPM_ALG_SHA256
            && fields.u16()? == TPM_ECC_NIST_P256
            && fields.u16()? == TPM_ALG_NULL;
        if !ours {
            return Ok(None);
        }
        let mut point = vec![0x04];
        for coordinate in [fields.sized()?, fields.sized()?] {
            if coordinate.is_empty() || coordinate.len() > 32 {
                return Ok(None);
            }
            // A coordinate may come without its leading zero bytes.
            point.resize(point.len() + 32 - coordinate.len(), 0);
            point.extend_from_slice(coordinate);
        }
        Ok(Some(point))
    })();
    match read {
        Ok(Some(point)) if fields.done() => Ok(point),
        _ => Err("it holds a key that is not one this chip made and keeps for hx".to_string()),
    }
}

/// A P-256 public point's SubjectPublicKeyInfo, in DER.
fn spki_der(point: &[u8]) -> Vec<u8> {
    let mut der = P256_SPKI_PREFIX.to_vec();
    der.extend_from_slice(point);
    der
}

/// An ECDSA signature's r and s in DER: SEQUENCE { INTEGER r, INTEGER s }
/// (RFC 3279), the form let.ai checks.
fn ecdsa_der(r: &[u8], s: &[u8]) -> Result<Vec<u8>, String> {
    let mut integers = Vec::with_capacity(70);
    for value in [r, s] {
        let first = value.iter().position(|&b| b != 0).ok_or_else(|| "the chip signed with a zero".to_string())?;
        let digits = &value[first..];
        if digits.len() > 32 {
            return Err(format!("the chip's signature has a {}-byte number, longer than P-256's", digits.len()));
        }
        // A DER INTEGER is signed: a leading 1 bit needs a zero byte before it.
        let pad = digits[0] & 0x80 != 0;
        integers.push(0x02);
        integers.push((digits.len() + pad as usize) as u8);
        if pad {
            integers.push(0);
        }
        integers.extend_from_slice(digits);
    }
    let mut der = vec![0x30, integers.len() as u8];
    der.extend_from_slice(&integers);
    Ok(der)
}

/// The key, loaded in the chip: what hx opened, or made.
struct Opened {
    wrapped: Wrapped,
    point: Vec<u8>,
    handle: u32,
}

/// What a read of the key file found.
enum Found {
    Usable(Opened),
    Missing,
    /// The file holds a key this chip can never load: the reason.
    Unusable(String),
    /// Something else stood in the way, perhaps only for now: the reason, in full.
    Failed(String),
}

/// Why a wrapped key did not load.
enum Loading {
    /// For good: this chip did not make it, or was cleared since.
    Unusable(String),
    /// Something else: the reason, in full.
    Failed(String),
}

/// Loads the wrapped key under the chip's storage key, and flushes the storage key again.
fn load_wrapped(line: &mut dyn Transport, wrapped: &Wrapped) -> Result<u32, Loading> {
    let parent = create_storage_key(line).map_err(|f| Loading::Failed(explain(&f, "make its storage key")))?;
    let loaded = load(line, parent, wrapped);
    let _ = flush(line, parent);
    loaded.map_err(|failure| match failure {
        // A refusal of TPM2_Load's own parameters, the wrapped private area
        // and the public area, is about the key's bytes: they never load here.
        Failure::Refused(rc) if rc_parameter(rc).is_some() => Loading::Unusable(format!("the chip refused to load it, {}", rc_text(rc))),
        other => Loading::Failed(explain(&other, "load the key for code")),
    })
}

fn read_key(line: &mut dyn Transport, path: &Path) -> Found {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Found::Missing,
        Err(e) => return Found::Failed(format!("cannot read the key for code, {}: {}", shown(path), e)),
    };
    let wrapped = match Wrapped::from_file(&bytes) {
        Ok(wrapped) => wrapped,
        Err(why) => return Found::Unusable(why),
    };
    let point = match key_point(&wrapped.public) {
        Ok(point) => point,
        Err(why) => return Found::Unusable(why),
    };
    match load_wrapped(line, &wrapped) {
        Ok(handle) => Found::Usable(Opened { wrapped, point, handle }),
        Err(Loading::Unusable(why)) => Found::Unusable(why),
        Err(Loading::Failed(why)) => Found::Failed(why),
    }
}

/// A new key for code, made in the chip under its storage key, and loaded.
fn make_key(line: &mut dyn Transport) -> Result<Opened, String> {
    let parent = create_storage_key(line).map_err(|f| explain(&f, "make its storage key"))?;
    let made = (|| {
        let wrapped = create_key(line, parent).map_err(|f| explain(&f, "make a key for code"))?;
        let point = key_point(&wrapped.public).map_err(|why| format!("this laptop's TPM 2.0 chip made a key hx did not ask for: {}", why))?;
        let handle = load(line, parent, &wrapped).map_err(|f| explain(&f, "load the key for code it just made"))?;
        Ok(Opened { wrapped, point, handle })
    })();
    let _ = flush(line, parent);
    made
}

/// The key in the chip, as hx holds it: the wrapped key, its public point,
/// and a line to the chip with the key loaded, kept between signatures.
pub(crate) struct TpmKey<C: Chip> {
    chip: C,
    path: PathBuf,
    wrapped: Wrapped,
    point: Vec<u8>,
    loaded: Mutex<Option<Loaded<C::Line>>>,
}

/// A line to the chip, and the handle of the key loaded on it.
struct Loaded<T: Transport> {
    line: T,
    handle: u32,
}

impl<T: Transport> Drop for Loaded<T> {
    fn drop(&mut self) {
        // The kernel flushes what a closed device loaded; a chip with no
        // resource manager in front of it, as in the tests, needs telling.
        let _ = flush(&mut self.line, self.handle);
    }
}

impl<C: Chip> TpmKey<C> {
    fn new(chip: C, path: PathBuf, line: C::Line, opened: Opened) -> TpmKey<C> {
        let Opened { wrapped, point, handle } = opened;
        TpmKey { chip, path, wrapped, point, loaded: Mutex::new(Some(Loaded { line, handle })) }
    }

    /// A new line to the chip, with the key loaded on it.
    fn reload(&self) -> Result<Loaded<C::Line>, String> {
        let mut line = self.chip.connect()?;
        match load_wrapped(&mut line, &self.wrapped) {
            Ok(handle) => Ok(Loaded { line, handle }),
            Err(Loading::Unusable(why)) => Err(unusable(&self.path, &why)),
            Err(Loading::Failed(why)) => Err(why),
        }
    }
}

impl<C: Chip> LaptopKey for TpmKey<C> {
    fn chip(&self) -> &'static str {
        "tpm2"
    }

    fn public_key_der(&self) -> Result<Vec<u8>, String> {
        Ok(spki_der(&self.point))
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        let digest = crate::crypto::sha256(message);
        let mut loaded = self.loaded.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The line kept from the last call may have broken since (the laptop
        // slept, or the chip was reset): then hx opens a new one, once.
        let kept = loaded.as_mut().map(|l| sign_digest(&mut l.line, l.handle, &digest));
        let (r, s) = match kept {
            Some(Ok(signature)) => signature,
            _ => {
                *loaded = None;
                let fresh = loaded.insert(self.reload()?);
                sign_digest(&mut fresh.line, fresh.handle, &digest).map_err(|f| explain(&f, "sign with the key for code"))?
            }
        };
        let der = ecdsa_der(&r, &s)?;
        // A signature that does not check out never reaches let.ai.
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &self.point)
            .verify(message, &der)
            .map_err(|_| "this laptop's TPM 2.0 chip gave a signature that does not check out against the key for code".to_string())?;
        Ok(der)
    }
}

/// The key kept in `dir`, made there when `create` is true and there is none
/// this chip can load.
pub(crate) fn open_in<C: Chip>(chip: C, dir: &Path, create: bool) -> Result<TpmKey<C>, String> {
    let path = dir.join(KEY_FILE);
    {
        let mut line = chip.connect()?;
        match read_key(&mut line, &path) {
            Found::Usable(opened) => return Ok(TpmKey::new(chip, path, line, opened)),
            Found::Failed(why) => return Err(why),
            Found::Missing if !create => return Err(no_key_yet()),
            Found::Unusable(why) if !create => return Err(unusable(&path, &why)),
            Found::Missing | Found::Unusable(_) => {}
        }
    }
    make_dir(dir)?;
    // hx holds no line to the chip while it waits for the lock: the hx that
    // holds the lock may be using the chip to make the key.
    let _lock = DirLock::take(dir)?;
    let mut line = chip.connect()?;
    // Another hx may have made the key while this one waited for the lock.
    match read_key(&mut line, &path) {
        Found::Usable(opened) => return Ok(TpmKey::new(chip, path, line, opened)),
        Found::Failed(why) => return Err(why),
        Found::Missing => {}
        Found::Unusable(_) => {
            let aside = dir.join(SET_ASIDE_FILE);
            fs::rename(&path, &aside).map_err(|e| format!("cannot set aside the key for code this chip cannot use, {}: {}", shown(&path), e))?;
        }
    }
    let opened = make_key(&mut line)?;
    if let Err(why) = write_key(&path, &opened.wrapped.to_file()) {
        let _ = flush(&mut line, opened.handle);
        return Err(why);
    }
    Ok(TpmKey::new(chip, path, line, opened))
}

fn delete_in(dir: &Path) -> Result<(), String> {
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

fn no_key_yet() -> String {
    format!("this laptop has no key for code yet: `{} git setup` makes one in its TPM 2.0 chip", crate::bin_name())
}

fn unusable(path: &Path, why: &str) -> String {
    format!(
        "this laptop's TPM 2.0 chip cannot use the key for code in {} ({}): it was made on another laptop, or this chip was cleared since. `{} git setup` makes a new one",
        shown(path),
        why,
        crate::bin_name()
    )
}

fn shown(path: &Path) -> String {
    crate::pathnorm::collapse_home(&path.to_string_lossy())
}

/// `~/.let/hx/laptop-key`, open to its owner only.
fn make_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {}", shown(dir), e))?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|e| format!("cannot limit {} to its owner: {}", shown(dir), e))
}

/// Writes the key's file whole, then renames it into place: a reader sees
/// the key or no key, never part of one.
fn write_key(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let written = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        file.write_all(bytes)?;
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
        let path = dir.join(LOCK_FILE);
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
            let e = io::Error::last_os_error();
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

// ---------------------------------------------------------------------------
// A laptop with no chip hx can use, in words, with the fix.

/// Why there is no `/dev/tpmrm0`, from what the kernel shows of the laptop's TPM.
fn missing_reason(device: &Path, sys: &Path) -> String {
    if device.with_file_name("tpm0").exists() || sys.join("tpm0").exists() {
        let major = fs::read_to_string(sys.join("tpm0").join("tpm_version_major"));
        return match major.as_ref().map(|v| v.trim()) {
            Ok("1") => "this laptop's TPM chip is TPM 1.2, and hx needs TPM 2.0: many laptops can switch their chip to 2.0 in the firmware settings, or with a firmware update from their maker".to_string(),
            Ok("2") => format!(
                "this laptop's Linux kernel does not share its TPM 2.0 chip: it has no {}, which Linux 4.12 and newer have. A newer kernel fixes this",
                device.display()
            ),
            _ => format!(
                "this laptop's TPM chip is not one hx can use: hx needs a TPM 2.0 chip at {}, which Linux 4.12 and newer give one. A TPM 1.2 chip can often be switched to 2.0 in the firmware settings",
                device.display()
            ),
        };
    }
    format!(
        "this laptop has no TPM 2.0 chip hx can use, as there is no {}: turn the chip on in the laptop's firmware settings, where it may be called TPM, fTPM, PTT or Security Chip",
        device.display()
    )
}

/// Why this person may not open the chip's device, and the fix.
fn refused_reason(device: &Path) -> String {
    match fs::metadata(device) {
        Ok(meta) => {
            let gid = meta.gid();
            let (group, listed) = match group_entry(gid) {
                Some((name, members)) => {
                    let listed = me().map(|(login, primary)| primary == gid || members.iter().any(|m| *m == login)).unwrap_or(false);
                    (Some(name), listed)
                }
                None => (None, false),
            };
            refusal_words(&device.display().to_string(), gid, meta.mode(), group, listed)
        }
        Err(_) => format!("you may not use this laptop's TPM 2.0 chip: {} is closed to you", device.display()),
    }
}

/// The words for a device open to `gid` with `mode`: `group` is the group's
/// name, and `listed` whether the system's group list names this person in
/// it although this session does not have it.
fn refusal_words(device: &str, gid: u32, mode: u32, group: Option<String>, listed: bool) -> String {
    if gid == 0 || mode & 0o060 != 0o060 {
        return format!(
            "only root may use this laptop's TPM 2.0 chip, as {} is open to no group: a udev rule that opens it to the `tss` group fixes that (your distribution's tpm2-tss package has one); then join the group with `sudo usermod -aG tss $USER`, and sign out and in again",
            device
        );
    }
    let group = group.unwrap_or_else(|| gid.to_string());
    if listed {
        format!("you may not use this laptop's TPM 2.0 chip yet: you joined the `{}` group, which {} is open to, after this session started. Sign out and in again", group, device)
    } else {
        format!(
            "you may not use this laptop's TPM 2.0 chip: {} is open to the `{}` group, and you are not in it. Join it with `sudo usermod -aG {} $USER`, then sign out and in again",
            device, group, group
        )
    }
}

/// A group's name, and the logins the system's group database lists in it.
fn group_entry(gid: u32) -> Option<(String, Vec<String>)> {
    let mut buf: Vec<libc::c_char> = vec![0; 4096];
    loop {
        // SAFETY: an all-zero `group` is a valid value for getgrgid_r to fill.
        let mut group: libc::group = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::group = std::ptr::null_mut();
        // SAFETY: `buf` outlives the call, and its length is passed with it.
        let rc = unsafe { libc::getgrgid_r(gid as libc::gid_t, &mut group, buf.as_mut_ptr(), buf.len(), &mut found) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || found.is_null() || group.gr_name.is_null() {
            return None;
        }
        // SAFETY: getgrgid_r filled `group`, whose strings live in `buf`; gr_mem ends with a null pointer.
        unsafe {
            let name = CStr::from_ptr(group.gr_name).to_string_lossy().into_owned();
            let mut members = Vec::new();
            let mut member = group.gr_mem;
            while !member.is_null() && !(*member).is_null() {
                members.push(CStr::from_ptr(*member).to_string_lossy().into_owned());
                member = member.add(1);
            }
            return Some((name, members));
        }
    }
}

/// This person's login and primary group.
fn me() -> Option<(String, u32)> {
    let mut buf: Vec<libc::c_char> = vec![0; 4096];
    loop {
        // SAFETY: an all-zero `passwd` is a valid value for getpwuid_r to fill.
        let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `buf` outlives the call, and its length is passed with it.
        let rc = unsafe { libc::getpwuid_r(libc::geteuid(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || found.is_null() || pw.pw_name.is_null() {
            return None;
        }
        // SAFETY: getpwuid_r filled `pw`, whose strings live in `buf`.
        let login = unsafe { CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned();
        return Some((login, pw.pw_gid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    /// A directory of the test's own, removed when dropped.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!("hx-tpm-{}-{}-{}", tag, std::process::id(), n));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    // RFC 6979, A.2.5: a P-256 public point and its deterministic ECDSA
    // signatures over SHA-256 of "sample" and "test"; and the point's
    // SubjectPublicKeyInfo as OpenSSL writes it.
    const RFC6979_X: &str = "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6";
    const RFC6979_Y: &str = "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    const RFC6979_SPKI: &str = "3059301306072a8648ce3d020106082a8648ce3d0301070342000460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    const SAMPLE_R: &str = "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716";
    const SAMPLE_S: &str = "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8";
    const SAMPLE_DER: &str = "3046022100efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716022100f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8";
    const TEST_R: &str = "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367";
    const TEST_S: &str = "019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083";
    const TEST_DER: &str = "3045022100f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d383670220019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083";

    fn rfc6979_point() -> Vec<u8> {
        [vec![0x04], unhex(RFC6979_X), unhex(RFC6979_Y)].concat()
    }

    /// A key for code's public area as the chip returns it, with this point.
    fn public_area(attributes: u32, x: &[u8], y: &[u8]) -> Vec<u8> {
        let mut area = Command(Vec::new());
        area.u16(TPM_ALG_ECC).u16(TPM_ALG_SHA256).u32(attributes).sized(&[]);
        area.u16(TPM_ALG_NULL).u16(TPM_ALG_ECDSA).u16(TPM_ALG_SHA256).u16(TPM_ECC_NIST_P256).u16(TPM_ALG_NULL);
        area.sized(x).sized(y);
        area.0
    }

    /// A chip whose replies are written in advance; it keeps the commands it was sent.
    struct Canned {
        replies: Vec<Vec<u8>>,
        sent: Vec<Vec<u8>>,
    }

    impl Transport for Canned {
        fn exchange(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
            self.sent.push(command.to_vec());
            if self.replies.is_empty() {
                return Err(io::Error::new(ErrorKind::BrokenPipe, "no reply left"));
            }
            Ok(self.replies.remove(0))
        }
    }

    fn reply(tag: u16, rc: u32, body: &[u8]) -> Vec<u8> {
        let mut r = Command(Vec::new());
        r.u16(tag).u32((10 + body.len()) as u32).u32(rc);
        r.0.extend_from_slice(body);
        r.0
    }

    #[test]
    fn the_storage_key_template_is_the_tcg_ecc_p256_storage_key() {
        assert_eq!(storage_key_template(), unhex("0023 000b 00030472 0000 0006 0080 0043 0010 0003 0010 0000 0000"));
    }

    #[test]
    fn the_key_for_code_is_an_ecdsa_p256_key_the_chip_makes_and_keeps() {
        assert_eq!(key_template(), unhex("0023 000b 00040472 0000 0010 0018 000b 0003 0010 0000 0000"));
        for attribute in [FIXED_TPM, FIXED_PARENT, SENSITIVE_DATA_ORIGIN, USER_WITH_AUTH, NO_DA, SIGN_ENCRYPT] {
            assert_ne!(KEY_ATTRIBUTES & attribute, 0);
        }
        assert_eq!(KEY_ATTRIBUTES & (RESTRICTED | DECRYPT), 0);
    }

    #[test]
    fn commands_are_laid_out_as_tpm2_part_2_has_them() {
        let mut flush_command = Command::new(TPM_CC_FLUSH_CONTEXT, &[], false);
        flush_command.u32(0x8000_0001);
        assert_eq!(flush_command.bytes(), unhex("8001 0000000e 00000165 80000001"));

        let mut canned = Canned { replies: vec![reply(TPM_ST_SESSIONS, 0, &unhex("80000000"))], sent: Vec::new() };
        assert_eq!(create_storage_key(&mut canned).unwrap(), 0x8000_0000);
        assert_eq!(
            canned.sent[0],
            unhex(
                "8002 00000043 00000131 40000001
                 00000009 40000009 0000 01 0000
                 0004 0000 0000
                 001a 0023 000b 00030472 0000 0006 0080 0043 0010 0003 0010 0000 0000
                 0000 00000000"
            )
        );

        let digest = crate::crypto::sha256(b"sample");
        let body = unhex(&format!("00000048 0018 000b 0020 {} 0020 {} 0000 01 0000", SAMPLE_R, SAMPLE_S));
        let mut canned = Canned { replies: vec![reply(TPM_ST_SESSIONS, 0, &body)], sent: Vec::new() };
        let (r, s) = sign_digest(&mut canned, 0x8000_0001, &digest).unwrap();
        assert_eq!((r, s), (unhex(SAMPLE_R), unhex(SAMPLE_S)));
        assert_eq!(
            canned.sent[0],
            unhex(&format!(
                "8002 00000049 0000015d 80000001
                 00000009 40000009 0000 01 0000
                 0020 {}
                 0018 000b
                 8024 40000007 0000",
                crate::crypto::hex(&digest)
            ))
        );
    }

    #[test]
    fn a_signature_is_der_and_checks_out_against_its_key() {
        assert_eq!(ecdsa_der(&unhex(SAMPLE_R), &unhex(SAMPLE_S)).unwrap(), unhex(SAMPLE_DER));
        assert_eq!(ecdsa_der(&unhex(TEST_R), &unhex(TEST_S)).unwrap(), unhex(TEST_DER));
        let point = rfc6979_point();
        let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &point);
        assert!(verifier.verify(b"sample", &unhex(SAMPLE_DER)).is_ok());
        assert!(verifier.verify(b"test", &unhex(TEST_DER)).is_ok());
        assert!(verifier.verify(b"sample", &unhex(TEST_DER)).is_err());
        // A number the chip sends with its leading zeros, or without them, is the same number.
        let padded = [vec![0u8; 3], unhex(TEST_S)].concat();
        assert_eq!(ecdsa_der(&unhex(TEST_R), &padded).unwrap(), unhex(TEST_DER));
        assert_eq!(ecdsa_der(&[0x7f], &[0x80]).unwrap(), unhex("3007 02017f 02020080"));
        assert!(ecdsa_der(&[0, 0], &[1]).is_err());
        assert!(ecdsa_der(&[1; 33], &[1]).is_err());
    }

    #[test]
    fn the_public_key_is_the_subject_public_key_info_openssl_writes() {
        let area = public_area(KEY_ATTRIBUTES, &unhex(RFC6979_X), &unhex(RFC6979_Y));
        let point = key_point(&area).unwrap();
        assert_eq!(point, rfc6979_point());
        assert_eq!(spki_der(&point), unhex(RFC6979_SPKI));
        // A coordinate that came without its leading zero byte is padded back.
        let mut x = unhex(RFC6979_X);
        x[0] = 0;
        let short = public_area(KEY_ATTRIBUTES, &x[1..], &unhex(RFC6979_Y));
        assert_eq!(&key_point(&short).unwrap()[..33], &[&[0x04u8][..], &x[..]].concat()[..]);
    }

    #[test]
    fn a_public_area_hx_did_not_ask_for_is_refused() {
        let (x, y) = (unhex(RFC6979_X), unhex(RFC6979_Y));
        // A key the chip took in from outside (no fixedTPM), or did not make itself (no sensitiveDataOrigin).
        assert!(key_point(&public_area(KEY_ATTRIBUTES & !FIXED_TPM, &x, &y)).is_err());
        assert!(key_point(&public_area(KEY_ATTRIBUTES & !SENSITIVE_DATA_ORIGIN, &x, &y)).is_err());
        assert!(key_point(&public_area(KEY_ATTRIBUTES | RESTRICTED, &x, &y)).is_err());
        let mut longer = public_area(KEY_ATTRIBUTES, &x, &y);
        longer.push(0);
        assert!(key_point(&longer).is_err());
        let area = public_area(KEY_ATTRIBUTES, &x, &y);
        assert!(key_point(&area[..area.len() - 1]).is_err());
        assert!(key_point(&public_area(KEY_ATTRIBUTES, &[], &y)).is_err());
        assert!(key_point(&public_area(KEY_ATTRIBUTES, &[1; 33], &y)).is_err());
    }

    #[test]
    fn the_key_file_reads_back_and_nothing_else_reads_as_one() {
        let wrapped = Wrapped { public: vec![1, 2, 3], private: vec![4, 5] };
        let file = wrapped.to_file();
        assert!(file.starts_with(b"hx laptop key for code, TPM 2.0, version 1\n"));
        assert_eq!(Wrapped::from_file(&file).unwrap(), wrapped);
        assert!(Wrapped::from_file(&file[..file.len() - 1]).is_err());
        assert!(Wrapped::from_file(&[&file[..], &[0u8][..]].concat()).is_err());
        assert!(Wrapped::from_file(&file[1..]).is_err());
        assert!(Wrapped::from_file(b"").is_err());
    }

    #[test]
    fn response_codes_read_as_what_they_are_about() {
        // TPM_RC_INTEGRITY about TPM2_Load's first parameter: a key made elsewhere.
        assert_eq!(rc_base(0x1df), RC_INTEGRITY);
        assert_eq!(rc_parameter(0x1df), Some(1));
        // TPM_RC_BAD_AUTH in the first session: a password is set.
        assert_eq!(rc_base(0x9a2), RC_BAD_AUTH);
        assert_eq!(rc_parameter(0x9a2), None);
        assert_eq!(rc_base(RC_RETRY), RC_RETRY);
        assert_eq!(rc_parameter(RC_RETRY), None);
        assert_eq!(rc_text(0x1df), "TPM_RC_INTEGRITY, 0x1df");
        assert_eq!(rc_text(0x123), "response code 0x123");
        let owner = explain(&Failure::Refused(0x9a2), "make its storage key");
        assert!(owner.contains("owner password") && owner.contains("tpm2_changeauth"), "{}", owner);
        let curve = explain(&Failure::Refused(0x2e6), "make a key for code");
        assert!(curve.contains("P-256"), "{}", curve);
    }

    #[test]
    fn a_busy_chip_is_asked_again() {
        let mut canned = Canned {
            replies: vec![reply(TPM_ST_NO_SESSIONS, RC_RETRY, &[]), reply(TPM_ST_NO_SESSIONS, RC_YIELDED, &[]), reply(TPM_ST_NO_SESSIONS, 0, &[])],
            sent: Vec::new(),
        };
        flush(&mut canned, 0x8000_0000).unwrap();
        assert_eq!(canned.sent.len(), 3);
        let mut refusing = Canned { replies: vec![reply(TPM_ST_NO_SESSIONS, 0x18b, &[])], sent: Vec::new() };
        assert!(matches!(flush(&mut refusing, 0x8000_0000), Err(Failure::Refused(0x18b))));
    }

    #[test]
    fn a_reply_is_read_whole_however_it_arrives() {
        // A socket may hand a reply over in pieces; the header says when it is whole.
        struct Trickle(Vec<u8>);
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.0.len().min(3).min(buf.len());
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0.drain(..n);
                Ok(n)
            }
        }
        let whole = reply(TPM_ST_NO_SESSIONS, 0, &[9; 20]);
        assert_eq!(read_reply(&mut Trickle(whole.clone())).unwrap(), whole);
        assert!(read_reply(&mut Trickle(whole[..15].to_vec())).is_err());
        assert!(read_reply(&mut Trickle(unhex("8001 00000004 00000000"))).is_err());
    }

    #[test]
    fn a_laptop_without_the_chip_hears_what_to_turn_on() {
        let dev = TempDir::new("dev");
        let sys = TempDir::new("sys");
        let device = dev.path().join("tpmrm0");
        let none = missing_reason(&device, sys.path());
        assert!(none.contains("no TPM 2.0 chip") && none.contains("firmware settings") && none.contains("fTPM"), "{}", none);

        fs::create_dir_all(sys.path().join("tpm0")).unwrap();
        fs::write(sys.path().join("tpm0").join("tpm_version_major"), "1\n").unwrap();
        let old_chip = missing_reason(&device, sys.path());
        assert!(old_chip.contains("TPM 1.2") && old_chip.contains("2.0"), "{}", old_chip);

        fs::write(sys.path().join("tpm0").join("tpm_version_major"), "2\n").unwrap();
        let old_kernel = missing_reason(&device, sys.path());
        assert!(old_kernel.contains("4.12"), "{}", old_kernel);

        let no_sys = TempDir::new("nosys");
        let kernel = Kernel { device, sys: no_sys.path().to_path_buf() };
        let keys = TempDir::new("keys");
        let refused = open_in(kernel, &keys.path().join("laptop-key"), true).err().unwrap();
        assert!(refused.contains("no TPM 2.0 chip"), "{}", refused);
        assert!(!keys.path().join("laptop-key").exists(), "nothing is written for a laptop with no chip");
    }

    #[test]
    fn a_person_outside_the_chips_group_hears_how_to_join_it() {
        let outside = refusal_words("/dev/tpmrm0", 59, 0o20660, Some("tss".to_string()), false);
        assert!(outside.contains("`tss` group") && outside.contains("sudo usermod -aG tss $USER") && outside.contains("sign out and in again"), "{}", outside);
        let joined = refusal_words("/dev/tpmrm0", 59, 0o20660, Some("tss".to_string()), true);
        assert!(joined.contains("after this session started") && joined.contains("Sign out and in again"), "{}", joined);
        let root_only = refusal_words("/dev/tpmrm0", 0, 0o20600, Some("root".to_string()), false);
        assert!(root_only.contains("only root") && root_only.contains("udev rule") && root_only.contains("`tss`"), "{}", root_only);
        let unnamed = refusal_words("/dev/tpmrm0", 4242, 0o20660, None, false);
        assert!(unnamed.contains("`4242` group"), "{}", unnamed);
    }

    #[test]
    fn a_device_closed_to_this_person_reads_as_a_refusal_with_its_fix() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root opens any file, so nothing here is closed to this test");
            return;
        }
        let dev = TempDir::new("closed");
        let device = dev.path().join("tpmrm0");
        fs::write(&device, b"").unwrap();
        fs::set_permissions(&device, fs::Permissions::from_mode(0o000)).unwrap();
        let kernel = Kernel { device, sys: dev.path().to_path_buf() };
        let refused = kernel.connect().err().unwrap();
        assert!(refused.contains("you may not use this laptop's TPM 2.0 chip") || refused.contains("only root"), "{}", refused);
    }

    #[test]
    fn deleting_takes_the_key_and_any_key_set_aside_and_is_ok_with_none() {
        let dir = TempDir::new("delete");
        let keys = dir.path().join("laptop-key");
        delete_in(&keys).unwrap();
        fs::create_dir_all(&keys).unwrap();
        fs::write(keys.join(KEY_FILE), b"x").unwrap();
        fs::write(keys.join(SET_ASIDE_FILE), b"y").unwrap();
        delete_in(&keys).unwrap();
        assert!(!keys.join(KEY_FILE).exists() && !keys.join(SET_ASIDE_FILE).exists());
        delete_in(&keys).unwrap();
    }

    // -----------------------------------------------------------------------
    // Against a software TPM 2.0, swtpm. These run when HX_TEST_SWTPM is set,
    // as hx's Linux CI sets it, and fail there when swtpm cannot run.

    mod swtpm {
        use super::super::*;
        use super::unhex;
        use std::net::{TcpListener, TcpStream};
        use std::process::{Child, Stdio};
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        /// Held from choosing a free port until swtpm listens on it, so that
        /// two tests never choose the same one.
        static STARTING: Mutex<()> = Mutex::new(());

        /// The swtpm to run: `HX_TEST_SWTPM=1` runs `swtpm` from PATH, any
        /// other value names the program. Unset, the tests that need a chip
        /// say they skipped.
        pub fn program() -> Option<String> {
            match std::env::var("HX_TEST_SWTPM") {
                Ok(v) if v == "1" => Some("swtpm".to_string()),
                Ok(v) if !v.is_empty() => Some(v),
                _ => None,
            }
        }

        /// A TPM 2.0 chip of a test's own: swtpm on a TCP port of the
        /// loopback address, until dropped. TCP, because the AppArmor profile
        /// Ubuntu gives swtpm lets it talk over Unix sockets only to libvirt.
        pub struct Swtpm {
            child: Child,
            port: u16,
            state: PathBuf,
        }

        impl Swtpm {
            pub fn start(program: &str) -> Swtpm {
                let n = NEXT.fetch_add(1, Ordering::SeqCst);
                let state = std::env::temp_dir().join(format!("hx-test-swtpm-{}-{}", std::process::id(), n));
                let _ = fs::remove_dir_all(&state);
                fs::create_dir_all(&state).unwrap();
                let _one_at_a_time = STARTING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
                let child = std::process::Command::new(program)
                    .arg("socket")
                    .arg("--tpm2")
                    .arg("--tpmstate")
                    .arg(format!("dir={}", state.display()))
                    .arg("--server")
                    .arg(format!("type=tcp,port={},bindaddr=127.0.0.1", port))
                    .args(["--flags", "not-need-init,startup-clear"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(fs::File::create(state.join("swtpm.log")).unwrap())
                    .spawn()
                    .unwrap_or_else(|e| panic!("HX_TEST_SWTPM is set, but {} does not start: {}", program, e));
                let mut tpm = Swtpm { child, port, state };
                tpm.wait_until_it_answers();
                tpm
            }

            /// Waits until a TPM answers on the port: TPM2_Startup, which
            /// swtpm has had already, answers TPM_RC_INITIALIZE.
            fn wait_until_it_answers(&mut self) {
                let started = Instant::now();
                loop {
                    if let Ok(Some(status)) = self.child.try_wait() {
                        panic!("swtpm ended ({}): {}", status, self.log());
                    }
                    if let Ok(mut line) = self.chip().connect() {
                        if let Ok(reply) = line.exchange(&unhex("8001 0000000c 00000144 0000")) {
                            assert_eq!(&reply[6..10], &RC_INITIALIZE.to_be_bytes(), "a TPM that had its TPM2_Startup");
                            return;
                        }
                    }
                    assert!(started.elapsed() < Duration::from_secs(10), "swtpm did not answer on port {}: {}", self.port, self.log());
                    std::thread::sleep(Duration::from_millis(20));
                }
            }

            fn log(&self) -> String {
                fs::read_to_string(self.state.join("swtpm.log")).unwrap_or_default().trim().to_string()
            }

            pub fn chip(&self) -> SwtpmChip {
                SwtpmChip { port: self.port }
            }
        }

        impl Drop for Swtpm {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = fs::remove_dir_all(&self.state);
            }
        }

        pub struct SwtpmChip {
            port: u16,
        }

        impl Chip for SwtpmChip {
            type Line = Socket;

            fn connect(&self) -> Result<Socket, String> {
                let stream = TcpStream::connect(("127.0.0.1", self.port)).map_err(|e| format!("swtpm is not on port {}: {}", self.port, e))?;
                stream.set_nodelay(true).map_err(|e| e.to_string())?;
                stream.set_read_timeout(Some(Duration::from_secs(60))).map_err(|e| e.to_string())?;
                Ok(Socket(stream))
            }
        }

        pub struct Socket(TcpStream);

        impl Transport for Socket {
            fn exchange(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
                self.0.write_all(command)?;
                read_reply(&mut self.0)
            }
        }

        /// The transient objects the chip holds: none, once hx is done with it.
        pub fn transient_objects(chip: &SwtpmChip) -> u32 {
            let mut line = chip.connect().unwrap();
            // TPM2_GetCapability(TPM_CAP_HANDLES, the first transient handle, up to 32).
            let mut command = Command::new(0x0000_017a, &[], false);
            command.u32(1).u32(0x8000_0000).u32(32);
            let reply = call(&mut line, &command.bytes()).unwrap();
            let mut fields = Fields::of_reply(&reply);
            fields.take(1).unwrap(); // moreData
            assert_eq!(fields.u32().unwrap(), 1, "TPM_CAP_HANDLES");
            fields.u32().unwrap()
        }
    }

    use swtpm::{program, transient_objects, Swtpm, SwtpmChip};

    fn skipped() {
        eprintln!("skipped: set HX_TEST_SWTPM=1 (with swtpm on PATH) to run the tests against a software TPM 2.0");
    }

    /// Checks a signature against a SubjectPublicKeyInfo, as let.ai does.
    fn checks_out(spki: &[u8], message: &[u8], signature: &[u8]) -> bool {
        match spki.strip_prefix(&P256_SPKI_PREFIX[..]) {
            Some(point) if point.len() == 65 => UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point).verify(message, signature).is_ok(),
            _ => false,
        }
    }

    #[test]
    fn the_chip_makes_the_key_and_signs_with_no_prompt() {
        let Some(program) = program() else { return skipped() };
        let tpm = Swtpm::start(&program);
        let home = TempDir::new("make");
        let dir = home.path().join("laptop-key");

        let refused = open_in(tpm.chip(), &dir, false).err().unwrap();
        assert!(refused.contains("no key for code yet") && refused.contains("git setup"), "{}", refused);

        let key = open_in(tpm.chip(), &dir, true).unwrap();
        assert_eq!(key.chip(), "tpm2");
        let public = key.public_key_der().unwrap();
        assert_eq!(public.len(), 91);
        assert_eq!(&public[..26], &P256_SPKI_PREFIX[..]);
        let body = br#"{"keyId":"k","path":"o/r","time":"2026-12-10T08:05:00Z"}"#;
        let first = key.sign(body).unwrap();
        let second = key.sign(body).unwrap();
        assert_eq!(first[0], 0x30, "a DER SEQUENCE");
        assert!(checks_out(&public, body, &first) && checks_out(&public, body, &second));
        assert!(!checks_out(&public, b"another body", &first));
        assert_eq!(fs::metadata(dir.join(KEY_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        drop(key);

        // The next git command opens the same key, and signs with it.
        let again = open_in(tpm.chip(), &dir, false).unwrap();
        assert_eq!(again.public_key_der().unwrap(), public);
        assert!(checks_out(&public, b"next", &again.sign(b"next").unwrap()));
        drop(again);
        // Asked to make one, hx keeps the key it has.
        let kept = open_in(tpm.chip(), &dir, true).unwrap();
        assert_eq!(kept.public_key_der().unwrap(), public);
        drop(kept);
        assert_eq!(transient_objects(&tpm.chip()), 0, "everything hx loaded is flushed");
    }

    #[test]
    fn a_copy_of_the_key_opens_nothing_in_another_chip() {
        let Some(program) = program() else { return skipped() };
        let (this, other) = (Swtpm::start(&program), Swtpm::start(&program));
        let (here, there) = (TempDir::new("here"), TempDir::new("there"));
        let (dir_here, dir_there) = (here.path().join("laptop-key"), there.path().join("laptop-key"));

        let public = open_in(this.chip(), &dir_here, true).unwrap().public_key_der().unwrap();
        fs::create_dir_all(&dir_there).unwrap();
        fs::copy(dir_here.join(KEY_FILE), dir_there.join(KEY_FILE)).unwrap();

        let refused = open_in(other.chip(), &dir_there, false).err().unwrap();
        assert!(refused.contains("cannot use the key for code") && refused.contains("TPM_RC_INTEGRITY") && refused.contains("git setup"), "{}", refused);
        // Asked for a key, the other chip sets the copy aside and makes its own.
        let own = open_in(other.chip(), &dir_there, true).unwrap();
        assert_ne!(own.public_key_der().unwrap(), public);
        assert!(dir_there.join(SET_ASIDE_FILE).exists());
        drop(own);
        // The chip that made the key still opens it.
        let again = open_in(this.chip(), &dir_here, false).unwrap();
        assert_eq!(again.public_key_der().unwrap(), public);
        drop(again);
        assert_eq!(transient_objects(&this.chip()), 0);
        assert_eq!(transient_objects(&other.chip()), 0);
    }

    #[test]
    fn a_key_file_that_was_tampered_with_opens_nothing() {
        let Some(program) = program() else { return skipped() };
        let tpm = Swtpm::start(&program);
        let home = TempDir::new("tamper");
        let dir = home.path().join("laptop-key");
        drop(open_in(tpm.chip(), &dir, true).unwrap());
        let file = fs::read(dir.join(KEY_FILE)).unwrap();
        // One bit of the wrapped private area, its last byte, flipped.
        let mut flipped = file.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 1;
        fs::write(dir.join(KEY_FILE), &flipped).unwrap();
        let refused = open_in(tpm.chip(), &dir, false).err().unwrap();
        assert!(refused.contains("cannot use the key for code"), "{}", refused);
        // A public area hx did not make: not one the chip keeps.
        let wrapped = Wrapped::from_file(&file).unwrap();
        let mut public = wrapped.public.clone();
        public[7] &= !(FIXED_TPM as u8);
        fs::write(dir.join(KEY_FILE), Wrapped { public, private: wrapped.private.clone() }.to_file()).unwrap();
        let refused = open_in(tpm.chip(), &dir, false).err().unwrap();
        assert!(refused.contains("not one this chip made"), "{}", refused);
        assert_eq!(transient_objects(&tpm.chip()), 0);
    }

    #[test]
    fn a_line_that_broke_is_opened_again() {
        let Some(program) = program() else { return skipped() };
        let tpm = Swtpm::start(&program);
        let home = TempDir::new("break");

        /// swtpm, whose first line breaks at its first TPM2_Sign: what a
        /// laptop's sleep or a chip's reset does to a line hx keeps open.
        struct Breaking {
            chip: SwtpmChip,
            lines: AtomicUsize,
        }
        struct BreakingLine {
            line: <SwtpmChip as Chip>::Line,
            breaks: bool,
        }
        impl Chip for Breaking {
            type Line = BreakingLine;
            fn connect(&self) -> Result<BreakingLine, String> {
                let first = self.lines.fetch_add(1, Ordering::SeqCst) == 0;
                Ok(BreakingLine { line: self.chip.connect()?, breaks: first })
            }
        }
        impl Transport for BreakingLine {
            fn exchange(&mut self, command: &[u8]) -> io::Result<Vec<u8>> {
                if self.breaks && command[6..10] == TPM_CC_SIGN.to_be_bytes() {
                    self.breaks = false;
                    return Err(io::Error::new(ErrorKind::ConnectionReset, "the laptop slept"));
                }
                self.line.exchange(command)
            }
        }

        let key = open_in(Breaking { chip: tpm.chip(), lines: AtomicUsize::new(0) }, &home.path().join("laptop-key"), true).unwrap();
        let public = key.public_key_der().unwrap();
        assert!(checks_out(&public, b"after a sleep", &key.sign(b"after a sleep").unwrap()));
        assert_eq!(key.chip.lines.load(Ordering::SeqCst), 2, "one new line");
        assert!(checks_out(&public, b"and again", &key.sign(b"and again").unwrap()));
        assert_eq!(key.chip.lines.load(Ordering::SeqCst), 2, "the new line is kept");
        drop(key);
        assert_eq!(transient_objects(&tpm.chip()), 0);
    }

    #[test]
    fn two_git_commands_at_once_make_one_key() {
        let Some(program) = program() else { return skipped() };
        let tpm = Swtpm::start(&program);
        let home = TempDir::new("race");
        let dir = home.path().join("laptop-key");
        let publics: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..2)
                .map(|_| {
                    let chip = tpm.chip();
                    let dir = dir.clone();
                    // Each hx lets go of the chip as soon as it has the key,
                    // as swtpm serves one line at a time.
                    scope.spawn(move || open_in(chip, &dir, true).map(|key| key.public_key_der().unwrap()))
                })
                .collect();
            runs.into_iter().map(|run| run.join().unwrap().unwrap()).collect()
        });
        assert_eq!(publics[0], publics[1]);
        assert!(!dir.join(SET_ASIDE_FILE).exists());
        assert_eq!(transient_objects(&tpm.chip()), 0);
    }

    /// Through the kernel's resource manager, on a laptop or runner with a
    /// TPM 2.0 chip: `HX_TEST_TPM_DEVICE=/dev/tpmrm0`. The key lives in a
    /// directory of the test's own; the chip keeps nothing of it.
    #[test]
    fn a_chip_behind_the_kernel_makes_the_key_and_signs() {
        let device = match std::env::var("HX_TEST_TPM_DEVICE") {
            Ok(device) if !device.is_empty() => PathBuf::from(device),
            _ => {
                eprintln!("skipped: set HX_TEST_TPM_DEVICE=/dev/tpmrm0 to make and use a key in this machine's TPM 2.0 chip");
                return;
            }
        };
        let home = TempDir::new("kernel");
        let dir = home.path().join("laptop-key");
        let kernel = || Kernel { device: device.clone(), sys: PathBuf::from("/sys/class/tpm") };
        let key = open_in(kernel(), &dir, true).unwrap();
        let public = key.public_key_der().unwrap();
        assert!(checks_out(&public, b"through the kernel", &key.sign(b"through the kernel").unwrap()));
        drop(key);
        let again = open_in(kernel(), &dir, false).unwrap();
        assert_eq!(again.public_key_der().unwrap(), public);
        assert!(checks_out(&public, b"once more", &again.sign(b"once more").unwrap()));
    }

    #[test]
    fn openssl_checks_the_signature_as_let_ai_does() {
        let Some(program) = program() else { return skipped() };
        let tpm = Swtpm::start(&program);
        let home = TempDir::new("openssl");
        let key = open_in(tpm.chip(), &home.path().join("laptop-key"), true).unwrap();
        let body = br#"{"publicKey":"...","chip":"tpm2"}"#;
        let files = TempDir::new("openssl-files");
        let (spki, message, signature, pem) =
            (files.path().join("public.der"), files.path().join("body.json"), files.path().join("signature.der"), files.path().join("public.pem"));
        fs::write(&spki, key.public_key_der().unwrap()).unwrap();
        fs::write(&message, body).unwrap();
        fs::write(&signature, key.sign(body).unwrap()).unwrap();
        let openssl = |args: &[&std::ffi::OsStr]| {
            std::process::Command::new("openssl").args(args).output().unwrap_or_else(|e| panic!("HX_TEST_SWTPM is set, but openssl does not run: {}", e))
        };
        let pkey = openssl(&["pkey".as_ref(), "-pubin".as_ref(), "-inform".as_ref(), "DER".as_ref(), "-in".as_ref(), spki.as_os_str(), "-out".as_ref(), pem.as_os_str()]);
        assert!(pkey.status.success(), "openssl pkey: {}", String::from_utf8_lossy(&pkey.stderr));
        let verify = |file: &Path| {
            openssl(&["dgst".as_ref(), "-sha256".as_ref(), "-verify".as_ref(), pem.as_os_str(), "-signature".as_ref(), signature.as_os_str(), file.as_os_str()])
        };
        let checked = verify(&message);
        assert!(checked.status.success() && String::from_utf8_lossy(&checked.stdout).contains("Verified OK"), "{:?}", checked);
        fs::write(&message, b"another body").unwrap();
        assert!(!verify(&message).status.success());
    }
}
