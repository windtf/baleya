//! The bridge between GPUI and the core.
//!
//! GPUI runs its own executor on the main thread; the core is built on Tokio
//! (for HTTP and child processes). Core work runs on a small Tokio runtime in
//! the background, and GPUI tasks await its results.

use std::future::Future;
use std::sync::OnceLock;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("baleya-core")
            .enable_all()
            .build()
            .expect("could not start the background runtime")
    })
}

/// Runs `future` on the core runtime. The returned future can be awaited from
/// GPUI tasks.
pub fn run<F, T>(future: F) -> impl Future<Output = anyhow::Result<T>> + 'static
where
    F: Future<Output = anyhow::Result<T>> + Send + 'static,
    T: Send + 'static,
{
    let handle = runtime().spawn(future);
    async move {
        match handle.await {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("background task failed: {error}")),
        }
    }
}

/// Runs blocking file-system work on the core runtime's blocking pool.
pub fn run_blocking<F, T>(work: F) -> impl Future<Output = anyhow::Result<T>> + 'static
where
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    run(async move { tokio::task::spawn_blocking(work).await? })
}
