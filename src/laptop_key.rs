//! The laptop's key for code: a P-256 key whose private half never leaves the
//! laptop's chip, the Secure Enclave on a Mac and the TPM 2.0 chip on Windows
//! and Linux. hx signs its requests for a git password with it, so a copy of
//! hx's files opens nothing on another machine.
//!
//! This file holds the trait and picks the platform's file:
//! `laptop_key_macos.rs`, `laptop_key_windows.rs` and `laptop_key_linux.rs`,
//! each with `pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String>`
//! and `pub fn delete() -> Result<(), String>`. A software key exists only in
//! tests, never in a build people install.

/// A laptop's key for code: a P-256 key whose private half never leaves the laptop's chip.
// `hx git setup` and `hx git-credential` call it.
#[allow(dead_code)]
pub trait LaptopKey {
    /// "secure-enclave" or "tpm2".
    fn chip(&self) -> &'static str;
    /// The public key, as an X.509 SubjectPublicKeyInfo in DER.
    fn public_key_der(&self) -> Result<Vec<u8>, String>;
    /// An ECDSA P-256 signature over SHA-256 of `message`, DER-encoded.
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String>;
}

/// This laptop's key for code, made on first use when `create` is true.
/// Err says why when the laptop has no chip hx can use.
// `hx git setup` and `hx git-credential` call it.
#[allow(dead_code)]
pub fn open_laptop_key(create: bool) -> Result<Box<dyn LaptopKey>, String> {
    #[cfg(target_os = "macos")]
    return crate::laptop_key_macos::open(create);
    #[cfg(windows)]
    return crate::laptop_key_windows::open(create);
    #[cfg(target_os = "linux")]
    return crate::laptop_key_linux::open(create);
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = create;
        Err("this laptop has no chip hx can use".to_string())
    }
}

/// Deletes this laptop's key for code from its chip; Ok when there is none.
// `hx git setup --remove` calls it.
#[allow(dead_code)]
pub fn delete_laptop_key() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return crate::laptop_key_macos::delete();
    #[cfg(windows)]
    return crate::laptop_key_windows::delete();
    #[cfg(target_os = "linux")]
    return crate::laptop_key_linux::delete();
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    Ok(())
}
