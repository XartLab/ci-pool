//! Which workflow a run belongs to, and the keys a test's health and a job's last report are kept
//! under. A test's identity is repository, branch, workflow, job and name: two workflows that each
//! have a job called `test` do not share a history. `Scope` is the one place that identity is
//! built: the key of a test's health, of a job's last report and the match of a per-commit
//! record all come from it, so a key without the workflow cannot be written by accident.
//! Records made before the workflow was known have none (`Scope::legacy`): the first result with
//! a workflow moves its test's record under the workflow's key once, and a record that stays
//! under the legacy key belongs to no workflow and answers for none.

/// The workflow file of a run (`ci.yml` from `.github/workflows/ci.yml@refs/heads/main`), or its
/// name when GitHub gave no path. At most 100 characters: it is part of a key.
pub fn of_run(run: &serde_json::Value) -> String {
    let path = run["path"].as_str().unwrap_or("");
    let file = path.split('@').next().unwrap_or("").rsplit('/').next().unwrap_or("");
    let w = if file.is_empty() { run["name"].as_str().unwrap_or("") } else { file };
    w.chars().filter(|c| !c.is_control()).take(100).collect()
}

/// Where results come from: repository, branch, workflow file and job. Add a test's hash and it
/// is the identity of a test. `workflow` is empty for a result recorded before it was known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope<'a> {
    pub repo: &'a str,
    pub branch: &'a str,
    pub workflow: &'a str,
    pub job: &'a str,
}

impl<'a> Scope<'a> {
    pub fn new(repo: &'a str, branch: &'a str, workflow: &'a str, job: &'a str) -> Self {
        Scope { repo, branch, workflow, job }
    }

    /// The same place as recorded before workflows were told apart.
    pub fn legacy(self) -> Self {
        Scope { workflow: "", ..self }
    }

    /// Key of one test's health: `repo \t branch \t job \t hash`, and `\t workflow` when known.
    pub fn health_key(&self, hash: &str) -> String {
        let k = format!("{}\t{}\t{}\t{hash}", self.repo, self.branch, self.job);
        if self.workflow.is_empty() {
            k
        } else {
            format!("{k}\t{}", self.workflow)
        }
    }

    /// Key of the job's last report (for dormancy).
    pub fn job_key(&self) -> String {
        let k = format!("{}\t{}\t{}", self.repo, self.branch, self.job);
        if self.workflow.is_empty() {
            k
        } else {
            format!("{k}\t{}", self.workflow)
        }
    }

    /// Whether a per-commit record (repository, job, workflow) is this scope's. The branch is not
    /// part of it: a commit is the same commit on every branch.
    pub fn holds(&self, repo: &str, job: &str, workflow: &str) -> bool {
        self.repo == repo && self.job == job && self.workflow == workflow
    }
}

/// A health key taken apart: (repo, branch, job, workflow). The hash is the fourth part.
pub fn split_hkey(k: &str) -> Option<(&str, &str, &str, &str)> {
    let mut it = k.split('\t');
    let (repo, branch, job, _hash) = (it.next()?, it.next()?, it.next()?, it.next()?);
    Some((repo, branch, job, it.next().unwrap_or("")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_workflow_is_the_file_of_the_path_or_else_the_name() {
        assert_eq!(of_run(&json!({"path": ".github/workflows/ci.yml@refs/heads/main", "name": "CI"})), "ci.yml");
        assert_eq!(of_run(&json!({"path": ".github/workflows/ci.yml"})), "ci.yml");
        assert_eq!(of_run(&json!({"name": "CI"})), "CI");
        assert_eq!(of_run(&json!({})), "");
        assert_eq!(of_run(&json!({"name": "a".repeat(300)})).len(), 100);
    }

    #[test]
    fn keys_carry_the_workflow_only_when_known_and_come_apart_again() {
        assert_eq!(Scope::new("o/r", "main", "", "t").health_key("ab"), "o/r\tmain\tt\tab");
        let k = Scope::new("o/r", "main", "ci.yml", "t").health_key("ab");
        assert_eq!(split_hkey(&k), Some(("o/r", "main", "t", "ci.yml")));
        assert_eq!(split_hkey("o/r\tmain\tt\tab"), Some(("o/r", "main", "t", "")));
        assert_ne!(Scope::new("o/r", "main", "a.yml", "t").job_key(), Scope::new("o/r", "main", "b.yml", "t").job_key());
        let w = Scope::new("o/r", "main", "a.yml", "t");
        assert_eq!(w.legacy().health_key("ab"), "o/r\tmain\tt\tab");
        assert!(w.holds("o/r", "t", "a.yml") && !w.holds("o/r", "t", "") && !w.holds("o/r", "t", "b.yml"));
    }
}
