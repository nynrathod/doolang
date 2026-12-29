//! Constants Module - Single Source of Truth
//!
//! All constants used across the compiler crates are centralized here.

pub mod env_vars;
pub mod ffi_names;
pub mod names;

// Re-export for convenience
pub use ffi_names::*;
pub use names::{demangle_method, mangle_method, METHOD_NAME_PREFIX};

pub const STD_ARRAY_TYPE: &str = "Array";
pub const STD_MAP_TYPE: &str = "Map";

pub fn mangle_specialization(base: &str, type_names: &[String]) -> String {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let joined = type_names
        .iter()
        .map(|s| sanitize(s))
        .collect::<Vec<_>>()
        .join("_");
    format!("{}__{}", base, joined)
}
