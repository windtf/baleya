//! What a running server uses (CPU and memory) and who is playing on it.

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// One measurement of a server process.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    /// Share of the whole computer, 0 to 100.
    pub cpu_percent: f32,
    /// Memory in use, in bytes.
    pub memory_bytes: u64,
}

/// Measures processes. CPU use is the change between two calls, so keep one
/// sampler per server and call [`Sampler::sample`] every second or two.
pub struct Sampler {
    /// `None` where the system cannot be measured.
    system: Option<System>,
    cpus: f32,
}

impl Default for Sampler {
    fn default() -> Self {
        Self::new()
    }
}

impl Sampler {
    pub fn new() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            system: System::new().ok(),
            cpus: cpus as f32,
        }
    }

    /// `None` once the process is gone. The first call reports 0% CPU.
    pub fn sample(&mut self, pid: u32) -> Option<Usage> {
        let pid = Pid::from_u32(pid);
        let system = self.system.as_mut()?;
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let process = system.process(pid)?;
        Some(Usage {
            cpu_percent: (process.cpu_usage() / self.cpus).clamp(0.0, 100.0),
            memory_bytes: process.memory(),
        })
    }
}

/// A player joining or leaving, read from a console line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlayerEvent {
    Joined(String),
    Left(String),
}

/// Reads `Steve joined the game` and `Steve left the game`. Every Minecraft
/// version prints these. Chat lines (`<Steve> I left the game`) are ignored.
pub fn player_event(line: &str) -> Option<PlayerEvent> {
    let line = line.trim_end();
    let (rest, joined) = match line.strip_suffix(" joined the game") {
        Some(rest) => (rest, true),
        None => (line.strip_suffix(" left the game")?, false),
    };
    let (before, name) = rest.rsplit_once(' ')?;
    // The name follows the log prefix, which ends in `]:`, `]` or `:`.
    if !(before.ends_with(':') || before.ends_with(']')) {
        return None;
    }
    let valid = !name.is_empty()
        && name.len() <= 16
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return None;
    }
    let name = name.to_string();
    Some(if joined {
        PlayerEvent::Joined(name)
    } else {
        PlayerEvent::Left(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_joins_and_leaves() {
        assert_eq!(
            player_event("[12:00:01] [Server thread/INFO]: Steve joined the game"),
            Some(PlayerEvent::Joined("Steve".into()))
        );
        assert_eq!(
            player_event(
                "[12:00:01] [Server thread/INFO] [minecraft/MinecraftServer]: Alex_2 left the game"
            ),
            Some(PlayerEvent::Left("Alex_2".into()))
        );
        // Minecraft 1.6 and older.
        assert_eq!(
            player_event("2013-05-01 12:00:01 [INFO] Notch joined the game"),
            Some(PlayerEvent::Joined("Notch".into()))
        );
        assert_eq!(
            player_event("[12:00:01] [Server thread/INFO]: <Steve> Alex left the game"),
            None
        );
        assert_eq!(player_event("[12:00:01] [Server thread/INFO]: Hello"), None);
    }

    #[test]
    fn measures_this_process() {
        let mut sampler = Sampler::new();
        let usage = sampler.sample(std::process::id()).unwrap();
        assert!(usage.memory_bytes > 0);
    }
}
