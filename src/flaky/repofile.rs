//! `.ci-pool/tests.toml` in a checkout: what the repository says about its own test results.
//! It can only narrow what the pool does (no reruns for a job or a test) or say where its results
//! are and what its job is called in the history; it never turns a rerun on. The slot reads it,
//! bounded; a file that does not read is named on stderr and ignored.

use std::path::Path;

pub const FILE: &str = ".ci-pool/tests.toml";
const MAX_BYTES: u64 = 16 * 1024;
const MAX_ENTRIES: usize = 32;
const MAX_ENTRY: usize = 200;
const MAX_JOB: usize = 64;

#[derive(Debug, Default, PartialEq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    job: String,
    #[serde(default)]
    no_rerun_jobs: Vec<String>,
    #[serde(default)]
    no_rerun_tests: Vec<String>,
    #[serde(default)]
    result_paths: Vec<String>,
}

#[derive(Debug, Default, PartialEq, Clone)]
pub struct RepoFile {
    /// The name the job has in the test history instead of the one GitHub gives it.
    pub job: String,
    pub no_rerun_jobs: Vec<String>,
    pub no_rerun_tests: Vec<String>,
    pub result_paths: Vec<String>,
}

fn plain(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_ENTRY && !s.chars().any(char::is_control)
}

/// The one-line file that names the job in the history, for a job whose name the workflow gives
/// (a matrix writes it per leg): it wins over `job` in `FILE`.
pub const JOB_FILE: &str = ".ci-pool/test-job";
const MAX_JOB_FILE: u64 = 256;

/// What `checkout` says. An unreadable or out-of-bound file gives the defaults and an error text.
/// The job name is the first line of `JOB_FILE` when there is one, else `job` of `FILE`; either
/// may hold `{matrix}` (`pinned_name`).
pub fn read(checkout: &Path) -> (RepoFile, Option<String>) {
    let mut out = RepoFile::default();
    let named = std::fs::symlink_metadata(checkout.join(JOB_FILE)).is_ok();
    let from_file = named.then(|| crate::util::read_regular(&checkout.join(JOB_FILE), MAX_JOB_FILE).map(|b| String::from_utf8_lossy(&b).lines().next().unwrap_or("").chars().filter(|c| !c.is_control()).take(MAX_JOB).collect::<String>()));
    let mut bad = None;
    match from_file {
        Some(Ok(n)) => out.job = n.trim().to_string(),
        Some(Err(e)) => bad = Some(format!("{JOB_FILE}: {e}: ignored")),
        None => {}
    }
    let (mut rest, e) = read_toml(checkout, out.job.clone());
    if rest.job.is_empty() {
        rest.job = out.job;
    }
    (rest, bad.or(e))
}

fn read_toml(checkout: &Path, pinned: String) -> (RepoFile, Option<String>) {
    let out = RepoFile { job: pinned.clone(), ..RepoFile::default() };
    let path = checkout.join(FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(_) => return (out, None),
    }
    let bytes = match crate::util::read_regular(&path, MAX_BYTES) {
        Ok(b) => b,
        Err(e) => return (out, Some(format!("{FILE}: {e}: ignored"))),
    };
    parse(&bytes, pinned)
}

/// What the text of `FILE` says (the supervisor reads it from the base branch's commit through the
/// API, the slot from the checkout); `pinned` is a job name that already won.
pub fn parse(bytes: &[u8], pinned: String) -> (RepoFile, Option<String>) {
    let mut out = RepoFile { job: pinned.clone(), ..RepoFile::default() };
    if bytes.len() as u64 > MAX_BYTES {
        return (out, Some(format!("{FILE}: over {MAX_BYTES} bytes: ignored")));
    }
    let raw: Raw = match std::str::from_utf8(bytes).map_err(|_| "not text".to_string()).and_then(|t| toml::from_str(t).map_err(|e| match e.span() {
        Some(sp) => format!("does not parse at byte {}", sp.start),
        None => "does not parse".to_string(),
    })) {
        Ok(r) => r,
        Err(e) => return (out, Some(format!("{FILE}: {e}: ignored"))),
    };
    if raw.no_rerun_jobs.len() > MAX_ENTRIES || raw.no_rerun_tests.len() > MAX_ENTRIES || raw.result_paths.len() > 16 || raw.job.len() > MAX_JOB || !raw.no_rerun_jobs.iter().chain(&raw.no_rerun_tests).all(|s| plain(s)) {
        return (out, Some(format!("{FILE}: more than {MAX_ENTRIES} entries or an entry over {MAX_ENTRY} characters or a job name over {MAX_JOB}: ignored")));
    }
    if let Some(g) = raw.result_paths.iter().find(|g| !plain(g) || g.starts_with('/') || g.contains("..") || g.contains('\\') || g.contains(':')) {
        return (out, Some(format!("{FILE}: result_paths has {g:?}: a path inside the checkout, written with `/`, no `..`: ignored")));
    }
    if !raw.job.is_empty() && pinned.is_empty() {
        out.job = raw.job.chars().filter(|c| !c.is_control()).collect();
    }
    out.no_rerun_jobs = raw.no_rerun_jobs;
    out.no_rerun_tests = raw.no_rerun_tests;
    out.result_paths = raw.result_paths;
    (out, None)
}

