//! ASR backend abstraction, actor worker, and pinned TinyASR native/child backends.

pub mod backend;
pub mod child;
pub mod error;
pub mod native;
pub mod worker;

pub use backend::{AsrBackend, EngineMode, SessionOptions};
pub use child::{ChildBackend, child_backend_from_env};
pub use error::EngineError;
pub use native::NativeBackend;
pub use worker::{EngineCommand, EngineEvent, EngineHandle};
