//! `ci-pool queue-info`.
use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// What the merge queue told CI about a batch (pull requests, scopes, base), read from the git note on its test commit
    #[command(display_order = 26)]
    QueueInfo(QueueInfo),
}

pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::QueueInfo(a) => match a.base().and_then(|b| merge_queue::info::read(&a.dir, &a.sha, &merge_queue::scopes::note_ref(&a.notes_ref, &b), a.fetch)) {
            Ok(meta) => {
                println!("{}", meta.json());
                // Under GitHub Actions the same goes to the step's outputs: `queue_metadata`, `merge_queue`.
                if let Ok(out) = std::env::var("GITHUB_OUTPUT") {
                    use std::io::Write;
                    let wrote = std::fs::OpenOptions::new().append(true).open(&out).and_then(|mut f| f.write_all(meta.outputs(&a.merge_queue_scope).as_bytes()));
                    if let Err(e) = wrote {
                        eprintln!("write {out}: {e}");
                        return 1;
                    }
                }
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
    }
}

/// The base branch a test branch of the queue (`merge-queue/test/<base>`, the base's `@` written `%40`, and `@<slot>` after
/// it for a slot after the first) was built for.
fn base_of_ref(r: &str) -> Option<String> {
    r.strip_prefix("merge-queue/test/").map(|part| queue_settings::base_of_part(queue_settings::without_slot(part)))
}

impl QueueInfo {
    fn base(&self) -> Result<String, String> {
        let from_ref = std::env::var("GITHUB_REF_NAME").ok().and_then(|r| base_of_ref(&r));
        self.base.clone().or(from_ref).ok_or_else(|| "which queue? pass --base BRANCH (the base branch the batch was built for) | on GitHub Actions it is read from GITHUB_REF_NAME of a merge-queue/test/<base> build".to_string())
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct QueueInfo {
    /// The checkout to read.
    #[arg(long, default_value = ".", allow_hyphen_values = true)]
    pub dir: String,
    /// The test commit of the batch.
    #[arg(long, default_value = "HEAD", allow_hyphen_values = true)]
    pub sha: String,
    /// `notes_ref` of `[queue.scopes]`: the notes live on `refs/notes/<this>/<base>`.
    #[arg(long, default_value = "ci-pool")]
    pub notes_ref: String,
    /// The base branch of the queue (its note lives on `<notes-ref>/<base>`). Default: the name
    /// of the test branch GitHub Actions is building (`merge-queue/test/<base>`).
    #[arg(long, allow_hyphen_values = true)]
    pub base: Option<String>,
    /// `merge_queue_scope` of `[queue.scopes]`: the output that says this build is a queue batch.
    #[arg(long, default_value = "merge-queue")]
    pub merge_queue_scope: String,
    /// Fetch the notes from origin first (a checkout does not fetch notes by itself).
    #[arg(long)]
    pub fetch: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    #[test]
    fn queue_info_reads_head_of_the_current_directory_by_default() {
        let Cmd::QueueInfo(q) = part::<Cmd>("queue-info").unwrap();
        assert_eq!(q, QueueInfo { dir: ".".into(), sha: "HEAD".into(), notes_ref: "ci-pool".into(), base: None, merge_queue_scope: "merge-queue".into(), fetch: false });
        let Cmd::QueueInfo(q) = part::<Cmd>("queue-info --fetch --sha abc --notes-ref x --dir /w").unwrap();
        assert_eq!((q.fetch, q.sha.as_str(), q.notes_ref.as_str(), q.dir.as_str()), (true, "abc", "x", "/w"));
    }

    #[test]
    fn the_base_is_read_back_from_the_test_branch_of_any_slot_and_any_base_name() {
        for (r, base) in [("merge-queue/test/main", Some("main")), ("merge-queue/test/main@2", Some("main")), ("merge-queue/test/rel/1", Some("rel/1")), ("merge-queue/test/main%401", Some("main@1")), ("merge-queue/test/main%401@3", Some("main@1")), ("merge-queue/test/a%2540b", Some("a%40b")), ("feature/x", None)] {
            assert_eq!(base_of_ref(r).as_deref(), base, "{r}");
        }
    }
}
