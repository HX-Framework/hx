//! The laptop's key for code (Work Locally): a P-256 key made inside the
//! laptop's chip, which signs hx's requests for a git password and never
//! leaves the chip, so a copy of hx's files opens nothing on another machine.
//!
//! This file holds the trait and picks the platform's file:
//! `laptop_key_macos.rs` (the Secure Enclave), `laptop_key_windows.rs` and
//! `laptop_key_linux.rs` (the TPM 2.0 chip). Each has
//! `pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String>` and
//! `pub fn delete() -> Result<(), String>`, which answers Ok when there is no key.
//! It also holds what the chips share: a public key's SubjectPublicKeyInfo,
//! the check of a signature, and `hx doctor laptop-key`.
//!
//! A software key exists only under `#[cfg(test)]` (`test_key`), never in a
//! build people install.

use std::time::Instant;

use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};

use crate::logger::say;

/// A laptop's key for code: a P-256 key whose private half never leaves the laptop's chip.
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
        Err("this laptop has no chip hx can use yet".to_string())
    }
}

/// Deletes this laptop's key for code from its chip; Ok when there is none.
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

/// The DER of a P-256 SubjectPublicKeyInfo up to its point: the
/// id-ecPublicKey and prime256v1 identifiers, then the bit string's header.
pub const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03,
    0x42, 0x00,
];

/// A P-256 public key's SubjectPublicKeyInfo in DER, from its uncompressed
/// point: 0x04, then X and Y, 32 bytes each (X9.63, as the chips give it).
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
pub fn p256_spki_der(point: &[u8]) -> Result<Vec<u8>, String> {
    if point.len() != 65 || point[0] != 0x04 {
        return Err(format!("the chip gave no uncompressed P-256 public key ({} bytes)", point.len()));
    }
    let mut der = Vec::with_capacity(P256_SPKI_PREFIX.len() + point.len());
    der.extend_from_slice(&P256_SPKI_PREFIX);
    der.extend_from_slice(point);
    Ok(der)
}

/// The uncompressed point of a P-256 SubjectPublicKeyInfo.
fn p256_point(public_key_der: &[u8]) -> Result<&[u8], String> {
    match public_key_der.strip_prefix(&P256_SPKI_PREFIX[..]) {
        Some(point) if point.len() == 65 && point[0] == 0x04 => Ok(point),
        _ => Err("the public key is not a P-256 SubjectPublicKeyInfo".to_string()),
    }
}

/// Checks a laptop key's signature as let.ai checks it: ECDSA P-256 over
/// SHA-256 of `message`, DER-encoded, against the SubjectPublicKeyInfo.
pub fn verify_signature(public_key_der: &[u8], message: &[u8], signature_der: &[u8]) -> Result<(), String> {
    let point = p256_point(public_key_der)?;
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point)
        .verify(message, signature_der)
        .map_err(|_| "the signature does not check out against the public key".to_string())
}

/// Where a chip keeps the key, in words.
fn chip_place(chip: &str) -> &'static str {
    match chip {
        "secure-enclave" => "this Mac's Secure Enclave",
        "tpm2" => "this laptop's TPM 2.0 chip",
        _ => "this laptop's chip",
    }
}

/// `SHA256:` and the base64 of SHA-256 over the public key's DER: enough to
/// tell one key from another, as `ssh-keygen -l` prints a key.
fn fingerprint(public_key_der: &[u8]) -> String {
    let b64 = crate::crypto::base64(&crate::crypto::sha256(public_key_der));
    format!("SHA256:{}", b64.trim_end_matches('='))
}

/// Signs a fresh test message and checks the signature; how long both took.
fn sign_and_check(key: &dyn LaptopKey, public_key_der: &[u8]) -> Result<u128, String> {
    // Nothing let.ai reads starts this way: a request it checks is JSON.
    let mut message = b"hx laptop key check ".to_vec();
    message.extend_from_slice(crate::crypto::base64url(&crate::crypto::random_bytes(32)).as_bytes());
    let started = Instant::now();
    let signature = key.sign(&message)?;
    verify_signature(public_key_der, &message, &signature)?;
    Ok(started.elapsed().as_millis())
}

