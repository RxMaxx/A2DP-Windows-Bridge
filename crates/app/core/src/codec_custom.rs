//! Codec tester: the user's saved ("custom") LC3 presets — a named sink (and,
//! for a duplex, microphone) QoS with its own Audio Context, kept per device
//! (headphones) as one JSON file per preset under `codec_presets/`. That file
//! is the portable format for the later import/export exchange. A preset also
//! records its test result per BT adapter (keyed by [`adapter_key`]), so the
//! one displayed colour can tell "works everywhere" from "works somewhere".
//!
//! This module is the pure storage part (load/save/delete a folder of JSON
//! files); the host-driving test that produces a verdict lives in the core
//! `state` dispatch, and the tree/colour rollup in `ui_model::view::codec_test`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use ipc::{CustomCodecPreset, CustomPresetVerdict, ScanAdapter};

use crate::codec_test::identity_key;
use crate::paths;

/// One reader or writer of the codec_presets folder at a time.
static PRESETS_DIR: Mutex<()> = Mutex::new(());

/// A stable id for a BT adapter, for keying a preset's per-adapter verdict:
/// VID:PID and the Windows instance id (so two of the same model differ).
pub fn adapter_key(a: &ScanAdapter) -> String {
    format!("{:04x}:{:04x}:{}", a.vid, a.pid, a.instance_id.trim())
}

/// A file-name-safe stem from a preset name: keeps ASCII alphanumerics, '-'
/// and '_', collapsing every other run into a single '_'. Empty -> "preset".
fn sanitize(name: &str) -> String {
    let mut out = String::new();
    let mut last_us = false;
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
            out.push(c);
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
    }
    let s = out.trim_matches('_').to_string();
    if s.is_empty() { "preset".into() } else { s }
}

/// Reads one preset file, `None` when missing or unparseable.
fn read_one(path: &Path) -> Option<CustomCodecPreset> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<CustomCodecPreset>(&t).ok())
}

/// Every custom preset in the folder (unlocked; callers hold the guard).
fn load_all_raw(dir: &Path) -> Vec<CustomCodecPreset> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(paths::codec_presets_dir(dir)) else {
        return out;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Some(p) = read_one(&path) {
            out.push(p);
        }
    }
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

/// Loads every custom preset in the folder (skips unparseable files).
pub fn load_all(dir: &Path) -> Vec<CustomCodecPreset> {
    let _g = PRESETS_DIR.lock().unwrap_or_else(|e| e.into_inner());
    load_all_raw(dir)
}

/// The custom presets of one device (by identity), sorted by name.
pub fn list_for(dir: &Path, device: &str) -> Vec<CustomCodecPreset> {
    let key = identity_key(device);
    let _g = PRESETS_DIR.lock().unwrap_or_else(|e| e.into_inner());
    load_all_raw(dir).into_iter().filter(|p| identity_key(&p.device) == key).collect()
}

/// The on-disk file of a device's preset by name (unlocked).
fn find_file_raw(dir: &Path, device: &str, name: &str) -> Option<PathBuf> {
    let key = identity_key(device);
    let rd = std::fs::read_dir(paths::codec_presets_dir(dir)).ok()?;
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Some(p) = read_one(&path)
            && identity_key(&p.device) == key
            && p.name == name
        {
            return Some(path);
        }
    }
    None
}

/// A free file path for a new preset: `<stem>.json`, or `<stem>_2.json`, ...
/// when that name is already taken by a *different* (device, name) preset.
fn free_path_raw(dir: &Path, preset: &CustomCodecPreset) -> PathBuf {
    let folder = paths::codec_presets_dir(dir);
    let stem = sanitize(&preset.name);
    let taken = |p: &Path| -> bool {
        match read_one(p) {
            // Not "taken" when it is this very preset (overwrite in place).
            Some(e) => !(identity_key(&e.device) == identity_key(&preset.device) && e.name == preset.name),
            None => p.exists(),
        }
    };
    let plain = folder.join(format!("{stem}.json"));
    if !taken(&plain) {
        return plain;
    }
    for n in 2..1000 {
        let p = folder.join(format!("{stem}_{n}.json"));
        if !taken(&p) {
            return p;
        }
    }
    plain
}

