//! Figma's REST API: credentials, requests, references and file snapshots.

pub mod auth;
pub mod guard;
pub mod http;
pub mod refs;
pub mod store;
pub mod types;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Whole milliseconds since the epoch, as `Date.now()`; tests move it by hand.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    })
}
