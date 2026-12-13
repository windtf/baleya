//! Light and dark themes.
//!
//! Baleya follows the system's appearance unless the user picks light or
//! dark from the button in the sidebar. The choice is kept in `app.json` in
//! Baleya's data folder.

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

impl Appearance {
    /// The next choice when the button is clicked.
    pub fn next(self) -> Self {
        match self {
            Appearance::System => Appearance::Light,
            Appearance::Light => Appearance::Dark,
            Appearance::Dark => Appearance::System,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Appearance::System => "Theme: same as system",
            Appearance::Light => "Theme: light",
            Appearance::Dark => "Theme: dark",
        }
    }

    /// Makes the app's theme match this choice.
    pub fn apply(self, window: &mut Window, cx: &mut App) {
        match self {
            Appearance::System => Theme::sync_system_appearance(Some(window), cx),
            Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
            Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Prefs {
    #[serde(default)]
    appearance: Appearance,
}

fn prefs_path(data_dir: &Path) -> PathBuf {
    data_dir.join("app.json")
}

pub fn load(data_dir: &Path) -> Appearance {
    std::fs::read_to_string(prefs_path(data_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Prefs>(&text).ok())
        .unwrap_or_default()
        .appearance
}

pub fn save(data_dir: &Path, appearance: Appearance) {
    let text = serde_json::to_string_pretty(&Prefs { appearance }).unwrap_or_default();
    if let Err(error) = std::fs::write(prefs_path(data_dir), text) {
        tracing::warn!("could not save the theme choice: {error}");
    }
}
