//! Keeps a server from outliving Baleya.
//!
//! Closing Baleya stops its servers properly. But if Baleya is force-quit or
//! crashes, nothing would stop them, and they would keep the port taken.
//!
//! - On macOS and Linux, [`protect`] starts a small watchdog: Baleya's own
//!   executable, run with [`WATCHDOG_FLAG`]. When Baleya is gone, it sends the
//!   server SIGTERM. Java then runs its shutdown hooks, and Minecraft saves
//!   the world and stops, the same as typing `stop`.
//! - On Windows, the server joins a job object that Windows ends when Baleya
//!   ends. Windows has no way to ask a console-less process to stop, so this
//!   ends it at once; the world keeps its last autosave (every five minutes).

use anyhow::Result;

/// The argument that makes Baleya's executable act as the watchdog.
pub const WATCHDOG_FLAG: &str = "--baleya-watchdog";

/// Call this first in `main`. When the process was started as a watchdog, it
/// does the watching and exits; otherwise it returns at once.
pub fn run_watchdog_if_asked() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some(WATCHDOG_FLAG) {
        return;
    }
    #[cfg(unix)]
    if let (Some(Ok(parent)), Some(Ok(child))) = (
        args.get(2).map(|a| a.parse::<i32>()),
        args.get(3).map(|a| a.parse::<i32>()),
    ) {
        unix::watch(parent, child);
    }
    std::process::exit(0);
}

/// Makes sure the server process `pid` ends when Baleya does.
pub fn protect(child: &tokio::process::Child) -> Result<()> {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        unix::start_watchdog(pid)?;
    }
    #[cfg(windows)]
    windows::join_job(child)?;
    #[cfg(not(any(unix, windows)))]
    let _ = child;
    Ok(())
}

#[cfg(unix)]
mod unix {
    use anyhow::{Context, Result};
    use std::process::{Command, Stdio};
    use std::time::Duration;

    /// After SIGTERM, how long the server gets to save before SIGKILL.
    const SAVE_TIMEOUT: Duration = Duration::from_secs(90);

    pub fn start_watchdog(server_pid: u32) -> Result<()> {
        let exe = std::env::current_exe().context("could not find Baleya's executable")?;
        let mut watchdog = Command::new(exe)
            .arg(super::WATCHDOG_FLAG)
            .arg(std::process::id().to_string())
            .arg(server_pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start the server watchdog")?;
        // Collect its exit status, so it does not linger as a zombie.
        std::thread::spawn(move || watchdog.wait());
        Ok(())
    }

    fn alive(pid: i32) -> bool {
        // Signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Returns when the server exits. If Baleya (`parent`) dies first, stops
    /// the server.
    pub fn watch(parent: i32, server: i32) {
        // A distinct name, so `pkill baleya` aimed at the app spares it (Linux).
        #[cfg(target_os = "linux")]
        unsafe {
            libc::prctl(libc::PR_SET_NAME, c"baleya-watchdog".as_ptr());
        }
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if !alive(server) {
                return;
            }
            // When Baleya dies, the system gives the watchdog a new parent.
            if unsafe { libc::getppid() } == parent {
                continue;
            }
            unsafe { libc::kill(server, libc::SIGTERM) };
            let deadline = std::time::Instant::now() + SAVE_TIMEOUT;
            while std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_secs(1));
                if !alive(server) {
                    return;
                }
            }
            unsafe { libc::kill(server, libc::SIGKILL) };
            return;
        }
    }
}

#[cfg(windows)]
mod windows {
    use anyhow::{Context, Result, bail};
    use std::sync::OnceLock;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    /// One job for every server. Baleya never closes its handle, so Windows
    /// closes it, and ends the servers, only when Baleya ends.
    fn job() -> Option<usize> {
        static JOB: OnceLock<Option<usize>> = OnceLock::new();
        *JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            (ok != 0).then_some(job as usize)
        })
    }

    pub fn join_job(child: &tokio::process::Child) -> Result<()> {
        let job = job().context("could not create a job object")?;
        let process = child
            .raw_handle()
            .context("the server has already exited")?;
        let ok = unsafe { AssignProcessToJobObject(job as _, process as _) };
        if ok == 0 {
            bail!("could not add the server to Baleya's job object");
        }
        Ok(())
    }
}
