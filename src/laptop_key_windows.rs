//! The laptop's key for code on Windows: a P-256 key made inside the laptop's
//! TPM 2.0 chip, which Windows 11 requires, by Windows' own key service for
//! that chip, the Microsoft Platform Crypto Provider (NCrypt).
//!
//! The key lives in this Windows user's own key store, under the name
//! `hx key for code`: each person on the laptop has a key of their own, and
//! another account's hx does not open it. Windows keeps the key in a file in
//! the user's profile, encrypted by the TPM with a key that never leaves the
//! chip, so a copy of the file opens nothing on another machine, and the
//! private key exists nowhere outside the chip. hx makes the key not
//! exportable. It signs with no prompt: the key has no PIN and no Windows
//! Hello, and every call is silent, so a call that would need a prompt fails
//! with a reason instead of waiting for a person.
//!
//! When the TPM can no longer use the key (it was cleared since, or the key
//! came from another laptop), opening it says so, and `open(true)` makes a
//! new key in its place.
//!
//! NCrypt answers an ECDSA signature as r and s side by side, 32 bytes each,
//! where let.ai takes it DER-encoded, and the public key as a
//! BCRYPT_ECCKEY_BLOB, where let.ai takes an X.509 SubjectPublicKeyInfo. Both
//! conversions are tested on every platform. On Windows the tests also run
//! the NCrypt calls themselves, against the Microsoft Software Key Storage
//! Provider, which every Windows has, and against the TPM where the machine
//! has one.

// Off Windows this file builds only for its tests, which leave the calls into
// Windows out.
#![cfg_attr(not(windows), allow(dead_code))]

use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};

#[cfg(windows)]
use crate::laptop_key::LaptopKey;

/// The key's name in this Windows user's key store.
const KEY_NAME: &str = "hx key for code";

/// Windows' key service for keys inside the TPM.
const PLATFORM_PROVIDER: &str = "Microsoft Platform Crypto Provider";

/// The DER before a P-256 public point in its SubjectPublicKeyInfo (RFC 5480):
/// SEQUENCE { SEQUENCE { id-ecPublicKey, prime256v1 }, BIT STRING { point } }.
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07,
    0x03, 0x42, 0x00,
];

/// How the BCRYPT_ECCKEY_BLOB of a P-256 public key starts: with
/// `BCRYPT_ECDSA_PUBLIC_P256_MAGIC` ("ECS1"), or with the
/// `BCRYPT_ECDSA_PUBLIC_GENERIC_MAGIC` ("ECDP") some providers write instead.
const ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345;
const ECDSA_PUBLIC_GENERIC_MAGIC: u32 = 0x5044_4345;

/// `TPM_VERSION_12`, as TBS reports a TPM 1.2 chip.
const TPM_VERSION_12: u32 = 1;

// What NCrypt and TBS (TPM Base Services) answer, from winerror.h.
const NTE_BAD_TYPE: u32 = 0x8009_000A;
const NTE_NO_KEY: u32 = 0x8009_000D;
const NTE_NO_MEMORY: u32 = 0x8009_000E;
const NTE_EXISTS: u32 = 0x8009_000F;
const NTE_PERM: u32 = 0x8009_0010;
const NTE_NOT_FOUND: u32 = 0x8009_0011;
const NTE_BAD_KEYSET: u32 = 0x8009_0016;
const NTE_SILENT_CONTEXT: u32 = 0x8009_0022;
const NTE_TEMPORARY_PROFILE: u32 = 0x8009_0024;
const NTE_INVALID_PARAMETER: u32 = 0x8009_0027;
const NTE_NOT_SUPPORTED: u32 = 0x8009_0029;
const NTE_UI_REQUIRED: u32 = 0x8009_002E;
const NTE_DEVICE_NOT_READY: u32 = 0x8009_0030;
const NTE_DEVICE_NOT_FOUND: u32 = 0x8009_0035;
const TBS_E_SERVICE_NOT_RUNNING: u32 = 0x8028_4008;
const TBS_E_TOO_MANY_TBS_CONTEXTS: u32 = 0x8028_4009;
const TBS_E_TOO_MANY_RESOURCES: u32 = 0x8028_400A;
const TBS_E_SERVICE_START_PENDING: u32 = 0x8028_400B;
const TBS_E_TPM_NOT_FOUND: u32 = 0x8028_400F;
const TBS_E_SERVICE_DISABLED: u32 = 0x8028_4010;
const TBS_E_ACCESS_DENIED: u32 = 0x8028_4012;
const TPM_E_PCP_DEVICE_NOT_READY: u32 = 0x8029_0401;
const HRESULT_FILE_NOT_FOUND: u32 = 0x8007_0002;
const HRESULT_PATH_NOT_FOUND: u32 = 0x8007_0003;
const E_ACCESSDENIED: u32 = 0x8007_0005;

/// This laptop's key for code, made in its TPM 2.0 chip on first use when `create` is true.
#[cfg(windows)]
pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String> {
    tpm_2()?;
    Ok(Box::new(open_in(PLATFORM_PROVIDER, KEY_NAME, create)?))
}

/// Deletes this laptop's key for code from its TPM 2.0 chip; Ok when there is none.
#[cfg(windows)]
pub fn delete() -> Result<(), String> {
    match tpm_version() {
        // No TPM, so no key in it.
        Err(status) if no_chip(status) => Ok(()),
        _ => delete_in(PLATFORM_PROVIDER, KEY_NAME),
    }
}

