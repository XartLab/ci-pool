//! What the queue knows of each open pull request that the pass's list of labelled ones does not
//! say: its head, labels, draft flag and when GitHub last changed it. One listing sorted by update
//! time, read down to the last time seen, brings every change (an unchanged one is answered "not
//! modified"); a pull request the listing has not named is read once. This is where `updated_at`
//! comes from in every configuration (entry, landing and protections alike).
use super::conditions::{Open, open_from};
use super::facts::Api;
use super::wire::Path;
use serde_json::Value;
use std::collections::HashMap;

/// A listing read less than this many seconds ago is not read again.
const KEEP_SECS: i64 = 5;
/// The most pull requests remembered (a listing of a first look at very many open ones is not).
const MOST: usize = 20_000;
/// The most pages of one listing: GitHub pages the listing the same way, a ceiling avoids a
/// server that ignores `page`.
const PAGES: u32 = 1000;

struct Listing {
    at: i64,
    since: String,
    deep: bool,
    opens: Vec<Open>,
    bodies: Vec<(u64, String)>,
    newest: String,
}

/// What a listing says: the changed pull requests (newest first), their descriptions, and the
/// newest change.
pub struct Recent {
    pub opens: Vec<Open>,
    pub bodies: Vec<(u64, String)>,
    pub newest: String,
}

#[derive(Default)]
pub struct Opens {
    map: HashMap<u64, Open>,
    cursor: String,
    listing: Option<Listing>,
    /// A listing that failed is not asked again for a moment either.
    failed: Option<(i64, String)>,
}

/// The entries of one page of the listing sorted by update time that changed since `since`, and
/// whether the listing has reached what was seen before (the rest is older: not read).
pub fn take_changed(page: Vec<Value>, since: &str) -> (Vec<Value>, bool) {
    let n = page.iter().take_while(|p| since.is_empty() || p["updated_at"].as_str().is_some_and(|u| u >= since)).count();
    let done = n < page.len();
    (page.into_iter().take(n).collect(), done)
}

impl Opens {
    /// The pull requests changed since `since` (empty: all of them when `deep`, else the first
    /// page only), newest first. A listing read a moment ago serves a later question that wants
    /// no more than it holds.
    pub fn recent(&mut self, api: &mut dyn Api, since: &str, deep: bool) -> Result<Recent, String> {
        let now = api.now();
        if let Some((at, e)) = &self.failed {
            if now - at < KEEP_SECS {
                return Err(e.clone());
            }
        }
        if let Some(l) = &self.listing {
            if now - l.at < KEEP_SECS && l.since.as_str() <= since && (l.deep || !deep || !since.is_empty()) {
                let keep = |o: &Open| since.is_empty() || o.updated_at.as_str() >= since;
                let opens: Vec<Open> = l.opens.iter().filter(|o| keep(o)).cloned().collect();
                let bodies = l.bodies.iter().filter(|(n, _)| opens.iter().any(|o| o.number == *n)).cloned().collect();
                return Ok(Recent { opens, bodies, newest: l.newest.clone() });
            }
        }
        let path = Path::repo(&api.repo()).then("/pulls").query("state", "open").query("base", &api.base()).query("sort", "updated").query("direction", "desc");
        let r = self.fetch(api, &path, since, deep);
        if let Err(e) = &r {
            self.failed = Some((now, e.clone()));
        }
        let (out, bodies_unused) = r?;
        let _ = bodies_unused;
        self.finish(now, since, deep, out)
    }

    fn fetch(&mut self, api: &mut dyn Api, path: &Path, since: &str, deep: bool) -> Result<(Vec<Value>, ()), String> {
        let mut out: Vec<Value> = Vec::new();
        use super::paging::{walk, Step};
        walk(PAGES, |n| {
            let Value::Array(page) = api.get(&path.clone().query("per_page", "100").query_num("page", u64::from(n)))? else {
                return Err(format!("{path}: missing open pull requests"));
            };
            let (take, done) = take_changed(page, since);
            let step = if done || take.len() < 100 || (since.is_empty() && !deep) { Step::Done(()) } else { Step::more(&take) };
            out.extend(take);
            Ok(step)
        }, |cut| cut.why("listing open pull requests", || format!("{path}: still more open pull requests after {PAGES} pages")))?;
        Ok((out, ()))
    }

    fn finish(&mut self, now: i64, since: &str, deep: bool, out: Vec<Value>) -> Result<Recent, String> {
        self.failed = None;
        let newest = out.first().and_then(|p| p["updated_at"].as_str()).unwrap_or(since).to_string();
        let bodies: Vec<(u64, String)> = out.iter().filter_map(|p| Some((p["number"].as_u64()?, p["body"].as_str()?.to_string()))).collect();
        let opens = open_from(&out);
        self.listing = Some(Listing { at: now, since: since.to_string(), deep, opens: opens.clone(), bodies: bodies.clone(), newest: newest.clone() });
        Ok(Recent { opens, bodies, newest })
    }

    /// Takes in what the listing says changed since the last look (the first look reads the first
    /// page only; a pull request it does not name is read once when it is asked for).
    pub fn sync(&mut self, api: &mut dyn Api) {
        let since = self.cursor.clone();
        if let Ok(r) = self.recent(api, &since, false) {
            self.apply(r.opens, r.newest);
        }
    }

