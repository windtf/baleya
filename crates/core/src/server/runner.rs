//! Running a server as a child process.
//!
//! [`start`] spawns Java in the server folder and returns a [`RunningServer`]
//! handle plus a channel of [`ServerEvent`]s: console lines, a "ready" signal
//! when the server finishes loading, and the exit.

use crate::progress;
use crate::server::folder::Folder;
use crate::server::instance::ServerConfig;
use crate::server::properties::ServerProperties;
use crate::util::now_unix;
use crate::{Launcher, net::join, server::guard, server::java, server::network};
use anyhow::{Context, Result, bail};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{Mutex, Notify, mpsc, watch};

/// How long a server gets to save and shut down after `stop` before it is killed.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerEvent {
    /// One line of console output (stdout or stderr).
    Output(String),
    /// The server finished loading and accepts players.
    Ready,
    /// The process ended, with its exit code when there is one.
    Exited(Option<i32>),
}

/// A handle to a running server. Cloning gives another handle to the same
/// process.
#[derive(Clone)]
pub struct RunningServer {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    kill: Arc<Notify>,
    stopping: Arc<AtomicBool>,
    exited: watch::Receiver<bool>,
    pid: Option<u32>,
}

impl RunningServer {
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Sends a console command, as if typed into the server console.
    pub async fn send(&self, command: &str) -> Result<()> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().context("the server is not running")?;
        stdin.write_all(command.trim_end().as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
        Ok(())
    }

    /// Asks the server to save and shut down. Kills it if it has not exited
    /// after [`STOP_TIMEOUT`].
    pub async fn stop(&self) -> Result<()> {
        if self.stopping.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let sent = self.send("stop").await;
        let kill = self.kill.clone();
        tokio::spawn(async move {
            tokio::time::sleep(STOP_TIMEOUT).await;
            kill.notify_one();
        });
        if sent.is_err() {
            self.kill();
        }
        Ok(())
    }

    /// Ends the process immediately. Unsaved world changes are lost.
    pub fn kill(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.kill.notify_one();
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Waits until the process has exited.
    pub async fn wait(&self) {
        let mut exited = self.exited.clone();
        let _ = exited.wait_for(|done| *done).await;
    }
}

/// Written next to Java 8 servers; see [`JAVA8_SECURITY`].
const JAVA8_SECURITY_FILE: &str = "baleya-java8.security";

/// Recent Java 8 updates treat jars signed with SHA-1 and no timestamp as
/// unsigned. Mods from around 2013 were signed that way, and some (Railcraft,
/// for one) stop the server when their signature does not check out ("Tampering
/// Detected"). This keeps Java's other limits and allows those signatures again.
const JAVA8_SECURITY: &str =
    "jdk.jar.disabledAlgorithms=MD2, MD5, RSA keySize < 1024, DSA keySize < 1024\n";

/// The full Java command line for a server, without the `java` itself.
pub fn java_args(config: &ServerConfig) -> Vec<String> {
    let mut args = vec![
        format!("-Xmx{}M", config.memory_mb),
        // Make console output UTF-8 everywhere, Windows included.
        // Older Java versions ignore these properties.
        "-Dstdout.encoding=UTF-8".to_string(),
        "-Dstderr.encoding=UTF-8".to_string(),
        "-Dfile.encoding=UTF-8".to_string(),
    ];
    if config.java_major <= 8 {
        args.push(format!("-Djava.security.properties={JAVA8_SECURITY_FILE}"));
    }
    args.extend(config.jvm_args.iter().cloned());
    args.extend(config.launch.for_this_platform().iter().cloned());
    args.push("nogui".to_string());
    args
}

/// Starts the server, in `folder`, which must be its own. The EULA must
/// already be accepted. The folder stays held until the server exits.
pub async fn start(
    launcher: &Launcher,
    config: &mut ServerConfig,
    folder: &Folder,
) -> Result<(RunningServer, mpsc::UnboundedReceiver<ServerEvent>)> {
    let dir = config.dir(launcher);
    if folder.dir() != dir {
        bail!(
            "Baleya holds {}, not this server's folder",
            folder.dir().display()
        );
    }
    if !config.eula_accepted(launcher) {
        bail!("accept the Minecraft EULA before starting the server");
    }
    choose_port(&dir)?;
    let java = java::ensure(launcher, config.java_major, &progress::silent()).await?;
    if config.java_major <= 8 {
        std::fs::write(dir.join(JAVA8_SECURITY_FILE), JAVA8_SECURITY)?;
    }

    let mut command = tokio::process::Command::new(&java);
    command
        .args(java_args(config))
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    hide_console_window(&mut command);
    let mut child = command
        .spawn()
        .with_context(|| format!("could not start {}", java.display()))?;
    // Stops the server if Baleya is force-quit. Not fatal: closing Baleya
    // normally still stops it.
    if let Err(error) = guard::protect(&child) {
        tracing::warn!("{error:#}");
    }

    config.last_started_at = Some(now_unix());
    config.save(launcher)?;

    let (tx, rx) = mpsc::unbounded_channel();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    // Servers before 1.7 log to stderr, newer ones to stdout; look for
    // "Done" on both, and report it once.
    let ready = Arc::new(AtomicBool::new(false));
    let readers = [
        tokio::spawn(forward(stdout, tx.clone(), ready.clone())),
        tokio::spawn(forward(stderr, tx.clone(), ready)),
    ];

    let (exited_tx, exited_rx) = watch::channel(false);
    let handle = RunningServer {
        stdin: Arc::new(Mutex::new(child.stdin.take())),
        kill: Arc::new(Notify::new()),
        stopping: Arc::new(AtomicBool::new(false)),
        exited: exited_rx,
        pid: child.id(),
    };

    let kill = handle.kill.clone();
    let stdin = handle.stdin.clone();
    let folder = folder.clone();
    tokio::spawn(async move {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = kill.notified() => {
                let _ = child.kill().await;
                child.wait().await
            }
        };
        // Let the readers drain the last lines before reporting the exit.
        for reader in readers {
            let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        }
        stdin.lock().await.take();
        // Before saying so, so whoever waits for the exit can take it.
        drop(folder);
        let _ = exited_tx.send(true);
        let code = status.ok().and_then(|s| s.code());
        let _ = tx.send(ServerEvent::Exited(code));
    });