/// The SubjectPublicKeyInfo, in DER, of the P-256 key in a BCRYPT_ECCKEY_BLOB
/// as NCrypt exports it: a magic number and the length of one coordinate
/// (32), both 32-bit little-endian, then X and Y, each big-endian.
fn spki_from_ecc_public_blob(blob: &[u8]) -> Result<Vec<u8>, String> {
    let word = |at: usize| blob.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let (magic, length) = match (word(0), word(4)) {
        (Some(magic), Some(length)) => (magic, length),
        _ => return Err(format!("the key for code's public half is {} bytes, too few to read", blob.len())),
    };
    let p256 = (magic == ECDSA_PUBLIC_P256_MAGIC || magic == ECDSA_PUBLIC_GENERIC_MAGIC) && length == 32 && blob.len() == 8 + 64;
    if !p256 {
        return Err(format!(
            "the key for code is not a P-256 ECDSA key: its public half starts 0x{:08x}, with {}-byte coordinates, {} bytes in all",
            magic,
            length,
            blob.len()
        ));
    }
    let mut der = Vec::with_capacity(P256_SPKI_PREFIX.len() + 65);
    der.extend_from_slice(&P256_SPKI_PREFIX);
    der.push(0x04);
    der.extend_from_slice(&blob[8..]);
    Ok(der)
}

/// The DER encoding of an ECDSA signature, SEQUENCE { INTEGER r, INTEGER s },
/// from the form NCrypt answers in: r and s side by side, 32 bytes each,
/// big-endian (IEEE P1363).
fn der_signature(fixed: &[u8]) -> Result<Vec<u8>, String> {
    if fixed.len() != 64 {
        return Err(format!("the TPM gave a {}-byte signature, where a P-256 signature has 64", fixed.len()));
    }
    let (r, s) = fixed.split_at(32);
    if r.iter().all(|&b| b == 0) || s.iter().all(|&b| b == 0) {
        return Err("the TPM gave a signature with a half that is zero, which no verifier takes".to_string());
    }
    let mut body = Vec::with_capacity(70);
    der_integer(&mut body, r);
    der_integer(&mut body, s);
    let mut der = Vec::with_capacity(2 + body.len());
    der.push(0x30);
    // At most 70 bytes, so the length takes one byte.
    der.push(body.len() as u8);
    der.extend_from_slice(&body);
    Ok(der)
}

/// A positive big-endian number as a DER INTEGER: without its leading zero
/// bytes, and with one zero byte in front when its top bit is set, so that it
/// reads as positive.
fn der_integer(out: &mut Vec<u8>, number: &[u8]) {
    let first = number.iter().position(|&b| b != 0).unwrap_or(number.len() - 1);
    let digits = &number[first..];
    let pad = digits[0] & 0x80 != 0;
    out.push(0x02);
    out.push((digits.len() + usize::from(pad)) as u8);
    if pad {
        out.push(0x00);
    }
    out.extend_from_slice(digits);
}

/// Whether `signature` (DER) is the ECDSA P-256 signature over SHA-256 of
/// `message` by the key of `public_der`, as let.ai checks it.
fn signature_checks_out(public_der: &[u8], message: &[u8], signature: &[u8]) -> bool {
    match public_der.strip_prefix(&P256_SPKI_PREFIX[..]) {
        Some(point) => UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point).verify(message, signature).is_ok(),
        None => false,
    }
}

/// Whether a call's answer means there is no key by that name.
fn missing(status: u32) -> bool {
    matches!(status, NTE_BAD_KEYSET | NTE_NO_KEY | NTE_NOT_FOUND | HRESULT_FILE_NOT_FOUND | HRESULT_PATH_NOT_FOUND)
}

/// Whether a call's answer means this laptop has no TPM at all.
fn no_chip(status: u32) -> bool {
    matches!(status, TBS_E_TPM_NOT_FOUND | NTE_DEVICE_NOT_FOUND)
}

/// Whether a call failed for a reason outside the key: no TPM, a TPM that
/// Windows cannot reach now, a prompt, or this account's permissions. Any
/// other failure on a key means that this TPM cannot use the key.
fn outside_the_key(status: u32) -> bool {
    no_chip(status)
        || matches!(
            status,
            TBS_E_SERVICE_NOT_RUNNING
                | TBS_E_SERVICE_START_PENDING
                | TBS_E_SERVICE_DISABLED
                | TBS_E_TOO_MANY_TBS_CONTEXTS
                | TBS_E_TOO_MANY_RESOURCES
                | TBS_E_ACCESS_DENIED
                | NTE_DEVICE_NOT_READY
                | TPM_E_PCP_DEVICE_NOT_READY
                | NTE_SILENT_CONTEXT
                | NTE_UI_REQUIRED
                | NTE_TEMPORARY_PROFILE
                | NTE_NO_MEMORY
                | NTE_PERM
                | E_ACCESSDENIED
        )
}

/// What a failed call means, in words for the person at the laptop: hx's
/// own, then Windows' (`windows_says`, empty when Windows has none) and the
/// call's code.
fn plain_reason(doing: &str, status: u32, windows_says: &str) -> String {
    let said = if windows_says.is_empty() { format!("0x{:08X}", status) } else { format!("{} (0x{:08X})", windows_says, status) };
    match status {
        TBS_E_TPM_NOT_FOUND | NTE_DEVICE_NOT_FOUND => format!(
            "this laptop has no TPM 2.0 chip hx can use (one turned off in the firmware settings, or a virtual machine without one), so it cannot keep a key for code. Windows says: {}",
            said
        ),
        TBS_E_SERVICE_NOT_RUNNING | TBS_E_SERVICE_START_PENDING | TBS_E_SERVICE_DISABLED => {
            format!("Windows' TPM Base Services is not running, so hx cannot {}. Windows says: {}", doing, said)
        }
        NTE_DEVICE_NOT_READY | TPM_E_PCP_DEVICE_NOT_READY => format!(
            "this laptop's TPM 2.0 chip is not ready, so hx cannot {}: it may be turned off in the firmware settings, or Windows has not finished setting it up. Windows says: {}",
            doing, said
        ),
        NTE_SILENT_CONTEXT | NTE_UI_REQUIRED => {
            format!("Windows wanted to show a prompt to {}, and hx uses the key for code with no prompt. Windows says: {}", doing, said)
        }
        NTE_TEMPORARY_PROFILE => format!(
            "Windows signed this account in with a temporary profile, which keeps no keys, so hx cannot {}. Windows says: {}",
            doing, said
        ),
        _ => format!("hx could not {}. Windows says: {}", doing, said),
    }
}

