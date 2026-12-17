//! The parts of getting the root filesystem that touch the machine: the download, the folder and
//! the `wsl --import`. The rules they follow (the pin, the redirects, what a folder may hold) are
//! in `rootfs.rs`, which does nothing.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::super::rootfs::{import_hint, judge, may_continue, next_hop, plan_prepare, url_is_ours, marker_text, Pin, Prep, DOWNLOAD_SECS, IMPORT_SECS, IN_PROGRESS, MAX_HOPS};
#[cfg(test)]
use super::super::rootfs::ROCKY;
use crate::wsl;

/// A tool of Windows by its full path, so no folder on the search path can stand in for it.
pub fn system_tool(name: &str) -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    Path::new(&root).join("System32").join(name)
}

/// The size and SHA-256 of a file on disk against the pin.
fn kept_file_is_good(pin: &Pin, path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let (mut hash, mut got) = (Sha256::new(), 0u64);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                got += n as u64;
                hash.update(&buf[..n]);
            }
            Err(_) => return false,
        }
    }
    let sha: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    judge(pin, got, &sha).is_ok()
}

/// Downloads the pinned file into `dir`, checks it, and returns its path. A copy kept from an
/// earlier run (a failed import leaves it) is used when it still checks out. Nothing that fails
/// the check is left behind. No credential is sent: this client holds no token.
pub fn fetch(pin: &Pin, dir: &Path) -> Result<PathBuf, String> {
    url_is_ours(pin.url, pin.host)?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let name = pin.url.rsplit('/').next().unwrap_or("rootfs.wsl");
    let (part, done) = (dir.join(format!("{name}.part")), dir.join(name));
    if kept_file_is_good(pin, &done) {
        return Ok(done);
    }
    let _ = std::fs::remove_file(&done);
    let _ = std::fs::remove_file(&part);
    let res = (|| -> Result<(), String> {
        let tls = ureq::tls::TlsConfig::builder().provider(ureq::tls::TlsProvider::NativeTls).root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
        let agent: ureq::Agent = ureq::Agent::config_builder().tls_config(tls).max_redirects(0).max_redirects_will_error(false).timeout_global(Some(Duration::from_secs(DOWNLOAD_SECS))).user_agent("ci-pool").build().into();
        let mut url = pin.url.to_string();
        let mut hops = 0;
        let resp = loop {
            let resp = agent.get(&url).call().map_err(|e| format!("{url}: {e}"))?;
            let loc = resp.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
            match next_hop(&url, resp.status().as_u16(), loc.as_deref(), pin)? {
                None => break resp,
                Some(next) => {
                    hops += 1;
                    if hops > MAX_HOPS {
                        return Err(format!("more than {MAX_HOPS} redirects: stopped"));
                    }
                    url = next;
                }
            }
        };
        if resp.status().as_u16() != 200 {
            return Err(format!("{url}: the server answered {}", resp.status()));
        }
        if let Some(len) = resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok()) {
            if len != pin.bytes {
                return Err(format!("the server says the file is {len} bytes, expected {}", pin.bytes));
            }
        }
        let mut body = resp.into_body().into_reader();
        let mut out = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
        let (mut hash, mut got, t0) = (Sha256::new(), 0u64, Instant::now());
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = body.read(&mut buf).map_err(|e| format!("download: {e}"))?;
            if n == 0 {
                break;
            }
            got += n as u64;
            may_continue(pin, got, t0.elapsed().as_secs())?;
            hash.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", part.display()))?;
        }
        out.flush().map_err(|e| e.to_string())?;
        let sha: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        judge(pin, got, &sha)
    })();
    match res {
        Ok(()) => std::fs::rename(&part, &done).map(|_| done.clone()).map_err(|e| format!("{}: {e}", done.display())),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// The folder an import is about to fill, made ready by the rules of `rootfs::plan_prepare`:
/// only the names a killed import of this distro made are removed. Says what it did.
fn prepare(dir: &Path, name: &str) -> Result<Option<String>, String> {
    let entries: Vec<String> = std::fs::read_dir(dir).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default();
    let marker = std::fs::read_to_string(dir.join(IN_PROGRESS)).ok();
    match plan_prepare(&dir.to_string_lossy(), name, &crate::winsys::wsl_distros(), &entries, marker.as_deref())? {
        Prep::Ready => Ok(None),
        Prep::Redo(names) => {
            for n in &names {
                std::fs::remove_file(dir.join(n)).map_err(|e| format!("{}: {e}", dir.join(n).display()))?;
            }
            Ok(Some(format!("{} held an import of {name} that did not finish: removed {}", dir.display(), names.join(", "))))
        }
    }
}

/// Imports `file` as a WSL 2 distro `name` with its disk in `dir`. The caller has checked the
/// name is not taken; this never replaces anything.
pub fn import(name: &str, dir: &Path, file: &Path) -> Result<(), String> {
    if let Some(said) = prepare(dir, name)? {
        println!("     distro: {said}");
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // First thing in the folder: if this run is killed, the next one knows whose import it was.
    let marker = dir.join(IN_PROGRESS);
    std::fs::write(&marker, marker_text(name)).map_err(|e| format!("{}: {e}", marker.display()))?;
    let mut c = crate::prog::wsl();
    c.args(["--import", name, &dir.to_string_lossy(), &file.to_string_lossy(), "--version", "2"]);
    let o = wsl::run_with(c, None, Duration::from_secs(IMPORT_SECS))?;
    let text = format!("{}{}", wsl::decode(&o.stdout), wsl::decode(&o.stderr));
    if o.code == Some(0) {
        std::fs::remove_file(&marker).map_err(|e| format!("the import worked but its marker {} could not be removed: {e}", marker.display()))?;
        return Ok(());
    }
    let tail = text.trim().lines().rev().take(3).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" / ");
    Err(match import_hint(&text) {
        Some(h) => format!("wsl --import failed: {tail}. {h}"),
        None => format!("wsl --import failed (exit {:?}): {tail}", o.code),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ci-pool-rootfs-test-{}-{name}", std::process::id()))
    }

    #[test]
    fn a_kept_download_is_used_only_when_it_still_checks_out() {
        let d = temp("kept");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("f.wsl");
        std::fs::write(&f, b"hello").unwrap();
        let sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        let pin = Pin { bytes: 5, sha256: sha, ..ROCKY };
        assert!(kept_file_is_good(&pin, &f));
        assert!(!kept_file_is_good(&Pin { bytes: 6, ..Pin { sha256: sha, ..ROCKY } }, &f));
        std::fs::write(&f, b"hellp").unwrap();
        assert!(!kept_file_is_good(&pin, &f));
        assert!(!kept_file_is_good(&pin, &d.join("none")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_the_names_a_killed_import_made_are_removed_from_its_folder() {
        let d = temp("left");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(IN_PROGRESS), marker_text("ci-pool-selftest-x")).unwrap();
        std::fs::write(d.join("ext4.vhdx"), b"half").unwrap();
        std::fs::write(d.join("mine.txt"), b"keep").unwrap();
        let err = prepare(&d, "ci-pool-selftest-x").unwrap_err();
        assert!(err.contains("mine.txt"), "{err}");
        assert!(d.join("mine.txt").exists() && d.join("ext4.vhdx").exists() && d.join(IN_PROGRESS).exists());
        std::fs::remove_file(d.join("mine.txt")).unwrap();
        assert!(prepare(&d, "ci-pool-selftest-x").unwrap().unwrap().contains("did not finish"));
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        assert_eq!(prepare(&d, "ci-pool-selftest-x"), Ok(None));
        assert_eq!(prepare(&d.join("new"), "ci-pool-selftest-x"), Ok(None));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `CI_POOL_ROOTFS_DIR=<a folder under tmp> cargo test --locked --bins the_pinned_file -- --ignored`
    #[test]
    #[ignore = "downloads the pinned root filesystem (154 MB) into CI_POOL_ROOTFS_DIR"]
    fn the_pinned_file_downloads_and_is_what_the_pin_says() {
        let dir = PathBuf::from(std::env::var("CI_POOL_ROOTFS_DIR").expect("CI_POOL_ROOTFS_DIR"));
        let t0 = Instant::now();
        let f = fetch(&ROCKY, &dir).unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().len(), ROCKY.bytes);
        println!("downloaded {} bytes in {} s to {}", ROCKY.bytes, t0.elapsed().as_secs(), f.display());
    }
}