    /// Takes in a list of pull requests as listed (number, head, base, `updated_at`, labels, draft,
    /// author: all that is used of them), whatever its source: the consumers read only `get`, so
    /// the listing of labelled pull requests the shared reader makes can be swapped in for `sync`.
    /// This file stays for what that reader does not give: the unlabelled ones `auto_queue` looks at.
    pub fn apply(&mut self, list: Vec<Open>, newest: String) {
        for o in list {
            self.insert(o);
        }
        self.cursor = newest;
    }

    pub fn insert(&mut self, o: Open) {
        if self.map.len() >= MOST {
            self.map.clear();
        }
        self.map.insert(o.number, o);
    }

    /// What is known of this pull request at this head.
    pub fn get(&self, number: u64, head: &str) -> Option<&Open> {
        self.map.get(&number).filter(|o| o.head == head)
    }

    /// When GitHub last changed the pull request, whatever its head; None when it is not known.
    pub fn updated_of(&self, number: u64) -> Option<&str> {
        self.map.get(&number).map(|o| o.updated_at.as_str())
    }

    /// When GitHub last changed the pull request at this head; empty when not known.
    pub fn updated(&self, number: u64, head: &str) -> String {
        self.get(number, head).map(|o| o.updated_at.clone()).unwrap_or_default()
    }

    pub fn retain(&mut self, keep: &std::collections::HashSet<u64>) {
        self.map.retain(|n, _| keep.contains(n));
    }

    /// One read of a pull request the listing has not named: None when it is closed, on another
    /// base or gone; the description is returned for `Depends-On`.
    pub fn read_one(&mut self, api: &mut dyn Api, n: u64) -> Result<Option<(Open, String)>, String> {
        match api.get(&Path::repo(&api.repo()).then("/pulls").num(n)) {
            Ok(v) if v["state"].as_str() == Some("open") && v["base"]["ref"].as_str() == Some(api.base().as_str()) => {
                let body = v["body"].as_str().unwrap_or("").to_string();
                let o = open_from(&[v]).into_iter().next();
                if let Some(o) = &o {
                    self.insert(o.clone());
                }
                Ok(o.map(|o| (o, body)))
            }
            Ok(_) => Ok(None),
            Err(e) if e.contains(": 404 ") => Ok(None),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::facts::tests::FakeApi;
    use serde_json::json;

    fn page(ts: &[&str]) -> Value {
        Value::Array(ts.iter().enumerate().map(|(i, t)| json!({"number": i + 1, "updated_at": t, "body": "b", "head": {"sha": format!("h{}", i + 1)}, "labels": []})).collect())
    }

    #[test]
    fn the_listing_by_update_time_is_read_only_down_to_the_last_time_seen() {
        let page = |ts: &[&str]| ts.iter().map(|t| json!({"updated_at": t})).collect::<Vec<_>>();
        let (got, done) = take_changed(page(&["2026-03-02T00:00:00Z", "2026-03-01T00:00:00Z", "2026-02-01T00:00:00Z"]), "2026-03-01T00:00:00Z");
        assert_eq!((got.len(), done), (2, true), "the one at the last time seen is looked at again (its facts are remembered), the older stop it");
        let (got, done) = take_changed(page(&["2026-03-02T00:00:00Z"]), "2026-03-02T00:00:00Z");
        assert_eq!((got.len(), done), (1, false), "an unchanged listing is one page, answered 'not modified'");
        let (got, done) = take_changed(page(&["a", "b"]), "");
        assert_eq!((got.len(), done), (2, false), "the first look reads everything");
    }

    #[test]
    fn updated_at_comes_from_one_listing_whatever_is_configured_and_a_second_question_costs_nothing() {
        let mut api = FakeApi::default().on("/repos/o/r/pulls?state=open", page(&["2026-03-02T00:00:00Z", "2026-03-01T00:00:00Z"]));
        let mut opens = Opens::default();
        opens.sync(&mut api);
        assert_eq!(opens.updated(1, "h1"), "2026-03-02T00:00:00Z");
        assert_eq!(opens.updated(1, "other"), "", "another head is not this pull request");
        let asked = api.asked.len();
        let again = opens.recent(&mut api, "2026-03-01T00:00:00Z", false).unwrap();
        assert_eq!((api.asked.len(), again.opens.len()), (asked, 2), "served from the listing read a moment ago");
        api.clock = 10;
        opens.sync(&mut api);
        assert_eq!(api.asked.len(), asked + 1, "the next pass reads one page");
    }

    #[test]
    fn a_pull_request_the_listing_has_not_named_is_read_once() {
        let mut api = FakeApi::default().on("/repos/o/r/pulls/9", json!({"number": 9, "state": "open", "updated_at": "t", "body": "d", "base": {"ref": "main"}, "head": {"sha": "h9"}, "labels": [], "draft": false}));
        let mut opens = Opens::default();
        let (o, body) = opens.read_one(&mut api, 9).unwrap().unwrap();
        assert_eq!((o.number, body.as_str(), opens.updated(9, "h9").as_str()), (9, "d", "t"));
        let mut closed = FakeApi::default().on("/repos/o/r/pulls/9", json!({"number": 9, "state": "closed", "base": {"ref": "main"}, "head": {"sha": "h"}}));
        assert!(opens.read_one(&mut closed, 9).unwrap().is_none());
    }
}
