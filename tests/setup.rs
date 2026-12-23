//! `valet setup`'s browser install, against a local fake download site.
use std::io::{Read, Write};
use std::path::Path;
use valet::setup::{CHROME_VERSION, install_chrome, installed_chrome};

/// A zip holding `chrome-linux64/chrome`, a script printing `version`.
fn fake_zip(dir: &Path, version: &str) -> Vec<u8> {
    let src = dir.join("src/chrome-linux64");
    std::fs::create_dir_all(&src).unwrap();
    let script = format!("#!/bin/sh\necho 'Google Chrome for Testing {version}'\n");
    std::fs::write(src.join("chrome"), script).unwrap();
    let zip = dir.join("chrome.zip");
    let ok = std::process::Command::new("python3")
        .args(["-c", "import sys,zipfile,os\nz=zipfile.ZipFile(sys.argv[1],'w')\ni=zipfile.ZipInfo('chrome-linux64/chrome')\ni.external_attr=(0o755<<16)\nz.writestr(i, open(sys.argv[2]).read())\nz.close()"])
        .arg(&zip)
        .arg(src.join("chrome"))
        .status()
        .unwrap();
    assert!(ok.success());
    std::fs::read(zip).unwrap()
}

/// Serves `body` for any request, counting requests; returns the base URL.
fn serve(body: Vec<u8>, hits: std::sync::Arc<std::sync::atomic::AtomicUsize>) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut s = s;
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(head.as_bytes());
            let _ = s.write_all(&body);
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn installs_checks_and_skips_reinstall() {
    let home = tempfile::tempdir().unwrap();
    // This test binary has no other tests, so setting VALET_HOME is safe.
    unsafe {
        std::env::set_var("VALET_HOME", home.path());
        std::env::remove_var("VALET_CHROME");
    }
    let work = tempfile::tempdir().unwrap();

    // A download of the wrong version is refused and nothing is installed.
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let wrong = serve(fake_zip(&work.path().join("w"), "1.2.3.4"), hits.clone());
    let e = install_chrome(false, Some(&wrong)).unwrap_err().to_string();
    assert!(e.contains("not Chrome for Testing"), "{e}");
    assert!(installed_chrome().is_none());

    // The right version installs where chrome_binary looks for it.
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let right = serve(fake_zip(&work.path().join("r"), CHROME_VERSION), hits.clone());
    let bin = install_chrome(false, Some(&right)).unwrap();
    assert_eq!(Some(bin.clone()), installed_chrome());
    assert!(bin.starts_with(home.path()));
    assert_eq!(valet::chrome::chrome_binary().unwrap(), bin);
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Already installed: no second download.
    install_chrome(false, Some(&right)).unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    // --force downloads again.
    install_chrome(true, Some(&right)).unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
    // No leftover work folders.
    let leftovers: Vec<_> = std::fs::read_dir(home.path().join("data/chrome"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".install"))
        .collect();
    assert!(leftovers.is_empty());
}