fn no_key_yet() -> String {
    format!("this laptop has no key for code yet: `{} git setup` makes one in its TPM 2.0 chip", crate::bin_name())
}

fn unusable(detail: &str) -> String {
    format!("this laptop cannot use its key for code: {}. `{} git setup` makes a new one", detail, crate::bin_name())
}

const TPM_12: &str = "this laptop's TPM is a version 1.2 chip, which cannot keep a P-256 key: hx keeps the key for code only in a TPM 2.0 chip";

/// Why a step with a key failed.
#[cfg(windows)]
#[derive(Debug)]
enum Trouble {
    /// An NCrypt call answered this status.
    Call(u32),
    /// What the key gave back cannot be right.
    Bad(String),
}

#[cfg(windows)]
impl Trouble {
    fn words(self, doing: &str) -> String {
        match self {
            Trouble::Call(status) => reason(doing, status),
            Trouble::Bad(why) => why,
        }
    }
}

/// The key, as hx holds it: NCrypt's handles, and the public key.
#[cfg(windows)]
struct TpmKey {
    // Freed before the provider it came from: fields drop in order.
    key: Handle,
    _provider: Handle,
    public_der: Vec<u8>,
}

#[cfg(windows)]
impl LaptopKey for TpmKey {
    fn chip(&self) -> &'static str {
        "tpm2"
    }

    fn public_key_der(&self) -> Result<Vec<u8>, String> {
        Ok(self.public_der.clone())
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
        sign_with(&self.key, &self.public_der, message).map_err(|trouble| match trouble {
            Trouble::Call(status) if !outside_the_key(status) => unusable(&reason("sign with it", status)),
            trouble => trouble.words("sign with the key for code"),
        })
    }
}

/// The key named `name` in this user's store of the provider `provider_name`:
/// made when there is none and `create` is true, and made anew, in place of
/// one this machine cannot use, when `create` is true.
#[cfg(windows)]
fn open_in(provider_name: &str, name: &str, create: bool) -> Result<TpmKey, String> {
    let provider = open_provider(provider_name).map_err(|status| reason("reach this laptop's TPM 2.0 chip", status))?;
    let mut overwrite = false;
    match open_key(&provider, name) {
        Ok(Some(key)) => match checked(&key, create) {
            Ok(public_der) => return Ok(TpmKey { key, _provider: provider, public_der }),
            Err(Trouble::Call(status)) if outside_the_key(status) => return Err(reason("use the key for code", status)),
            Err(trouble) if !create => return Err(unusable(&trouble.words("read it"))),
            // Made anew below, in its place.
            Err(_) => overwrite = true,
        },
        Ok(None) if !create => return Err(no_key_yet()),
        Ok(None) => {}
        Err(status) if outside_the_key(status) => return Err(reason("open the key for code", status)),
        Err(status) if !create => return Err(unusable(&reason("open it", status))),
        Err(_) => overwrite = true,
    }
    let key = make_key(&provider, name, overwrite)?;
    match checked(&key, true) {
        Ok(public_der) => Ok(TpmKey { key, _provider: provider, public_der }),
        Err(trouble) => Err(trouble.words("use the key for code it made")),
    }
}

/// The key's public half, once the key proves usable: a P-256 key whose
/// public half reads, and with `sign_too`, whose signature checks out.
#[cfg(windows)]
fn checked(key: &Handle, sign_too: bool) -> Result<Vec<u8>, Trouble> {
    let public_der = public_key(key)?;
    if sign_too {
        sign_with(key, &public_der, b"hx checks the key for code")?;
    }
    Ok(public_der)
}

/// Makes the key `name`, a P-256 key that cannot be exported, in place of the
/// one there when `overwrite`. When another hx made it a moment before, opens
/// that one instead.
#[cfg(windows)]
fn make_key(provider: &Handle, name: &str, overwrite: bool) -> Result<Handle, String> {
    let doing = "make the key for code";
    let wide_name = wide(name);
    let algorithm = wide("ECDSA_P256");
    let flags = if overwrite { win::NCRYPT_OVERWRITE_KEY_FLAG } else { 0 };
    let mut raw: win::NCRYPT_HANDLE = 0;
    // SAFETY: NCrypt writes the new key's handle into `raw`; both names end in NUL and outlive the call.
    let status = unsafe { win::NCryptCreatePersistedKey(provider.0, &mut raw, algorithm.as_ptr(), wide_name.as_ptr(), 0, flags) } as u32;
    if status == NTE_EXISTS {
        return made_by_another(provider, name);
    }
    if status != 0 {
        return Err(reason(doing, status));
    }
    let key = Handle(raw);
    // Not exportable. A provider with no export policy keeps the private key
    // inside the TPM all the same.
    let policy: u32 = 0;
    let property = wide("Export Policy");
    // SAFETY: NCrypt reads the 4 bytes of `policy`.
    let status = unsafe { win::NCryptSetProperty(key.0, property.as_ptr(), &policy as *const u32 as *const u8, 4, 0) } as u32;
    if status != 0 && status != NTE_NOT_SUPPORTED {
        return Err(reason(doing, status));
    }
    // SAFETY: finalizes the key this function made, with no prompt.
    let status = unsafe { win::NCryptFinalizeKey(key.0, win::NCRYPT_SILENT_FLAG) } as u32;
    if status == NTE_EXISTS {
        drop(key);
        return made_by_another(provider, name);
    }
    if status != 0 {
        return Err(reason(doing, status));
    }
    Ok(key)
}

