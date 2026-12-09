//! The laptop's key for code in a Windows laptop's TPM 2.0 chip, through Windows' Platform Crypto Provider.
//!
//! A stand-in until that key is built: it answers that this laptop has no
//! chip hx can use yet, so `hx git setup` refuses and nothing opens, and it
//! has no key to delete.

use crate::laptop_key::LaptopKey;

/// This laptop's key for code, made on first use when `create` is true.
pub fn open(create: bool) -> Result<Box<dyn LaptopKey>, String> {
    let _ = create;
    Err("this laptop has no chip hx can use yet".to_string())
}

/// Deletes this laptop's key for code; Ok when there is none.
pub fn delete() -> Result<(), String> {
    Ok(())
}
