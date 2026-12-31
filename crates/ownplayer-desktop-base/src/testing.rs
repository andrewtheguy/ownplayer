//! What the tests of the crates that run on the core thread need. Not behind a
//! feature, which would have every crate built once with it and once without.

use std::future::Future;
use std::time::{Duration, Instant};

/// Run a test on a core thread of its own.
pub fn run(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, test);
}

/// Poll until `condition` holds; fail after five seconds.
pub async fn wait_until(condition: impl Fn() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
