//! The laptop's key for code (Work Locally): a P-256 key made inside the
//! laptop's chip, which signs hx's requests for a git password and never
//! leaves the chip, so a copy of hx's files opens nothing on another machine.
//!
//! This file holds the trait and picks the platform's file:
//! `laptop_key_macos.rs` (the Secure Enclave), `laptop_key_windows.rs` and
//! `laptop_key_linux.rs` (the TPM 2.0 chip). Each has
//! `pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String>` and
//! `pub fn delete() -> Result<(), String>`, which answers Ok when there is no key.
//!
//! A software key exists only under `#[cfg(test)]` (`test_key`), never in a
//! build people install.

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
        Err("this laptop has no chip hx can use".to_string())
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
#[cfg(test)]
pub const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03,
    0x42, 0x00,
];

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
}