/// Creates or overwrites a preset. Overwrites the existing file of the same
/// (device, name); otherwise writes a fresh, non-colliding file.
pub fn save(dir: &Path, preset: &CustomCodecPreset) -> std::io::Result<()> {
    let _g = PRESETS_DIR.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(paths::codec_presets_dir(dir))?;
    let path = find_file_raw(dir, &preset.device, &preset.name).unwrap_or_else(|| free_path_raw(dir, preset));
    let text = serde_json::to_string_pretty(preset).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// Deletes a device's preset by name (a no-op when it is already gone).
pub fn delete(dir: &Path, device: &str, name: &str) -> std::io::Result<()> {
    let _g = PRESETS_DIR.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(path) = find_file_raw(dir, device, name) {
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    } else {
        Ok(())
    }
}

/// Records a preset's test result on one adapter (a no-op when the preset is
/// gone). The other adapters' verdicts are left intact.
pub fn set_verdict(
    dir: &Path,
    device: &str,
    name: &str,
    adapter: &str,
    verdict: CustomPresetVerdict,
) -> std::io::Result<()> {
    let _g = PRESETS_DIR.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = find_file_raw(dir, device, name) else {
        return Ok(());
    };
    let Some(mut preset) = read_one(&path) else {
        return Ok(());
    };
    preset.verdicts.insert(adapter.to_string(), verdict);
    let text = serde_json::to_string_pretty(&preset).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// Sets a preset's "show in device codecs" flag in place (a no-op when the
/// preset is gone). Everything else on the file is left intact — this is the
/// Developer list's per-preset switch, which must not need a full save.
pub fn set_show_in_codecs(dir: &Path, device: &str, name: &str, show: bool) -> std::io::Result<()> {
    let _g = PRESETS_DIR.lock().unwrap_or_else(|e| e.into_inner());
    let Some(path) = find_file_raw(dir, device, name) else {
        return Ok(());
    };
    let Some(mut preset) = read_one(&path) else {
        return Ok(());
    };
    if preset.show_in_codecs == show {
        return Ok(());
    }
    preset.show_in_codecs = show;
    let text = serde_json::to_string_pretty(&preset).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// Writes a preset's *settings* (per-adapter verdicts cleared) to an arbitrary
/// path the user chose, for sharing. The stored copy is left untouched.
pub fn export_to(path: &Path, preset: &CustomCodecPreset) -> std::io::Result<()> {
    let mut p = preset.clone();
    p.verdicts.clear();
    let text = serde_json::to_string_pretty(&p).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// The default export file name for a preset: `<stem>.json`.
pub fn export_file_name(preset: &CustomCodecPreset) -> String {
    format!("{}.json", sanitize(&preset.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipc::{CodecAudioContext, CodecVerdict, CustomLc3Qos};

    fn qos() -> CustomLc3Qos {
        CustomLc3Qos {
            rate_hz: 48000,
            frame_us: 10000,
            octets: 120,
            rtn: 5,
            max_transport_latency_ms: 20,
            presentation_delay_us: 40000,
        }
    }

    fn preset(name: &str, device: &str) -> CustomCodecPreset {
        CustomCodecPreset {
            name: name.into(),
            device: device.into(),
            duplex: false,
            sink: qos(),
            mic: None,
            context: CodecAudioContext::Media,
            mic_context: CodecAudioContext::Auto,
            show_in_codecs: false,
            verdicts: Default::default(),
        }
    }

    #[test]
    fn round_trip_and_per_device_filter() {
        let tmp = std::env::temp_dir().join(format!("bc_custom_{}", now()));
        let dir = tmp.as_path();
        let a = "AA:BB:CC:DD:EE:FF";
        let b = "11:22:33:44:55:66";

        save(dir, &preset("48 game", a)).unwrap();
        save(dir, &preset("48 game", b)).unwrap(); // same name, different device
        save(dir, &preset("quiet", a)).unwrap();

        let for_a = list_for(dir, "aa:bb:cc:dd:ee:ff"); // identity-insensitive
        assert_eq!(for_a.len(), 2);
        let for_b = list_for(dir, b);
        assert_eq!(for_b.len(), 1);
        assert_eq!(for_b[0].name, "48 game");

        // Same name on two devices must not clobber: two files on disk.
        let files = std::fs::read_dir(paths::codec_presets_dir(dir)).unwrap().count();
        assert_eq!(files, 3);

        delete(dir, a, "48 game").unwrap();
        assert_eq!(list_for(dir, a).len(), 1);
        assert_eq!(list_for(dir, b).len(), 1); // b's same-named preset survives

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn per_adapter_verdict() {
        let tmp = std::env::temp_dir().join(format!("bc_custom_v_{}", now()));
        let dir = tmp.as_path();
        let a = "AA:BB:CC:DD:EE:FF";
        save(dir, &preset("p", a)).unwrap();

        set_verdict(dir, a, "p", "0bda:8771:usb1", CustomPresetVerdict { sink: CodecVerdict::Heard, mic: None })
            .unwrap();
        set_verdict(dir, a, "p", "8087:0033:usb2", CustomPresetVerdict { sink: CodecVerdict::Failed, mic: None })
            .unwrap();

        let got = &list_for(dir, a)[0];
        assert_eq!(got.verdicts.len(), 2);
        assert_eq!(got.verdicts["0bda:8771:usb1"].sink, CodecVerdict::Heard);
        assert_eq!(got.verdicts["8087:0033:usb2"].sink, CodecVerdict::Failed);

        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn export_clears_verdicts() {
        let tmp = std::env::temp_dir().join(format!("bc_custom_e_{}", now()));
        std::fs::create_dir_all(&tmp).unwrap();
        let mut p = preset("p", "AA:BB:CC:DD:EE:FF");
        p.verdicts.insert("x".into(), CustomPresetVerdict { sink: CodecVerdict::Heard, mic: None });
        let out = tmp.join("shared.json");
        export_to(&out, &p).unwrap();
        let back: CustomCodecPreset = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert!(back.verdicts.is_empty());
        assert_eq!(back.name, "p");
        std::fs::remove_dir_all(&tmp).ok();
    }

    fn now() -> u128 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    }
}
