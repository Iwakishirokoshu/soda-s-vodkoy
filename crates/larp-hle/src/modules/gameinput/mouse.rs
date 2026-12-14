//! Compatibility for Soda settings import and the presenter window.
//! All gameplay input and live edits are owned by Vodka's mnk module.
use super::mnk;
pub(crate) use crate::vehicle::AutoCenterMode;
pub use mnk::bound_keys;
pub(crate) use mnk::{
    CONTROLS, invert_y as look_invert_y, keyboard_driving_setting as keyboard_driving_wanted,
    stick_sensitivity as look_sensitivity, vehicle_auto_center_mode,
};
use std::{collections::HashMap, path::PathBuf, sync::OnceLock};
pub const MIN_SENS: f32 = 0.02;
pub const MAX_SENS: f32 = 0.50;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ControlsMode {
    Auto,
    Mnk,
    Pad,
}

pub fn controls_mode() -> ControlsMode {
    static MODE: OnceLock<ControlsMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let v = std::env::var("LARP_CONTROLS")
            .or_else(|_| std::env::var("DARNER_CONTROLS"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        match v.as_str() {
            "mnk" | "kbm" | "kb" | "mouse" | "keyboard" => ControlsMode::Mnk,
            "pad" | "controller" | "gamepad" => ControlsMode::Pad,
            _ => ControlsMode::Auto,
        }
    })
}

pub(crate) fn parse_ini_text(text: &str) -> HashMap<String, String> {
    let mut custom = HashMap::new();
    for line in text.trim_start_matches('\u{FEFF}').lines() {
        let t = line.split([';', '#']).next().unwrap_or("").trim();
        if t.is_empty() || t.starts_with('[') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim().trim_start_matches('\u{FEFF}').to_ascii_lowercase();
            let val = v.trim().to_owned();
            if !key.is_empty() && !val.is_empty() {
                custom.insert(key, val);
            }
        }
    }
    custom
}
pub(crate) fn decode_controls(bytes: &[u8]) -> String {
    let utf16 = |rest: &[u8], word: fn([u8; 2]) -> u16| {
        let words = rest.chunks_exact(2).map(|c| word([c[0], c[1]]));
        char::decode_utf16(words)
            .map(|c| c.unwrap_or('\u{FFFD}'))
            .collect()
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}
pub(crate) fn clean_binding(text: &str) -> Option<String> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("unbound") {
        return Some("none".to_owned());
    }
    let names: Option<Vec<String>> = t
        .split(',')
        .map(|p| mnk::key(p.trim()).map(mnk::vk_name))
        .collect();
    names.filter(|n| !n.is_empty()).map(|n| n.join(", "))
}
#[derive(Default)]
pub(crate) struct ControlsImport {
    pub(crate) profile: Option<Profile>,
    pub(crate) enabled: Option<bool>,
    pub(crate) sensitivity: Option<f32>,
    pub(crate) invert_y: Option<bool>,
    pub(crate) wheel_invert: Option<bool>,
    pub(crate) vehicle_auto_center: Option<AutoCenterMode>,
    pub(crate) keyboard_driving: Option<bool>,
    /// Control key (`CONTROLS`) and its key text (`clean_binding`'s).
    pub(crate) binds: Vec<(&'static str, String)>,
}

impl ControlsImport {
    /// How many values it sets.
    pub(crate) fn count(&self) -> usize {
        [
            self.profile.is_some(),
            self.enabled.is_some(),
            self.sensitivity.is_some(),
            self.invert_y.is_some(),
            self.wheel_invert.is_some(),
            self.vehicle_auto_center.is_some(),
            self.keyboard_driving.is_some(),
        ]
        .into_iter()
        .filter(|&b| b)
        .count()
            + self.binds.len()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Modern,
    Classic,
    Custom,
}

impl Profile {
    pub(crate) fn parse(text: &str) -> Option<Profile> {
        match text.trim().to_ascii_lowercase().as_str() {
            "modern" | "default" => Some(Profile::Modern),
            "classic" => Some(Profile::Classic),
            "custom" => Some(Profile::Custom),
            _ => None,
        }
    }
}

pub fn mnk_enabled() -> bool {
    mnk::enabled()
}

pub fn handle_window_message(
    hwnd: *mut std::ffi::c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> bool {
    mnk::window_message(hwnd, message, wparam, lparam).is_some()
}

pub(crate) fn binding_text(key: &str) -> Option<String> {
    let text = mnk::format_binding(key);
    match text.as_str() {
        "(off)" => None,
        "(unbound)" => Some("none".into()),
        _ => Some(text),
    }
}

pub(crate) fn import_controls(c: &ControlsImport) -> Result<PathBuf, String> {
    mnk::save_edit(|raw| {
        let mut text = raw.to_owned();
        let mut put = |key: &str, aliases: &[&str], value: &str| {
            text = mnk::upsert_ini_key(&text, key, aliases, value);
        };
        if let Some(v) = c.sensitivity {
            put("Sensitivity", &[], &v.to_string());
        }
        if let Some(v) = c.invert_y {
            put("InvertY", &["invert_y"], if v { "1" } else { "0" });
        }
        if let Some(v) = c.keyboard_driving {
            put(
                "KeyboardDriving",
                &["keyboard_driving"],
                if v { "1" } else { "0" },
            );
        }
        if let Some(v) = c.vehicle_auto_center {
            put("VehicleAutoCenter", &["vehicle_auto_center"], v.as_str());
        }
        for (key, value) in &c.binds {
            let meta = CONTROLS
                .iter()
                .find(|m| m.key == *key)
                .ok_or("Unknown binding")?;
            put(key, meta.aliases, value);
        }
        Ok(text)
    })
}
