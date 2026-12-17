//! The files of the state directory that the pool reads when it starts, other than the test
//! history (`flaky::kept`, which has a rule of its own: it runs in memory until its file reads).
//! None of them may stop the start: a file that cannot be read (another program holds it open,
//! no access) or does not parse gives its default, said in the log and by `doctor`
//! (`problems`). Each default costs something small (sizes learnt again, a list of leftovers
//! written again) and is replaced by the next write.

use serde::de::DeserializeOwned;

/// What reading a state file gave.
#[derive(Debug, PartialEq)]
enum Probe {
    Missing,
    Fine,
    Unreadable(String),
    Unparsed(String),
}

fn probe_json<T: DeserializeOwned>(path: &str) -> Probe {
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Probe::Missing,
        Err(e) => Probe::Unreadable(e.to_string()),
        Ok(b) => match serde_json::from_slice::<T>(&b) {
            Ok(_) => Probe::Fine,
            Err(e) => Probe::Unparsed(e.to_string()),
        },
    }
}

/// A file of text: it only has to read.
fn probe_text(path: &str) -> Probe {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Probe::Missing,
        Err(e) => Probe::Unreadable(e.to_string()),
        Ok(_) => Probe::Fine,
    }
}

/// The files, what reads each, and what the pool does without it.
const FILES: &[(&str, fn(&str) -> Probe, &str)] = &[
    ("peaks.json", probe_json::<crate::peaks::Peaks>, "jobs start at the size of their label until they have run again and been measured"),
    ("times.json", probe_json::<crate::peaks::Peaks>, "how long jobs of each kind waited is learnt again"),
    ("day.json", probe_json::<crate::vitals::Ledger>, "the summary of the last 24 hours starts empty"),
    ("quarantine.json", probe_json::<crate::quarantine::Store>, "no test is quarantined or skipped, and `ci-pool tests quarantine` refuses until it reads"),
    ("test-runs.json", probe_json::<crate::flaky::SavedRuns>, "the pool must look up existing checks on GitHub"),
    ("served.json", probe_json::<Vec<(String, String)>>, "scale sets an earlier run created are not known, so those of repositories that left are not removed until it is written again"),
    ("carry.txt", probe_text, "the runs the last run left to report or run again are forgotten"),
    ("found.json", probe_json::<crate::discover::Kept>, "the repositories found by the last look are served only after the first look of this run ends"),
    ("attention.json", probe_json::<serde_json::Value>, "what needs a person starts empty and is written again at the next pass, with its start counted from then"),
    (crate::wsl::STOPPED_FILE, probe_json::<crate::wsl::StoppedRecord>, "the time of the last stop of the distro is not known, so the gap between two stops counts from the start"),
    ("distro-closed.json", probe_json::<super::distro::ClosedRecord>, "a program of an earlier run that still works on the distro's image is not known of, and the distro is not held closed for it"),
];

/// What is wrong with the files that the start reads, as `(level, what, fix)`. A file that is not
/// there is not wrong. `found.json` that is old is said too: it is served all the same.
pub(super) fn problems(state_dir: &str, now: u64) -> Vec<(&'static str, String, String)> {
    problems_with(state_dir, &crate::attention::record_dir(), now)
}

