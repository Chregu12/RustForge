//! Validation rules module
//!
//! This module contains all built-in validation rules organized by category.

pub mod array;
pub mod boolean;
pub mod composite;
pub mod conditional;
pub mod database;
pub mod date;
pub mod encoding;
pub mod field;
pub mod file;
#[cfg(feature = "image-content")]
mod iso_image;
pub mod measure;
pub mod network;
pub mod numeric;
pub mod scalar;
pub mod string;

// Re-export all rules for convenient access
pub use array::*;
pub use composite::*;
pub use conditional::*;
pub use database::*;
pub use date::*;
pub use encoding::*;
pub use field::*;
pub use file::*;
pub use measure::*;
pub use network::*;
pub use numeric::*;
pub use scalar::*;
pub use string::*;
