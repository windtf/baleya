use std::sync::Arc;

/// One progress update from a long operation.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// What is happening now, for example "Downloading Java 21".
    pub message: String,
    /// How far along the current step is, from 0.0 to 1.0, when known.
    pub fraction: Option<f32>,
}

/// Receives progress updates. Must be cheap: it is called often.
pub type Reporter = Arc<dyn Fn(Progress) + Send + Sync>;

/// A reporter that ignores everything.
pub fn silent() -> Reporter {
    Arc::new(|_| {})
}

pub(crate) fn step(reporter: &Reporter, message: impl Into<String>) {
    reporter(Progress {
        message: message.into(),
        fraction: None,
    });
}

pub(crate) fn fraction(reporter: &Reporter, message: &str, done: u64, total: u64) {
    let fraction = if total == 0 {
        None
    } else {
        Some((done as f32 / total as f32).min(1.0))
    };
    reporter(Progress {
        message: message.to_string(),
        fraction,
    });
}