/// `hx doctor laptop-key`: opens this laptop's key for code, making it when
/// there is none, signs a test message and checks the signature; then opens
/// the key again from scratch, as the next git command will, and signs again.
/// It tells let.ai nothing: `hx git setup` does that.
pub fn cmd_doctor_laptop_key() -> Result<i32, String> {
    let (key, made) = match open_laptop_key(false) {
        Ok(key) => (key, false),
        Err(first) => match open_laptop_key(true) {
            Ok(key) => (key, true),
            Err(why) => {
                say(&format!("The key for code:  none: {}", if why == first { why } else { format!("{} ({})", why, first) }));
                return Ok(1);
            }
        },
    };
    let place = chip_place(key.chip());
    say(&format!("The key for code:  in {}, {}", place, if made { "made just now" } else { "made earlier" }));
    let public = key.public_key_der()?;
    say(&format!("Public key:        {}", fingerprint(&public)));
    let ms = sign_and_check(key.as_ref(), &public)?;
    say(&format!("Signature:         made and checked, {} ms, no prompt", ms));
    drop(key);
    let again = open_laptop_key(false)?;
    if again.public_key_der()? != public {
        return Err("opened again, the key for code was another key".to_string());
    }
    let ms = sign_and_check(again.as_ref(), &public)?;
    say(&format!("Opened again:      the same key, signed and checked, {} ms", ms));
    Ok(0)
}

/// A software P-256 key that stands in for the chip in tests.
#[cfg(test)]
pub mod test_key {
    use super::{LaptopKey, P256_SPKI_PREFIX};
    use ring::rand::SystemRandom;
    use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

    pub struct TestKey {
        pair: EcdsaKeyPair,
        pkcs8: Vec<u8>,
    }

    impl TestKey {
        pub fn generate() -> TestKey {
            let rng = SystemRandom::new();
            let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("a P-256 key");
            TestKey::from_pkcs8(doc.as_ref())
        }

        pub fn from_pkcs8(pkcs8: &[u8]) -> TestKey {
            let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &SystemRandom::new()).expect("a P-256 key in PKCS#8");
            TestKey { pair, pkcs8: pkcs8.to_vec() }
        }

        /// The key as PKCS#8, to hand the same key to another process of the test.
        pub fn pkcs8(&self) -> &[u8] {
            &self.pkcs8
        }

