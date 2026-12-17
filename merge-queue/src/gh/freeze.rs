//! What GitHub and the state directory say about stopping a queue: the freezing issue, and what
//! the scopes of freezes and merge schedules may ask about each ready pull request.
use super::*;
use crate::core::{Facts, Labelled, Rules};

/// An open issue with this label on a repository stops its queue.
pub const FREEZE_LABEL: &str = "merge-freeze";

/// GraphQL for the open issues carrying the freeze label. Asked of `issues`, not of the REST
/// issues list: that list holds pull requests too, newest first, so a page of pull requests can
/// hide an older freezing issue on a page not read.
pub const FREEZE_QUERY: &str = "query($o:String!,$r:String!,$l:String!){repository(owner:$o,name:$r){issues(first:20,states:OPEN,labels:[$l],orderBy:{field:CREATED_AT,direction:ASC}){nodes{number title}}}}";

/// The freezing issue, if any: the oldest open issue with the label. An answer that has no list
/// of issues is an error, never "not frozen": a reading that failed must not let a merge through.
pub fn freeze_from(v: &Value) -> Result<Option<String>, String> {
    let nodes = v["data"]["repository"]["issues"]["nodes"].as_array().ok_or("freeze check: GitHub's answer has no list of issues, so the repository is treated as frozen")?;
    let Some(i) = nodes.iter().filter(|i| i["number"].is_u64()).min_by_key(|i| i["number"].as_u64().unwrap_or(u64::MAX)) else { return Ok(None) };
    let title: String = i["title"].as_str().unwrap_or("").chars().take(60).collect();
    Ok(Some(format!("frozen by #{} ({title}): close that issue to resume merging", i["number"])))
}

pub use super::facts::facts_in;

/// What the rules of a queue need besides GitHub: where its pause, its freezes and its merge
/// schedules are read from (none: nothing is stopped).
#[derive(Default)]
pub struct Rulebook {
    pub source: Option<crate::holds::Source>,
    /// What was last said about the file the rules come from (a restore, or why it cannot be
    /// read), so each is said once.
    pub said: String,
    /// The final judge hands these rows to the local hold check once, in this step.
    pub(super) landing: Option<BTreeMap<u64, Facts>>,
}

impl Reader {
    /// The final hold uses exactly the facts the protections just judged. During
    /// selection the labelled list and the stack walk together cover the queue.
    pub fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        if let Some(rows) = self.rulebook.landing.take() {
            return Ok(rows);
        }
        let mut rows = facts_in(&self.labelled_all()?, prs);
        for p in prs {
            if let std::collections::btree_map::Entry::Vacant(slot) = rows.entry(p.number) {
                if let Some(f) = self.stack.member_facts(p.number) {
                    slot.insert(f);
                }
            }
        }
        Ok(rows)
    }

    pub fn frozen(&mut self) -> Result<Option<String>, String> {
        let (owner, name) = self.names.repo.split_once('/').map(|(o, n)| (o.to_string(), n.to_string())).ok_or("repository name has no owner")?;
        let v = self.graphql(FREEZE_QUERY, json!({"o": owner, "r": name, "l": FREEZE_LABEL}))?;
        freeze_from(&v)
    }

    /// The rules as the file and the config say them this moment, and this moment (a local read):
    /// see `Hub::rules_now`. Nothing without a source: nothing is read from anywhere.
    pub fn rules_now(&self) -> Result<Option<(Rules, u64)>, String> {
        self.rulebook.source.as_ref().map(|s| s.rules_now()).transpose()
    }

    pub fn rules(&mut self) -> Result<Rules, String> {
        self.rulebook.landing = None;
        let got = self.rulebook.source.as_ref().map_or_else(|| Ok(Rules::default()), |s| s.rules());
        let said = match &got {
            Ok(r) => r.notice.clone().unwrap_or_default(),
            Err(e) => e.clone(),
        };
        if said != self.rulebook.said {
            self.note = Some(if said.is_empty() { "pauses and freezes can be read again".to_string() } else { said.clone() });
            self.rulebook.said = said;
        }
        got
    }
}

