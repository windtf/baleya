//! Small text formatting helpers.

pub fn downloads(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}K", n as f64 / 1_000.0).replace(".0K", "K"),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0).replace(".0M", "M"),
    }
}

pub fn memory(mb: u32) -> String {
    if mb.is_multiple_of(1024) {
        format!("{} GB", mb / 1024)
    } else {
        format!("{:.1} GB", mb as f64 / 1024.0)
    }
}

/// "Fabric 0.16.5 · Minecraft 1.21.1"
pub fn server_summary(config: &baleya_core::ServerConfig) -> String {
    match &config.loader_version {
        Some(v) => format!(
            "{} {} · Minecraft {}",
            config.loader, v, config.game_version
        ),
        None => format!("{} · Minecraft {}", config.loader, config.game_version),
    }
}

/// First letter of a name, for icon placeholders.
pub fn initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".into())
}

/// "45s", "12m", "1h 5m", "2d 3h"
pub fn duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3_600 => format!("{}m", s / 60),
        3_600..86_400 => format!("{}h {}m", s / 3_600, s % 3_600 / 60),
        _ => format!("{}d {}h", s / 86_400, s % 86_400 / 3_600),
    }
}

/// "512 MB", "2.1 GB"
pub fn bytes(n: u64) -> String {
    const MB: u64 = 1024 * 1024;
    if n < 1024 * MB {
        format!("{} MB", n / MB)
    } else {
        format!("{:.1} GB", n as f64 / (1024 * MB) as f64)
    }
}

/// `text` with its first letter in capitals, for an error shown on its own.
pub fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
