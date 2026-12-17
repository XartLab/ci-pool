//! The distro `setup` makes when the machine has none: a root filesystem the distribution itself
//! publishes for WSL, pinned here by address and SHA-256, downloaded within a size and a time
//! limit, checked before anything is imported, and imported under a name that is not yet taken.



/// The distribution the provisioning scripts are written for: `dnf`, XFS tools and systemd, as
/// Rocky Linux ships them (deploy/provision.sh, deploy/volume.sh).
pub struct Pin {
    pub distribution: &'static str,
    pub version: &'static str,
    pub url: &'static str,
    pub host: &'static str,
    /// Hosts a redirect from `host` may lead to (none today: the file is served from `host`).
    pub redirects: &'static [&'static str],
    pub sha256: &'static str,
    pub bytes: u64,
}

/// Read on 2026-12-16 from the distribution's own download site:
/// `https://dl.rockylinux.org/pub/rocky/10/images/x86_64/`, the listing (file size 153674173) and
/// the signed-file neighbour `CHECKSUM` in the same folder, line
/// `SHA256 (Rocky-10-WSL-Base-10.3-20261112.0.x86_64.wsl) = 90a61cdb...`. The dated name is
/// pinned, not `.latest.`, so the bytes never change under the checksum. Update by reading the
/// same two pages again, then run `ci-pool setup` against a throw-away distro name.
pub const ROCKY: Pin = Pin {
    distribution: "Rocky Linux",
    version: "10.3 (build 20261112.0, WSL base image)",
    url: "https://dl.rockylinux.org/pub/rocky/10/images/x86_64/Rocky-10-WSL-Base-10.3-20261112.0.x86_64.wsl",
    host: "dl.rockylinux.org",
    redirects: &[],
    sha256: "90a61cdba21116a399cf4957b66929cf9349fddfeca96b9af4901d751c34bf93",
    bytes: 153_674_173,
};

/// The most time a download may take, whatever the speed.
pub const DOWNLOAD_SECS: u64 = 1800;
/// How long an import may take.
pub const IMPORT_SECS: u64 = 1200;