/// The three questions of a `Hub` that every kind of hub answers through its reader.
macro_rules! stops_of_reader {
    () => {
        fn frozen(&mut self) -> Result<Option<String>, String> {
            self.0.frozen()
        }
        fn rules(&mut self) -> Result<crate::core::Rules, String> {
            self.0.rules()
        }
        fn rules_now(&mut self) -> Result<Option<(crate::core::Rules, u64)>, String> {
            self.0.rules_now()
        }
        fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, crate::core::Facts>, String> {
            self.0.facts(prs)
        }
    };
}
pub(super) use stops_of_reader;

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(nodes: Value) -> Value {
        json!({"data": {"repository": {"issues": {"nodes": nodes}}}})
    }

    #[test]
    fn the_oldest_open_freezing_issue_is_named() {
        assert_eq!(freeze_from(&answer(json!([]))), Ok(None));
        let got = freeze_from(&answer(json!([{"number": 12, "title": "incident"}, {"number": 8, "title": "release window"}])));
        assert_eq!(got, Ok(Some("frozen by #8 (release window): close that issue to resume merging".into())));
    }

    #[test]
    fn an_answer_that_cannot_be_read_is_an_error_not_a_thaw() {
        assert!(freeze_from(&json!({})).is_err());
        assert!(freeze_from(&json!({"data": {"repository": null}})).is_err());
        assert!(freeze_from(&json!({"data": {"repository": {"issues": null}}})).is_err());
        assert!(freeze_from(&answer(Value::Null)).is_err());
    }

    #[test]
    fn the_oldest_open_freezing_issue_is_the_freeze_and_a_failed_read_is_not_a_thaw() {
        assert_eq!(freeze_from(&answer(json!([]))), Ok(None));
        let got = freeze_from(&answer(json!([{"number": 12, "title": "incident"}, {"number": 8, "title": "release window"}])));
        assert_eq!(got, Ok(Some("frozen by #8 (release window): close that issue to resume merging".into())));
        assert!(freeze_from(&json!({})).is_err());
        assert!(freeze_from(&json!({"data": {"repository": null}})).is_err());
        assert!(freeze_from(&json!({"data": {"repository": {"issues": null}}})).is_err());
    }

    #[test]
    fn the_freeze_question_asks_for_issues_only_and_is_not_a_page_of_the_pull_request_list() {
        assert!(FREEZE_QUERY.contains("issues(") && !FREEZE_QUERY.contains("pullRequests"));
        assert!(FREEZE_QUERY.contains("states:OPEN") && FREEZE_QUERY.contains("labels:[$l]"));
    }

    fn listed(n: u64, author: &str, labels: &[&str]) -> Labelled {
        Labelled { number: n, base: "main".into(), author: author.into(), labels: labels.iter().map(|l| l.to_string()).collect(), ..Labelled::default() }
    }

    #[test]
    fn the_facts_of_a_pull_request_are_its_labels_author_and_base_from_the_listing_already_read() {
        let listing = vec![listed(4, "dependabot[bot]", &["release", "ready-to-merge"]), listed(5, "", &[])];
        let f = facts_in(&listing, &[Pr { number: 4, head_sha: "h".into() }, Pr { number: 5, head_sha: "h".into() }, Pr { number: 6, head_sha: "h".into() }]);
        assert_eq!(f[&4], Facts { base: "main".into(), author: "dependabot[bot]".into(), labels: vec!["release".into(), "ready-to-merge".into()], ..Default::default() });
        assert_eq!((f[&5].author.as_str(), f[&5].labels.len()), ("", 0));
        assert!(!f.contains_key(&6), "a pull request the listing does not hold has no facts");
    }

    #[test]
    fn the_facts_do_not_depend_on_the_order_of_the_listing() {
        let listing = vec![listed(9, "a", &["x"]), listed(2, "b", &["y"]), listed(5, "c", &[])];
        let f = facts_in(&listing, &[Pr { number: 2, head_sha: "h".into() }, Pr { number: 9, head_sha: "h".into() }, Pr { number: 5, head_sha: "h".into() }]);
        assert_eq!(f.iter().map(|(n, x)| (*n, x.author.as_str())).collect::<Vec<_>>(), vec![(2, "b"), (5, "c"), (9, "a")]);
    }

    #[test]
    fn the_facts_are_those_of_the_pull_requests_asked_about_and_not_of_every_open_one() {
        let listing: Vec<Labelled> = (1..=50).map(|n| listed(n, "a", &["x"])).collect();
        let got = facts_in(&listing, &[Pr { number: 7, head_sha: "h7".into() }, Pr { number: 9, head_sha: "h9".into() }]);
        assert_eq!(got.keys().copied().collect::<Vec<_>>(), vec![7, 9]);
    }

    #[test]
    fn a_hub_asks_the_file_for_the_rules_right_before_it_acts_and_needs_no_request_for_it() {
        let d = std::env::temp_dir().join(format!("mq-pausenow-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&d);
        let names = Names { repo: "o/r".into(), base: "main".into(), label: "ready".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
        let mut reader = Reader::new(names, "token");
        reader.rulebook.source = Some(crate::holds::Source::new(&queue_settings::Settings::default(), &d, "o/r", "main"));
        let mut hub = ReadOnly(reader);
        let pause = |hub: &mut ReadOnly| Hub::rules_now(hub).map(|r| r.map(|(rules, _)| rules.pause.map(|p| p.reason)));
        assert_eq!(pause(&mut hub), Ok(Some(None)));
        crate::holds::pause(&d, None, None, "CI incident", crate::now()).unwrap();
        assert_eq!(pause(&mut hub), Ok(Some(Some("CI incident".into()))));
        // Without a source nothing can be paused by a person.
        let mut plain = ReadOnly(Reader::new(Names { repo: "o/r".into(), base: "main".into(), label: "r".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() }, "t"));
        assert_eq!(Hub::rules_now(&mut plain), Ok(None), "nothing is read from anywhere, so there is nothing newer than the step's own reading");
        let _ = std::fs::remove_dir_all(&d);
    }
}
