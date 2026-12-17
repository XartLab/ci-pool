//! Reading a list to its end. A list that GitHub pages (a `Link: rel="next"` header, or a
//! GraphQL `endCursor`) is read page by page until it says there is no next one, however long
//! it is: 25 repositories a page and a thousand pages for an account with many repositories, a
//! hundred runs a page for a repository with thousands of open pull requests. Pure: the caller
//! gives a function that fetches one page, so the walk is tested against a fake list.
//!
//! A bound on the pages is still there, for the case where a list never ends (a next link that
//! points back, a cursor that does not move): reaching it is a `Cut`, and a cut is said in the
//! log and in `doctor` (`Gh::cut`), never dropped quietly.

use std::collections::{BTreeMap, HashSet};

/// One page: what it held, and where the next one is (`None`: this was the last).
pub struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
}

/// Why a walk stopped before the end of the list.
#[derive(Clone, Debug, PartialEq)]
pub enum Cut {
    /// The bound on pages was reached with more still to read.
    Bound(usize),
    /// A page named a next page that had been read already.
    Loop,
    /// GitHub hands out only part of this list: it counts `total` and lists `got`.
    Capped { got: usize, total: usize },
    /// A page named a next page that is not on GitHub's API (the address it names): it is not
    /// followed, and it is not the last page either.
    Elsewhere(String),
}

impl Cut {
    pub fn words(&self, what: &str) -> String {
        match self {
            Cut::Bound(n) => format!("{what}: stopped after {n} pages, the rest of the list is not read"),
            Cut::Loop => format!("{what}: a page named a next page that was read already, the rest of the list is not read"),
            Cut::Capped { got, total } => format!("{what}: GitHub lists {got} of its {total}, the rest cannot be read through this list"),
            Cut::Elsewhere(url) => format!("{what}: a page named a next page at {url}, which is not GitHub's API, the rest of the list is not read"),
        }
    }
}

/// Where the next page of a list is.
#[derive(Clone, Debug, PartialEq)]
pub enum Next {
    /// There is none: the page read is the last.
    End,
    /// On the API: the path to ask for.
    Path(String),
    /// Somewhere else (the whole address): not followed, and not the end of the list either.
    Elsewhere(String),
}

impl Next {
    /// From the `Link` header of an answer, and the API's address.
    pub fn of_header(link: Option<&str>, api: &str) -> Next {
        match link.and_then(link_next) {
            None => Next::End,
            Some(url) => match url.strip_prefix(api) {
                Some(path) if path.starts_with('/') => Next::Path(path.to_string()),
                _ => Next::Elsewhere(url),
            },
        }
    }

    /// The path to read next: `None` at the end of the list. A next page elsewhere is an error,
    /// for a reader that cannot say "this list was cut": it is not the end of the list.
    pub fn path(self) -> Result<Option<String>, String> {
        match self {
            Next::End => Ok(None),
            Next::Path(p) => Ok(Some(p)),
            Next::Elsewhere(url) => Err(format!("the next page is at {url}, which is not GitHub's API: the rest of the list is not read")),
        }
    }

    /// What is kept with an answer: a path, or the whole address of a page elsewhere.
    pub fn raw(&self) -> Option<String> {
        match self {
            Next::End => None,
            Next::Path(s) | Next::Elsewhere(s) => Some(s.clone()),
        }
    }

    pub fn from_raw(raw: Option<String>) -> Next {
        match raw {
            None => Next::End,
            Some(s) if s.starts_with('/') => Next::Path(s),
            Some(s) => Next::Elsewhere(s),
        }
    }
}

/// What to do after a page of a list read by following `Link` headers: `Ok(path)` to read next,
/// `Err(None)` at the end of the list, `Err(Some(cut))` when it must stop short (a page already
/// read, a page elsewhere, too many pages).
pub fn follow(read: &[String], next: Next, bound: usize) -> Result<String, Option<Cut>> {
    match next {
        Next::End => Err(None),
        Next::Elsewhere(url) => Err(Some(Cut::Elsewhere(url))),
        Next::Path(p) if read.contains(&p) => Err(Some(Cut::Loop)),
        Next::Path(_) if read.len() >= bound => Err(Some(Cut::Bound(bound))),
        Next::Path(p) => Ok(p),
    }
}

