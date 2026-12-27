//! Command Event System for RustForge
//!
//! This crate provides a comprehensive event system for command lifecycle management,
//! enabling hooks into command execution with async event listeners.
//!
//! # Features
//!
//! - Event-based command lifecycle hooks
//! - Async event listeners
//! - Priority-based execution
//! - Error handling without breaking execution
//! - Broadcasting to multiple listeners
//!
//! # Example
//!
//! ```rust
//! use rf_command_events::{EventDispatcher, CommandFinished, EventListener, Result};
//!
//! // Implement `EventListener` for your own type
//! struct LogListener;
//!
//! #[async_trait::async_trait]
//! impl EventListener<CommandFinished> for LogListener {
//!     async fn handle(&self, event: &CommandFinished) -> Result<()> {
//!         println!("Command {} finished in {}ms", event.command, event.duration);
//!         Ok(())
//!     }
//! }
//!
//! #[tokio::main]
//! async fn main() {
//!     let dispatcher = EventDispatcher::new();
//!
//!     dispatcher.listen(LogListener).await;
//!
//!     // Fire event
//!     dispatcher.dispatch(CommandFinished {
//!         command: "make:model".to_string(),
//!         duration: 150,
//!         exit_code: 0,
//!         output: "Model created successfully".to_string(),
//!     }).await.unwrap();
//! }
//! ```

mod context;
mod dispatcher;
mod error;
mod events;
mod listener;

pub use context::EventContext;
pub use dispatcher::EventDispatcher;
pub use error::{EventError, Result};
pub use events::*;
pub use listener::{EventListener, ListenerPriority};
