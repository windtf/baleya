pub mod create;
pub mod discover;
pub mod guide;
pub mod join;
pub mod members;
pub mod realms;
pub mod server;
pub mod servers;
pub mod signin;

/// Memory choices offered for a server, in megabytes.
pub const MEMORY_CHOICES_MB: [u32; 7] = [2048, 3072, 4096, 6144, 8192, 12288, 16384];

pub fn memory_labels() -> Vec<gpui_kit::SharedString> {
    MEMORY_CHOICES_MB
        .iter()
        .map(|mb| crate::ui::format::memory(*mb).into())
        .collect()
}

/// Index of the memory choice closest to `mb`.
pub fn memory_index(mb: u32) -> usize {
    MEMORY_CHOICES_MB
        .iter()
        .enumerate()
        .min_by_key(|(_, choice)| choice.abs_diff(mb))
        .map_or(2, |(i, _)| i)
}