/// The lists that were not read to their end, by what they are, for `status.json` and `doctor`:
/// a bounded record (the log has every one). When it is full the one recorded longest ago goes,
/// and the list says how many did.
#[derive(Debug)]
pub struct Cuts {
    max: usize,
    seq: u64,
    map: BTreeMap<String, (u64, String)>,
    gone: usize,
}

impl Cuts {
    pub fn new(max: usize) -> Cuts {
        Cuts { max, seq: 0, map: BTreeMap::new(), gone: 0 }
    }

    /// A list was read to its end (`None`) or not. Returns the line for the log when something
    /// changed: it started to be cut, or it reads through again.
    pub fn note(&mut self, what: &str, cut: Option<&Cut>) -> Option<String> {
        let Some(c) = cut else {
            return self.map.remove(what).map(|_| format!("{what}: read to its end again"));
        };
        let words = c.words(what);
        if self.map.get(what).is_some_and(|(_, w)| *w == words) {
            return None;
        }
        self.seq += 1;
        self.map.insert(what.to_string(), (self.seq, words.clone()));
        if self.map.len() > self.max {
            if let Some(old) = self.map.iter().min_by_key(|(_, (n, _))| *n).map(|(k, _)| k.clone()) {
                self.map.remove(&old);
                self.gone += 1;
            }
        }
        Some(words)
    }

    pub fn list(&self) -> BTreeMap<String, String> {
        let mut out: BTreeMap<String, String> = self.map.iter().map(|(k, (_, w))| (k.clone(), w.clone())).collect();
        if self.gone > 0 {
            out.insert("(older)".to_string(), format!("{} older lists that were not read to their end are in the log only", self.gone));
        }
        out
    }
}

pub struct Walked<T> {
    pub items: Vec<T>,
    /// How many pages it took: what the tests count the requests by.
    #[cfg_attr(not(test), allow(dead_code))]
    pub pages: usize,
    pub cut: Option<Cut>,
}

/// Reads the first page (`fetch(None)`) and every page after it (`fetch(Some(next))`) until a
/// page has no next one, or `bound` pages were read. An error from `fetch` ends the walk.
pub fn walk<T>(bound: usize, mut fetch: impl FnMut(Option<&str>) -> Result<Page<T>, String>) -> Result<Walked<T>, String> {
    let (mut items, mut seen, mut cursor, mut pages) = (Vec::new(), HashSet::new(), None::<String>, 0);
    loop {
        if pages >= bound {
            return Ok(Walked { items, pages, cut: Some(Cut::Bound(bound)) });
        }
        let page = fetch(cursor.as_deref())?;
        pages += 1;
        items.extend(page.items);
        match page.next {
            None => return Ok(Walked { items, pages, cut: None }),
            Some(next) if !seen.insert(next.clone()) => return Ok(Walked { items, pages, cut: Some(Cut::Loop) }),
            Some(next) => cursor = Some(next),
        }
    }
}

/// How many items GitHub hands out of one list of workflow runs, however many match.
pub const RUNS_LIST_CAP: usize = 1000;

/// How many pages of one list are read before it is called cut.
pub const PAGE_BOUND: usize = 2000;

/// A list GitHub counts at `total` but stopped handing out at its cap with `got`: the rest is out
/// of reach of this list. A count that is a few off because runs came and went between two
/// pages is not that.
pub fn capped(got: usize, total: usize) -> Option<Cut> {
    (got >= RUNS_LIST_CAP && total > got).then_some(Cut::Capped { got, total })
}

