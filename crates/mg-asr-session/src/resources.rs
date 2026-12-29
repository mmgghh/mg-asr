//! Shared post-processing model resources loaded once per daemon/embedded runtime.

use std::fmt;
use std::sync::Arc;

use mg_asr_post::Punctuator;

/// Loaded punctuation adapters shared across sessions.
///
/// Models are loaded once by the caller (daemon or embedded entry point) and
/// cloned cheaply via `Arc` into a per-session `PostprocPipeline` constructed on
/// every `Start` with that request's `PostprocSettings`.
#[derive(Clone, Default)]
pub struct PostprocResources {
    pub english: Option<Arc<dyn Punctuator>>,
    pub persian: Option<Arc<dyn Punctuator>>,
}

impl PostprocResources {
    pub fn new(english: Option<Arc<dyn Punctuator>>, persian: Option<Arc<dyn Punctuator>>) -> Self {
        Self { english, persian }
    }
}

impl fmt::Debug for PostprocResources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostprocResources")
            .field("english", &self.english.as_ref().map(|p| p.id()))
            .field("persian", &self.persian.as_ref().map(|p| p.id()))
            .finish()
    }
}
