//! A Chromium that exits during launch is reported as such, quickly.
//! (Own test binary: it sets VALET_CHROME for the whole process.)
use std::time::{Duration, Instant};
use valet::chrome::{Browser, Display};

#[tokio::test]
async fn quick_exit_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    for (bin, want) in [("/bin/true", "exited during launch without an error"), ("/bin/false", "exited during launch with status 1")] {
        // SAFETY: the only test in this binary; nothing reads it concurrently.
        unsafe { std::env::set_var("VALET_CHROME", bin) };
        let started = Instant::now();
        let e = Browser::launch(dir.path(), Display::Headless, "about:blank").await.err().expect("launch fails").to_string();
        assert!(e.contains(want), "{bin}: {e}");
        assert!(started.elapsed() < Duration::from_secs(5), "{bin}: slow");
    }
}