/// The address of the next page in a `Link` header (`<url>; rel="next", <url>; rel="last"`).
pub fn link_next(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        let is_next = params.split(';').any(|p| p.trim().replace(' ', "") == "rel=\"next\"");
        let url = url.trim().strip_prefix('<')?.strip_suffix('>')?;
        is_next.then(|| url.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A list of `n` items served `per` to a page, as GitHub serves one: a request names its
    /// page and counts toward `asked`.
    struct Hub {
        n: usize,
        per: usize,
        asked: usize,
        /// The page number the last page points back to, to make a list that never ends.
        loops_to: Option<usize>,
    }

    impl Hub {
        fn page(&mut self, cursor: Option<&str>) -> Result<Page<usize>, String> {
            self.asked += 1;
            let no: usize = cursor.map(|c| c.trim_start_matches("page=").parse().unwrap()).unwrap_or(1);
            let (from, to) = ((no - 1) * self.per, (no * self.per).min(self.n));
            let last = to >= self.n;
            let next = if !last { Some(format!("page={}", no + 1)) } else { self.loops_to.map(|p| format!("page={p}")) };
            Ok(Page { items: (from..to).collect(), next })
        }
    }

    #[test]
    fn a_list_is_read_to_its_end_whatever_its_length() {
        for (n, per, pages) in [(10, 25, 1), (999, 25, 40), (1000, 25, 40), (1001, 25, 41), (25_000, 25, 1000), (10_000, 100, 100)] {
            let mut hub = Hub { n, per, asked: 0, loops_to: None };
            let w = walk(5000, |c| hub.page(c)).unwrap();
            assert_eq!((w.items.len(), w.pages, w.cut.clone(), hub.asked), (n, pages, None, pages), "{n} items at {per} a page");
            assert_eq!(w.items, (0..n).collect::<Vec<_>>(), "in order, none twice");
        }
    }

    #[test]
    fn an_account_of_a_thousand_one_repositories_is_not_cut_at_a_thousand() {
        // The old walk read at most 40 pages of 25: repository 1001 onward was never looked at.
        let mut hub = Hub { n: 1001, per: 25, asked: 0, loops_to: None };
        assert_eq!(walk(5000, |c| hub.page(c)).unwrap().items.len(), 1001);
        let old = walk(40, |c| Hub { n: 1001, per: 25, asked: 0, loops_to: None }.page(c)).unwrap();
        assert_eq!((old.items.len(), old.cut), (1000, Some(Cut::Bound(40))), "with the old bound the last repository is out, and the walk says so");
    }

    #[test]
    fn a_bound_is_a_cut_that_says_so_and_a_list_that_loops_ends() {
        let mut hub = Hub { n: 1000, per: 10, asked: 0, loops_to: None };
        let w = walk(30, |c| hub.page(c)).unwrap();
        assert_eq!((w.items.len(), w.pages, w.cut.clone()), (300, 30, Some(Cut::Bound(30))));
        assert!(Cut::Bound(30).words("runs of o/a").contains("o/a") && Cut::Bound(30).words("runs of o/a").contains("stopped after 30 pages"));
        // A last page that points back to the first would be read forever.
        let mut looped = Hub { n: 50, per: 10, asked: 0, loops_to: Some(2) };
        let w = walk(1_000_000, |c| looped.page(c)).unwrap();
        assert_eq!(w.cut, Some(Cut::Loop));
        assert!(looped.asked <= 7, "{}", looped.asked);
    }

    #[test]
    fn a_page_that_fails_fails_the_walk() {
        let mut n = 0;
        let r = walk(10, |_| {
            n += 1;
            if n == 3 { Err("GET /x: 502".to_string()) } else { Ok(Page { items: vec![n], next: Some(format!("p{n}")) }) }
        });
        assert_eq!(r.err().as_deref(), Some("GET /x: 502"));
    }

    #[test]
    fn a_list_github_stops_at_a_thousand_is_called_cut_and_a_miscount_is_not() {
        assert_eq!(capped(1000, 4200), Some(Cut::Capped { got: 1000, total: 4200 }));
        assert!(Cut::Capped { got: 1000, total: 4200 }.words("runs queued of o/a").contains("1000 of its 4200"));
        assert_eq!(capped(100, 101), None, "a run that came in between two pages");
        assert_eq!(capped(1000, 1000), None);
        assert_eq!(capped(120, 119), None);
    }

    #[test]
    fn the_next_page_is_read_from_the_link_header() {
        let h = "<https://api.github.com/repositories/1/actions/runs?status=queued&per_page=100&page=2>; rel=\"next\", <https://api.github.com/repositories/1/actions/runs?status=queued&per_page=100&page=10>; rel=\"last\"";
        assert_eq!(link_next(h).as_deref(), Some("https://api.github.com/repositories/1/actions/runs?status=queued&per_page=100&page=2"));
        // On the last page there is a `prev` and a `first`, no `next`.
        assert_eq!(link_next("<https://api.github.com/x?page=9>; rel=\"prev\", <https://api.github.com/x?page=1>; rel=\"first\""), None);
        assert_eq!(link_next("<https://api.github.com/x?page=3>; rel=\"prev\", <https://api.github.com/x?page=5>; rel=\"next\""), Some("https://api.github.com/x?page=5".into()));
        assert_eq!(link_next(""), None);
        assert_eq!(link_next("garbage"), None);
    }

    #[test]
    fn a_next_page_not_on_the_api_is_not_the_end_of_the_list() {
        let api = "https://api.github.com";
        let link = |u: &str| format!("<{u}>; rel=\"next\", <https://api.github.com/x?page=9>; rel=\"last\"");
        assert_eq!(Next::of_header(None, api), Next::End);
        assert_eq!(Next::of_header(Some("<https://api.github.com/x?page=1>; rel=\"prev\""), api), Next::End);
        assert_eq!(Next::of_header(Some(&link("https://api.github.com/repos/o/r/runs?page=2")), api), Next::Path("/repos/o/r/runs?page=2".into()));
        // Another host, or a host that only starts with the API's name: it is not followed, and it is not the last page.
        for url in ["https://elsewhere.example/repos/o/r/runs?page=2", "https://api.github.com.evil.example/x?page=2", "http://api.github.com/x?page=2"] {
            assert_eq!(Next::of_header(Some(&link(url)), api), Next::Elsewhere(url.into()), "{url}");
            assert!(Next::of_header(Some(&link(url)), api).path().is_err());
        }
        assert_eq!(Next::from_raw(Next::Elsewhere("https://x/y".into()).raw()), Next::Elsewhere("https://x/y".into()), "what is remembered with an answer keeps the difference");
        assert!(Cut::Elsewhere("https://x/y".into()).words("jobs").contains("not GitHub's API"));
    }

    #[test]
    fn a_list_followed_by_its_links_stops_on_a_page_read_before_and_on_a_page_elsewhere() {
        let read: Vec<String> = vec!["/a?page=1".into(), "/a?page=2".into()];
        assert_eq!(follow(&read, Next::Path("/a?page=3".into()), 10), Ok("/a?page=3".into()));
        assert_eq!(follow(&read, Next::End, 10), Err(None));
        assert_eq!(follow(&read, Next::Path("/a?page=1".into()), 10), Err(Some(Cut::Loop)), "a next link that points back would never end");
        assert_eq!(follow(&read, Next::Path("/a?page=3".into()), 2), Err(Some(Cut::Bound(2))));
        assert_eq!(follow(&read, Next::Elsewhere("https://x.example/a".into()), 10), Err(Some(Cut::Elsewhere("https://x.example/a".into()))), "not read, and not the end");
    }

    #[test]
    fn the_record_of_cut_lists_is_bounded_says_each_change_once_and_says_what_it_let_go() {
        let mut c = Cuts::new(3);
        let cap = Cut::Capped { got: 1000, total: 4000 };
        assert!(c.note("runs of a", Some(&cap)).unwrap().contains("1000 of its 4000"));
        assert_eq!(c.note("runs of a", Some(&cap)), None, "said once");
        assert!(c.note("runs of a", Some(&Cut::Bound(7))).is_some(), "said again when it changed");
        assert_eq!(c.note("runs of a", None).unwrap(), "runs of a: read to its end again");
        assert_eq!(c.note("runs of a", None), None);
        assert!(c.list().is_empty());
        for i in 0..10 {
            c.note(&format!("list {i}"), Some(&cap));
        }
        let l = c.list();
        assert_eq!(l.len(), 4, "three kept and the line about the rest: {l:?}");
        assert!(l.contains_key("list 9") && l.contains_key("list 7") && !l.contains_key("list 0"), "the oldest went: {l:?}");
        assert!(l["(older)"].contains("7 older lists"), "{l:?}");
    }
}
