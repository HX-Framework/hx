//! The laptop's key for code on Windows, in the TPM 2.0 chip. A stand-in until
//! that build lands: it answers that this laptop has no chip hx can use yet.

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