/// The key another hx made between this one's look and its own make.
#[cfg(windows)]
fn made_by_another(provider: &Handle, name: &str) -> Result<Handle, String> {
    match open_key(provider, name) {
        Ok(Some(key)) => Ok(key),
        Ok(None) => Err("another hx made the key for code at the same moment, and then it was gone".to_string()),
        Err(status) => Err(reason("open the key for code", status)),
    }
}

/// The key `name` deleted from this user's store of the provider
/// `provider_name`; Ok when there is none.
#[cfg(windows)]
fn delete_in(provider_name: &str, name: &str) -> Result<(), String> {
    let provider = match open_provider(provider_name) {
        Ok(provider) => provider,
        // No TPM, so no key in it.
        Err(status) if no_chip(status) => return Ok(()),
        Err(status) => return Err(reason("reach this laptop's TPM 2.0 chip", status)),
    };
    let mut key = match open_key(&provider, name) {
        Ok(Some(key)) => key,
        Ok(None) => return Ok(()),
        Err(status) => return Err(reason("open the key for code to delete it", status)),
    };
    // SAFETY: deletes the key behind a handle this function holds. When it
    // succeeds NCrypt frees the handle itself, so it is not freed again.
    let status = unsafe { win::NCryptDeleteKey(key.0, win::NCRYPT_SILENT_FLAG) } as u32;
    if status != 0 {
        return Err(reason("delete the key for code", status));
    }
    key.0 = 0;
    Ok(())
}

/// The key's DER signature over SHA-256 of `message`, checked against its
/// public key before it goes anywhere.
#[cfg(windows)]
fn sign_with(key: &Handle, public_der: &[u8], message: &[u8]) -> Result<Vec<u8>, Trouble> {
    let digest = crate::crypto::sha256(message);
    let mut fixed = [0u8; 64];
    let mut written: u32 = 0;
    // SAFETY: NCrypt reads the 32-byte digest and writes at most 64 bytes into `fixed`.
    let status = unsafe {
        win::NCryptSignHash(
            key.0,
            std::ptr::null(),
            digest.as_ptr(),
            digest.len() as u32,
            fixed.as_mut_ptr(),
            fixed.len() as u32,
            &mut written,
            win::NCRYPT_SILENT_FLAG,
        )
    } as u32;
    if status != 0 {
        return Err(Trouble::Call(status));
    }
    let signature = der_signature(&fixed[..(written as usize).min(fixed.len())]).map_err(Trouble::Bad)?;
    if !signature_checks_out(public_der, message, &signature) {
        return Err(Trouble::Bad("the TPM's signature does not check out against the key for code's public half".to_string()));
    }
    Ok(signature)
}

/// The key's public half, as a SubjectPublicKeyInfo.
#[cfg(windows)]
fn public_key(key: &Handle) -> Result<Vec<u8>, Trouble> {
    let blob = match export_key(key, "ECCPUBLICBLOB") {
        // A provider that does not export the ECC blob by that name still
        // exports the generic public blob, which for an ECC key is the same.
        Err(NTE_NOT_SUPPORTED | NTE_BAD_TYPE | NTE_INVALID_PARAMETER) => export_key(key, "PUBLICBLOB"),
        exported => exported,
    }
    .map_err(Trouble::Call)?;
    spki_from_ecc_public_blob(&blob).map_err(Trouble::Bad)
}

/// The key exported as `blob_type`.
#[cfg(windows)]
fn export_key(key: &Handle, blob_type: &str) -> Result<Vec<u8>, u32> {
    let blob_type = wide(blob_type);
    let mut size: u32 = 0;
    // SAFETY: with no output buffer NCrypt only writes the size it needs into `size`.
    let status = unsafe {
        win::NCryptExportKey(key.0, 0, blob_type.as_ptr(), std::ptr::null(), std::ptr::null_mut(), 0, &mut size, win::NCRYPT_SILENT_FLAG)
    } as u32;
    if status != 0 {
        return Err(status);
    }
    let mut blob = vec![0u8; size as usize];
    // SAFETY: NCrypt writes at most `size` bytes into `blob`, which holds that many.
    let status = unsafe {
        win::NCryptExportKey(key.0, 0, blob_type.as_ptr(), std::ptr::null(), blob.as_mut_ptr(), size, &mut size, win::NCRYPT_SILENT_FLAG)
    } as u32;
    if status != 0 {
        return Err(status);
    }
    blob.truncate(size as usize);
    Ok(blob)
}

/// This user's store of the key service `name`.
#[cfg(windows)]
fn open_provider(name: &str) -> Result<Handle, u32> {
    let name = wide(name);
    let mut raw: win::NCRYPT_HANDLE = 0;
    // SAFETY: NCrypt writes the provider's handle into `raw`; `name` ends in NUL and outlives the call.
    let status = unsafe { win::NCryptOpenStorageProvider(&mut raw, name.as_ptr(), 0) } as u32;
    if status == 0 {
        Ok(Handle(raw))
    } else {
        Err(status)
    }
}

/// The key `name` in this user's store; None when there is none.
#[cfg(windows)]
fn open_key(provider: &Handle, name: &str) -> Result<Option<Handle>, u32> {
    let name = wide(name);
    let mut raw: win::NCRYPT_HANDLE = 0;
    // SAFETY: NCrypt writes the key's handle into `raw`; `name` ends in NUL and outlives the call.
    let status = unsafe { win::NCryptOpenKey(provider.0, &mut raw, name.as_ptr(), 0, win::NCRYPT_SILENT_FLAG) } as u32;
    match status {
        0 => Ok(Some(Handle(raw))),
        status if missing(status) => Ok(None),
        status => Err(status),
    }
}

