//! Which repositories to serve, found instead of registered. A repository opts in by naming the
//! pool in a workflow's `runs-on`; the config only lists the accounts to look in.
//! - An organization gets one organization-level scale set, which covers its private
//!   repositories. Its public repositories that use the pool are listed one by one, so they get
//!   their own scale set and their own caches.
//! - A user account cannot have an account-level scale set, so each of its repositories that
//!   uses the pool is listed.
//! Whether a repository is public comes from GitHub, never from a person.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// True when a workflow file asks for the pool: a `runs-on` that names `name` or `name-<label>`.
pub fn uses_pool(workflow: &str, name: &str) -> bool {
    let word = |s: &str| {
        s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .any(|t| t.eq_ignore_ascii_case(name) || t.to_ascii_lowercase().strip_prefix(&format!("{}-", name.to_ascii_lowercase())).is_some_and(|r| !r.is_empty()))
    };
    let mut lines = workflow.lines().map(|l| l.split('#').next().unwrap_or("")).peekable();
    while let Some(l) = lines.next() {
        let Some(rest) = l.trim_start().strip_prefix("runs-on:") else { continue };
        if word(rest) {
            return true;
        }
        // `runs-on:` followed by a YAML list on the next lines.
        if rest.trim().is_empty() {
            while let Some(n) = lines.peek() {
                if !n.trim_start().starts_with('-') {
                    break;
                }
                if word(n) {
                    return true;
                }
                lines.next();
            }
        }
    }
    false
}

pub fn base64(text: &str) -> Vec<u8> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in text.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

#[derive(Debug, Default, PartialEq, Clone, Serialize, Deserialize)]
pub struct Found {
    pub repos: Vec<String>,
    pub orgs: Vec<String>,
    pub public: Vec<String>,
}

impl Found {
    /// What of this belongs to the accounts `owners`: a repository to the account before its `/`,
    /// an organization to itself. Names are not case sensitive.
    pub fn for_owners(&self, owners: &[String]) -> Found {
        let named = |o: &str| owners.iter().any(|w| w.eq_ignore_ascii_case(o));
        let of = |r: &&String| r.split('/').next().is_some_and(named);
        Found { repos: self.repos.iter().filter(of).cloned().collect(), orgs: self.orgs.iter().filter(|o| named(o)).cloned().collect(), public: self.public.iter().filter(of).cloned().collect() }
    }
}

/// A set found this old is still served, and `doctor` says how old it is.
pub const FOUND_STALE_SECS: u64 = 86_400;

/// What the last whole look found, as kept in the state directory (`found.json`) so that a
/// restart serves it at once instead of after its first look (which waits for GitHub and may
/// fail): the accounts it was about, the pool's name, and when it ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    pub owners: Vec<String>,
    pub pool: String,
    /// When the whole look that found it ended (seconds since 1970).
    pub at: u64,
    pub found: Found,
}

impl Kept {
    pub fn path(state_dir: &str) -> String {
        format!("{state_dir}/found.json")
    }

    /// What of it holds for `owners` and the pool name `pool`: what belongs to accounts that are
    /// still named, and nothing for another pool name (a repository names a pool in its workflow
    /// files: for another name it is another question).
    pub fn for_accounts(&self, owners: &[String], pool: &str) -> Option<Found> {
        (self.pool == pool).then(|| self.found.for_owners(owners))
    }

    /// A missing file is no set; one that does not read or parse is an error.
    pub fn load(state_dir: &str) -> Result<Option<Kept>, String> {
        let path = Kept::path(state_dir);
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| format!("{path} does not parse: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{path} cannot be read: {e}")),
        }
    }

    /// Atomically: a restart must find the whole of it or the one before.
    pub fn save(&self, state_dir: &str) -> Result<(), String> {
        let path = Kept::path(state_dir);
        crate::util::write_atomic(&path, &serde_json::to_vec(self).map_err(|e| e.to_string())?).map_err(|e| format!("{path}: {e}"))
    }
}

/// One code-search hit that was confirmed by reading the workflow file.
pub struct Hit {
    pub repo: String,
    pub private: bool,
}

