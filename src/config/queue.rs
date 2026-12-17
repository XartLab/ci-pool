//! `[queue]`: the merge queue. It has no list of repositories: it follows the `ready-to-merge`
//! label in every repository of the owners.
//!
//! The settings are defined once, in the `queue-settings` crate (`merge-queue/settings/src/lib.rs`),
//! with their defaults and the words the schema shows; this section is that type. Add a
//! setting there; the only thing the pool adds is which accounts the queue serves.
use super::Config;

pub use queue_settings::Settings as Queue;

/// The `[queue]` keys that say where notifications and metrics go: a webhook's address is often
/// its password, and only the supervisor sends.
const HOST_ONLY: [&str; 4] = ["notify_url", "notify_slack_url", "notify_command", "dogstatsd"];

/// The config as the distro gets it: the same, without `HOST_ONLY`. The distro runs no queue, and
/// its copy is read by the job-start hook as the job's own user, so job code can read it too.
pub fn guest_copy(text: &str) -> Result<String, String> {
    let mut all: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
    if let Some(q) = all.get_mut("queue").and_then(toml::Value::as_table_mut) {
        for k in HOST_ONLY {
            q.remove(k);
        }
    }
    toml::to_string(&all).map_err(|e| e.to_string())
}

impl Config {
    /// Every mistake in `[[queue.freeze]]` and `[[queue.schedule]]` (a time that does not read, an
    /// unknown time zone, a condition with no meaning), each naming the entry and the fix. The
    /// Linux half does not run the queue and does not carry what reads them.
    pub fn check_queue(&self) -> Result<(), String> {
        #[cfg(windows)]
        return merge_queue::core::rules::check_settings(&self.queue);
        #[cfg(not(windows))]
        Ok(())
    }
}

#[cfg(windows)]
impl Config {
    /// What the merge queue runs on: its settings, the state directory, and every account that
    /// owns something served (the label search then covers all its repositories).
    pub fn merge_queue(&self) -> merge_queue::Config {
        let mut owners = self.owners.clone();
        for o in self.orgs.iter().cloned().chain(self.repos.iter().filter_map(|r| r.split('/').next().map(str::to_string))) {
            if !owners.iter().any(|x| x.eq_ignore_ascii_case(&o)) {
                owners.push(o);
            }
        }
        merge_queue::Config { state_dir: format!("{}/queue", self.state_dir), owners, queue: self.queue.clone(), repo: Vec::new(), file: String::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, parse_with, DEFAULTS, SAMPLE};

    #[test]
    fn the_built_in_defaults_are_the_types_defaults() {
        let c = parse_with(&SAMPLE.replace("[env]", "[queue]\n[env]"), DEFAULTS).unwrap();
        assert_eq!(c.queue, Queue::default());
    }

    #[test]
    fn the_guest_copy_has_no_address_or_command_the_queue_sends_to() {
        let keys = "notify_url = \"https://hooks.example/tok-1\"\nnotify_slack_url = \"https://hooks.slack.com/services/tok-2\"\nnotify_command = \"curl tok-3\"\ndogstatsd = \"tok-4:8125\"\n";
        let in_section = SAMPLE.replace("[env]", &format!("[queue]\nbatch_max = 7\n{keys}[env]"));
        let dotted = format!("queue.notify_url = \"https://hooks.example/tok-5\"\n{SAMPLE}");
        for text in [in_section, dotted, SAMPLE.to_string()] {
            let copy = guest_copy(&text).unwrap();
            assert!(!copy.contains("tok-"), "{copy}");
            let (mut whole, guest) = (parse(&text).unwrap(), parse(&copy).unwrap());
            let q = &mut whole.queue;
            (q.notify_url, q.notify_slack_url, q.notify_command, q.dogstatsd) = Default::default();
            assert_eq!(format!("{whole:?}"), format!("{guest:?}"));
        }
        assert!(guest_copy("not = [toml").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_queue_runs_on_the_settings_and_every_served_account() {
        let c = parse(&SAMPLE.replace("[env]", "[queue]\nbatch_max = 7\nstatus_comments = \"outcomes\"\n[env]")).unwrap();
        let q = c.merge_queue();
        assert_eq!((q.queue.batch_max, q.queue.status_comments, q.state_dir.as_str(), q.owners.as_slice()), (7, queue_settings::StatusComments::Outcomes, "state/queue", &["o".to_string()][..]));
        assert!(parse(&SAMPLE.replace("[env]", "[queue]\nbogus = 1\n[env]")).is_err());
    }
}