    Ok((handle, rx))
}

/// Gives the server a random port of its own and saves it in
/// `server.properties`.
///
/// Minecraft's default port, 25565, is the one every other server and LAN
/// game reaches for first, so a server on it moves to a free port the system
/// picks. So does a server on the [join proxy's](crate::net::join) port, or on a
/// port something else holds. After that the port stays the same from one
/// start to the next, so players on the local network keep the same address.
pub fn choose_port(dir: &std::path::Path) -> Result<u16> {
    let mut props = ServerProperties::load(dir).unwrap_or_default();
    let ip = props
        .get("server-ip")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
    let current = network::port(dir);
    let reserved = [network::DEFAULT_PORT, join::PROXY_PORT];
    if !reserved.contains(&current) && std::net::TcpListener::bind((ip, current)).is_ok() {
        return Ok(current);
    }
    // Port 0 asks the system for any free port.
    let port = std::net::TcpListener::bind((ip, 0))
        .and_then(|l| l.local_addr())
        .context("could not find a free port for the server")?
        .port();
    props.set("server-port", &port.to_string());
    props.save(dir)?;
    Ok(port)
}

async fn forward(
    stream: impl AsyncRead + Unpin,
    tx: mpsc::UnboundedSender<ServerEvent>,
    ready_sent: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // NeoForge and some mods color their logs. Drop the escape codes so
        // the console shows plain text.
        let plain = strip_ansi_escapes::strip(&buf);
        // Lossy decoding: a stray byte in a mod's log line must not end the stream.
        let line = String::from_utf8_lossy(&plain)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        let ready = is_ready_line(&line) && !ready_sent.swap(true, Ordering::Relaxed);
        if tx.send(ServerEvent::Output(line)).is_err() {
            break;
        }
        if ready {
            let _ = tx.send(ServerEvent::Ready);
        }
    }
}

/// Vanilla and every loader print `Done (4.2s)! For help, type "help"` once
/// the server accepts players.
pub fn is_ready_line(line: &str) -> bool {
    line.contains("Done (") && line.contains("For help")
}

/// On Windows, stops a console window from flashing up for the Java process.
pub fn hide_console_window(command: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

#[cfg(test)]
mod port_tests {
    use super::*;

    #[test]
    fn a_server_leaves_the_default_port_and_keeps_its_new_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("server.properties"), "server-port=25565\n").unwrap();
        let port = choose_port(dir.path()).unwrap();
        assert_ne!(port, network::DEFAULT_PORT);
        assert_eq!(network::port(dir.path()), port);
        // The next start keeps it.
        assert_eq!(choose_port(dir.path()).unwrap(), port);
    }

    #[test]
    fn a_new_server_gets_a_random_port() {
        let dir = tempfile::tempdir().unwrap();
        let port = choose_port(dir.path()).unwrap();
        assert_ne!(port, network::DEFAULT_PORT);
        assert_ne!(port, join::PROXY_PORT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_color_codes() {
        let raw = b"\x1b[m\x1b[32m[12:51:30] [main/INFO] Hello\x1b[m";
        let plain = String::from_utf8(strip_ansi_escapes::strip(raw)).unwrap();
        assert_eq!(plain, "[12:51:30] [main/INFO] Hello");
    }

    #[test]
    fn ready_line() {
        assert!(is_ready_line(
            "[12:00:01] [Server thread/INFO]: Done (3.512s)! For help, type \"help\""
        ));
        assert!(!is_ready_line(
            "[12:00:01] [Server thread/INFO]: Preparing spawn area"
        ));
    }
}
