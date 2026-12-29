pub mod crud;
pub mod field;
#[expect(
    clippy::module_inception,
    reason = "Existing consumers import both this public module and its re-exports"
)]
pub mod resource;

pub use crud::*;
pub use field::*;
pub use resource::*;
