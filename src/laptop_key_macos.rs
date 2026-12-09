//! The laptop's key for code on a Mac, in the Secure Enclave. A stand-in until
//! that build lands: it answers that this laptop has no chip hx can use yet.

use crate::laptop_key::LaptopKey;

pub fn open(_create: bool) -> Result<Box<dyn LaptopKey>, String> {
    Err("this laptop has no chip hx can use yet".to_string())
}

pub fn delete() -> Result<(), String> {
    Ok(())
}
