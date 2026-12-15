//! Light and dark themes.
//!
//! Baleya follows the system's appearance unless the user picks light or
//! dark from the button in the sidebar. The choice is kept with the other
//! [preferences](crate::state::prefs).

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;
use serde::{Deserialize, Serialize};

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