/// The TPM's version as TBS, Windows' TPM Base Services, reports it: 1 for
/// TPM 1.2, 2 for TPM 2.0. Err holds the code TBS answered.
#[cfg(windows)]
fn tpm_version() -> Result<u32, u32> {
    let mut info = win::TPM_DEVICE_INFO::default();
    // SAFETY: TBS writes at most the size it is given into `info`.
    let status = unsafe {
        win::Tbsi_GetDeviceInfo(std::mem::size_of::<win::TPM_DEVICE_INFO>() as u32, &mut info as *mut win::TPM_DEVICE_INFO as *mut core::ffi::c_void)
    };
    if status == 0 {
        Ok(info.tpmVersion)
    } else {
        Err(status)
    }
}

/// Ok when this laptop has a TPM 2.0 chip; else why not, in plain words.
#[cfg(windows)]
fn tpm_2() -> Result<(), String> {
    match tpm_version() {
        Ok(TPM_VERSION_12) => Err(TPM_12.to_string()),
        Ok(_) => Ok(()),
        Err(status) => Err(reason("reach this laptop's TPM 2.0 chip", status)),
    }
}

#[cfg(windows)]
fn reason(doing: &str, status: u32) -> String {
    plain_reason(doing, status, &windows_says(status))
}

/// Windows' own words for a code, on one line; empty when it has none.
#[cfg(windows)]
fn windows_says(status: u32) -> String {
    let mut buf = [0u16; 1024];
    // SAFETY: FormatMessageW writes at most `buf.len()` UTF-16 units into `buf`, and reads no inserts.
    let n = unsafe {
        win::FormatMessageW(
            win::FORMAT_MESSAGE_FROM_SYSTEM | win::FORMAT_MESSAGE_IGNORE_INSERTS,
            std::ptr::null(),
            status,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        )
    };
    let text = String::from_utf16_lossy(&buf[..(n as usize).min(buf.len())]);
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.strip_suffix('.').unwrap_or(&text).to_string()
}

#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An NCrypt handle, freed when it drops.
#[cfg(windows)]
struct Handle(win::NCRYPT_HANDLE);

#[cfg(windows)]
impl Drop for Handle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: a handle NCrypt gave this process, freed once, here.
            unsafe { win::NCryptFreeObject(self.0) };
        }
    }
}

/// NCrypt (ncrypt.h), TBS (tbs.h) and FormatMessageW, as Windows declares them.
#[cfg(windows)]
#[allow(non_snake_case, non_camel_case_types, clippy::upper_case_acronyms)]
mod win {
    use core::ffi::c_void;

    /// NCRYPT_HANDLE, NCRYPT_PROV_HANDLE and NCRYPT_KEY_HANDLE: a ULONG_PTR.
    pub type NCRYPT_HANDLE = usize;
    pub type SECURITY_STATUS = i32;

    pub const NCRYPT_SILENT_FLAG: u32 = 0x0000_0040;
    pub const NCRYPT_OVERWRITE_KEY_FLAG: u32 = 0x0000_0080;
    pub const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x0000_0200;
    pub const FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x0000_1000;

    #[repr(C)]
    #[derive(Default)]
    pub struct TPM_DEVICE_INFO {
        pub structVersion: u32,
        pub tpmVersion: u32,
        pub tpmInterfaceType: u32,
        pub tpmImpRevision: u32,
    }

    #[link(name = "ncrypt")]
    extern "system" {
        pub fn NCryptOpenStorageProvider(phProvider: *mut NCRYPT_HANDLE, pszProviderName: *const u16, dwFlags: u32) -> SECURITY_STATUS;
        pub fn NCryptOpenKey(hProvider: NCRYPT_HANDLE, phKey: *mut NCRYPT_HANDLE, pszKeyName: *const u16, dwLegacyKeySpec: u32, dwFlags: u32) -> SECURITY_STATUS;
        pub fn NCryptCreatePersistedKey(
            hProvider: NCRYPT_HANDLE,
            phKey: *mut NCRYPT_HANDLE,
            pszAlgId: *const u16,
            pszKeyName: *const u16,
            dwLegacyKeySpec: u32,
            dwFlags: u32,
        ) -> SECURITY_STATUS;
        pub fn NCryptSetProperty(hObject: NCRYPT_HANDLE, pszProperty: *const u16, pbInput: *const u8, cbInput: u32, dwFlags: u32) -> SECURITY_STATUS;
        #[cfg(test)]
        pub fn NCryptGetProperty(
            hObject: NCRYPT_HANDLE,
            pszProperty: *const u16,
            pbOutput: *mut u8,
            cbOutput: u32,
            pcbResult: *mut u32,
            dwFlags: u32,
        ) -> SECURITY_STATUS;
        pub fn NCryptFinalizeKey(hKey: NCRYPT_HANDLE, dwFlags: u32) -> SECURITY_STATUS;
        pub fn NCryptExportKey(
            hKey: NCRYPT_HANDLE,
            hExportKey: NCRYPT_HANDLE,
            pszBlobType: *const u16,
            pParameterList: *const c_void,
            pbOutput: *mut u8,
            cbOutput: u32,
            pcbResult: *mut u32,
            dwFlags: u32,
        ) -> SECURITY_STATUS;
        pub fn NCryptSignHash(
            hKey: NCRYPT_HANDLE,
            pPaddingInfo: *const c_void,
            pbHashValue: *const u8,
            cbHashValue: u32,
            pbSignature: *mut u8,
            cbSignature: u32,
            pcbResult: *mut u32,
            dwFlags: u32,
        ) -> SECURITY_STATUS;
        pub fn NCryptDeleteKey(hKey: NCRYPT_HANDLE, dwFlags: u32) -> SECURITY_STATUS;
        pub fn NCryptFreeObject(hObject: NCRYPT_HANDLE) -> SECURITY_STATUS;
    }

