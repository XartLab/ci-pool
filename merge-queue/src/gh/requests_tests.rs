//! What a pass of the reader costs GitHub at a thousand labelled pull requests that each stand on two others: the
//! whole of `Reader::ready` (the shared listing, the rotation that reads what chains run through, the chains) and the
//! reads a batch with a stack makes of `Hub::fresh` and `Hub::layout`, counted at a server on this machine that
//! answers the way GitHub does. `cargo test requests -- --nocapture` prints the table.
use super::reader_http::{reader, serve, Hit, Server};
use super::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

const TOPS: u64 = 1000;
const WHEN: &str = "2026-01-01T00:00:00Z";

/// The repository: every pull request as GitHub's REST gives it (`number`, `state`, `base.ref`, `head.ref`, ...).
type World = Arc<Mutex<BTreeMap<u64, Value>>>;

fn rest(n: u64, base: &str, head: &str, labelled: bool, body: &str) -> Value {
    json!({"number": n, "state": "open", "draft": false, "title": format!("title {n}"), "user": {"login": "alice"}, "body": body, "updated_at": WHEN, "created_at": WHEN,
           "base": {"ref": base, "repo": {"full_name": "o/r"}}, "head": {"sha": format!("s{n}"), "ref": head, "repo": {"full_name": "o/r"}},
           "labels": if labelled { vec![json!({"name": "ready-to-merge"})] } else { vec![] }})
}

/// Each top `n` (labelled) stands on `3000 + n`, which stands on `2000 + n`, which stands on `main`.
fn thousand_tops() -> World {
    let mut prs = BTreeMap::new();
    for n in 1..=TOPS {
        prs.insert(2000 + n, rest(2000 + n, "main", &format!("lo{n}"), false, ""));
        prs.insert(3000 + n, rest(3000 + n, &format!("lo{n}"), &format!("mid{n}"), false, &format!("Depends-On: #{}", 2000 + n)));
        prs.insert(n, rest(n, &format!("mid{n}"), &format!("hi{n}"), true, &format!("Depends-On: #{}", 3000 + n)));
    }
    Arc::new(Mutex::new(prs))
}

fn node(p: &Value) -> Value {
    let labels: Vec<Value> = p["labels"].as_array().cloned().unwrap_or_default();
    json!({"number": p["number"], "title": p["title"], "body": p["body"], "isDraft": false, "baseRefName": p["base"]["ref"], "headRefName": p["head"]["ref"], "headRefOid": p["head"]["sha"],
           "updatedAt": WHEN, "createdAt": WHEN, "author": {"login": "alice"}, "isCrossRepository": false, "state": "OPEN", "labels": {"totalCount": labels.len(), "nodes": labels}})
}

/// GitHub, as far as the reader asks it: the repository, the two questions of the listing (an ETag each), the
/// labelled listing a hundred a page, a pull request by number, the pull requests with a head branch, and the
/// stacks it does not have.
fn github(world: World) -> Server {
    serve(move |h: &Hit| {
        let prs = world.lock().unwrap();
        let tag = |t: &str| match h.headers.get("if-none-match") {
            Some(have) if have == t => (304, vec![("etag", t.to_string())], String::new()),
            _ => (200, vec![("etag", t.to_string())], "[{\"id\":1,\"number\":1}]".to_string()),
        };
        if h.path.starts_with("/repos/o/r/issues/events?") {
            return tag("W/\"feed\"");
        }
        if h.path.starts_with("/repos/o/r/issues?labels=") {
            return tag("W/\"top\"");
        }
        if h.path == "/repos/o/r" {
            return (200, vec![], "{\"default_branch\":\"main\"}".into());
        }
        if let Some(rest) = h.path.strip_prefix("/repos/o/r/pulls?state=all&head=o%3A") {
            let head = rest.split('&').next().unwrap_or("");
            let found: Vec<&Value> = prs.values().filter(|p| p["head"]["ref"].as_str() == Some(head)).collect();
            return (200, vec![], json!(found).to_string());
        }
        if h.method == "POST" && h.path == "/graphql" {
            let body: Value = serde_json::from_str(&h.body).unwrap();
            let (q, vars) = (body["query"].as_str().unwrap_or(""), &body["variables"]);
            if q.contains("pullRequests(") {
                let from: usize = vars["after"].as_str().and_then(|c| c.strip_prefix('c')).and_then(|c| c.parse().ok()).unwrap_or(0);
                let all: Vec<&Value> = prs.values().filter(|p| !p["labels"].as_array().unwrap().is_empty()).collect();
                let page: Vec<Value> = all.iter().skip(from).take(100).map(|p| node(p)).collect();
                let more = from + 100 < all.len();
                let end = if more { json!(format!("c{}", from + 100)) } else { Value::Null };
                return (200, vec![("x-ratelimit-remaining", "4000".into())], json!({"data": {"repository": {"pullRequests": {"totalCount": all.len(), "pageInfo": {"hasNextPage": more, "endCursor": end}, "nodes": page}}}}).to_string());
            }
            // `p<alias>: pullRequest(number: N)` (the rotation) or `p<i>:pullRequest(number:$n<i>)` (`Hub::fresh`).
            let mut repository = serde_json::Map::new();
            if q.contains("$n0") {
                for i in 0.. {
                    let Some(n) = vars[format!("n{i}")].as_u64() else { break };
                    repository.insert(format!("p{i}"), prs.get(&n).map(node).unwrap_or(Value::Null));
                }
            } else {
                for n in q.split("pullRequest(number: ").skip(1).map(|r| r.split(')').next().unwrap().parse::<u64>().unwrap()) {
                    repository.insert(format!("p{n}"), prs.get(&n).map(node).unwrap_or(Value::Null));
                }
            }
            return (200, vec![("x-ratelimit-remaining", "4000".into())], json!({"data": {"repository": repository}}).to_string());
        }
        (404, vec![], "{\"message\":\"Not Found\"}".into())
    })
}

