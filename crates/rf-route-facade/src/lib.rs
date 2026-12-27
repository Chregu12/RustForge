//! # rf-route-facade
//!
//! Laravel-style Route facade for the RustForge framework.
//!
//! This crate provides a static, fluent API for defining routes similar to Laravel's routing,
//! making it easy to define routes with middleware, names, and groups.
//!
//! ## Controller actions
//!
//! Use `rustforge::Route` or `rf_route_facade::Route` for controller names.
//! Bind every handler, named view and middleware before compiling the registry.
//! A missing binding is an error, including on protected routes.
//! The `rf::Route` and `rustforge::Route` facades share this registry.
//! Use the free `rf::get` and `rf::post` helpers for direct Rust handlers.
//!
//! ```
//! use rf_route_facade::Route;
//! use axum::extract::Path;
//!
//! Route::get("/users/{id}", "Users@show").name("users.show");
//! Route::registry().bind("Users@show", |Path(id): Path<u64>| async move {
//!     format!("User {id}")
//! });
//! let app = Route::router()?;
//! # Ok::<(), rf_route_facade::RouteBuildError>(())
//! ```
//!
//! ## Features
//!
//! - **Static Route API**: Define routes using `Route::get()`, `Route::post()`, etc.
//! - **Fluent Builder**: Chain methods like `.middleware()`, `.name()`
//! - **Global Router Registry**: Thread-safe global router accessible from anywhere
//! - **Route Groups**: Organize routes with shared configuration
//! - **Resource Routes**: RESTful resource routing
//!
//! ## Quick Start
//!
//! ```rust,no_run
//! use rf_route_facade::Route;
//!
//! // Define routes using the static API
//! Route::get("/users", "UserController@index")
//!     .name("users.index")
//!     .middleware("auth");
//!
//! Route::post("/users", "UserController@store")
//!     .name("users.store")
//!     .middleware("auth");
//! ```
//!
//! ## Route Groups
//!
//! ```rust,no_run
//! use rf_route_facade::Route;
//!
//! Route::group()
//!     .prefix("/api")
//!     .middleware("auth")
//!     .routes(|group| {
//!         group.get("/users", "UserController@index");
//!         group.post("/users", "UserController@store");
//!     });
//! ```
//!
//! ## Resource Routes
//!
//! ```rust,no_run
//! use rf_route_facade::Route;
//!
//! // Generates standard RESTful routes
//! Route::resource("posts", "PostController");
//! ```

pub use rf_routing::RouteBuildError;
pub mod builder;
pub mod facade;
pub mod group;
pub mod handler;
pub mod registry;

pub use builder::FacadeRouteBuilder;
pub use facade::{MiddlewareGroupBuilder, Route};
pub use group::{GroupBuilder, RouteGroupFacade};
pub use handler::{Handler, HandlerFunc};
pub use registry::{global_router, GlobalRouter};

// Re-export commonly used types from rf-routing
pub use rf_routing::{ControllerAction, DomainParams, HttpMethod};