/// `problems`, with the directory of the supervisor's record (beside the program) given.
fn problems_with(state_dir: &str, record_dir: &std::path::Path, now: u64) -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    // The record of where the supervisor runs is beside the program, not in the state directory: it has to be found with no config.
    let record = record_dir.join(crate::attention::RUN_RECORD).to_string_lossy().into_owned();
    for (what, e) in [probe_json::<crate::attention::Running>(&record)].into_iter().filter_map(|p| match p {
        Probe::Unreadable(e) => Some(("cannot be read", e)),
        Probe::Unparsed(e) => Some(("does not parse", e)),
        _ => None,
    }) {
        out.push(("WARN", format!("{} {what} ({e}): `ci-pool` and `ci-pool doctor` cannot find the pool's files while the config does not load", crate::attention::RUN_RECORD), "nothing to do: the next start of the supervisor writes it again; delete it to stop this line".to_string()));
    }
    for (name, probe, without) in FILES {
        match probe(&format!("{state_dir}/{name}")) {
            Probe::Missing | Probe::Fine => {}
            Probe::Unreadable(e) => out.push(("WARN", format!("state file {name} cannot be read ({e}): the pool starts without it, so {without}"), "close what holds it open (a backup or virus scan, another program) or give the pool's user read access; it is read at start, so restart the pool".to_string())),
            Probe::Unparsed(e) => out.push(("WARN", format!("state file {name} does not parse ({e}): the pool starts without it, so {without}"), "nothing to do: the next write replaces it; delete it to stop this line".to_string())),
        }
    }
    if let Ok(Some(k)) = crate::discover::Kept::load(state_dir) {
        let age = now.saturating_sub(k.at);
        if age >= crate::discover::FOUND_STALE_SECS {
            out.push(("WARN", format!("discovery: the {} repositories served come from a look that ended {} hours ago (found.json), and no look has ended since", k.found.repos.len(), age / 3600), "the pool serves them until a look ends whole: see `github:` above and `ci-pool discover` for why it does not (GitHub unreachable, a token that cannot list the accounts)".to_string()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-statefiles-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_file_that_is_missing_is_not_wrong_and_one_that_does_not_read_or_parse_is_said() {
        let d = dir("problems");
        let s = d.to_str().unwrap();
        assert!(problems(s, 1_800_000_000).is_empty(), "an empty state directory: nothing wrong");
        std::fs::write(d.join("peaks.json"), b"{not json").unwrap();
        std::fs::create_dir(d.join("day.json")).unwrap(); // cannot be read
        std::fs::write(d.join("served.json"), b"[[\"a\",\"b\"]]").unwrap(); // fine
        std::fs::write(d.join("carry.txt"), b"anything").unwrap(); // fine
        let p = problems(s, 1_800_000_000);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].1.contains("peaks.json does not parse") && p[0].1.contains("jobs start at the size of their label"), "{p:?}");
        assert!(p[1].1.contains("day.json cannot be read") && p[1].2.contains("restart the pool"), "{p:?}");
        // What found.json holds is served however old, and the age is said.
        let kept = crate::discover::Kept { owners: vec!["me".into()], pool: "cp".into(), at: 1_800_000_000 - 3 * 86_400, found: Default::default() };
        kept.save(s).unwrap();
        let p = problems(s, 1_800_000_000);
        assert!(p.iter().any(|x| x.1.contains("ended 72 hours ago") && x.1.contains("found.json")), "{p:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_record_of_where_the_supervisor_runs_is_probed_beside_the_program() {
        let (state, program) = (dir("rec-state"), dir("rec-program"));
        let s = state.to_str().unwrap();
        assert!(problems_with(s, &program, 1_800_000_000).is_empty(), "no record: nothing wrong");
        crate::attention::write_record(&program, "C:/x/ci-pool.toml", s, 1, 1_800_000_000).unwrap();
        assert!(problems_with(s, &program, 1_800_000_000).is_empty());
        std::fs::write(program.join(crate::attention::RUN_RECORD), b"{not json").unwrap();
        let p = problems_with(s, &program, 1_800_000_000);
        assert!(p.len() == 1 && p[0].1.contains("ci-pool-run.json does not parse") && p[0].1.contains("while the config does not load"), "{p:?}");
        std::fs::remove_file(program.join(crate::attention::RUN_RECORD)).unwrap();
        std::fs::create_dir(program.join(crate::attention::RUN_RECORD)).unwrap();
        assert!(problems_with(s, &program, 1_800_000_000)[0].1.contains("cannot be read"));
        let _ = (std::fs::remove_dir_all(&state), std::fs::remove_dir_all(&program));
    }

    #[test]
    fn the_pool_starts_whatever_state_file_cannot_be_read() {
        // Every file it reads at start is unreadable (a directory stands in its place): the start goes on, with defaults.
        let d = dir("start");
        for name in ["peaks.json", "times.json", "day.json", "quarantine.json", "served.json", "carry.txt", "found.json", "attention.json", "tests.json"] {
            std::fs::create_dir(d.join(name)).unwrap();
        }
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = d.to_string_lossy().into_owned();
        let mut pool = Pool::new(cfg, d.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(Gh::for_program("t".into(), "gh")));
        pool.load_carry();
        assert!(pool.reruns.list.is_empty());
        let u = pool.ledger.unread().expect("the test history runs in memory");
        assert!(u.cause.contains("cannot be read"), "{u:?}");
        assert_eq!(problems(&pool.cfg.state_dir, now()).len(), 8, "each one but the test history is said by doctor");
        let _ = std::fs::remove_dir_all(&d);
    }
}