/// What the requests since `from` were for.
fn kinds(s: &Server, from: usize) -> BTreeMap<&'static str, usize> {
    let mut out = BTreeMap::new();
    for h in s.hits.lock().unwrap().iter().skip(from) {
        let k = if h.path.starts_with("/repos/o/r/issues") {
            "probe"
        } else if h.path.contains("/pulls?state=all&head=") {
            "link"
        } else if h.path == "/graphql" && h.body.contains("pullRequests(") {
            "listing page"
        } else if h.path == "/graphql" && h.body.contains("$n0") {
            "fresh"
        } else if h.path == "/graphql" {
            "rotation"
        } else {
            "other"
        };
        *out.entry(k).or_insert(0) += 1;
    }
    out
}

fn show(what: &str, k: &BTreeMap<&'static str, usize>) {
    println!("{what:<46} {} request(s): {k:?}", k.values().sum::<usize>());
}

#[test]
fn requests_a_pass_at_a_thousand_tops_a_rotation_pass_and_the_reads_of_a_build_with_a_stack() {
    let s = github(thousand_tops());
    let shared = labelled::Shared::default();
    let mut r = reader(&s, "main").sharing(&shared);
    r.stack.on = true;
    // The first passes find the chains: each pass looks at no more than the walks it may make (`WALK_FOR` keeps them).
    let (mut passes, mut first_listing) = (0, None);
    let (steady, ready) = loop {
        passes += 1;
        assert!(passes < 60, "the chains are never all found");
        shared.begin_pass();
        let mark = s.count();
        let ready = r.ready().unwrap().len();
        let k = kinds(&s, mark);
        if passes == 1 {
            show("first pass (listing, nothing remembered yet)", &k);
            first_listing = Some(k.clone());
        }
        if !k.contains_key("link") && passes > 1 {
            break (k, ready);
        }
    };
    println!("{passes} passes to find every chain; {ready} pull requests are in the queue (1000 tops and the 2000 they stand on)");
    assert_eq!(ready, 3 * TOPS as usize);
    // The first listing is a hundred a page.
    assert_eq!(first_listing.unwrap().get("listing page").copied(), Some(10));
    // A pass in which nothing changed: the two conditional questions, and the rotation of this pass (200 pull requests, 50 a request).
    show("pass, nothing changed (rotation included)", &steady);
    assert_eq!(steady, BTreeMap::from([("probe", 2), ("rotation", 4)]));
    // A pass that does not rotate costs the questions alone: the same reader asked again within the pass.
    let mark = s.count();
    r.ready().unwrap();
    assert_eq!(s.count(), mark, "a second ask in the pass costs nothing");
    // Ten passes read every one of the 2000 pull requests the chains run through, and the walks are believed meanwhile.
    let mark = s.count();
    for _ in 0..10 {
        shared.begin_pass();
        r.ready().unwrap();
    }
    let ten = kinds(&s, mark);
    show("ten passes in a row, nothing changed", &ten);
    assert_eq!(ten, BTreeMap::from([("probe", 20), ("rotation", 40)]));
    // A batch of four tops, each with its two below: what the core asks before it builds, while it tests and before it lands.
    let numbers: Vec<u64> = (1..=4u64).flat_map(|n| [n, 3000 + n, 2000 + n]).collect();
    let prs: Vec<Pr> = numbers.iter().map(|n| Pr { number: *n, head_sha: format!("s{n}") }).collect();
    let mark = s.count();
    let layout = r.layout(&prs).unwrap();
    assert_eq!(layout.stacks.members.len(), 3 * TOPS as usize, "the stacks are the chains the passes found, kept: asking for the layout costs no request");
    show("layout of a batch (what fresh_split asks first)", &kinds(&s, mark));
    let mark = s.count();
    let found = r.fresh(&numbers).unwrap();
    assert_eq!(found.len(), 12);
    let one = kinds(&s, mark);
    show("one fresh read of a batch of 12 (build, test, land)", &one);
    assert_eq!(one, BTreeMap::from([("fresh", 1)]));
    // 120 pull requests is three requests (50 each).
    let all: Vec<u64> = (1..=TOPS).take(120).collect();
    let mark = s.count();
    r.fresh(&all).unwrap();
    assert_eq!(kinds(&s, mark), BTreeMap::from([("fresh", 3)]));
}