/// Turn confirmed hits into what to serve. `owners` carries (name, is_organization).
pub fn decide(owners: &[(String, bool)], hits: &[Hit]) -> Found {
    let mut f = Found::default();
    for (owner, is_org) in owners {
        if *is_org {
            f.orgs.push(owner.clone());
        }
        for h in hits.iter().filter(|h| h.repo.split('/').next().is_some_and(|o| o.eq_ignore_ascii_case(owner))) {
            if !h.private {
                f.public.push(h.repo.clone());
            }
            if (!h.private || !*is_org) && !f.repos.contains(&h.repo) {
                f.repos.push(h.repo.clone());
            }
        }
    }
    f.public.sort();
    f.public.dedup();
    f
}

/// A repository as the cheap list of an account names it: no workflow text.
#[derive(Clone, Debug, PartialEq)]
pub struct Listed {
    pub repo: String,
    pub private: bool,
    /// When it was last pushed to (empty for a repository with no push): a workflow file cannot
    /// have changed while this did not.
    pub pushed: String,
    /// Name of its default branch (empty when it has none): the workflow files are read from it,
    /// and switching it changes them without a push to the repository's `pushedAt`.
    pub branch: String,
}

/// Repositories in a page of the list of an account.
pub const LIST_PAGE: usize = 100;
/// Repositories whose workflow files one request reads.
pub const READ_BATCH: usize = 25;
/// The query for one page of the list of an account (`first`: `LIST_PAGE` repositories, no workflow text).
pub const LIST_QUERY: &str = "query($owner:String!,$after:String,$privacy:RepositoryPrivacy,$first:Int!){repositoryOwner(login:$owner){repositories(first:$first,after:$after,ownerAffiliations:OWNER,privacy:$privacy,isFork:false){pageInfo{hasNextPage endCursor} nodes{nameWithOwner isPrivate isArchived isDisabled pushedAt defaultBranchRef{name}}}}}";
/// How many repositories' answers a look remembers: about 150 bytes each, 8 MB at most.
pub const MEMO_REPOS: usize = 50_000;

/// What earlier looks found: per repository, when it was pushed to, which branch was its default
/// and whether the workflow files there named the pool. A repository that was not pushed to since,
/// and whose default branch is the same, is not read again.
pub struct Memo {
    pool: String,
    seen: crate::lru::Fifo<String, (String, String, bool)>,
}

impl Memo {
    pub fn new(cap: usize) -> Memo {
        Memo { pool: String::new(), seen: crate::lru::Fifo::new(cap) }
    }

    /// What is remembered of `l` for the pool `name`: all forgotten when the name changed (an
    /// answer about another name is no answer).
    fn recall(&mut self, name: &str, l: &Listed) -> Option<bool> {
        if self.pool != name {
            *self = Memo::new(self.seen.cap());
            self.pool = name.to_string();
        }
        self.seen.get(&l.repo.to_ascii_lowercase()).filter(|(pushed, branch, _)| !l.pushed.is_empty() && *pushed == l.pushed && *branch == l.branch).map(|(_, _, uses)| *uses)
    }

    fn remember(&mut self, l: &Listed, uses: bool) {
        self.seen.put(l.repo.to_ascii_lowercase(), (l.pushed.clone(), l.branch.clone(), uses));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.seen.len()
    }
}

/// What a look cost, in requests.
#[derive(Debug, Default, PartialEq, Clone, Copy)]
pub struct Tally {
    /// Pages of the list of repositories.
    pub list_pages: usize,
    /// Requests that read workflow files.
    pub reads: usize,
    /// Repositories whose workflow files were read (new, or pushed to since).
    pub repos_read: usize,
    /// Repositories in the list.
    pub repos: usize,
}

