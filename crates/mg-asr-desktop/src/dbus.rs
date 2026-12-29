//! D-Bus interface `org.mgasr.MgAsr1` and client proxy for service `org.mgasr.MgAsr`.
//!
//! Wire contract (all JSON payloads cross D-Bus as plain strings):
//! - `Start(s) -> ()` (`StartRequest` JSON; D-Bus error reply with non-transcript string on failure)
//! - `Stop() -> ()`, `Cancel() -> ()`
//! - `Toggle(s) -> ()` (`"en"`, `"fa"`, or `""`)
//! - `GetSnapshot() -> s` (`SessionSnapshot` JSON, including initial Idle snapshot)
//! - `ListInputs() -> s` (`InputDevice` JSON array)
//! - `CopyLast() -> ()` (clipboard only; D-Bus error reply on failure)
//! - `SetAutoPaste(b) -> ()`
//! - `Doctor() -> s` (capability report JSON; no transcripts, secrets, or env dump)
//! - Signal `Event(s)` (`RuntimeEvent` JSON: `Snapshot`, `Finished`, `Error`)

use zbus::fdo;
use zbus::object_server::SignalEmitter;

use crate::service::DaemonService;

/// Well-known session bus service name.
pub const SERVICE_NAME: &str = "org.mgasr.MgAsr";
/// Object path served by the daemon.
pub const OBJECT_PATH: &str = "/org/mgasr/MgAsr";
/// Interface name served at [`OBJECT_PATH`].
pub const INTERFACE_NAME: &str = "org.mgasr.MgAsr1";

/// D-Bus adapter wrapping a cloneable [`DaemonService`].
pub struct MgAsrDbus {
    service: DaemonService,
}

impl MgAsrDbus {
    pub fn new(service: DaemonService) -> Self {
        Self { service }
    }

    pub fn service(&self) -> &DaemonService {
        &self.service
    }
}

#[zbus::interface(name = "org.mgasr.MgAsr1", spawn = false)]
impl MgAsrDbus {
    pub fn start(&self, request_json: &str) -> fdo::Result<()> {
        self.service.start(request_json).map_err(fdo::Error::Failed)
    }

    pub fn stop(&self) -> fdo::Result<()> {
        self.service.stop().map_err(fdo::Error::Failed)
    }

    pub fn cancel(&self) -> fdo::Result<()> {
        self.service.cancel().map_err(fdo::Error::Failed)
    }

    pub fn toggle(&self, language: &str) -> fdo::Result<()> {
        self.service.toggle(language).map_err(fdo::Error::Failed)
    }

    pub fn get_snapshot(&self) -> String {
        self.service.get_snapshot_json()
    }

    pub fn list_inputs(&self) -> fdo::Result<String> {
        self.service.list_inputs_json().map_err(fdo::Error::Failed)
    }

    pub fn copy_last(&self) -> fdo::Result<()> {
        self.service.copy_last().map_err(fdo::Error::Failed)
    }

    pub fn set_auto_paste(&self, enabled: bool) -> fdo::Result<()> {
        self.service
            .set_auto_paste(enabled)
            .map_err(fdo::Error::Failed)
    }

    pub fn doctor(&self) -> String {
        self.service.doctor_json()
    }

    #[zbus(signal)]
    async fn event(emitter: &SignalEmitter<'_>, payload: &str) -> zbus::Result<()>;
}

/// Client proxy matching [`MgAsrDbus`] (`MgAsr1Proxy::new(&conn)` uses well-known defaults).
#[zbus::proxy(
    interface = "org.mgasr.MgAsr1",
    default_service = "org.mgasr.MgAsr",
    default_path = "/org/mgasr/MgAsr"
)]
pub trait MgAsr1 {
    fn start(&self, request_json: &str) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
    fn cancel(&self) -> zbus::Result<()>;
    fn toggle(&self, language: &str) -> zbus::Result<()>;
    fn get_snapshot(&self) -> zbus::Result<String>;
    fn list_inputs(&self) -> zbus::Result<String>;
    fn copy_last(&self) -> zbus::Result<()>;
    fn set_auto_paste(&self, enabled: bool) -> zbus::Result<()>;
    fn doctor(&self) -> zbus::Result<String>;

    #[zbus(signal)]
    fn event(&self, payload: &str) -> zbus::Result<()>;
}

/// Extract the human-readable error message string from a D-Bus client error.
///
/// `MethodError` carries our `fdo::Error` message in its optional detail argument.
pub fn method_error_message(err: &zbus::Error) -> String {
    match err {
        zbus::Error::MethodError(_, Some(detail), _) => detail.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_match_global_constraints() {
        assert_eq!(SERVICE_NAME, "org.mgasr.MgAsr");
        assert_eq!(OBJECT_PATH, "/org/mgasr/MgAsr");
        assert_eq!(INTERFACE_NAME, "org.mgasr.MgAsr1");
        assert_eq!(INTERFACE_NAME, format!("{SERVICE_NAME}1"));
    }
}