    #[link(name = "tbs")]
    extern "system" {
        pub fn Tbsi_GetDeviceInfo(Size: u32, Info: *mut c_void) -> u32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn FormatMessageW(
            dwFlags: u32,
            lpSource: *const c_void,
            dwMessageId: u32,
            dwLanguageId: u32,
            lpBuffer: *mut u16,
            nSize: u32,
            Arguments: *const c_void,
        ) -> u32;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    // RFC 6979, A.2.5: the P-256 key, and its deterministic SHA-256
    // signatures of "sample" and "test", as r and s and DER-encoded. The
    // SubjectPublicKeyInfo is OpenSSL's for the same key.
    const KEY_X: &str = "60fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb6";
    const KEY_Y: &str = "7903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    const SPKI: &str = "3059301306072a8648ce3d020106082a8648ce3d0301070342000460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    const SAMPLE_R: &str = "efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716";
    const SAMPLE_S: &str = "f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8";
    const SAMPLE_DER: &str = "3046022100efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716022100f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8";
    const TEST_R: &str = "f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d38367";
    const TEST_S: &str = "019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083";
    const TEST_DER: &str = "3045022100f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d383670220019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083";

    /// A BCRYPT_ECCKEY_BLOB as NCrypt exports one.
    fn blob(magic: u32, length: u32, coordinates: &[u8]) -> Vec<u8> {
        let mut blob = magic.to_le_bytes().to_vec();
        blob.extend_from_slice(&length.to_le_bytes());
        blob.extend_from_slice(coordinates);
        blob
    }

    #[test]
    fn ncrypts_r_and_s_become_the_der_signatures_of_rfc_6979() {
        let sample = der_signature(&unhex(&format!("{}{}", SAMPLE_R, SAMPLE_S))).unwrap();
        assert_eq!(sample, unhex(SAMPLE_DER));
        let test = der_signature(&unhex(&format!("{}{}", TEST_R, TEST_S))).unwrap();
        assert_eq!(test, unhex(TEST_DER));
        let spki = unhex(SPKI);
        assert!(signature_checks_out(&spki, b"sample", &sample));
        assert!(signature_checks_out(&spki, b"test", &test));
        assert!(!signature_checks_out(&spki, b"test", &sample));
        assert!(!signature_checks_out(&spki, b"sample!", &sample));
    }

    #[test]
    fn an_integer_loses_its_leading_zeros_and_stays_positive() {
        let mut fixed = [0u8; 64];
        // r = 1, then s = 0x80 followed by 31 zero bytes.
        fixed[31] = 0x01;
        fixed[32] = 0x80;
        let mut want = vec![0x30, 0x26, 0x02, 0x01, 0x01, 0x02, 0x21, 0x00, 0x80];
        want.extend_from_slice(&[0u8; 31]);
        assert_eq!(der_signature(&fixed).unwrap(), want);

        // r starts 00 80 (one zero dropped, one put back), s starts 00 00 7f.
        let mut fixed = [0x11u8; 64];
        fixed[0] = 0x00;
        fixed[1] = 0x80;
        fixed[32] = 0x00;
        fixed[33] = 0x00;
        fixed[34] = 0x7f;
        let der = der_signature(&fixed).unwrap();
        let mut want = vec![0x30, 0x42, 0x02, 0x20, 0x00, 0x80];
        want.extend_from_slice(&[0x11u8; 30]);
        want.extend_from_slice(&[0x02, 0x1e, 0x7f]);
        want.extend_from_slice(&[0x11u8; 29]);
        assert_eq!(der, want);
    }

    #[test]
    fn a_signature_of_another_length_or_with_a_zero_half_is_refused() {
        let good = unhex(&format!("{}{}", SAMPLE_R, SAMPLE_S));
        assert!(der_signature(&good[..63]).is_err());
        assert!(der_signature(&[&good[..], &[0u8][..]].concat()).is_err());
        assert!(der_signature(&[]).is_err());
        let mut zero_r = good.clone();
        zero_r[..32].fill(0);
        assert!(der_signature(&zero_r).is_err());
        let mut zero_s = good.clone();
        zero_s[32..].fill(0);
        assert!(der_signature(&zero_s).is_err());
    }

    #[test]
    fn signatures_in_ncrypts_form_check_out_once_encoded() {
        // ring signs in the form NCrypt answers in: r and s, 32 bytes each.
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let point = pair.public_key().as_ref();
        assert_eq!((point.len(), point[0]), (65, 0x04));
        let spki = spki_from_ecc_public_blob(&blob(ECDSA_PUBLIC_P256_MAGIC, 32, &point[1..])).unwrap();
        let (mut padded, mut shortened) = (0, 0);
        for i in 0..2000u32 {
            let message = i.to_le_bytes();
            let fixed = pair.sign(&rng, &message).unwrap();
            let fixed = fixed.as_ref();
            padded += usize::from(fixed[0] & 0x80 != 0) + usize::from(fixed[32] & 0x80 != 0);
            shortened += usize::from(fixed[0] == 0) + usize::from(fixed[32] == 0);
            let der = der_signature(fixed).unwrap();
            assert!(signature_checks_out(&spki, &message, &der), "signature {} does not check out", i);
            assert!(!signature_checks_out(&spki, &(i + 1).to_le_bytes(), &der));
        }
        // Both edges came up: a half with its top bit set, which gains a zero
        // byte in front, and a half that starts with a zero byte, which loses it.
        assert!(padded > 0 && shortened > 0, "{} padded, {} shortened", padded, shortened);
    }

    #[test]
    fn the_public_blob_becomes_the_subject_public_key_info_openssl_writes() {
        let coordinates = unhex(&format!("{}{}", KEY_X, KEY_Y));
        assert_eq!(spki_from_ecc_public_blob(&blob(ECDSA_PUBLIC_P256_MAGIC, 32, &coordinates)).unwrap(), unhex(SPKI));
        assert_eq!(spki_from_ecc_public_blob(&blob(ECDSA_PUBLIC_GENERIC_MAGIC, 32, &coordinates)).unwrap(), unhex(SPKI));
    }

    #[test]
    fn a_public_blob_of_another_kind_of_key_is_refused() {
        let coordinates = unhex(&format!("{}{}", KEY_X, KEY_Y));
        // A P-384 key ("ECS3"), a P-256 private blob ("ECS2"), an RSA key ("RSA1").
        assert!(spki_from_ecc_public_blob(&blob(0x3353_4345, 48, &[1u8; 96])).is_err());
        assert!(spki_from_ecc_public_blob(&blob(0x3253_4345, 32, &coordinates)).is_err());
        assert!(spki_from_ecc_public_blob(&blob(0x3141_5352, 32, &coordinates)).is_err());
        // The right magic with the wrong sizes.
        assert!(spki_from_ecc_public_blob(&blob(ECDSA_PUBLIC_P256_MAGIC, 48, &coordinates)).is_err());
        assert!(spki_from_ecc_public_blob(&blob(ECDSA_PUBLIC_P256_MAGIC, 32, &coordinates[..63])).is_err());
        assert!(spki_from_ecc_public_blob(&blob(ECDSA_PUBLIC_P256_MAGIC, 32, &[&coordinates[..], &[0u8][..]].concat())).is_err());
        assert!(spki_from_ecc_public_blob(&[0x45, 0x43, 0x53, 0x31, 0x20]).is_err());
        assert!(spki_from_ecc_public_blob(&[]).is_err());
    }

    #[test]
    fn a_laptop_without_a_tpm_hears_why_in_plain_words() {
        let windows = "A compatible Trusted Platform Module (TPM) Security Device cannot be found on this computer";
        let why = plain_reason("reach this laptop's TPM 2.0 chip", TBS_E_TPM_NOT_FOUND, windows);
        assert!(why.starts_with("this laptop has no TPM 2.0 chip hx can use"), "{}", why);
        assert!(why.ends_with(&format!("Windows says: {} (0x8028400F)", windows)), "{}", why);
        assert!(plain_reason("make the key for code", NTE_DEVICE_NOT_FOUND, "").starts_with("this laptop has no TPM 2.0 chip hx can use"));
        assert!(plain_reason("sign with the key for code", NTE_SILENT_CONTEXT, "").contains("with no prompt"));
        assert!(plain_reason("open the key for code", TBS_E_SERVICE_DISABLED, "").starts_with("Windows' TPM Base Services is not running"));
        // A failure hx has no words of its own for still says what hx was doing, and Windows' code.
        assert_eq!(plain_reason("sign with the key for code", 0x8009_0020, ""), "hx could not sign with the key for code. Windows says: 0x80090020");
        assert_eq!(no_key_yet(), "this laptop has no key for code yet: `hx git setup` makes one in its TPM 2.0 chip");
        assert!(unusable("hx could not sign with it").ends_with("`hx git setup` makes a new one"));
    }

    #[test]
    fn a_missing_key_a_missing_chip_and_a_key_the_tpm_cannot_use_are_told_apart() {
        for status in [NTE_BAD_KEYSET, NTE_NO_KEY, NTE_NOT_FOUND, HRESULT_FILE_NOT_FOUND, HRESULT_PATH_NOT_FOUND] {
            assert!(missing(status) && !no_chip(status) && !outside_the_key(status), "0x{:08X}", status);
        }
        for status in [TBS_E_TPM_NOT_FOUND, NTE_DEVICE_NOT_FOUND] {
            assert!(no_chip(status) && outside_the_key(status) && !missing(status), "0x{:08X}", status);
        }
        for status in [TBS_E_SERVICE_NOT_RUNNING, NTE_DEVICE_NOT_READY, NTE_SILENT_CONTEXT, NTE_TEMPORARY_PROFILE, E_ACCESSDENIED] {
            assert!(outside_the_key(status) && !no_chip(status) && !missing(status), "0x{:08X}", status);
        }
        // A failure about the key itself, as after the TPM was cleared: the key is made anew.
        for status in [0x8009_0003, 0x8028_0040, 0x8029_0402] {
            assert!(!outside_the_key(status) && !missing(status), "0x{:08X}", status);
        }
    }
}

/// The NCrypt calls themselves, on this Windows: against the software key
/// service every Windows has, and against the TPM when this machine has one.
/// Every key a test makes has a name of its own, and is deleted when the test
/// ends; the key of the person at the laptop is never touched.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::time::Instant;

