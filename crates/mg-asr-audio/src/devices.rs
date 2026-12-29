//! Microphone and system-output (sink) input inventory via `pactl`.

use std::collections::HashSet;

use mg_asr_core::input::{InputDevice, InputKind};
use serde_json::Value;

use crate::command::run_pactl;
use crate::error::AudioError;

/// List available microphones (`InputKind::Microphone`) and system outputs
/// (`InputKind::SystemOutput`, one per sink, never an "all system audio" entry).
///
/// Microphones come from `pactl -f json list sources` (falling back to
/// `pactl list short sources`), excluding monitor sources. Sinks come from
/// `pactl -f json list sinks` (falling back to `pactl list short sinks`) and are
/// labelled `System audio — <description>`; sink-listing failures degrade to
/// microphones only. Defaults come from `pactl get-default-source` /
/// `pactl get-default-sink` or the `Default Source:` / `Default Sink:` lines of
/// `pactl info`. Missing `pactl` returns [`AudioError::Unavailable`].
pub fn list_inputs() -> Result<Vec<InputDevice>, AudioError> {
    let mut devices = match list_sources_json() {
        Some(devices) => devices,
        None => list_sources_short()?,
    };
    if let Some(default_name) = default_source_name() {
        for device in &mut devices {
            device.is_default = device.id == default_name;
        }
    }

    let mut sinks = match list_sinks_json() {
        Some(sinks) => sinks,
        None => list_sinks_short().unwrap_or_default(),
    };
    if let Some(default_name) = default_sink_name() {
        for sink in &mut sinks {
            sink.is_default = sink.id == default_name;
        }
    }

    // Keep inventory IDs unique (microphone entry wins if a helper reports the
    // same name for both a source and a sink).
    devices.extend(sinks);
    dedup_by_id(&mut devices);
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
    let names = list_short_names("sources")?;
    Ok(names
        .into_iter()
        .filter(|name| !name.ends_with(".monitor"))
        .map(|name| InputDevice {
            id: name.clone(),
            label: name,
            kind: InputKind::Microphone,
            is_default: false,
        })
        .collect())
}

fn list_sinks_json() -> Option<Vec<InputDevice>> {
    let out = run_pactl(&["-f", "json", "list", "sinks"]).ok()?;
    if !out.status.success() {
        return None;
    }
    let value: Value = serde_json::from_slice(&out.stdout).ok()?;
    let entries = value.as_array()?;
    let mut sinks = Vec::new();
    for entry in entries {
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let description = entry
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
        sinks.push(InputDevice {
            id: name.to_owned(),
            label: format!("System audio — {description}"),
            kind: InputKind::SystemOutput,
            is_default: false,
        });
    }
    Some(sinks)
}

fn list_sinks_short() -> Result<Vec<InputDevice>, AudioError> {
    let names = list_short_names("sinks")?;
    Ok(names
        .into_iter()
        .map(|name| InputDevice {
            label: format!("System audio — {name}"),
            id: name,
            kind: InputKind::SystemOutput,
            is_default: false,
        })
        .collect())
}

fn list_short_names(kind: &str) -> Result<Vec<String>, AudioError> {
    debug_assert!(kind == "sources" || kind == "sinks");
    let out = run_pactl(&["list", "short", kind])?;
    if !out.status.success() {
        return Err(AudioError::Unavailable(format!(
            "pactl failed to list {kind} ({})",
            out.status
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut names = Vec::new();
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
        names.push(name.to_owned());
    }
    Ok(names)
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
    default_named_entity("get-default-source", "default source")
}

/// Resolve the current default sink name via `pactl get-default-sink`, falling
/// back to the `Default Sink:` line of `pactl info`. Shared with capture so
/// `SystemOutput { sink: None }` resolves the default sink at Start.
pub(crate) fn default_sink_name() -> Option<String> {
    default_named_entity("get-default-sink", "default sink")
}

fn default_named_entity(subcommand: &str, info_key: &str) -> Option<String> {
    if let Ok(out) = run_pactl(&[subcommand])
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
            && key.trim().eq_ignore_ascii_case(info_key)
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
