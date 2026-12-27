//! Route facade module providing Laravel-style static routing API

mod dispatch;
mod middleware;
mod options;
pub mod signature;
pub use dispatch::RouteBuildError;
pub mod builder;
pub mod group;
pub mod handler;
pub mod registry;
pub mod route;
mod singleton;
pub use singleton::{SingletonResource, SingletonRouteError};

pub use builder::FacadeRouteBuilder;
pub use group::GroupBuilder;
pub use registry::{global_router, GlobalRouter};
pub use route::{MiddlewareGroupBuilder, Route};
