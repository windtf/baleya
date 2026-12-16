//! The app's own preferences, kept in `app.json` in Baleya's data folder.

use crate::ui::appearance::Appearance;
use baleya_core::ids::ServerId;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Prefs {
    #[serde(default)]
    pub appearance: Appearance,
    /// The user agreed to the Minecraft EULA once, so new servers accept it
    /// without asking again.
    #[serde(default)]
    pub eula_agreed: bool,
    /// The servers made before realms were listed for upload.
    #[serde(default)]
    pub migrated: bool,
    /// Those not uploaded yet: tried again at each sign-in.
    #[serde(default)]
    pub to_migrate: Vec<ServerId>,
}

fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("app.json")
}

impl Prefs {
    pub fn load(data_dir: &Path) -> Self {
        std::fs::read_to_string(path(data_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, data_dir: &Path) {
        let text = serde_json::to_string_pretty(self).unwrap_or_default();
        if let Err(error) = std::fs::write(path(data_dir), text) {
            tracing::warn!("could not save preferences: {error}");
        }
    }
}