/// The repositories of one account that name the pool `name`. `list` gives a page of the
/// account's repositories (`None`: the first), `read` says for each of the given repositories
/// whether its workflow files name the pool. A repository not pushed to since it was last read
/// is not read again. A list that does not reach its end, or a read that fails, is an error:
/// what is missing from a partial answer must never be taken for a repository that left the pool.
pub fn look_through(name: &str, memo: &mut Memo, list: impl FnMut(Option<&str>) -> Result<crate::paging::Page<Listed>, String>, mut read: impl FnMut(&[Listed]) -> Result<Vec<bool>, String>) -> Result<(Vec<Hit>, Tally), String> {
    let walked = crate::paging::walk(crate::paging::PAGE_BOUND, list)?;
    if let Some(cut) = &walked.cut {
        return Err(format!("{}: nothing is taken from a list that was not read to its end", cut.words("the list of repositories")));
    }
    let mut tally = Tally { list_pages: walked.pages, repos: walked.items.len(), ..Tally::default() };
    let mut uses: Vec<bool> = vec![false; walked.items.len()];
    let mut todo: Vec<usize> = Vec::new();
    for (i, l) in walked.items.iter().enumerate() {
        match memo.recall(name, l) {
            Some(u) => uses[i] = u,
            None => todo.push(i),
        }
    }
    for chunk in todo.chunks(READ_BATCH) {
        let batch: Vec<Listed> = chunk.iter().map(|&i| walked.items[i].clone()).collect();
        let answers = read(&batch)?;
        if answers.len() != batch.len() {
            return Err(format!("{} repositories were asked about and {} answers came back", batch.len(), answers.len()));
        }
        tally.reads += 1;
        tally.repos_read += batch.len();
        for ((&i, l), u) in chunk.iter().zip(&batch).zip(answers) {
            memo.remember(l, u);
            uses[i] = u;
        }
    }
    let hits = walked.items.iter().zip(uses).filter(|(_, u)| *u).map(|(l, _)| Hit { repo: l.repo.clone(), private: l.private }).collect();
    Ok((hits, tally))
}

/// The list of an account, one page: `repos` is the GraphQL `repositories` object. Archived and
/// disabled repositories are left out (they run nothing). A page that says there are more and
/// names no cursor, or an answer with no list at all, is an error: stopping there would leave
/// out every repository after it, and an account with nothing in it would be taken for one that
/// has left.
pub fn list_page_of(repos: &Value) -> Result<crate::paging::Page<Listed>, String> {
    let Some(nodes) = repos["nodes"].as_array() else { return Err("the answer has no list of repositories".into()) };
    let mut items = Vec::new();
    for r in nodes {
        if r["isArchived"].as_bool() == Some(true) || r["isDisabled"].as_bool() == Some(true) {
            continue;
        }
        if let Some(repo) = r["nameWithOwner"].as_str() {
            items.push(Listed { repo: repo.to_string(), private: r["isPrivate"].as_bool().unwrap_or(false), pushed: r["pushedAt"].as_str().unwrap_or("").to_string(), branch: r["defaultBranchRef"]["name"].as_str().unwrap_or("").to_string() });
        }
    }
    let next = match (repos["pageInfo"]["hasNextPage"].as_bool(), repos["pageInfo"]["endCursor"].as_str()) {
        (Some(true), Some(cursor)) => Some(cursor.to_string()),
        (Some(true), None) => return Err("GitHub says there are more repositories and names no cursor to read them from".into()),
        _ => None,
    };
    Ok(crate::paging::Page { items, next })
}

/// The request that reads the workflow files of `batch`: the query and its variables (names go
/// in as variables, never into the text of the query).
pub fn read_request(batch: &[Listed]) -> (String, Value) {
    let (mut head, mut body, mut vars) = (Vec::new(), String::new(), serde_json::Map::new());
    for (i, l) in batch.iter().enumerate() {
        let (owner, name) = l.repo.split_once('/').unwrap_or(("", &l.repo));
        head.push(format!("$o{i}:String!,$n{i}:String!"));
        body.push_str(&format!("r{i}:repository(owner:$o{i},name:$n{i}){{object(expression:\"HEAD:.github/workflows\"){{... on Tree{{entries{{name object{{... on Blob{{text}}}}}}}}}}}}"));
        vars.insert(format!("o{i}"), Value::from(owner));
        vars.insert(format!("n{i}"), Value::from(name));
    }
    (format!("query({}){{{body}}}", head.join(",")), Value::Object(vars))
}

