//! What a laptop says about itself for Work Locally: its name, its system,
//! and whether its disk is encrypted. hx sends these with its key at
//! `hx git setup` and with each request for a git password; let.ai decides
//! from them whether the laptop may hold a customer's code.
//!
//! A stand-in until the laptop checks are built: it names the system and
//! answers `disk_encrypted: None`, which let.ai refuses, so nothing opens
//! before the real checks land.

use crate::json::{obj, Json};

pub struct LaptopFacts {
    pub name: String,
    pub os: &'static str, // "macos" | "windows" | "linux"
    pub version: String,
    pub build: Option<String>,
    pub edition: Option<String>, // Windows only: "Home" | "Pro" | "Enterprise" | "Education"
    pub distro: Option<String>,
    pub distro_version: Option<String>,
    pub disk_encrypted: Option<bool>, // None: hx cannot tell
    pub encryption: Option<String>,   // "FileVault" | "BitLocker" | "LUKS"
}

fn this_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

pub fn read_laptop_facts() -> LaptopFacts {
    LaptopFacts {
        name: crate::connect::os_hostname(),
        os: this_os(),
        version: String::new(),
        build: None,
        edition: None,
        distro: None,
        distro_version: None,
        disk_encrypted: None,
        encryption: None,
    }
}

impl LaptopFacts {
    /// The JSON let.ai reads:
    /// `{ "name", "os", "version", "build", "edition", "distro", "distroVersion", "diskEncrypted", "encryption" }`.
    pub fn to_json(&self) -> String {
        obj(vec![
            ("name", Json::str(&self.name)),
            ("os", Json::str(self.os)),
            ("version", Json::str(&self.version)),
            ("build", Json::opt_str(self.build.as_deref())),
            ("edition", Json::opt_str(self.edition.as_deref())),
            ("distro", Json::opt_str(self.distro.as_deref())),
            ("distroVersion", Json::opt_str(self.distro_version.as_deref())),
            ("diskEncrypted", self.disk_encrypted.map(Json::Bool).unwrap_or(Json::Null)),
            ("encryption", Json::opt_str(self.encryption.as_deref())),
        ])
        .stringify()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_facts_are_the_json_let_ai_reads() {
        let facts = LaptopFacts {
            name: "Ada's MacBook Pro".to_string(),
            os: "macos",
            version: "15.2".to_string(),
            build: Some("24C101".to_string()),
            edition: None,
            distro: None,
            distro_version: None,
            disk_encrypted: Some(true),
            encryption: Some("FileVault".to_string()),
        };
        assert_eq!(
            facts.to_json(),
            "{\"name\":\"Ada's MacBook Pro\",\"os\":\"macos\",\"version\":\"15.2\",\"build\":\"24C101\",\"edition\":null,\"distro\":null,\"distroVersion\":null,\"diskEncrypted\":true,\"encryption\":\"FileVault\"}"
        );
    }

    #[test]
    fn the_stand_in_cannot_tell_whether_the_disk_is_encrypted() {
        let facts = read_laptop_facts();
        assert_eq!(facts.disk_encrypted, None);
        assert!(facts.to_json().contains("\"diskEncrypted\":null"));
    }
}
