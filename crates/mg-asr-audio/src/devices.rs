//! Microphone input inventory via `pactl`.

use std::collections::HashSet;

use mg_asr_core::input::{InputDevice, InputKind};
use serde_json::Value;

use crate::command::run_pactl;
use crate::error::AudioError;

/// List available microphones (`InputKind::Microphone`).
///
/// Parses `pactl -f json list sources`, falling back to `pactl list short sources`
/// when JSON output is unsupported or malformed. Monitor sources are excluded so
/// Phase 2 lists microphones only. The default source comes from
/// `pactl get-default-source` or the `Default Source:` line of `pactl info`.
/// Missing `pactl` returns [`AudioError::Unavailable`].
pub fn list_inputs() -> Result<Vec<InputDevice>, AudioError> {
    let mut devices = match list_sources_json() {
        Some(devices) => devices,
        None => list_sources_short()?,
    };
    dedup_by_id(&mut devices);

    if let Some(default_name) = default_source_name() {
        for device in &mut devices {
            device.is_default = device.id == default_name;
        }
    }
    Ok(devices)
}

fn list_sources_json() -> Option<Vec<InputDevice>> {
    let out = run_pactl(&["-f", "json", "list", "sources"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&out.stdout).ok()?;
    let entries = value.as_array()?;
    let mut devices = Vec::new();
    for entry in entries {
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if is_monitor_source(entry, name) {
            continue;
        }
        let label = entry
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                entry
                    .get("properties")
                    .and_then(|p| p.get("device.description"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(name);
        devices.push(InputDevice {
            id: name.to_owned(),
            label: label.to_owned(),
            kind: InputKind::Microphone,
            is_default: false,
        });
    }
    Some(devices)
}

fn list_sources_short() -> Result<Vec<InputDevice>, AudioError> {
    let out = run_pactl(&["list", "short", "sources"])?;
    if !out.status.success() {
        return Err(AudioError::Unavailable(format!(
            "pactl failed to list sources ({})",
            out.status
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut devices = Vec::new();
    for line in text.lines() {
        let mut cols = line.split_whitespace();
        let Some(first) = cols.next() else {
            continue;
        };
        // Short format columns: <index> <name> <driver> <sample-spec> <state>.
        // Also tolerate a bare-name column when an index is omitted.
        let name = match cols.next() {
            Some(second) => second,
            None if first.parse::<u64>().is_err() => first,
            None => continue,
        };
        if name.ends_with(".monitor") {
            continue;
        }
        devices.push(InputDevice {
            id: name.to_owned(),
            label: name.to_owned(),
            kind: InputKind::Microphone,
            is_default: false,
        });
    }
    Ok(devices)
}

fn is_monitor_source(entry: &Value, name: &str) -> bool {
    if name.ends_with(".monitor") {
        return true;
    }
    if let Some(props) = entry.get("properties")
        && props.get("device.class").and_then(Value::as_str) == Some("monitor")
    {
        return true;
    }
    if let Some(monitor_name) = entry.get("monitor_of_sink_name").and_then(Value::as_str)
        && !monitor_name.is_empty()
    {
        return true;
    }
    match entry.get("monitor_of_sink") {
        None | Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_u64() != Some(u64::from(u32::MAX)),
        Some(_) => true,
    }
}

fn default_source_name() -> Option<String> {
    if let Ok(out) = run_pactl(&["get-default-source"])
        && out.status.success()
        && let Some(name) = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
    {
        return Some(name.to_owned());
    }

    let out = run_pactl(&["info"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.lines() {
        if let Some((key, value)) = line.trim().split_once(':')
            && key.trim().eq_ignore_ascii_case("default source")
        {
            let name = value.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    None
}

fn dedup_by_id(devices: &mut Vec<InputDevice>) {
    let mut seen = HashSet::new();
    devices.retain(|d| seen.insert(d.id.clone()));
}