/// Whether each of `n` repositories' workflow files name the pool, from `data` of the answer to
/// `read_request`. A repository the answer has null for is gone or closed to us: it does not use
/// the pool. One the answer does not mention at all is an error.
pub fn uses_of(data: &Value, n: usize, name: &str) -> Result<Vec<bool>, String> {
    (0..n)
        .map(|i| {
            let Some(r) = data.get(format!("r{i}")) else { return Err(format!("the answer says nothing of repository {i} of {n}")) };
            let entries = r["object"]["entries"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            Ok(entries.iter().any(|e| {
                let n = e["name"].as_str().unwrap_or("");
                (n.ends_with(".yml") || n.ends_with(".yaml")) && e["object"]["text"].as_str().is_some_and(|t| uses_pool(t, name))
            }))
        })
        .collect()
}

/// What in a GraphQL answer is an error that makes it unusable: any, except a repository that
/// was not found (it was deleted since the list, and says so in `errors`).
pub fn graphql_failure(status: u16, v: &Value) -> Option<String> {
    let errors = v["errors"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let bad: Vec<&Value> = errors.iter().filter(|e| e["type"].as_str() != Some("NOT_FOUND")).collect();
    if status != 200 || !bad.is_empty() || (v["data"].is_null() && !errors.is_empty()) {
        return Some(format!("{status} {}", Value::from(errors.to_vec()).to_string().chars().take(200).collect::<String>()));
    }
    None
}

#[cfg(windows)]
pub mod net {
    use super::*;
    use crate::config::{self, Config};
    use crate::gh::Gh;
    use crate::log;

    fn json(gh: &Gh, path: &str) -> Result<Value, String> {
        serde_json::from_slice(gh.get(path)?.body()).map_err(|e| format!("GET {path}: {e}"))
    }

    fn graphql(gh: &Gh, what: &str, query: &str, vars: Value) -> Result<Value, String> {
        let (status, raw) = gh.send("POST", "/graphql", &serde_json::json!({"query": query, "variables": vars}))?;
        gh.calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("graphql for {what}: {status} {e}: {}", String::from_utf8_lossy(&raw).chars().take(160).collect::<String>()))?;
        match graphql_failure(status, &v) {
            Some(why) => Err(format!("graphql for {what}: {why}")),
            None => Ok(v),
        }
    }

    /// Repositories of `owner` whose workflows name the pool, from the first repository to the
    /// last: an account of ten thousand repositories is 100 pages and is read to the end, and an
    /// answer that does not reach its end is an error, never a shorter list. Forks are left out:
    /// their workflow files were written upstream, by someone else. A fork to serve is listed in
    /// `repos`.
    ///
    /// What it costs: a page of the list is 100 repositories in one request, and the workflow
    /// files of 25 repositories are one request. A repository not pushed to since the memo saw it is not read: 3000
    /// repositories are 30 requests when nothing changed and 150 (30 + 120) the first time.
    /// (Before: 120 requests every time, all of it on the thread of the supervisor.)
    fn owner_hits(gh: &Gh, owner: &str, public_only: bool, name: &str, memo: &mut Memo) -> Result<Vec<Hit>, String> {
        let list = |after: Option<&str>| {
            let vars = serde_json::json!({"owner": owner, "after": after, "first": LIST_PAGE, "privacy": if public_only { Value::from("PUBLIC") } else { Value::Null }});
            let v = graphql(gh, owner, LIST_QUERY, vars)?;
            list_page_of(&v["data"]["repositoryOwner"]["repositories"])
        };
        let read = |batch: &[Listed]| {
            let (query, vars) = read_request(batch);
            let v = graphql(gh, owner, &query, vars)?;
            uses_of(&v["data"], batch.len(), name)
        };
        let (hits, t) = look_through(name, memo, list, read)?;
        log!("discovery owner={owner}: {} repositories in {} pages, {} read in {} requests, {} serve the pool", t.repos, t.list_pages, t.repos_read, t.reads, hits.len());
        Ok(hits)
    }

    /// What the accounts of `cfg` serve now. Any error, or a list that was not read to its end, is
    /// an error for the whole look: its caller keeps what it had.
    pub fn find(cfg: &Config, gh: &Gh, memo: &mut Memo) -> Result<Found, String> {
        let (mut owners, mut hits) = (Vec::new(), Vec::new());
        for owner in &cfg.owners {
            let is_org = json(gh, &format!("/users/{owner}"))?["type"].as_str() == Some("Organization");
            owners.push((owner.clone(), is_org));
            // An organization's private repositories need no look: its scale set covers them.
            hits.extend(owner_hits(gh, owner, is_org, &cfg.wsl.scale_set, memo)?);
        }
        Ok(decide(&owners, &hits))
    }

    /// What `discover` says: what would be served right now, and what finding out cost.
    #[derive(serde::Serialize, Debug, PartialEq)]
    pub struct Look {
        pub organizations: Vec<String>,
        pub repositories: Vec<String>,
        pub public: Vec<String>,
        /// Organizations (by id) GitHub left out of an answer because the token is not authorized for them.
        pub left_out: Vec<String>,
        pub found: usize,
        pub api_calls: u64,
        pub ms: u128,
    }

    /// Look through the owners of the config at `path` with GitHub's token. Changes nothing.
    pub fn look(path: &str, gh: &Gh) -> Result<Look, String> {
        let t0 = std::time::Instant::now();
        let (cfg, _, found) = effective(path, gh)?;
        Ok(Look { organizations: cfg.orgs, repositories: cfg.repos, public: cfg.public_repos, left_out: gh.sso_partial(), found: found.repos.len(), api_calls: gh.calls.load(std::sync::atomic::Ordering::Relaxed), ms: t0.elapsed().as_millis() })
    }

    /// `ci-pool discover [--config FILE]`: what would be served right now, and what it cost to find out.
    pub fn cmd(config: &str) -> i32 {
        let path = config.to_string();
        let program = crate::config::gh_of(&path);
        let gh = match crate::gh::token(&program) {
            Ok(t) => Gh::for_program(t, &program),
            Err(e) => {
                eprintln!("{e}");
                return 3;
            }
        };
        match look(&path, &gh) {
            Ok(l) => {
                println!("organizations: {:?}", l.organizations);
                println!("repositories:  {:?}", l.repositories);
                println!("public:        {:?}", l.public);
                if !l.left_out.is_empty() {
                    println!("PARTIAL: GitHub left out organization(s) {} because the token is not authorized for them (single sign-on); what they have is not in the list above. Authorize the token for them at github.com/settings/tokens", l.left_out.join(", "));
                }
                println!("found by looking: {} repositories; {} API calls, {} ms", l.found, l.api_calls, l.ms);
                0
            }
            Err(e) => {
                eprintln!("discover: {e}");
                1
            }
        }
    }

    /// The config as written plus what discovery finds now: the parsed result and its text.
    /// Without owners nothing is looked up.
    pub fn effective(path: &str, gh: &Gh) -> Result<(Config, String, Found), String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        let cfg = config::parse_file(path, &text)?;
        if cfg.owners.is_empty() {
            return Ok((cfg, text, Found::default()));
        }
        let found = find(&cfg, gh, &mut Memo::new(MEMO_REPOS))?;
        let full = config::with_found(&text, &found.repos, &found.orgs, &found.public)?;
        Ok((config::parse(&full)?, full, found))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workflow_opts_in_through_runs_on() {
        assert!(uses_pool("jobs:\n  a:\n    runs-on: cp\n", "cp"));
        assert!(uses_pool("    runs-on: [cp-docker]\n", "cp"));
        assert!(uses_pool("    runs-on: CP  # ours\n", "cp"));
        assert!(uses_pool("    runs-on:\n      - self-hosted\n      - cp\n    steps: []\n", "cp"));
        assert!(uses_pool("    runs-on: ${{ matrix.os == 'x' && 'cp' || 'ubuntu-latest' }}\n", "cp"));
        assert!(!uses_pool("    runs-on: ubuntu-latest\n    steps:\n      - run: cp a b\n", "cp"));
        assert!(!uses_pool("    # runs-on: cp\n    runs-on: ubuntu-latest\n", "cp"));
        assert!(!uses_pool("    runs-on: cpx\n", "cp") && !uses_pool("    runs-on: cp-\n", "cp") && !uses_pool("    runs-on: my-cp-box\n", "cp"));
        assert!(!uses_pool("    runs-on:\n      - ubuntu-latest\n    steps:\n      - cp\n", "cp"));
    }

    #[test]
    fn base64_decodes_what_the_contents_api_returns() {
        assert_eq!(base64("cnVucy1vbjog\nY3A=\n"), b"runs-on: cp");
        assert_eq!(base64(""), b"");
    }

    /// An account of `n` repositories as GitHub answers for it: every seventh names the pool, and
    /// what was asked is counted.
    struct Account {
        n: usize,
        pushed: std::cell::RefCell<Vec<String>>,
        /// A repository whose default branch was switched to another one.
        switched: std::cell::Cell<Option<usize>>,
        pages: std::cell::Cell<usize>,
        reads: std::cell::Cell<usize>,
        read_repos: std::cell::Cell<usize>,
    }

    impl Account {
        fn new(n: usize) -> Account {
            Account { n, pushed: std::cell::RefCell::new((0..n).map(|_| "2026-01-01T00:00:00Z".to_string()).collect()), switched: Default::default(), pages: Default::default(), reads: Default::default(), read_repos: Default::default() }
        }

        fn list(&self, cursor: Option<&str>) -> Result<crate::paging::Page<Listed>, String> {
            self.pages.set(self.pages.get() + 1);
            let from: usize = cursor.map(|c| c.trim_start_matches('c').parse().unwrap()).unwrap_or(0);
            let to = (from + LIST_PAGE).min(self.n);
            let nodes: Vec<Value> = (from..to).map(|i| serde_json::json!({"nameWithOwner": format!("me/r{i}"), "isPrivate": false, "isArchived": false, "isDisabled": false, "pushedAt": self.pushed.borrow()[i], "defaultBranchRef": {"name": if self.switched.get() == Some(i) { "trunk" } else { "main" }}})).collect();
            list_page_of(&serde_json::json!({"nodes": nodes, "pageInfo": {"hasNextPage": to < self.n, "endCursor": format!("c{to}")}}))
        }

        fn read(&self, batch: &[Listed]) -> Result<Vec<bool>, String> {
            self.reads.set(self.reads.get() + 1);
            self.read_repos.set(self.read_repos.get() + batch.len());
            let mut data = serde_json::Map::new();
            for (k, l) in batch.iter().enumerate() {
                let i: usize = l.repo.trim_start_matches("me/r").parse().unwrap();
                let text = if i % 7 == 0 { "jobs:\n  a:\n    runs-on: cp\n" } else { "jobs:\n  a:\n    runs-on: ubuntu-latest\n" };
                data.insert(format!("r{k}"), serde_json::json!({"object": {"entries": [{"name": "ci.yml", "object": {"text": text}}]}}));
            }
            uses_of(&Value::Object(data), batch.len(), "cp")
        }

        fn look(&self, memo: &mut Memo) -> Result<(Vec<Hit>, Tally), String> {
            look_through("cp", memo, |c| self.list(c), |b| self.read(b))
        }
    }

    #[test]
    fn an_account_with_far_more_than_a_thousand_repositories_is_read_to_its_last_one() {
        // 40 pages of 25 was the whole of what was read; the repositories after the 1000th that use the pool were not served.
        for n in [10, 1000, 1001, 4321] {
            let a = Account::new(n);
            let (hits, t) = a.look(&mut Memo::new(MEMO_REPOS)).unwrap();
            let want: Vec<String> = (0..n).filter(|i| i % 7 == 0).map(|i| format!("me/r{i}")).collect();
            assert_eq!(hits.iter().map(|h| h.repo.clone()).collect::<Vec<_>>(), want, "{n} repositories");
            assert_eq!((t.list_pages, t.repos), (n.div_ceil(LIST_PAGE), n), "{n} repositories");
        }
    }

    #[test]
    fn three_thousand_repositories_cost_150_requests_the_first_time_and_30_when_nothing_was_pushed() {
        let a = Account::new(3000);
        let mut memo = Memo::new(MEMO_REPOS);
        let (first, t1) = a.look(&mut memo).unwrap();
        assert_eq!((t1.list_pages, t1.reads, t1.repos_read), (30, 120, 3000), "first look: 30 list pages and 120 reads of 25 repositories = 150 requests");
        let (again, t2) = a.look(&mut memo).unwrap();
        assert_eq!((t2.list_pages, t2.reads, t2.repos_read), (30, 0, 0), "nothing pushed: the list and no workflow text = 30 requests");
        assert_eq!(first.len(), again.len());
        // Two repositories are pushed to: only those are read (one request).
        a.pushed.borrow_mut()[5] = "2026-06-01T00:00:00Z".into();
        a.pushed.borrow_mut()[2999] = "2026-06-01T00:00:00Z".into();
        let (_, t3) = a.look(&mut memo).unwrap();
        assert_eq!((t3.list_pages, t3.reads, t3.repos_read), (30, 1, 2));
        assert_eq!((a.pages.get(), a.reads.get(), a.read_repos.get()), (90, 121, 3002));
    }

    #[test]
    fn a_repository_whose_default_branch_was_switched_is_read_again_though_it_was_not_pushed_to() {
        let a = Account::new(300);
        let mut memo = Memo::new(MEMO_REPOS);
        a.look(&mut memo).unwrap();
        a.switched.set(Some(7));
        let (hits, t) = a.look(&mut memo).unwrap();
        assert_eq!((t.reads, t.repos_read), (1, 1), "only the repository whose default branch changed is read");
        assert!(hits.iter().any(|h| h.repo == "me/r7"));
        let (_, t) = a.look(&mut memo).unwrap();
        assert_eq!(t.repos_read, 0, "and then it is known again");
    }

    #[test]
    fn a_look_that_does_not_reach_the_end_of_the_list_gives_no_answer_at_all() {
        // The list loops back to a page it read: the repositories after it were never seen, and taking this for the whole list
        // would end the listeners of everything not in it.
        let a = Account::new(500);
        let mut memo = Memo::new(MEMO_REPOS);
        let looped = |c: Option<&str>| {
            let mut p = a.list(c)?;
            p.next = Some("c100".into());
            Ok(p)
        };
        let e = look_through("cp", &mut memo, looped, |b| a.read(b)).err().unwrap();
        assert!(e.contains("not read to its end") && e.contains("nothing is taken"), "{e}");
        // Too many pages.
        let endless = |c: Option<&str>| Ok(crate::paging::Page { items: Vec::<Listed>::new(), next: Some(format!("{}x", c.unwrap_or(""))) });
        assert!(look_through("cp", &mut memo, endless, |_| Ok(vec![])).is_err());
        // A list that came from a page that is not a list (the owner is gone, a null where `repositories` is).
        assert!(list_page_of(&Value::Null).err().unwrap().contains("no list"));
        // A read that fails half way gives no answer either, and what was read before it is not read again.
        let b = Account::new(100);
        let failing = |batch: &[Listed]| if b.reads.get() >= 2 { Err("502".to_string()) } else { b.read(batch) };
        let mut memo2 = Memo::new(MEMO_REPOS);
        assert_eq!(look_through("cp", &mut memo2, |c| b.list(c), failing).err().unwrap(), "502");
        assert_eq!(memo2.len(), 50, "two reads of 25 stay known");
        b.reads.set(0);
        b.read_repos.set(0);
        let (_, t) = b.look(&mut memo2).unwrap();
        assert_eq!(t.repos_read, 50, "only the rest is read");
    }

    #[test]
    fn the_memory_of_a_look_forgets_what_does_not_hold_for_the_pool_asked_about_and_stays_bounded() {
        let l = |r: &str, pushed: &str| Listed { repo: r.into(), private: false, pushed: pushed.into(), branch: "main".into() };
        let mut m = Memo::new(3);
        assert_eq!(m.recall("cp", &l("o/a", "t1")), None);
        m.remember(&l("o/a", "t1"), true);
        assert_eq!(m.recall("cp", &l("O/A", "t1")), Some(true), "names are not case sensitive");
        assert_eq!(m.recall("cp", &l("o/a", "t2")), None, "pushed since");
        // Switching the default branch does not move `pushedAt`, and the workflow files read are those of the other branch.
        let switched = Listed { branch: "trunk".into(), ..l("o/a", "t1") };
        assert_eq!(m.recall("cp", &switched), None, "the default branch is another one");
        assert_eq!(m.recall("cp", &l("o/a", "t1")), Some(true), "and the same branch is still known");
        m.remember(&l("o/n", ""), true);
        assert_eq!(m.recall("cp", &l("o/n", "")), None, "no push time: nothing to tell it unchanged by");
        assert_eq!(m.recall("other", &l("o/a", "t1")), None, "an answer about another pool name is no answer");
        for i in 0..10 {
            m.remember(&l(&format!("o/r{i}"), "t"), false);
        }
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn what_was_found_is_cut_down_to_the_accounts_still_named_and_kept_in_a_file_for_a_restart() {
        let f = Found { repos: vec!["me/a".into(), "Acme/b".into(), "other/c".into()], orgs: vec!["acme".into()], public: vec!["Acme/b".into(), "other/c".into()] };
        let g = f.for_owners(&["ME".into(), "acme".into()]);
        assert_eq!((g.repos, g.orgs, g.public), (vec!["me/a".to_string(), "Acme/b".to_string()], vec!["acme".to_string()], vec!["Acme/b".to_string()]), "names are not case sensitive");
        assert_eq!(f.for_owners(&[]), Found::default());
        let d = std::env::temp_dir().join(format!("cipool-found-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        let dir = d.to_str().unwrap();
        assert_eq!(Kept::load(dir).unwrap(), None, "no file, no set");
        let k = Kept { owners: vec!["me".into(), "acme".into()], pool: "cp".into(), at: 1_800_000_000, found: f };
        k.save(dir).unwrap();
        assert_eq!(Kept::load(dir).unwrap(), Some(k.clone()));
        assert_eq!(k.for_accounts(&["me".into()], "cp").unwrap().repos, vec!["me/a".to_string()]);
        assert!(k.for_accounts(&["me".into()], "other").is_none(), "another pool name is another question");
        std::fs::write(d.join("found.json"), b"{cut").unwrap();
        assert!(Kept::load(dir).unwrap_err().contains("does not parse"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_list_query_asks_for_the_page_size_the_requests_are_counted_by() {
        assert!(LIST_QUERY.contains("first:$first") && LIST_QUERY.contains("pushedAt") && LIST_QUERY.contains("defaultBranchRef{name}") && !LIST_QUERY.contains("Blob"));
        assert!(LIST_PAGE <= 100, "GraphQL gives at most 100 to a page");
    }

    #[test]
    fn the_request_that_reads_workflow_files_carries_names_as_variables_and_its_answer_is_read_with_care() {
        let evil = Listed { repo: "me/x\"){y} #".into(), private: false, pushed: String::new(), branch: String::new() };
        let (q, vars) = read_request(&[Listed { repo: "me/a".into(), private: true, pushed: "t".into(), branch: "main".into() }, evil]);
        assert!(q.starts_with("query($o0:String!,$n0:String!,$o1:String!,$n1:String!){r0:repository(owner:$o0,name:$n0)") && !q.contains("me/"), "{q}");
        assert_eq!((vars["o0"].as_str(), vars["n0"].as_str(), vars["n1"].as_str()), (Some("me"), Some("a"), Some("x\"){y} #")));
        let data = serde_json::json!({"r0": null, "r1": {"object": {"entries": [{"name": "a.yml", "object": {"text": "runs-on: cp"}}, {"name": "README.md", "object": {"text": "runs-on: cp"}}]}}});
        assert_eq!(uses_of(&data, 2, "cp").unwrap(), vec![false, true], "a repository that is gone (null) does not use the pool");
        assert!(uses_of(&data, 3, "cp").err().unwrap().contains("nothing of repository 2"), "an answer that leaves one out is not read as 'no'");
        let page = list_page_of(&serde_json::json!({"nodes": [{"nameWithOwner": "me/old", "isArchived": true}, {"nameWithOwner": "me/a", "isPrivate": true, "pushedAt": "t", "defaultBranchRef": {"name": "main"}}], "pageInfo": {"hasNextPage": false}})).unwrap();
        assert_eq!(page.items, vec![Listed { repo: "me/a".into(), private: true, pushed: "t".into(), branch: "main".into() }]);
        assert!(list_page_of(&serde_json::json!({"nodes": [], "pageInfo": {"hasNextPage": true, "endCursor": null}})).err().unwrap().contains("names no cursor"));
        assert!(list_page_of(&serde_json::json!({"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}})).unwrap().next.is_none());
    }

    #[test]
    fn a_graphql_answer_with_errors_is_unusable_except_for_a_repository_that_was_not_found() {
        let nf = serde_json::json!({"data": {"r0": null}, "errors": [{"type": "NOT_FOUND", "path": ["r0"]}]});
        assert_eq!(graphql_failure(200, &nf), None);
        let other = serde_json::json!({"data": {"r0": null}, "errors": [{"type": "RATE_LIMITED"}]});
        assert!(graphql_failure(200, &other).unwrap().contains("RATE_LIMITED"));
        assert!(graphql_failure(502, &serde_json::json!({})).unwrap().starts_with("502"));
        assert!(graphql_failure(200, &serde_json::json!({"data": null, "errors": [{"type": "NOT_FOUND"}]})).is_some(), "an owner that is not found has no data at all");
        assert_eq!(graphql_failure(200, &serde_json::json!({"data": {"r0": {}}})), None);
    }

    #[test]
    fn organizations_cover_private_repositories_and_public_ones_stand_alone() {
        let hit = |r: &str, private: bool| Hit { repo: r.into(), private };
        let f = decide(&[("me".into(), false), ("acme".into(), true)], &[hit("me/a", true), hit("me/open", false), hit("acme/secret", true), hit("acme/open", false), hit("other/x", true)]);
        assert_eq!(f.repos, vec!["me/a", "me/open", "acme/open"]);
        assert_eq!(f.orgs, vec!["acme"]);
        assert_eq!(f.public, vec!["acme/open", "me/open"]);
        assert_eq!(decide(&[("acme".into(), true)], &[]), Found { repos: vec![], orgs: vec!["acme".into()], public: vec![] });
    }
}
