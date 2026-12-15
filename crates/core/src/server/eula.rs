//! The Minecraft EULA. A server refuses to start until `eula.txt` says
//! `eula=true`, and only the user may agree to it.

use anyhow::Result;
use std::path::Path;

pub const EULA_URL: &str = "https://aka.ms/MinecraftEULA";

pub fn accepted(server_dir: &Path) -> bool {
    std::fs::read_to_string(server_dir.join("eula.txt"))
        .map(|text| {
            text.lines()
                .map(str::trim)
                .any(|line| line.eq_ignore_ascii_case("eula=true"))
        })
        .unwrap_or(false)
}

pub fn accept(server_dir: &Path) -> Result<()> {
    std::fs::write(
        server_dir.join("eula.txt"),
        format!("# Accepted in Baleya. See {EULA_URL}\neula=true\n"),
    )?;
    Ok(())
}