    const SOFTWARE_PROVIDER: &str = "Microsoft Software Key Storage Provider";

    /// A key name no person and no other test uses, its key deleted when it drops.
    struct TestName {
        provider: &'static str,
        name: String,
    }

    impl TestName {
        fn new(provider: &'static str) -> TestName {
            let name = format!("hx key for code test {} {}", std::process::id(), crate::crypto::hex(&crate::crypto::random_bytes(8)));
            TestName { provider, name }
        }
    }

    impl Drop for TestName {
        fn drop(&mut self) {
            let _ = delete_in(self.provider, &self.name);
        }
    }

    fn export_policy(key: &TpmKey) -> Option<u32> {
        let property = wide("Export Policy");
        let mut policy: u32 = 0;
        let mut written: u32 = 0;
        // SAFETY: NCrypt writes at most 4 bytes into `policy`.
        let status = unsafe { win::NCryptGetProperty(key.key.0, property.as_ptr(), &mut policy as *mut u32 as *mut u8, 4, &mut written, 0) };
        (status == 0).then_some(policy)
    }

    /// Everything the key for code does, on one provider: no key, then a key
    /// made, read, kept from export, signing; opened again as the next git
    /// command opens it; deleted. How long a make and a signature took.
    fn every_step(provider: &'static str) -> (u128, u128) {
        let test = TestName::new(provider);
        assert_eq!(open_in(provider, &test.name, false).err(), Some(no_key_yet()));

        let started = Instant::now();
        let key = open_in(provider, &test.name, true).expect("a key is made");
        let make_ms = started.elapsed().as_millis();
        assert_eq!(key.chip(), "tpm2");
        let public = key.public_key_der().unwrap();
        assert_eq!(public.len(), 91);
        assert_eq!(&public[..26], &P256_SPKI_PREFIX[..]);
        // The generic public blob, which hx falls back on, says the same. The
        // software key service exports it; a TPM's provider need not.
        match export_key(&key.key, "PUBLICBLOB") {
            Ok(blob) => assert_eq!(spki_from_ecc_public_blob(&blob).unwrap(), public),
            Err(status) => assert_ne!(provider, SOFTWARE_PROVIDER, "PUBLICBLOB: 0x{:08X}", status),
        }

        // Not exportable: the private key never comes out.
        if let Some(policy) = export_policy(&key) {
            assert_eq!(policy, 0, "export policy 0x{:x}", policy);
        }
        assert!(export_key(&key.key, "ECCPRIVATEBLOB").is_err(), "the private key was exported");

        let started = Instant::now();
        for i in 0..8 {
            let message = format!("{{\"nonce\":{}}}", i);
            let signature = key.sign(message.as_bytes()).unwrap();
            assert_eq!(signature[0], 0x30, "a DER SEQUENCE");
            assert!(signature_checks_out(&public, message.as_bytes(), &signature));
            assert!(!signature_checks_out(&public, b"another body", &signature));
        }
        let sign_ms = started.elapsed().as_millis() / 8;
        drop(key);

        // Opened again, as the next git command opens it: the same key.
        let again = open_in(provider, &test.name, false).expect("the key opens again");
        assert_eq!(again.public_key_der().unwrap(), public);
        let signature = again.sign(b"again").unwrap();
        assert!(signature_checks_out(&public, b"again", &signature));
        drop(again);
        // Asked to make a key while there is one: the same key.
        let kept = open_in(provider, &test.name, true).unwrap();
        assert_eq!(kept.public_key_der().unwrap(), public);
        drop(kept);

        delete_in(provider, &test.name).unwrap();
        assert_eq!(open_in(provider, &test.name, false).err(), Some(no_key_yet()));
        delete_in(provider, &test.name).unwrap();
        (make_ms, sign_ms)
    }

