//! Small text formatting helpers.

pub fn downloads(n: usize) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{:.1}K", n as f64 / 1_000.0).replace(".0K", "K"),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0).replace(".0M", "M"),
    }
}

pub fn memory(mb: u32) -> String {
    if mb % 1024 == 0 {
        format!("{} GB", mb / 1024)
    } else {
        format!("{:.1} GB", mb as f64 / 1024.0)
    }
}

pub fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.0} KB", n as f64 / 1024.0),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
    }
}

/// "Fabric 0.16.5 · Minecraft 1.21.1"
pub fn server_summary(config: &baleya_core::ServerConfig) -> String {
    match &config.loader_version {
        Some(v) => format!("{} {} · Minecraft {}", config.loader, v, config.game_version),
        None => format!("{} · Minecraft {}", config.loader, config.game_version),
    }
}

/// First letter of a name, for icon placeholders.
pub fn initial(name: &str) -> String {
    name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into())
}
