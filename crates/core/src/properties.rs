//! Reading and writing `server.properties` without losing comments or order.

use anyhow::Result;
use std::path::Path;

pub const FILE: &str = "server.properties";

/// Settings shown in the settings screen, in display order.
pub const COMMON_KEYS: &[(&str, &str)] = &[
    ("motd", "Message of the day"),
    ("server-port", "Port"),
    ("max-players", "Max players"),
    ("gamemode", "Game mode"),
    ("difficulty", "Difficulty"),
    ("online-mode", "Online mode"),
    ("white-list", "Whitelist"),
    ("pvp", "PvP"),
    ("view-distance", "View distance"),
    ("level-seed", "World seed"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Line {
    Entry { key: String, value: String },
    Other(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerProperties {
    lines: Vec<Line>,
}

impl ServerProperties {
    /// Loads the file, or an empty set when the server has not created it yet.
    pub fn load(server_dir: &Path) -> Result<Self> {
        match std::fs::read_to_string(server_dir.join(FILE)) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn parse(text: &str) -> Self {
        let lines = text
            .lines()
            .map(|raw| {
                let trimmed = raw.trim_start();
                if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
                    return Line::Other(raw.to_string());
                }
                let split = find_separator(trimmed);
                let (key, value) = match split {
                    Some(i) => (&trimmed[..i], trimmed[i + 1..].trim_start()),
                    None => (trimmed, ""),
                };
                Line::Entry {
                    key: unescape(key.trim_end()),
                    value: unescape(value),
                }
            })
            .collect();
        Self { lines }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.lines.iter().rev().find_map(|line| match line {
            Line::Entry { key: k, value } if k == key => Some(value.as_str()),
            _ => None,
        })
    }

    pub fn set(&mut self, key: &str, value: &str) {
        for line in self.lines.iter_mut() {
            if let Line::Entry { key: k, value: v } = line
                && k == key
            {
                *v = value.to_string();
                return;
            }
        }
        self.lines.push(Line::Entry {
            key: key.to_string(),
            value: value.to_string(),
        });
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lines.iter().filter_map(|line| match line {
            Line::Entry { key, value } => Some((key.as_str(), value.as_str())),
            Line::Other(_) => None,
        })
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for line in &self.lines {
            match line {
                Line::Entry { key, value } => {
                    out.push_str(&escape(key));
                    out.push('=');
                    out.push_str(&escape(value));
                }
                Line::Other(text) => out.push_str(text),
            }
            out.push('\n');
        }
        out
    }

    pub fn save(&self, server_dir: &Path) -> Result<()> {
        std::fs::write(server_dir.join(FILE), self.to_text())?;
        Ok(())
    }
}

fn find_separator(line: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match c {
            '\\' if !escaped => escaped = true,
            '=' | ':' if !escaped => return Some(i),
            _ => escaped = false,
        }
    }
    None
}

fn unescape(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('u') => {
                let hex: String = chars.by_ref().take(4).collect();
                match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                    Some(ch) => out.push(ch),
                    None => out.push_str(&hex),
                }
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

fn escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii() => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{unit:04X}"));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_keeps_comments_and_order() {
        let text = "#Minecraft server properties\n#Sat Dec 12\nmotd=A Minecraft Server\nserver-port=25565\n";
        let mut props = ServerProperties::parse(text);
        assert_eq!(props.get("server-port"), Some("25565"));
        props.set("server-port", "25570");
        props.set("max-players", "10");
        assert_eq!(
            props.to_text(),
            "#Minecraft server properties\n#Sat Dec 12\nmotd=A Minecraft Server\nserver-port=25570\nmax-players=10\n"
        );
    }

    #[test]
    fn unicode_motd() {
        let props = ServerProperties::parse("motd=Caf\\u00E9 \\u00A7aGreen\n");
        assert_eq!(props.get("motd"), Some("Café §aGreen"));
        assert_eq!(props.to_text(), "motd=Caf\\u00E9 \\u00A7aGreen\n");
    }
}
