//! The line a slot prints for the job that just ended: its test results, and what the checkout
//! says about them.

use super::{batch_of, head_sha, repofile, MAX_LINE};
use std::path::Path;
use std::time::{Instant, SystemTime};

/// When the job that started `started` ago began: the oldest a result file may be to be its own.
pub fn began(started: Instant) -> SystemTime {
    SystemTime::now().checked_sub(started.elapsed()).unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Host settings and, for pull requests, the paths sent by the supervisor from the base commit.
#[derive(Default, Debug)]
pub struct Globs {
    pub paths: Vec<String>,
    /// `Some([])` still excludes the checkout's settings and job names.
    pub base_paths: Option<Vec<String>>,
    pub include_green: bool,
    pub problem: String,
}

impl Globs {
    /// A malformed command must never turn a pull request into a checkout-controlled scan.
    pub fn with_base_paths(mut self, paths: Option<serde_json::Result<Vec<String>>>) -> Option<Self> {
        match paths.transpose() {
            Ok(paths) => {
                self.base_paths = paths;
                Some(self)
            }
            Err(e) => {
                eprintln!("slot-exec: invalid test-paths command: {e}");
                None
            }
        }
    }
}

/// The globs of the config at `path` (the slot's copy); none when it is not given. A config that
/// does not read gives no globs and a problem: the job's results are then found by name and
/// folder only.
pub fn result_paths_of(path: &str) -> Globs {
    if path.is_empty() {
        return Globs::default();
    }
    match crate::config::load(path) {
        Ok(c) => Globs { paths: c.tests.result_paths, include_green: c.tests.rerun_new > 0, ..Globs::default() },
        Err(e) => {
            eprintln!("slot-exec: [tests] result_paths not read from {path}: {e}");
            Globs { problem: format!("[tests] result_paths not read from the slot's config: {e}").chars().take(200).collect(), ..Globs::default() }
        }
    }
}

/// The text of the `CIPOOL_TESTS` line for the job that just ended in `checkout`, or `None`
/// when it left no results or diagnostics or the commit is unknown. `build_dirs` are the build
/// directories the job was given outside the checkout (`CARGO_TARGET_DIR`), read for the files
/// written since `since`; call this before anything empties them. Refused files are not hidden:
/// they are counted in `refused` and named on stderr.
pub fn batch_line(checkout: &Path, build_dirs: &[&Path], since: SystemTime, globs: &Globs) -> Option<String> {
    let sha = head_sha(checkout)?;
    let mut problem = globs.problem.clone();
    let file = if globs.base_paths.is_none() {
        let (file, bad) = repofile::read(checkout);
        if let Some(e) = bad {
            eprintln!("slot-exec: {e}");
            problem = e.chars().take(200).collect();
        }
        Some(file)
    } else {
        None
    };
    let extra = globs.base_paths.as_ref().or_else(|| file.as_ref().map(|f| &f.result_paths));
    let paths: Vec<String> = globs.paths.iter().chain(extra.into_iter().flatten()).take(2 * crate::config::MAX_GLOBS).cloned().collect();
    let mut scan = crate::junit::scan_globs(checkout, build_dirs, since, &paths);
    report_diagnostics(&mut scan);
    if scan.cases.is_empty() && scan.refused.is_empty() && !scan.cut && scan.unread.is_empty() && problem.is_empty() {
        return None;
    }
    let mut batch = batch_of(&sha, &scan);
    // What the job said of itself. Asking for no rerun only narrows what the pool does, so it holds
    // wherever the checkout is read; a name is taken only where the checkout's settings are.
    let (note, unknown) = crate::jobnote::read(checkout);
    for u in &unknown {
        eprintln!("slot-exec: {} not understood: {u}", crate::jobnote::FILE);
    }
    if !note.rerun {
        batch.optout_jobs.push("*".into());
    }
    if let Some(file) = file {
        // A report's own name for the job wins, then the one-line file, then `job` of the tests file.
        batch.optout_jobs.extend(file.no_rerun_jobs);
        batch.optout_tests = file.no_rerun_tests;
        // The job's own note (`jobnote`) comes between: it names the job where a report does not.
        let noted = if note.name.is_empty() { file.job } else { note.name.clone() };
        batch.job = if scan.job.is_empty() { noted } else { scan.job };
    } else if globs.include_green {
        // Keep this transient part of the line within the existing byte bound, even for long ids.
        let mut bytes = 0;
        for case in scan.cases.iter().filter(|c| c.status == crate::junit::Status::Passed) {
            bytes += case.id.len() + case.file.len() + 8;
            if bytes > MAX_LINE / 2 {
                // Only the optional policy details are missing. All pass hashes still travel.
                break;
            }
            batch.green.push((case.id.clone(), case.file.clone()));
        }
    }
    batch.problem = problem;
    loop {
        match serde_json::to_string(&batch) {
            Ok(line) if line.len() <= MAX_LINE => return Some(line),
            Ok(_) => {}
            Err(e) => {
                eprintln!("slot-exec: cannot serialize test results: {e}");
                return None;
            }
        }
        // Escaping can push the line over the bound even when the raw text fits.
        if !batch.green.is_empty() {
            batch.green.clear();
            continue;
        }
        // Preserve the scan diagnostics and failure identities before message text.
        batch.cut = true;
        if !batch.failed_msgs.is_empty() {
            batch.failed_msgs.clear();
        } else {
            // Keep a common prefix. The bounded metadata and pass/skip hashes fit on their own.
            let keep = batch.failed.len() / 2;
            batch.failed.truncate(keep);
            batch.failed_hashes.truncate(keep);
            batch.failed_files.truncate(keep);
        }
    }
}

/// A checkout can put terminal controls and line breaks in a filename. Clean the
/// paths before printing them and before copying unread names into the slot line.
fn report_diagnostics(scan: &mut crate::junit::Scan) {
    for path in &mut scan.unread {
        path.retain(|c| !c.is_control());
        eprintln!("slot-exec: {path} looks like a test report but is not where the pool reads: name it in [tests] result_paths");
    }
    for (path, why) in &mut scan.refused {
        path.retain(|c| !c.is_control());
        why.retain(|c| !c.is_control());
        eprintln!("slot-exec: test results {path} refused: {why}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::Batch;
    use std::fs;

    #[test]
    fn slot_diagnostics_keep_unread_and_refused_paths_on_one_line() {
        let mut scan = crate::junit::Scan {
            unread: vec!["odd\nPASS \x1b[32mout.xml".into()],
            refused: vec![("reports/\r\nFAIL test.xml".into(), "cut short".into())],
            ..Default::default()
        };
        report_diagnostics(&mut scan);
        assert_eq!(scan.unread, ["oddPASS [32mout.xml"]);
        assert_eq!(scan.refused[0].0, "reports/FAIL test.xml");
    }

    fn slot_batch(name: &str, reports: impl IntoIterator<Item = String>) -> Batch {
        let dir = std::env::temp_dir().join(format!("cipool-line-{name}-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/HEAD"), "a".repeat(40)).unwrap();
        for (i, xml) in reports.into_iter().enumerate() {
            fs::write(dir.join(format!("junit-{i}.xml")), xml).unwrap();
        }
        let globs = Globs { base_paths: Some(Vec::new()), include_green: true, ..Globs::default() };
        let line = batch_line(&dir, &[], SystemTime::UNIX_EPOCH, &globs);
        fs::remove_dir_all(dir).unwrap();
        let line = line.expect("the slot must send diagnostics even without usable cases");
        assert!(line.len() <= MAX_LINE);
        serde_json::from_str(&line).unwrap()
    }

    #[test]
    fn a_refused_report_alone_reaches_the_supervisor() {
        let b = slot_batch("refusal", ["<testsuite><testcase name='a'>".into()]);
        assert_eq!((b.files, b.refused), (1, 1));
        assert!(b.failed.is_empty() && b.passed.is_empty());
    }

    #[test]
    fn a_walk_cut_before_any_case_reaches_the_supervisor() {
        let b = slot_batch("walk", (0..201).map(|_| "<testsuite/>".into()));
        assert!(b.cut && b.failed.is_empty() && b.passed.is_empty());
    }

    #[test]
    fn escaped_failure_messages_over_the_byte_limit_leave_a_cut_batch() {
        use std::fmt::Write;
        let mut xml = String::from("<testsuite>");
        let file = "f".repeat(200);
        let quotes = "\"".repeat(2000);
        for i in 0..500 {
            let msg = if i < 50 { quotes.as_str() } else { "" };
            write!(xml, "<testcase name='{i:0300}' file='{file}'><failure message='{msg}'/></testcase>").unwrap();
        }
        xml.push_str("</testsuite>");
        let b = slot_batch("escaped", [xml]);
        assert!(b.cut);
        assert_eq!((b.files, b.refused, b.failed.len()), (1, 0, 500));
        assert_eq!(b.failed_files[499], file);
    }

    #[test]
    fn shedding_green_details_leaves_complete_red_results() {
        use std::fmt::Write;
        let mut xml = String::from("<testsuite><testcase name='Q'><failure/></testcase>");
        for i in 0..2000 {
            write!(xml, "<testcase name='{i:0100}'/>").unwrap();
        }
        xml.push_str("</testsuite>");
        let b = slot_batch("green", [xml]);
        assert_eq!(b.failed, ["Q"]);
        assert_eq!(b.passed.len(), 2000);
        assert!(!b.cut && b.refused == 0);
    }

    #[test]
    fn shedding_green_details_after_json_escaping_keeps_the_red_message() {
        use std::fmt::Write;
        let msg = "\"".repeat(2000);
        let mut xml = format!("<testsuite><testcase name='Q'><failure message='{msg}'/></testcase>");
        let suffix = "\"".repeat(99);
        for i in 0..1800 {
            write!(xml, "<testcase name='{i:04}{suffix}'/>").unwrap();
        }
        xml.push_str("</testsuite>");
        let b = slot_batch("green-escaped", [xml]);
        assert!(b.green.is_empty() && !b.cut);
        assert_eq!(b.passed.len(), 1800);
        assert_eq!(b.failed_msgs, [msg]);
    }

    #[test]
    fn oversized_multibyte_failures_keep_aligned_results_and_refusals() {
        use std::fmt::Write;
        let mut xml = String::from("<testsuite>");
        let suffix = "名".repeat(297);
        for i in 0..500 {
            write!(xml, "<testcase name='{i:03}{suffix}' file='{i}.rs'><failure/></testcase>").unwrap();
        }
        xml.push_str("</testsuite>");
        let b = slot_batch("wide", [xml, "<testsuite>".into()]);
        assert_eq!((b.files, b.refused), (2, 1));
        assert!(b.cut && !b.failed.is_empty());
        assert_eq!(b.failed.len(), b.failed_hashes.len());
        assert_eq!(b.failed.len(), b.failed_files.len());
        for (i, id) in b.failed.iter().enumerate() {
            assert_eq!(b.failed_hashes[i], crate::flaky::short_hash(id));
            assert_eq!(b.failed_files[i], format!("{i}.rs"));
        }
    }

    #[test]
    fn base_paths_replace_checkout_paths_and_ignore_its_pins_and_optouts() {
        let d = std::env::temp_dir().join(format!("cipool-base-paths-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::create_dir_all(d.join(".ci-pool")).unwrap();
        fs::write(d.join(".git/HEAD"), "0123456789abcdef0123456789abcdef01234567").unwrap();
        fs::write(d.join(repofile::FILE), "job = 'forged'\nno_rerun_jobs = ['unit']\nno_rerun_tests = ['*']\nresult_paths = ['forged/**']\n").unwrap();
        fs::write(d.join(repofile::JOB_FILE), "from-file\n").unwrap();
        for dir in ["host", "base", "forged"] {
            fs::create_dir_all(d.join(dir)).unwrap();
            fs::write(d.join(dir).join("out.xml"), format!(r#"<testsuite><properties><property name="ci-pool.job" value="from-report"/></properties><testcase name="{dir}"><failure/></testcase><testcase name="pass-{dir}" file="tests/{dir}.py"/></testsuite>"#)).unwrap();
        }
        let scan = |paths| {
            let host = Globs { paths: vec!["host/**".into()], include_green: true, ..Globs::default() };
            let globs = host.with_base_paths(paths).unwrap();
            let line = batch_line(&d, &[], SystemTime::UNIX_EPOCH, &globs).unwrap();
            serde_json::from_str::<Batch>(&line).unwrap()
        };
        let branch = scan(None);
        assert_eq!(branch.failed, ["forged", "host"]);
        assert_eq!(branch.job, "from-report");
        assert_eq!(branch.optout_jobs, ["unit"]);
        assert_eq!(branch.optout_tests, ["*"]);
        for (json, expected) in [(r#"["base/**"]"#, vec!["base", "host"]), ("[]", vec!["host"])] {
            let pr = scan(Some(serde_json::from_str(json)));
            assert_eq!(pr.failed, expected);
            assert!(pr.green.contains(&("pass-host".into(), "tests/host.py".into())));
            assert!(!pr.green.iter().any(|(id, _)| id == "pass-forged"));
            assert!(pr.job.is_empty() && pr.optout_jobs.is_empty() && pr.optout_tests.is_empty());
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn the_job_note_names_the_history_and_turns_the_rerun_off_where_the_settings_of_the_checkout_stand() {
        let d = std::env::temp_dir().join(format!("cipool-job-note-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(d.join(".git")).unwrap();
        fs::write(d.join(".git/HEAD"), "0123456789abcdef0123456789abcdef01234567").unwrap();
        fs::write(d.join("out.xml"), r#"<testsuite><testcase name="t"><failure/></testcase></testsuite>"#).unwrap();
        let scan = |globs: Globs| serde_json::from_str::<Batch>(&batch_line(&d, &[], SystemTime::UNIX_EPOCH, &globs).unwrap()).unwrap();
        let plain = scan(Globs::default());
        assert!(plain.job.is_empty() && plain.optout_jobs.is_empty(), "no note: nothing said");
        fs::write(d.join(crate::jobnote::FILE), "rerun = off\nname = unit-{matrix}\nsurprise = 1\n").unwrap();
        let b = scan(Globs::default());
        assert_eq!((b.job.as_str(), b.optout_jobs.as_slice()), ("unit-{matrix}", ["*".to_string()].as_slice()), "the name goes where main's pin goes, so the matrix part is filled and the history is one");
        fs::create_dir_all(d.join(".ci-pool")).unwrap();
        fs::write(d.join(repofile::JOB_FILE), "from-file\n").unwrap();
        assert_eq!(scan(Globs::default()).job, "unit-{matrix}", "the note names the job before the one-line file does");
        fs::write(d.join("out.xml"), r#"<testsuite><properties><property name="ci-pool.job" value="from-report"/></properties><testcase name="t"><failure/></testcase></testsuite>"#).unwrap();
        assert_eq!(scan(Globs { paths: vec!["out.xml".into()], ..Globs::default() }).job, "from-report", "a report's own name still wins");
        let pr = scan(Globs { base_paths: Some(Vec::new()), ..Globs::default() });
        assert!(pr.job.is_empty() && pr.optout_jobs == ["*"], "a pull request's checkout cannot name the job, but can ask for fewer reruns");
        fs::remove_dir_all(d).unwrap();
    }
}