        /// The public key as an uncompressed point, as a verifier takes it.
        pub fn public_point(&self) -> Vec<u8> {
            self.pair.public_key().as_ref().to_vec()
        }
    }

    impl LaptopKey for TestKey {
        fn chip(&self) -> &'static str {
            "tpm2"
        }

        fn public_key_der(&self) -> Result<Vec<u8>, String> {
            let mut der = P256_SPKI_PREFIX.to_vec();
            der.extend_from_slice(self.pair.public_key().as_ref());
            Ok(der)
        }

        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, String> {
            self.pair.sign(&SystemRandom::new(), message).map(|s| s.as_ref().to_vec()).map_err(|_| "the test key could not sign".to_string())
        }
    }

    /// Whether `signature` is the key's signature over SHA-256 of `message`.
    pub fn verifies(point: &[u8], message: &[u8], signature: &[u8]) -> bool {
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_ASN1, point).verify(message, signature).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::test_key::{verifies, TestKey};
    use super::*;

    #[test]
    fn the_test_key_signs_sha256_of_the_message_in_der() {
        let key = TestKey::generate();
        let sig = key.sign(b"{\"a\":1}").unwrap();
        // A DER ECDSA signature: a SEQUENCE of two INTEGERs.
        assert_eq!(sig[0], 0x30);
        assert!(verifies(&key.public_point(), b"{\"a\":1}", &sig));
        assert!(!verifies(&key.public_point(), b"{\"a\":2}", &sig));
    }

    #[test]
    fn the_test_keys_public_half_is_a_p256_subject_public_key_info() {
        let key = TestKey::generate();
        let der = key.public_key_der().unwrap();
        assert_eq!(der.len(), 91);
        assert_eq!(&der[..26], &P256_SPKI_PREFIX);
        assert_eq!(&der[26..], key.public_point().as_slice());
        assert_eq!(der[26], 0x04, "an uncompressed point");
    }

    #[test]
    fn the_same_key_comes_back_from_its_pkcs8() {
        let key = TestKey::generate();
        let again = TestKey::from_pkcs8(key.pkcs8());
        assert_eq!(key.public_point(), again.public_point());
        let sig = again.sign(b"x").unwrap();
        assert!(verifies(&key.public_point(), b"x", &sig));
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    // RFC 6979, A.2.5: the P-256 key, and its deterministic signatures with
    // SHA-256. The SubjectPublicKeyInfo is OpenSSL's for the same key.
    const RFC6979_POINT: &str = "0460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    const RFC6979_SPKI: &str = "3059301306072a8648ce3d020106082a8648ce3d0301070342000460fed4ba255a9d31c961eb74c6356d68c049b8923b61fa6ce669622e60f29fb67903fe1008b8bc99a41ae9e95628bc64f2f1b20c2d7e9f5177a3c294d4462299";
    const RFC6979_SAMPLE_SIG: &str = "3046022100efd48b2aacb6a8fd1140dd9cd45e81d69d2c877b56aaf991c34d0ea84eaf3716022100f7cb1c942d657c41d436c7a1b6e29f65f3e900dbb9aff4064dc4ab2f843acda8";
    const RFC6979_TEST_SIG: &str = "3045022100f1abb023518351cd71d881567b1ea663ed3efcf6c5132b354f28d3b0b7d383670220019f4113742a2b14bd25926b49c649155f267e60d3814b4c0cc84250e46f0083";

    #[test]
    fn the_public_key_is_the_subject_public_key_info_openssl_writes() {
        assert_eq!(p256_spki_der(&unhex(RFC6979_POINT)).unwrap(), unhex(RFC6979_SPKI));
        assert_eq!(p256_point(&unhex(RFC6979_SPKI)).unwrap(), &unhex(RFC6979_POINT)[..]);
    }

    #[test]
    fn only_an_uncompressed_p256_point_makes_a_public_key() {
        let point = unhex(RFC6979_POINT);
        assert!(p256_spki_der(&point[..64]).is_err());
        assert!(p256_spki_der(&[&point[..], &[0u8][..]].concat()).is_err());
        let mut compressed = point[..33].to_vec();
        compressed[0] = 0x02;
        assert!(p256_spki_der(&compressed).is_err());
        let mut wrong_tag = point.clone();
        wrong_tag[0] = 0x05;
        assert!(p256_spki_der(&wrong_tag).is_err());
        assert!(p256_point(&unhex(RFC6979_SPKI)[1..]).is_err());
    }

    #[test]
    fn the_verifier_takes_the_rfc6979_signatures_and_nothing_else() {
        let spki = unhex(RFC6979_SPKI);
        verify_signature(&spki, b"sample", &unhex(RFC6979_SAMPLE_SIG)).unwrap();
        verify_signature(&spki, b"test", &unhex(RFC6979_TEST_SIG)).unwrap();
        assert!(verify_signature(&spki, b"test", &unhex(RFC6979_SAMPLE_SIG)).is_err());
        assert!(verify_signature(&spki, b"sample!", &unhex(RFC6979_SAMPLE_SIG)).is_err());
        let mut flipped = unhex(RFC6979_SAMPLE_SIG);
        flipped[40] ^= 1;
        assert!(verify_signature(&spki, b"sample", &flipped).is_err());
        let other = TestKey::generate().public_key_der().unwrap();
        assert!(verify_signature(&other, b"sample", &unhex(RFC6979_SAMPLE_SIG)).is_err());
    }

    #[test]
    fn the_verifier_takes_what_a_key_signs() {
        let key = TestKey::generate();
        let public = key.public_key_der().unwrap();
        assert_eq!(p256_spki_der(&key.public_point()).unwrap(), public);
        let signature = key.sign(b"a body").unwrap();
        verify_signature(&public, b"a body", &signature).unwrap();
        assert!(verify_signature(&public, b"another body", &signature).is_err());
        assert!(sign_and_check(&key, &public).is_ok());
    }

    #[test]
    fn a_fingerprint_names_the_key() {
        let spki = unhex(RFC6979_SPKI);
        let printed = fingerprint(&spki);
        assert!(printed.starts_with("SHA256:"));
        assert!(!printed.ends_with('='));
        assert_eq!(printed, fingerprint(&spki));
        assert_ne!(printed, fingerprint(&TestKey::generate().public_key_der().unwrap()));
    }
}