/// The job name for the history: `pinned` (what the checkout or a report says) with `{matrix}`
/// filled with the part of the job's display name `name` in brackets (`test (linux, 3.12)` gives
/// `linux, 3.12`; none gives nothing), or `name` itself when nothing is pinned. At most 64
/// characters, no control characters.
pub fn pinned_name(pinned: &str, name: &str) -> String {
    if pinned.is_empty() {
        return name.to_string();
    }
    let part = |open: char, close: char| name.rfind(close).and_then(|e| name[..e].rfind(open).map(|s| name[s + open.len_utf8()..e].trim().to_string()));
    let matrix = part('(', ')').or_else(|| part('[', ']')).unwrap_or_default();
    pinned.replace("{matrix}", &matrix).chars().filter(|c| !c.is_control()).take(MAX_JOB).collect::<String>().trim().to_string()
}

/// Whether `name` (a job's or a test's) is named by one of `patterns` (exact, or with `*` as in a
/// result path): the one way both of the file's lists match.
pub fn names(patterns: &[String], name: &str) -> bool {
    patterns.iter().any(|p| p == name || crate::junit::glob_match(p, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout(tag: &str, text: Option<&str>) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-repofile-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(".ci-pool")).unwrap();
        if let Some(t) = text {
            std::fs::write(d.join(FILE), t).unwrap();
        }
        d
    }

    #[test]
    fn the_file_gives_opt_outs_a_job_name_and_result_paths_and_the_one_line_file_names_the_job_before_it() {
        let d = checkout("ok", Some("job = \"unit\"\nno_rerun_jobs = [\"e2e\"]\nno_rerun_tests = [\"db::*\"]\nresult_paths = [\"out/**\"]\n"));
        let (f, err) = read(&d);
        assert_eq!(err, None);
        assert_eq!((f.job.as_str(), f.no_rerun_jobs, f.no_rerun_tests, f.result_paths), ("unit", vec!["e2e".to_string()], vec!["db::*".to_string()], vec!["out/**".to_string()]));
        std::fs::write(d.join(JOB_FILE), "unit-{matrix}\nsecond line\n").unwrap();
        assert_eq!(read(&d).0.job, "unit-{matrix}", "the one-line file wins over the tests file, and only its first line counts");
        let d2 = checkout("nothing", None);
        assert_eq!(read(&d2).0.job, "", "nothing in the slot's environment names a job any more");
        std::fs::write(d2.join(JOB_FILE), "x".repeat(5000)).unwrap();
        let (f, err) = read(&d2);
        assert!(f.job.is_empty() && err.unwrap().contains("ignored"), "a file over its bound is ignored and said");
        assert!(names(&["db::*".into()], "db::slow") && !names(&["db::*".into()], "api::x") && names(&["e2e-*".into()], "e2e-linux"));
    }

    #[test]
    fn the_matrix_part_of_a_job_name_fills_the_pinned_name_so_a_leg_keeps_its_name_when_the_job_is_renamed() {
        assert_eq!(pinned_name("unit-{matrix}", "test (linux, 3.12)"), "unit-linux, 3.12");
        assert_eq!(pinned_name("unit-{matrix}", "build and test (linux, 3.12)"), "unit-linux, 3.12", "a rename of the job leaves the leg's name");
        assert_eq!(pinned_name("unit-{matrix}", "test [arm]"), "unit-arm");
        assert_eq!(pinned_name("unit-{matrix}", "test"), "unit-", "a job with no legs has nothing to fill in");
        assert_eq!(pinned_name("unit", "test (a)"), "unit");
        assert_eq!(pinned_name("", "test (a)"), "test (a)", "nothing pinned: the display name");
        assert!(pinned_name(&"p".repeat(200), "x").chars().count() <= MAX_JOB && !pinned_name("a\u{7}b", "x").contains('\u{7}'));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_a_fifo_a_device_and_a_directory_are_not_read_and_no_content_is_echoed() {
        let secret = std::env::temp_dir().join(format!("cipool-rf-secret-{}", std::process::id()));
        std::fs::write(&secret, "TOPSECRET = [\n").unwrap();
        for kind in ["link", "fifo", "zero", "dir"] {
            let d = checkout(kind, None);
            let p = d.join(FILE);
            match kind {
                "link" => std::os::unix::fs::symlink(&secret, &p).unwrap(),
                "zero" => std::os::unix::fs::symlink("/dev/zero", &p).unwrap(),
                "fifo" => {
                    use std::os::unix::ffi::OsStrExt;
                    let path = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
                    // SAFETY: path remains a live, NUL-terminated string for the call.
                    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0, "{}", std::io::Error::last_os_error());
                }
                _ => std::fs::create_dir_all(&p).unwrap(),
            }
            let t0 = std::time::Instant::now();
            let (f, err) = read(&d);
            assert!(t0.elapsed() < std::time::Duration::from_secs(5), "{kind} hung");
            assert_eq!(f, RepoFile::default(), "{kind}");
            let e = err.unwrap_or_default();
            assert!(e.contains("ignored") && !e.contains("TOPSECRET"), "{kind}: {e}");
        }
        let d = checkout("parse", Some("TOPSECRET = [\n"));
        let e = read(&d).1.unwrap();
        assert!(!e.contains("TOPSECRET"), "{e}");
        let _ = std::fs::remove_file(&secret);
    }

    #[test]
    fn a_file_over_its_bounds_or_with_an_unknown_key_or_a_path_outside_is_ignored_and_said() {
        for text in ["no_rerun_tests = [\"a\", \"b\"]\nrerun_everything = true\n", "result_paths = [\"../x\"]\n", &format!("no_rerun_jobs = [\"{}\"]\n", "j".repeat(300)), &"x".repeat(20_000), "not toml ["] {
            let d = checkout("bad", Some(text));
            let (f, err) = read(&d);
            assert_eq!(f, RepoFile::default(), "{text:.40}");
            assert!(err.unwrap().contains("ignored"));
        }
    }
}