/// Whether `url` is an address the pin may be fetched from: HTTPS, on the distribution's own
/// host, with no user information and no other port.
pub fn url_is_ours(url: &str, host: &str) -> Result<(), String> {
    let rest = url.strip_prefix("https://").ok_or_else(|| format!("{url} is not an https address"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.eq_ignore_ascii_case(host) {
        Ok(())
    } else {
        Err(format!("{url} is not on {host}"))
    }
}

/// The most redirects a download follows.
pub const MAX_HOPS: usize = 5;

/// Where a response with `status` and a `Location` sends the download next, when it may go there:
/// only to https addresses on the pin's own host or one it names.
pub fn next_hop(from: &str, status: u16, location: Option<&str>, pin: &Pin) -> Result<Option<String>, String> {
    if !matches!(status, 301 | 302 | 303 | 307 | 308) {
        return Ok(None);
    }
    let loc = location.ok_or_else(|| format!("{from} redirects without saying where"))?;
    let next = if loc.starts_with("https://") {
        loc.to_string()
    } else if let Some(path) = loc.strip_prefix('/') {
        let origin = from.strip_prefix("https://").and_then(|r| r.split('/').next()).ok_or_else(|| format!("{from} is not an https address"))?;
        format!("https://{origin}/{path}")
    } else {
        return Err(format!("{from} redirects to {loc}, which is not an https address"));
    };
    let ok = std::iter::once(pin.host).chain(pin.redirects.iter().copied()).any(|h| url_is_ours(&next, h).is_ok());
    if ok { Ok(Some(next)) } else { Err(format!("{from} redirects to {next}, which is not on {} or a host it allows: stopped", pin.host)) }
}

/// What a finished download must be: the size and the SHA-256 of the pin.
pub fn judge(pin: &Pin, got_bytes: u64, got_sha: &str) -> Result<(), String> {
    if got_bytes != pin.bytes {
        return Err(format!("the download is {got_bytes} bytes, {} says {}", pin.distribution, pin.bytes));
    }
    if !got_sha.eq_ignore_ascii_case(pin.sha256) {
        return Err(format!("the download has sha256 {got_sha}, expected {}", pin.sha256));
    }
    Ok(())
}

/// Whether a download that has read `got` bytes in `secs` may go on: it may not pass the size
/// of the pin (one byte more is already wrong) nor the time limit.
pub fn may_continue(pin: &Pin, got: u64, secs: u64) -> Result<(), String> {
    if got > pin.bytes {
        return Err(format!("the server sent more than the {} bytes the file has: stopped", pin.bytes));
    }
    if secs > DOWNLOAD_SECS {
        return Err(format!("the download took more than {DOWNLOAD_SECS} s: stopped"));
    }
    Ok(())
}

/// Written first into the folder an import fills, removed when the import worked; it names the
/// distro of the import (`marker_text`): a folder that has it, names this distro and holds nothing
/// else an import makes was left by a run that was killed, and is redone.
pub const IN_PROGRESS: &str = ".ci-pool-import-in-progress";

/// What an import writes into its folder, and nothing else (the marker is added to the list).
pub const IMPORT_MADE: [&str; 2] = ["ext4.vhdx", "shortcut.ico"];

/// What the marker says: which distro the run that wrote it was importing.
pub fn marker_text(distro: &str) -> String {
    format!("wsl --import {distro} was running here")
}

/// Whether the text of a marker found in the image folder of a distro that is registered is the
/// stale marker of this distro's own import (the import finished, the marker was left).
pub fn marker_is_stale(text: &str, distro: &str) -> bool {
    text == marker_text(distro)
}

/// What to do with the folder an import is about to fill.
#[derive(Debug, PartialEq, Eq)]
pub enum Prep {
    /// New or empty: nothing to do.
    Ready,
    /// A run of this very import was killed: these names, and only these, are removed.
    Redo(Vec<String>),
}

fn norm(p: &str) -> String {
    super::plan::strip_verbatim(p).replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

/// Decides about the folder from what is in it, without touching it. `registered`: every distro
/// with the folder it lives in; `marker`: the text of the marker file when there is one.
pub fn plan_prepare(dir: &str, distro: &str, registered: &[(String, String)], entries: &[String], marker: Option<&str>) -> Result<Prep, String> {
    if let Some((n, _)) = registered.iter().find(|(_, b)| norm(b) == norm(dir)) {
        return Err(format!("the distro {n} is registered with its image in {dir}: it is not touched; pass --distro-dir with another folder"));
    }
    if entries.is_empty() {
        return Ok(Prep::Ready);
    }
    let ours = |e: &String| e == IN_PROGRESS || IMPORT_MADE.contains(&e.as_str());
    let (own, other): (Vec<&String>, Vec<&String>) = entries.iter().partition(|e| ours(e));
    if marker == Some(marker_text(distro).as_str()) && other.is_empty() {
        return Ok(Prep::Redo(own.into_iter().cloned().collect()));
    }
    let list = entries.iter().take(8).cloned().collect::<Vec<_>>().join(", ");
    let why = match marker {
        Some(m) if m != marker_text(distro) => "an import of another distro was left here".to_string(),
        Some(_) => format!("besides what an import makes it holds {}", other.iter().map(|e| e.as_str()).collect::<Vec<_>>().join(", ")),
        None => "it is not empty".to_string(),
    };
    Err(format!("the image folder {dir} cannot be used ({why}); it holds: {list}. Pass --distro-dir with a new or empty folder"))
}

/// Why `wsl --import` failed, as a fix when the words say what is missing on the machine.
pub fn import_hint(output: &str) -> Option<&'static str> {
    let o = output.to_ascii_lowercase();
    if o.contains("0x80370102") || o.contains("virtualization") || o.contains("virtual machine platform") {
        Some("virtualization is off or the Virtual Machine Platform feature is missing: turn virtualization on in the firmware settings (or in the hypervisor, on a virtual machine), run `wsl --install --no-distribution` from an elevated prompt, restart the machine, and run setup again")
    } else if o.contains("0x8007019e") || o.contains("subsystem for linux") && o.contains("not enabled") {
        Some("the Windows Subsystem for Linux feature is off: run `wsl --install --no-distribution` from an elevated prompt, restart the machine, and run setup again")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pinned_address_is_on_the_distributions_own_host() {
        assert!(url_is_ours(ROCKY.url, ROCKY.host).is_ok());
        assert_eq!(ROCKY.host, "dl.rockylinux.org");
        assert!(ROCKY.url.starts_with("https://dl.rockylinux.org/pub/rocky/10/images/x86_64/"));
        assert_eq!(ROCKY.sha256.len(), 64);
        assert!(ROCKY.sha256.chars().all(|c| c.is_ascii_hexdigit()));
        // The dated name, not a moving `latest`: the checksum stays true.
        assert!(!ROCKY.url.contains("latest"));
    }

    #[test]
    fn an_address_that_is_not_the_hosts_is_refused() {
        let h = "dl.rockylinux.org";
        assert!(url_is_ours("http://dl.rockylinux.org/x.wsl", h).is_err());
        assert!(url_is_ours("https://dl.rockylinux.org.evil.example/x.wsl", h).is_err());
        assert!(url_is_ours("https://user@dl.rockylinux.org/x.wsl", h).is_err());
        assert!(url_is_ours("https://evil.example/dl.rockylinux.org/x.wsl", h).is_err());
        assert!(url_is_ours("https://dl.rockylinux.org:8443/x.wsl", h).is_err());
        assert!(url_is_ours("https://DL.rockylinux.org/x.wsl", h).is_ok());
    }

    #[test]
    fn a_download_that_is_not_the_pinned_file_is_not_used() {
        assert!(judge(&ROCKY, ROCKY.bytes, ROCKY.sha256).is_ok());
        assert!(judge(&ROCKY, ROCKY.bytes, &ROCKY.sha256.to_uppercase()).is_ok());
        assert!(judge(&ROCKY, ROCKY.bytes - 1, ROCKY.sha256).unwrap_err().contains("bytes"));
        let wrong = "0".repeat(64);
        assert!(judge(&ROCKY, ROCKY.bytes, &wrong).unwrap_err().contains("sha256"));
    }

    #[test]
    fn a_download_is_stopped_at_the_size_and_at_the_time_limit() {
        assert!(may_continue(&ROCKY, ROCKY.bytes, DOWNLOAD_SECS).is_ok());
        assert!(may_continue(&ROCKY, ROCKY.bytes + 1, 1).unwrap_err().contains("more than"));
        assert!(may_continue(&ROCKY, 1, DOWNLOAD_SECS + 1).unwrap_err().contains("took more"));
    }

    #[test]
    fn an_image_folder_is_redone_only_when_it_holds_what_this_import_made_and_nothing_else() {
        let e = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mine = marker_text("ci-pool");
        let none: Vec<(String, String)> = vec![];
        assert_eq!(plan_prepare("/d/x", "ci-pool", &none, &[], None), Ok(Prep::Ready));
        // Killed import of this distro: its own names go, nothing else is named.
        assert_eq!(plan_prepare("/d/x", "ci-pool", &none, &e(&[IN_PROGRESS, "ext4.vhdx"]), Some(&mine)), Ok(Prep::Redo(e(&[IN_PROGRESS, "ext4.vhdx"]))));
        // The marker alone does not empty a folder: anything else present is refused, and said.
        let err = plan_prepare("/d/x", "ci-pool", &none, &e(&[IN_PROGRESS, "ext4.vhdx", "mine.txt", "sub"]), Some(&mine)).unwrap_err();
        assert!(err.contains("mine.txt") && err.contains("--distro-dir"), "{err}");
        // A marker of another distro's import, no marker, a bare folder with files: refused.
        assert!(plan_prepare("/d/x", "ci-pool", &none, &e(&[IN_PROGRESS]), Some(&marker_text("other"))).unwrap_err().contains("another distro"));
        assert!(plan_prepare("/d/x", "ci-pool", &none, &e(&["ext4.vhdx"]), None).is_err());
        assert!(plan_prepare("/d/x", "ci-pool", &none, &e(&["a", "b"]), None).unwrap_err().contains("a, b"));
        // A distro registered with its image in that folder (by path, whatever its name): refused.
        let reg = vec![("someone".to_string(), "/D/X/".to_string())];
        assert!(plan_prepare("/d/x", "ci-pool", &reg, &[], None).unwrap_err().contains("someone"));
        assert!(plan_prepare("\\d\\x", "ci-pool", &reg, &e(&[IN_PROGRESS]), Some(&mine)).is_err());
    }

    #[test]
    fn a_machine_that_cannot_run_a_distro_is_told_how_to_fix_it() {
        assert!(import_hint("Error code: Wsl/Service/RegisterDistro/CreateVm/HCS/HCS_E_HYPERV_NOT_INSTALLED 0x80370102").unwrap().contains("virtualization"));
        assert!(import_hint("Please enable the Virtual Machine Platform Windows feature and ensure virtualization is enabled in the BIOS.").is_some());
        assert!(import_hint("The distribution is corrupt").is_none());
    }





    #[test]
    fn a_redirect_goes_only_where_the_pin_allows() {
        let pin = &ROCKY;
        assert_eq!(next_hop(pin.url, 200, None, pin), Ok(None));
        assert_eq!(next_hop(pin.url, 302, Some("/pub/other/file.wsl"), pin).unwrap().as_deref(), Some("https://dl.rockylinux.org/pub/other/file.wsl"));
        assert_eq!(next_hop(pin.url, 301, Some("https://dl.rockylinux.org/x"), pin).unwrap().as_deref(), Some("https://dl.rockylinux.org/x"));
        for bad in ["https://evil.example/x", "http://dl.rockylinux.org/x", "https://dl.rockylinux.org.evil.example/x", "https://user@evil.example/x", "ftp://dl.rockylinux.org/x", "x"] {
            assert!(next_hop(pin.url, 302, Some(bad), pin).is_err(), "{bad}");
        }
        assert!(next_hop(pin.url, 302, None, pin).is_err());
        let mirrors = Pin { redirects: &["mirror.example"], ..ROCKY };
        assert!(next_hop(pin.url, 302, Some("https://mirror.example/f"), &mirrors).unwrap().is_some());
    }

}