    #[test]
    fn every_ncrypt_call_works_on_the_software_key_service() {
        let (make_ms, sign_ms) = every_step(SOFTWARE_PROVIDER);
        println!("software key service: made a key in {} ms, signed in {} ms", make_ms, sign_ms);
    }

    #[test]
    fn a_key_by_that_name_that_is_not_p256_is_refused_then_replaced() {
        let test = TestName::new(SOFTWARE_PROVIDER);
        {
            // A P-384 key under the name, as another program could have left there.
            let provider = open_provider(SOFTWARE_PROVIDER).unwrap();
            let (name, algorithm) = (wide(&test.name), wide("ECDSA_P384"));
            let mut raw: win::NCRYPT_HANDLE = 0;
            // SAFETY: as in make_key.
            let status = unsafe { win::NCryptCreatePersistedKey(provider.0, &mut raw, algorithm.as_ptr(), name.as_ptr(), 0, 0) };
            assert_eq!(status, 0);
            let other = Handle(raw);
            // SAFETY: finalizes the key made just above.
            assert_eq!(unsafe { win::NCryptFinalizeKey(other.0, win::NCRYPT_SILENT_FLAG) }, 0);
        }
        let refused = open_in(SOFTWARE_PROVIDER, &test.name, false).err().expect("a P-384 key is refused");
        assert!(refused.contains("not a P-256 ECDSA key") && refused.ends_with("`hx git setup` makes a new one"), "{}", refused);

        let key = open_in(SOFTWARE_PROVIDER, &test.name, true).expect("a P-256 key replaces it");
        let public = key.public_key_der().unwrap();
        let signature = key.sign(b"replaced").unwrap();
        assert!(signature_checks_out(&public, b"replaced", &signature));
        drop(key);
        assert_eq!(open_in(SOFTWARE_PROVIDER, &test.name, false).unwrap().public_key_der().unwrap(), public);
    }

    #[test]
    fn a_key_another_hx_made_a_moment_before_is_opened_not_replaced() {
        let test = TestName::new(SOFTWARE_PROVIDER);
        let first = open_in(SOFTWARE_PROVIDER, &test.name, true).unwrap();
        // As if this hx had looked just before the other made it: its make finds the key there.
        let provider = open_provider(SOFTWARE_PROVIDER).unwrap();
        let key = make_key(&provider, &test.name, false).unwrap();
        assert_eq!(public_key(&key).unwrap(), first.public_key_der().unwrap());
    }

    #[test]
    fn tpm_a_real_key_when_this_machine_has_a_tpm_2_chip() {
        match tpm_2() {
            Err(why) => println!("TPM: none hx can use here, so no real key was made. {}", why),
            Ok(()) => {
                let (make_ms, sign_ms) = every_step(PLATFORM_PROVIDER);
                println!(
                    "TPM: made a key in this machine's TPM 2.0 chip in {} ms, signed with it in {} ms each, opened it again and deleted it",
                    make_ms, sign_ms
                );
            }
        }
    }

    #[test]
    fn tpm_a_machine_without_one_hears_why() {
        match tpm_version() {
            Err(status) if no_chip(status) => {
                let why = open(false).err().expect("no key without a TPM");
                assert!(why.starts_with("this laptop has no TPM 2.0 chip hx can use"), "{}", why);
                assert_eq!(open(true).err(), Some(why.clone()));
                // No chip, so no key to delete.
                assert_eq!(delete(), Ok(()));
                println!("TPM: none here. open answers: {}", why);
            }
            Err(status) => println!("TPM: TBS answers 0x{:08X} here: {}", status, reason("reach this laptop's TPM 2.0 chip", status)),
            Ok(version) => println!("TPM: this machine has one, of version {}; what a laptop without one hears is checked where there is none", version),
        }
    }
}
