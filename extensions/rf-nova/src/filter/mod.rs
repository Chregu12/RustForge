#[expect(
    clippy::module_inception,
    reason = "Existing consumers import both this public module and its re-exports"
)]
pub mod filter;

pub use filter::*;
