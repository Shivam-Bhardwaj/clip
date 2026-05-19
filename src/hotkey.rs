//! Global hotkey via evdev. Spawns one OS thread per keyboard-like device
//! (anything that advertises the configured key in its capabilities) and
//! blocks on `fetch_events`. On the configured key's *press* event, sends
//! a single [`HotkeyEvent::Toggle`] through the channel.
//!
//! Requires read access to `/dev/input/event*`. The `curious` user is in
//! the `input` group, which gets that access on this box.

use anyhow::{Context as _, Result, anyhow};
use crossbeam_channel::Sender;
use evdev::{Device, EventType, KeyCode};
use std::thread;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum HotkeyEvent {
    /// F8 by default — toggle screen-only recording (no camera).
    ToggleScreen,
    /// F7 by default — toggle camera-only recording (no screen).
    ToggleCamera,
    /// F9 by default — toggle dual recording: screen and camera captured
    /// to two independent MP4s in parallel, then ffmpeg-merged on stop.
    ToggleDual,
}

/// Look up an evdev KeyCode by its symbolic name ("F8", "F9", …). Only the
/// keys we expect to bind are supported; everything else is an error.
pub fn parse_key(name: &str) -> Result<KeyCode> {
    Ok(match name.to_ascii_uppercase().as_str() {
        "F1" => KeyCode::KEY_F1,
        "F2" => KeyCode::KEY_F2,
        "F3" => KeyCode::KEY_F3,
        "F4" => KeyCode::KEY_F4,
        "F5" => KeyCode::KEY_F5,
        "F6" => KeyCode::KEY_F6,
        "F7" => KeyCode::KEY_F7,
        "F8" => KeyCode::KEY_F8,
        "F9" => KeyCode::KEY_F9,
        "F10" => KeyCode::KEY_F10,
        "F11" => KeyCode::KEY_F11,
        "F12" => KeyCode::KEY_F12,
        "PAUSE" => KeyCode::KEY_PAUSE,
        "SCROLLLOCK" => KeyCode::KEY_SCROLLLOCK,
        "INSERT" => KeyCode::KEY_INSERT,
        other => return Err(anyhow!("unsupported hotkey: {other}")),
    })
}

/// Open every device that advertises the configured key and spawn one
/// thread per device. Each thread blocks on `fetch_events`; this function
/// returns immediately.
pub fn spawn(key_name: &str, emit: HotkeyEvent, tx: Sender<HotkeyEvent>) -> Result<()> {
    let key = parse_key(key_name)?;
    let mut started = 0usize;
    for (path, device) in evdev::enumerate() {
        let supports = device
            .supported_keys()
            .map(|k| k.contains(key))
            .unwrap_or(false);
        if !supports {
            continue;
        }
        let path_display = path.display().to_string();
        let tx_thread = tx.clone();
        thread::Builder::new()
            .name(format!("hotkey:{path_display}:{key_name}"))
            .spawn(move || {
                if let Err(e) = run_device(device, key, emit, tx_thread) {
                    tracing::warn!("hotkey thread for {path_display} ended: {e}");
                }
            })
            .context("spawning hotkey thread")?;
        started += 1;
    }
    if started == 0 {
        return Err(anyhow!(
            "no input device advertises key {key_name} — is the user in the `input` group?"
        ));
    }
    tracing::info!(devices = started, key = key_name, event = ?emit, "hotkey threads up");
    Ok(())
}

fn run_device(
    mut device: Device,
    key: KeyCode,
    emit: HotkeyEvent,
    tx: Sender<HotkeyEvent>,
) -> Result<()> {
    let target_code = key.code();
    loop {
        let events = device.fetch_events().context("fetch_events")?;
        for ev in events {
            if ev.event_type() == EventType::KEY
                && ev.code() == target_code
                && ev.value() == 1
            {
                if tx.send(emit).is_err() {
                    return Ok(()); // receiver dropped; main loop ended
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_keys() {
        assert_eq!(parse_key("F8").unwrap(), KeyCode::KEY_F8);
        assert_eq!(parse_key("f8").unwrap(), KeyCode::KEY_F8);
        assert_eq!(parse_key("INSERT").unwrap(), KeyCode::KEY_INSERT);
        assert_eq!(parse_key("Pause").unwrap(), KeyCode::KEY_PAUSE);
    }

    #[test]
    fn parse_unknown_key_errors() {
        assert!(parse_key("Q").is_err());
        assert!(parse_key("").is_err());
    }
}
