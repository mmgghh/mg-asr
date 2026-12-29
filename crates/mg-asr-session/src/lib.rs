//! Session runtime wiring capture, engine, transcript, post-processing, and delivery intents.

pub mod client;
pub mod resources;
pub mod runtime;

pub use client::EmbeddedClient;
pub use resources::PostprocResources;
pub use runtime::{AudioCaptureFactory, CaptureControl, CaptureFactory, RuntimeHandle};

pub use mg_asr_core::{
    DeliveryIntent, EngineSettings, RuntimeCommand, RuntimeError, RuntimeEvent, SegmentView,
    SessionPhase, SessionSnapshot, StartRequest,
};
