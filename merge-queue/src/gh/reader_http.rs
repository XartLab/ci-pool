//! The reader's own HTTP, against a server on this machine that says what GitHub says: the
//! conditional requests, the rate-limit headers, and one listing shared by two queues.
use super::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

pub(super) struct Hit {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: String,
}

/// (status, headers, body)
pub(super) type Said = (u16, Vec<(&'static str, String)>, String);

pub(super) struct Server {
    pub(super) api: String,
    pub(super) hits: Arc<Mutex<Vec<Hit>>>,
}

impl Server {
    pub(super) fn count(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

fn read_request(s: &mut std::net::TcpStream) -> Option<Hit> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split(' ');
    let (method, path) = (first.next()?.to_string(), first.next()?.to_string());
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string())).collect();
    let want: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    while buf.len() < head_end + 4 + want {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[(head_end + 4).min(buf.len())..]).to_string();
    Some(Hit { method, path, headers, body })
}

pub(super) fn serve(mut script: impl FnMut(&Hit) -> Said + Send + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let Some(hit) = read_request(&mut s) else { continue };
            let (status, headers, body) = script(&hit);
            seen.lock().unwrap().push(hit);
            if status == 0 {
                // Close after accepting the whole request, before any response headers.
                continue;
            }
            let body = if status == 304 { String::new() } else { body };
            let mut out = format!("HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Type: application/json\r\n");
            if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length")) {
                out += &format!("Content-Length: {}\r\n", body.len());
            }
            for (k, v) in headers {
                out += &format!("{k}: {v}\r\n");
            }
            out += "\r\n";
            let _ = s.write_all(out.as_bytes());
            let _ = s.write_all(body.as_bytes());
        }
    });
    Server { api, hits }
}

#[test]
fn lost_write_reply_warns_the_status_caller_and_the_webhook() {
    let s = serve(|h| if h.method == "GET" { (200, vec![], json!({"head":{"sha":"abc"}}).to_string()) } else { (0, vec![], String::new()) });
    let mut w = Writer(reader(&s, "main"));
    let crate::core::Wrote::Refused { status: 0, why } = w.show_ok(7, "pending", "why") else { panic!("expected a lost answer") };
    let hook = crate::webhook::hook(std::time::Duration::from_secs(5));
    let hook_err = crate::notify::post_json(&hook, &format!("{}/secret", s.api), &json!({})).unwrap_err();
    let hits = s.hits.lock().unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!((hits[1].method.as_str(), hits[1].path.as_str()), ("POST", "/repos/o/r/statuses/abc"));
    assert_eq!(serde_json::from_str::<Value>(&hits[1].body).unwrap()["state"], "pending");
    for err in [why, hook_err] {
        assert!(err.contains("the request may have been sent") && !err.contains("secret"), "{err}");
    }
}

#[test]
fn cold_protections_charge_a_truncated_first_look_before_the_next_pr() {
    let s = serve(|h| if h.path.contains("/pulls?") {
        (503, vec![], "unavailable".into())
    } else {
        (200, vec![("Content-Length", "500".into())], "{\"state\":".into())
    });
    let settings: queue_settings::Settings = toml::from_str("[protections]\nmerge_after = true").unwrap();
    let mut r = reader(&s, "main");
    r.rules = Some(Arc::new(crate::rules::compile(&settings).unwrap()));
    let ready: Vec<_> = (1..=8).map(|number| Pr { number, head_sha: format!("h{number}") }).collect();
    budget::set_per_minute(1);
    // The protections pass still sees the ready list while landing is paused.
    let outcomes = r.protection_outcomes(&mut State::default(), &ready);
    assert!(outcomes.is_empty());
    let hits = s.hits.lock().unwrap();
    assert!(hits[0].path.contains("/pulls?"));
    assert_eq!(hits[1].path, "/repos/o/r/pulls/1");
    assert_eq!(hits.len(), 2, "the listing and exactly one cold GET");
    assert_eq!(r.calls, 2);
    assert!(!budget::may_look());
}

pub(super) fn reader(server: &Server, base: &str) -> Reader {
    let names = Names { repo: "o/r".into(), base: base.into(), label: "ready-to-merge".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
    Reader::new(names, "token").at(&server.api)
}

#[test]
fn an_answer_is_kept_with_its_etag_and_asked_again_with_it() {
    let s = serve(|h| match h.headers.get("if-none-match") {
        Some(t) if t == "W/\"1\"" => (304, vec![("etag", "W/\"1\"".into())], String::new()),
        _ => (200, vec![("etag", "W/\"1\"".into())], "{\"a\":1}".into()),
    });
    let mut r = reader(&s, "main");
    let first = r.answer(&Path::lit("/repos/o/r/thing"));
    assert_eq!((first.status, first.body["a"].clone(), r.not_modified), (200, json!(1), 0));
    let again = r.answer(&Path::lit("/repos/o/r/thing"));
    assert_eq!((again.status, again.body["a"].clone(), r.not_modified), (200, json!(1), 1), "a 304 is the kept answer");
    let hits = s.hits.lock().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].headers.get("if-none-match"), None);
    assert_eq!(hits[1].headers.get("if-none-match").map(String::as_str), Some("W/\"1\""));
    assert_eq!(hits[0].headers.get("authorization").map(String::as_str), Some("Bearer token"));
}

#[test]
fn a_redirect_is_the_answer_and_is_never_followed() {
    // GitHub answers 301 for a repository that was renamed. Followed, the request would go on without
    // the token (a redirected request never carries it), to be answered as somebody else.
    let s = serve(|h| if h.path.starts_with("/repos/o/r/issues") { (301, vec![("location", "/repositories/7/issues".to_string())], "{\"message\":\"Moved Permanently\",\"url\":\"https://api.github.com/repositories/7/issues\"}".into()) } else { (200, vec![], "[]".into()) });
    let mut r = reader(&s, "main");
    let got = labelled::Net::get(&mut r, &Path::lit("/repos/o/r/issues?labels=x"), None);
    assert_eq!((got.status, got.body["url"].as_str()), (301, Some("https://api.github.com/repositories/7/issues")));
    assert_eq!(s.count(), 1, "one request, not the one the Location names");
}

#[test]
fn an_ordinary_403_is_a_refusal_and_not_a_rate_limit() {
    let s = serve(|_| (403, vec![("x-ratelimit-remaining", "4000".into()), ("x-ratelimit-reset", "9999999999".into())], "{\"message\":\"Resource not accessible by integration\"}".into()));
    let mut r = reader(&s, "main");
    let a = r.answer(&Path::lit("/repos/o/r/a"));
    assert_eq!(a.status, 403);
    assert!(r.shared().waiting(Mono::now()).is_none());
    // The next request is sent: nothing waits.
    assert_eq!(r.answer(&Path::lit("/repos/o/r/b")).status, 403);
    assert_eq!(s.count(), 2);
}

#[test]
fn retry_after_stops_every_request_until_it_has_passed() {
    let s = serve(|_| (403, vec![("retry-after", "120".into())], "{\"message\":\"You have exceeded a secondary rate limit.\"}".into()));
    let mut r = reader(&s, "main");
    assert_eq!(r.answer(&Path::lit("/repos/o/r/a")).status, 403);
    let w = r.shared().waiting(Mono::now()).expect("waiting");
    assert!((118..=121).contains(&w.secs_left(Mono::now())), "{}", w.secs_left(Mono::now()));
    // Reads and writes are not sent while it lasts, and say why.
    let got = r.answer(&Path::lit("/repos/o/r/b"));
    assert_eq!(got.status, 0);
    assert!(got.body["message"].as_str().unwrap().contains("not sent"), "{}", got.body);
    let mut writer = Writer(r);
    let e = writer.send("POST", &Path::lit("/repos/o/r/issues/1/comments"), Some(json!({"body": "x"}))).unwrap_err();
    assert!(e.contains("not sent") && e.contains("rate limit"), "{e}");
    assert_eq!(s.count(), 1, "one request went out, the rest stayed here");
}

#[test]
fn the_last_request_the_allowance_lets_through_starts_the_wait() {
    let reset = epoch() + 90;
    let s = serve(move |_| (200, vec![("x-ratelimit-remaining", "0".into()), ("x-ratelimit-reset", reset.to_string()), ("x-ratelimit-resource", "graphql".into())], "{\"data\":{}}".into()));
    let mut r = reader(&s, "main");
    assert!(r.graphql("query{x}", json!({})).is_ok());
    let w = r.shared().waiting(Mono::now()).expect("waiting");
    assert!((88..=92).contains(&w.secs_left(Mono::now())) && w.why.contains("graphql"), "{w:?}");
    // The core allowance is another one: reads of it are not held back.
    assert!(r.shared().blocks("core", Mono::now()).is_none() && r.shared().blocks("graphql", Mono::now()).is_some());
    assert_eq!(r.graphql("query{x}", json!({})).unwrap_err().contains("not sent"), true);
    assert_eq!(s.count(), 1);
}

#[test]
fn an_exhausted_graphql_allowance_starts_the_wait_on_refusal() {
    let reset = epoch() + 90;
    let s = serve(move |h| {
        let (status, remaining) = if h.body.contains("denied") { (403, "0") } else { (200, "1") };
        (status, vec![("x-ratelimit-remaining", remaining.into()), ("x-ratelimit-reset", reset.to_string()), ("x-ratelimit-resource", "graphql".into())], "{\"data\":{}}".into())
    });
    let mut r = reader(&s, "main");
    assert!(r.graphql("query{x}", json!({})).is_ok());
    assert!(r.shared().waiting(Mono::now()).is_none());
    assert!(r.graphql("query{denied}", json!({})).is_err());
    let w = r.shared().waiting(Mono::now()).expect("waiting");
    assert!((88..=92).contains(&w.secs_left(Mono::now())) && w.why.contains("graphql"), "{w:?}");
    // The core allowance is another one: reads of it are not held back.
    assert!(r.shared().blocks("core", Mono::now()).is_none() && r.shared().blocks("graphql", Mono::now()).is_some());
    assert_eq!(r.graphql("query{x}", json!({})).unwrap_err().contains("not sent"), true);
    assert_eq!(s.count(), 2);
}

#[test]
fn graphql_says_a_limit_with_a_200_and_an_error() {
    let s = serve(|h| (if h.body.contains("denied") { 403 } else { 200 }, vec![], "{\"errors\":[{\"type\":\"RATE_LIMITED\",\"message\":\"API rate limit already exceeded for user ID 7.\"}]}".into()));
    let mut r = reader(&s, "main");
    assert!(r.graphql("query{x}", json!({})).is_err());
    assert!(r.shared().waiting(Mono::now()).is_none());
    assert!(r.graphql("query{denied}", json!({})).is_err());
    let w = r.shared().waiting(Mono::now()).expect("waiting");
    assert!((59..=61).contains(&w.secs_left(Mono::now())));
}

#[test]
fn a_429_on_a_write_holds_the_reads_too_and_a_wait_that_has_ended_is_forgotten() {
    let s = serve(|_| (429, vec![("retry-after", "1".into())], "{\"message\":\"slow down\"}".into()));
    let mut w = Writer(reader(&s, "main"));
    assert_eq!(w.send("POST", &Path::lit("/repos/o/r/issues/1/comments"), Some(json!({"body": "x"}))).unwrap().0, 429);
    assert!(w.0.shared().waiting(Mono::now()).is_some());
    assert!(w.0.answer(&Path::lit("/repos/o/r/a")).body["message"].as_str().unwrap().contains("not sent"));
    // A second later the wait is over without anybody clearing it, and the next request goes out.
    std::thread::sleep(Duration::from_millis(2200));
    assert!(w.0.shared().waiting(Mono::now()).is_none());
    assert_eq!(w.0.answer(&Path::lit("/repos/o/r/a")).status, 429);
    assert_eq!(s.count(), 2);
}

/// A GitHub for the reader's listing: the two questions with an ETag each and the GraphQL list.
fn listing_server(labelled: Vec<u64>) -> Server {
    serve(move |h| {
        if h.path.starts_with("/repos/o/r/issues/events?per_page=") {
            return match h.headers.get("if-none-match") {
                Some(t) if t == "W/\"feed\"" => (304, vec![("etag", "W/\"feed\"".into())], String::new()),
                _ => (200, vec![("etag", "W/\"feed\"".into())], "[{\"id\":1}]".into()),
            };
        }
        if h.path.starts_with("/repos/o/r/issues?labels=ready-to-merge&state=open&sort=updated&direction=desc&per_page=1") {
            return match h.headers.get("if-none-match") {
                Some(t) if t == "W/\"top\"" => (304, vec![("etag", "W/\"top\"".into())], String::new()),
                _ => (200, vec![("etag", "W/\"top\"".into())], "[{\"number\":1}]".into()),
            };
        }
        if h.method == "DELETE" {
            return (200, vec![], "[]".into());
        }
        if h.method == "POST" && h.path == "/graphql" {
            let nodes: Vec<Value> = labelled.iter().map(|n| json!({"number": n, "baseRefName": if n % 2 == 0 { "release" } else { "main" }, "headRefOid": format!("h{n}"), "isDraft": false, "body": format!("Depends-On: #{}", n + 100), "labels": {"totalCount": 1, "nodes": [{"name": "ready-to-merge"}]}})).collect();
            return (200, vec![("x-ratelimit-remaining", "4000".into())], json!({"data": {"repository": {"pullRequests": {"totalCount": nodes.len(), "pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": nodes}}}}).to_string());
        }
        (404, vec![], "{\"message\":\"Not Found\"}".into())
    })
}

#[test]
fn two_queues_of_one_repository_share_one_probe_and_one_listing_per_pass() {
    let s = listing_server(vec![5, 6, 7, 8]);
    let shared = labelled::Shared::default();
    let (mut main, mut release) = (reader(&s, "main").sharing(&shared), reader(&s, "release").sharing(&shared));
    shared.begin_pass();
    let a: Vec<u64> = main.ready().unwrap().iter().map(|p| p.number).collect();
    let b: Vec<u64> = release.ready().unwrap().iter().map(|p| p.number).collect();
    assert_eq!((a, b), (vec![5, 7], vec![6, 8]));
    assert_eq!(s.count(), 3, "the two questions and a listing, for both queues");
    assert_eq!((main.labelled_all().unwrap().len(), main.labelled_base().unwrap().len(), release.labelled_base().unwrap().len()), (4, 2, 2));
    assert_eq!(s.count(), 3, "asking again in the pass costs nothing");
    // Descriptions come from the same listing: Depends-On needs no call of its own.
    assert_eq!(main.body_of(5), "Depends-On: #105");
    assert_eq!(main.body_of(99), "");
    // The next pass, nothing changed: two conditional requests, which GitHub answers 304.
    shared.begin_pass();
    assert_eq!(main.ready().unwrap().len() + release.ready().unwrap().len(), 4);
    assert_eq!(s.count(), 5);
    let hits = s.hits.lock().unwrap();
    assert_eq!(hits[3].headers.get("if-none-match").map(String::as_str), Some("W/\"top\""));
    assert_eq!(hits[4].headers.get("if-none-match").map(String::as_str), Some("W/\"feed\""));
    assert!(hits[2].body.contains("\"variables\"") && hits[2].body.contains("ready-to-merge"));
}

#[test]
fn what_a_scope_asks_of_a_pull_request_comes_from_the_pass_listing_and_costs_no_request() {
    // A pass of a queue with a pause, a freeze and a window to judge: the facts every scope reads
    // (labels, author, base branch) are fields of the listing the pass read once, for both queues.
    let s = listing_server(vec![5, 6, 7, 8]);
    let shared = labelled::Shared::default();
    let (mut main, mut release) = (ReadOnly(reader(&s, "main").sharing(&shared)), ReadOnly(reader(&s, "release").sharing(&shared)));
    shared.begin_pass();
    let (a, b) = (main.ready().unwrap(), release.ready().unwrap());
    assert_eq!(s.count(), 3, "the two questions and a listing");
    let (fa, fb) = (Hub::facts(&mut main, &a).unwrap(), Hub::facts(&mut release, &b).unwrap());
    assert_eq!(fa.keys().copied().collect::<Vec<_>>(), vec![5, 7]);
    assert_eq!(fb.keys().copied().collect::<Vec<_>>(), vec![6, 8]);
    assert!(fa.values().all(|f| f.base == "main" && f.labels == vec!["ready-to-merge".to_string()]));
    assert!(fb.values().all(|f| f.base == "release"));
    // Asked again at every look of the step (the batch, the others, the landing): still no request.
    for _ in 0..10 {
        Hub::facts(&mut main, &a).unwrap();
        Hub::facts(&mut main, &a[..1]).unwrap();
    }
    assert_eq!(s.count(), 3, "the facts cost no request of their own");
    // A pull request the listing does not hold has no facts, and one the pass could not read is an
    // error: a scope that cannot be judged does not let a merge through.
    assert!(Hub::facts(&mut main, &[Pr { number: 99, head_sha: "h".into() }]).unwrap().is_empty());
    let down = serve(|_| (500, vec![], "{\"message\":\"down\"}".into()));
    let mut lost = ReadOnly(reader(&down, "main"));
    assert!(Hub::facts(&mut lost, &a).is_err());
}
#[test]
fn what_the_writer_took_out_or_landed_is_left_out_of_the_listing_though_github_still_lists_it() {
    // The server lists 5 and 7 (on main) at every request, as GitHub does for a few seconds after the
    // queue took the label off one or moved the base branch to a commit holding the other.
    let s = listing_server(vec![5, 7, 9]);
    let shared = labelled::Shared::default();
    let mut w = Writer(reader(&s, "main").sharing(&shared));
    w.0.legacy_comment = false;
    shared.begin_pass();
    assert_eq!(w.ready().unwrap().iter().map(|p| p.number).collect::<Vec<_>>(), vec![5, 7, 9]);
    w.eject(5, "merge conflict with the base branch").unwrap();
    assert!(s.hits.lock().unwrap().iter().any(|h| h.method == "DELETE" && h.path == "/repos/o/r/issues/5/labels/ready-to-merge"));
    shared.begin_pass();
    assert_eq!(w.ready().unwrap().iter().map(|p| p.number).collect::<Vec<_>>(), vec![7, 9], "#5 is not queued, whatever the listing says");
    w.landed(&[Pr { number: 7, head_sha: "h7".into() }], "tip");
    shared.begin_pass();
    assert_eq!(w.ready().unwrap().iter().map(|p| p.number).collect::<Vec<_>>(), vec![9], "#7 landed");
    // The read-only hub does not tell anything it did not do.
    let mut ro = ReadOnly(reader(&s, "main").sharing(&shared));
    ro.landed(&[Pr { number: 9, head_sha: "h9".into() }], "tip");
    shared.begin_pass();
    assert_eq!(ro.ready().unwrap().iter().map(|p| p.number).collect::<Vec<_>>(), vec![9]);
}

#[test]
fn a_reader_made_alone_has_its_own_listing_and_its_own_waits() {
    let s = listing_server(vec![3]);
    let (mut a, mut b) = (reader(&s, "main"), reader(&s, "main"));
    assert_eq!(a.ready().unwrap().len(), 1);
    assert_eq!(b.ready().unwrap().len(), 1);
    assert_eq!(s.count(), 6);
}

#[test]
fn the_answers_kept_for_conditional_requests_are_one_cache_for_the_process_and_one_token_never_gets_the_others() {
    let s = serve(|h| match h.headers.get("if-none-match") {
        Some(t) if t == "W/\"1\"" => (304, vec![("etag", "W/\"1\"".into())], String::new()),
        _ => (200, vec![("etag", "W/\"1\"".into())], "{\"a\":[1,2,3]}".into()),
    });
    let shared = labelled::Shared::default();
    let names = |b: &str| Names { repo: "o/r".into(), base: b.into(), label: "ready-to-merge".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
    let (mut one, mut two) = (Reader::new(names("main"), "token").at(&s.api).sharing(&shared), Reader::new(names("release"), "token").at(&s.api).sharing(&shared));
    let mut other = Reader::new(names("main"), "another token").at(&s.api).sharing(&shared);
    assert_eq!(one.answer(&Path::lit("/repos/o/r/thing")).body["a"], json!([1, 2, 3]));
    // The second reader of the same token asks with the ETag the first one's answer left, and gets its text back.
    assert_eq!((two.answer(&Path::lit("/repos/o/r/thing")).body["a"].clone(), two.not_modified), (json!([1, 2, 3]), 1));
    // Another token is not given what a token with other rights was: it asks without.
    assert_eq!(other.answer(&Path::lit("/repos/o/r/thing")).status, 200);
    let hits = s.hits.lock().unwrap();
    let asked: Vec<Option<&str>> = hits.iter().map(|h| h.headers.get("if-none-match").map(String::as_str)).collect();
    assert_eq!(asked, vec![None, Some("W/\"1\""), None]);
    drop(hits);
    // What is held is counted by what it takes: the text, its key and ETag, and the slots.
    let (entries, bytes) = shared.cache_size();
    assert_eq!(entries, 2);
    assert!(bytes > 2 * ("{\"a\":[1,2,3]}".len()), "{bytes}");
}

#[test]
fn a_member_asked_for_by_number_is_one_request_and_everything_that_exists_is_returned_for_the_caller_to_judge() {
    let s = serve(|h| {
        assert!(h.method == "POST" && h.path == "/graphql");
        let node = |n: u64, base: &str| json!({"state": "OPEN", "number": n, "baseRefName": base, "headRefOid": format!("h{n}"), "isDraft": n == 3, "labels": {"totalCount": 1, "nodes": [{"name": "ready-to-merge"}]}});
        (200, vec![], json!({"data": {"repository": {"p0": node(1, "main"), "p1": node(2, "release"), "p2": node(3, "main"), "p3": {"state": "MERGED", "number": 4, "baseRefName": "main", "headRefOid": "h4", "labels": {"totalCount": 0, "nodes": []}}}}}).to_string())
    });
    let shared = labelled::Shared::default();
    let mut main = reader(&s, "main").sharing(&shared);
    let got = main.fresh(&[1, 2, 3, 4]).unwrap();
    let by: Vec<_> = got.iter().map(|p| (p.number, p.draft, p.head.clone(), p.base.clone(), p.state)).collect();
    let (open, merged) = (crate::core::PrState::Open, crate::core::PrState::Merged);
    assert_eq!(by, vec![(1, false, "h1".to_string(), "main".to_string(), open), (2, false, "h2".to_string(), "release".to_string(), open), (3, true, "h3".to_string(), "main".to_string(), open), (4, false, "h4".to_string(), "main".to_string(), merged)]);
    assert_eq!(s.count(), 1);
    let sent: Value = serde_json::from_str(&s.hits.lock().unwrap()[0].body).unwrap();
    assert_eq!((sent["variables"]["n0"].clone(), sent["variables"]["n3"].clone(), sent["variables"]["l"].clone()), (json!(1), json!(4), Value::Null), "numbers are variables; the label is read from the answer, not asked");
}

#[test]
fn what_is_kept_for_a_conditional_request_belongs_to_the_api_host_as_well_as_the_token() {
    // Two hosts, one token, one cache: the second host must not be sent the first one's ETag and must
    // not be answered with the first one's text.
    let a = serve(|_| (200, vec![("etag", "W/\"a\"".into())], "{\"from\":\"a\"}".into()));
    let b = serve(|h| match h.headers.get("if-none-match") {
        Some(_) => (304, vec![], String::new()),
        None => (200, vec![("etag", "W/\"b\"".into())], "{\"from\":\"b\"}".into()),
    });
    let shared = labelled::Shared::default();
    let (mut ra, mut rb) = (reader(&a, "main").sharing(&shared), reader(&b, "main").sharing(&shared));
    assert_eq!(ra.get(&Path::lit("/repos/o/r/x")).unwrap()["from"], "a");
    assert_eq!(rb.get(&Path::lit("/repos/o/r/x")).unwrap()["from"], "b");
    // Each is answered from its own entry afterwards.
    assert_eq!(rb.get(&Path::lit("/repos/o/r/x")).unwrap()["from"], "b");
    assert_eq!(shared.cache_size().0, 2);
}

/// Records the status of every GET of the reader it forwards to.
struct Spy<'a>(&'a mut Reader, Vec<(String, u16)>);
impl labelled::Net for Spy<'_> {
    fn get(&mut self, path: &Path, etag: Option<&str>) -> labelled::Reply {
        let r = self.0.fetch(path, etag);
        self.1.push((path.to_string(), r.status));
        r
    }
    fn graphql(&mut self, query: &str, vars: &Value) -> labelled::Reply {
        self.0.post_graphql(query, vars)
    }
}

/// Against GitHub itself, read-only: `cargo test live -- --ignored --nocapture` (needs `gh auth login`).
/// A public repository with some labelled pull requests; the numbers are what a pass costs.
#[test]
#[ignore = "reads GitHub: needs a token, and the repository's labelled pull requests"]
fn live_an_unchanged_pass_is_two_conditional_requests() {
    let token = token("").expect("gh auth login");
    let shared = labelled::Shared::default();
    let names = Names { repo: "cli/cli".into(), base: "trunk".into(), label: "external".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
    let mut r = Reader::new(names, &token).sharing(&shared);
    shared.begin_pass();
    let first = r.labelled_all().unwrap();
    let after_first = r.calls;
    let ready = r.ready().unwrap();
    assert_eq!(r.calls, after_first, "a second ask in the pass costs nothing");
    shared.begin_pass();
    let again = r.labelled_all().unwrap();
    println!("labelled {}, ready on trunk {}, first pass {} requests, unchanged pass {} request(s), same listing reused: {}", first.len(), ready.len(), after_first, r.calls - after_first, Arc::ptr_eq(&first, &again));
    assert_eq!(after_first, 3, "the two questions and one page");
    assert_eq!(r.calls - after_first, 2, "the two questions");
    // What GitHub answered to each of the two (a spy on the next unchanged pass).
    shared.begin_pass();
    let mut spy = Spy(&mut r, Vec::new());
    shared.read("cli/cli", "external", &mut spy, Mono::now()).unwrap();
    println!("an unchanged pass: {:?}", spy.1);
    // A busy repository's feed may well have moved in these seconds (and an irrelevant event costs nothing more).
    assert!(spy.1.len() == 2 && spy.1.iter().all(|s| s.1 == 304 || s.1 == 200), "{:?}", spy.1);
    // What changed and the members by number, with the queries the reader sends, against GitHub itself.
    let mark = first.iter().map(|p| p.updated.clone()).max().unwrap();
    let (changed, total) = labelled::list_changed_for_test(&mut r, "cli/cli", "external", &mark).unwrap();
    println!("changed since the newest member ({mark}): {} of {total} labelled", changed.len());
    assert!(total == first.len() && !changed.is_empty() && changed.len() < first.len().max(2));
    let numbers: Vec<u64> = first.iter().take(3).map(|p| p.number).collect();
    let before = r.calls;
    let now = r.fresh(&numbers).unwrap();
    println!("fresh: {} of {} members asked for, {} request(s); heads equal the listing: {}", now.len(), numbers.len(), r.calls - before, now.iter().all(|p| first.iter().any(|f| f.number == p.number && f.head == p.head)));
    println!("facts of the first member: state {:?}, review {:?}, milestone {:?}, {} labels", now[0].state, now[0].review_decision, now[0].milestone, now[0].labels.len());
    assert_eq!(r.calls - before, 1);
}

/// What a workflow does on GitHub, as far as a test branch goes: a run starts when a commit is pushed to a branch
/// (a branch pointed at the commit it is at is no push) or a branch is created; a run that was run again is the
/// same run, with another attempt.
#[derive(Default)]
struct Actions {
    branch: Option<String>,
    /// (id, commit, attempt, ended, days old)
    runs: Vec<(u64, String, u64, bool, u64)>,
    /// Runs of other workflows of the same commit (a deploy, a release: pushes to the base): (id, commit, ended).
    others: Vec<(u64, String, bool)>,
    /// What was asked of the branches and the runs, in order.
    asked: Vec<String>,
}

impl Actions {
    fn push(&mut self, sha: &str) {
        let id = self.runs.len() as u64 + 1;
        self.runs.push((id, sha.to_string(), 1, false, 0));
    }
}

fn actions_server(g: Arc<Mutex<Actions>>) -> Server {
    serve(move |h| {
        let mut g = g.lock().unwrap();
        let (path, query) = h.path.split_once('?').unwrap_or((h.path.as_str(), ""));
        let body: Value = serde_json::from_str(&h.body).unwrap_or(Value::Null);
        let sha = body["sha"].as_str().unwrap_or("").to_string();
        g.asked.push(format!("{} {path}", h.method));
        match (h.method.as_str(), path) {
            ("GET", "/repos/o/r/git/ref/heads/t") => match &g.branch {
                Some(at) => (200, vec![], json!({"object": {"sha": at}}).to_string()),
                None => (404, vec![], "{\"message\":\"Not Found\"}".into()),
            },
            ("GET", "/repos/o/r/actions/runs") => {
                let want = query.split('&').find_map(|q| q.strip_prefix("head_sha=")).unwrap_or("");
                let others: Vec<Value> = g.others.iter().filter(|r| r.1 == want).map(|r| json!({"id": r.0, "head_sha": r.1, "head_branch": "main", "event": "push", "run_attempt": 1, "status": if r.2 { "completed" } else { "in_progress" }, "conclusion": "success", "created_at": humantime::format_rfc3339_seconds(std::time::SystemTime::now()).to_string()})).collect();
                let mut list: Vec<Value> = g.runs.iter().filter(|r| r.1 == want).map(|r| json!({"id": r.0, "head_sha": r.1, "head_branch": "t", "event": "push", "run_attempt": r.2, "status": if r.3 { "completed" } else { "in_progress" }, "conclusion": if r.3 { json!("failure") } else { Value::Null }, "created_at": humantime::format_rfc3339_seconds(std::time::SystemTime::now() - std::time::Duration::from_secs(r.4 * 86_400)).to_string()})).collect();
                list.extend(others);
                (200, vec![], json!({"workflow_runs": list}).to_string())
            }
            ("PATCH", "/repos/o/r/git/refs/heads/t") if g.branch.is_none() => (404, vec![], "{\"message\":\"Reference does not exist\"}".into()),
            ("PATCH", "/repos/o/r/git/refs/heads/t") => {
                if g.branch.as_deref() != Some(sha.as_str()) {
                    g.push(&sha);
                }
                g.branch = Some(sha);
                (200, vec![], "{}".into())
            }
            ("POST", "/repos/o/r/git/refs") => {
                g.push(&sha);
                g.branch = Some(sha);
                (201, vec![], "{}".into())
            }
            ("DELETE", "/repos/o/r/git/refs/heads/t") => {
                g.branch = None;
                (204, vec![], String::new())
            }
            ("POST", p) if p.starts_with("/repos/o/r/actions/runs/") && p.ends_with("/rerun") => {
                let id: u64 = p.trim_start_matches("/repos/o/r/actions/runs/").trim_end_matches("/rerun").parse().unwrap();
                match g.runs.iter_mut().find(|r| r.0 == id) {
                    Some(r) => {
                        r.2 += 1;
                        r.3 = false;
                        (201, vec![], "{}".into())
                    }
                    None => (404, vec![], "{\"message\":\"Not Found\"}".into()),
                }
            }
            _ => (404, vec![], "{\"message\":\"no such thing here\"}".into()),
        }
    })
}

#[test]
fn testing_a_commit_again_that_the_test_branch_is_at_starts_a_run_for_certain() {
    let g = Arc::new(Mutex::new(Actions::default()));
    let s = actions_server(g.clone());
    let mut w = Writer(reader(&s, "main"));
    // The first time: the branch is made, and the push runs the workflows.
    w.start_test("abc", 0).unwrap();
    assert_eq!(g.lock().unwrap().runs.len(), 1);
    // What pointing a branch at the commit it is at does: nothing starts (the premise of all this).
    w.point("t", "abc").unwrap();
    assert_eq!(g.lock().unwrap().runs.len(), 1, "no push, no run");
    // Tested again after the run ended: the run is run again, a new attempt of the run there is.
    g.lock().unwrap().runs[0].3 = true;
    g.lock().unwrap().asked.clear();
    w.start_test("abc", 0).unwrap();
    {
        let g = g.lock().unwrap();
        assert_eq!((g.runs.len(), g.runs[0].2, g.runs[0].3), (1, 2, false), "attempt 2 of the same run, running");
        assert!(g.asked.iter().any(|a| a == "POST /repos/o/r/actions/runs/1/rerun") && !g.asked.iter().any(|a| a.contains("/git/refs")), "{:?}", g.asked);
    }
    // One that has not ended is the test: nothing is asked of GitHub but the list.
    g.lock().unwrap().asked.clear();
    w.start_test("abc", 0).unwrap();
    assert!(g.lock().unwrap().asked.iter().all(|a| a.starts_with("GET")), "{:?}", g.lock().unwrap().asked);
    // A run too old to be run again: the branch is deleted and made again, and that is a push: a new run.
    {
        let mut g = g.lock().unwrap();
        g.runs[0].3 = true;
        g.runs[0].4 = 40;
    }
    w.start_test("abc", 0).unwrap();
    let g = g.lock().unwrap();
    assert_eq!(g.runs.len(), 2, "a new run id: {:?}", g.runs);
    assert_eq!(g.runs[1].0, 2);
    assert!(g.asked.iter().any(|a| a == "DELETE /repos/o/r/git/refs/heads/t") && g.branch.as_deref() == Some("abc"), "{:?}", g.asked);
}

/// The base's own tip is the probe commit of a test of the base: other workflows ran on it when it was pushed to the base
/// (a deploy, a release). Those runs are not the queue's test: they are never run again and never count as going.
#[test]
fn only_the_runs_of_the_queues_test_branch_are_run_again_or_counted_as_going() {
    // A deploy that ended and one that has not, beside the queue's own run that ended.
    let g = Arc::new(Mutex::new(Actions { branch: Some("abc".into()), runs: vec![(1, "abc".into(), 1, true, 0)], others: vec![(100, "abc".into(), true), (101, "abc".into(), false)], ..Actions::default() }));
    let s = actions_server(g.clone());
    let mut w = Writer(reader(&s, "main"));
    // The deploy that has not ended is no test that is going: the queue's run is run again.
    assert!(!w.0.going("abc").unwrap(), "a deploy that goes on is not the queue's test");
    w.start_test("abc", 0).unwrap();
    {
        let g = g.lock().unwrap();
        assert_eq!((g.runs[0].2, g.runs[0].3), (2, false), "the queue's run was run again");
        let posts: Vec<&String> = g.asked.iter().filter(|a| a.starts_with("POST")).collect();
        assert_eq!(posts, vec!["POST /repos/o/r/actions/runs/1/rerun"], "nothing else is run again: {:?}", g.asked);
    }
    // Only the deploy is there (its run ended): the queue has no run of its own, so the branch is made anew.
    let g = Arc::new(Mutex::new(Actions { branch: Some("abc".into()), others: vec![(100, "abc".into(), true)], ..Actions::default() }));
    let s = actions_server(g.clone());
    let mut w = Writer(reader(&s, "main"));
    w.start_test("abc", 0).unwrap();
    let g = g.lock().unwrap();
    assert!(!g.asked.iter().any(|a| a.contains("/rerun")), "{:?}", g.asked);
    assert_eq!(g.runs.len(), 1, "a new run of the queue's own: {:?}", g.runs);
}

#[test]
fn a_workflow_that_is_not_the_queues_test_says_nothing_of_the_commit_and_is_not_stopped_by_the_queue() {
    use crate::core::Verdict;
    // A deploy that succeeded and one that goes on, on the commit the queue is about to test (or tests).
    let g = Arc::new(Mutex::new(Actions { branch: Some("abc".into()), others: vec![(100, "abc".into(), true), (101, "abc".into(), false)], ..Actions::default() }));
    let s = actions_server(g.clone());
    let mut w = Writer(reader(&s, "main"));
    assert_eq!(w.0.runs("abc").unwrap(), Verdict::Nothing, "a deploy that succeeded is no test of the commit");
    w.call_off("abc").unwrap();
    assert!(!g.lock().unwrap().asked.iter().any(|a| a.contains("/cancel")), "a run that is not the queue's is not the queue's to stop: {:?}", g.lock().unwrap().asked);
}

#[test]
fn testing_a_commit_no_run_of_which_exists_makes_the_branch_anew() {
    let g = Arc::new(Mutex::new(Actions { branch: Some("abc".into()), ..Actions::default() }));
    let s = actions_server(g.clone());
    let mut w = Writer(reader(&s, "main"));
    w.start_test("abc", 0).unwrap();
    assert_eq!(g.lock().unwrap().runs.len(), 1, "the branch was there and nothing had run: a new branch, a new run");
}

#[test]
fn a_commit_github_does_not_answer_for_is_not_a_commit_that_is_not_an_ancestor() {
    let s = serve(|h| match h.path.as_str() {
        p if p.contains("/compare/gone...") => (404, vec![], "{\"message\":\"Not Found\"}".into()),
        p if p.contains("/compare/unknown...") => (422, vec![], "{\"message\":\"No common ancestor between these commits\"}".into()),
        p if p.contains("/compare/ahead...") => (200, vec![], "{\"status\":\"ahead\"}".into()),
        _ => (200, vec![], "{\"status\":\"diverged\"}".into()),
    });
    let mut r = reader(&s, "main");
    let e = r.is_ancestor_of("gone", "b").unwrap_err();
    assert!(e.contains("404"), "{e}");
    assert!(r.is_ancestor_of("unknown", "b").unwrap_err().contains("422"));
    assert_eq!(r.is_ancestor_of("ahead", "b"), Ok(true));
    assert_eq!(r.is_ancestor_of("other", "b"), Ok(false), "a commit that diverged is not in it: that is an answer");
}

/// A queue that was running when the land ref was named `<build branch>-land` may have left one: tidy removes it too.
#[test]
fn tidy_sweeps_the_land_ref_under_its_old_name_as_well() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let s = serve(move |h| {
        log.lock().unwrap().push(format!("{} {}", h.method, h.path));
        match h.method.as_str() {
            "DELETE" => (204, vec![], String::new()),
            _ => (200, vec![], "[]".into()),
        }
    });
    let mut r = reader(&s, "main");
    (r.names.build_branch, r.names.test_branch, r.names.land_branch) = ("merge-queue/build/main".into(), "merge-queue/test/main".into(), "merge-queue/land/main".into());
    Writer(r).tidy().unwrap();
    let said = seen.lock().unwrap().clone();
    for b in ["merge-queue/build/main", "merge-queue/test/main", "merge-queue/land/main", "merge-queue/build/main-land"] {
        assert!(said.contains(&format!("DELETE /repos/o/r/git/refs/heads/{b}")), "{b}: {said:?}");
    }
}

#[test]
fn the_merge_commit_names_its_members_in_its_last_line_and_a_ref_of_its_own_gives_them_back() {
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    // What the queue's merge was made with: GitHub gives it back as the commit the ref holds.
    let made = Arc::new(Mutex::new(String::new()));
    let kept = made.clone();
    let s = serve(move |h| {
        log.lock().unwrap().push(format!("{} {}", h.method, h.path));
        match (h.method.as_str(), h.path.as_str()) {
            ("POST", "/repos/o/r/git/refs") => (201, vec![], "{}".into()),
            ("POST", "/repos/o/r/merges") => {
                let v: Value = serde_json::from_str(&h.body).unwrap();
                log.lock().unwrap().push(format!("base {} message {}", v["base"], v["commit_message"]));
                *kept.lock().unwrap() = v["commit_message"].as_str().unwrap().to_string();
                (201, vec![], json!({"sha": "m1", "parents": [{"sha": "b0"}, {"sha": "tip123456789"}]}).to_string())
            }
            ("GET", "/repos/o/r/git/ref/heads/merge-queue/land/main") => (200, vec![], json!({"object": {"sha": "m1"}}).to_string()),
            ("GET", "/repos/o/r/git/commits/m1") => (200, vec![], json!({"message": *kept.lock().unwrap(), "parents": [{"sha": "b0"}, {"sha": "tip123456789"}]}).to_string()),
            // A squash-merged pull request whose description holds such a line, a merge of something else, and a merge that
            // names another commit than its own second parent (the same title made for another batch).
            ("GET", "/repos/o/r/git/commits/squash") => (200, vec![], json!({"message": "Fix the thing (#7)\n\nQueue-Members: 1 2 3", "parents": [{"sha": "b0"}]}).to_string()),
            ("GET", "/repos/o/r/git/commits/theirs") => (200, vec![], json!({"message": "Merge branch 'x'\n\nQueue-Members: 1 2 3", "parents": [{"sha": "b0"}, {"sha": "x1"}]}).to_string()),
            ("GET", "/repos/o/r/git/commits/other") => (200, vec![], json!({"message": "Merge queue batch aaaaaaaa into main\n\nQueue-Members: 1 2 3", "parents": [{"sha": "b0"}, {"sha": "bbbbbbbbbbbb"}]}).to_string()),
            ("GET", "/repos/o/r/git/ref/heads/squash") => (200, vec![], json!({"object": {"sha": "squash"}}).to_string()),
            ("GET", "/repos/o/r/git/ref/heads/theirs") => (200, vec![], json!({"object": {"sha": "theirs"}}).to_string()),
            ("GET", "/repos/o/r/git/ref/heads/other") => (200, vec![], json!({"object": {"sha": "other"}}).to_string()),
            _ => (404, vec![], "{\"message\":\"Not Found\"}".into()),
        }
    });
    let mut r = reader(&s, "main");
    r.names.land_branch = "merge-queue/land/main".into();
    let mut w = Writer(r);
    assert_eq!(w.merge_off_to_the_side("b0", "tip123456789", &[12, 15, 19]).unwrap(), Some("m1".to_string()));
    let said = seen.lock().unwrap().join("\n");
    assert!(said.contains("base \"merge-queue/land/main\"") && said.contains("Queue-Members: 12 15 19\""), "{said}");
    // The commit of the batch is not asked for: whatever its message says (a custom `commit_title`, a squash's own,
    // the merge-batch title), the merge is the queue's by its own title, which names that commit.
    assert_eq!(w.0.land_ref_of().unwrap(), Some(crate::core::LandRef { commit: "m1".into(), members: vec![12, 15, 19] }));
    assert!(!seen.lock().unwrap().iter().any(|l| l.contains("commits/tip123456789")), "{:?}", seen.lock().unwrap());
    // The line is believed on a merge commit of the queue only: not in a squash-merged description, not on a merge of
    // something the queue did not build, not on a merge whose title names another commit than its second parent.
    for (branch, why) in [("squash", "one parent"), ("theirs", "the title is not the queue's"), ("other", "the title names another commit")] {
        let mut r = reader(&s, "main");
        r.names.land_branch = branch.into();
        assert_eq!(r.land_ref_of().unwrap().map(|l| l.members), Some(Vec::new()), "{why}");
    }
    // No such ref: nothing is open.
    let none = serve(|_| (404, vec![], "{\"message\":\"Not Found\"}".into()));
    assert_eq!(reader(&none, "main").land_ref_of(), Ok(None));
    let broken = serve(|_| (500, vec![], "{\"message\":\"boom\"}".into()));
    assert!(reader(&broken, "main").land_ref_of().is_err(), "a read that failed is not 'none'");
}

/// Finding 15: the checks Fail First names are those the verdict calls failed: not the ones of a run the pool holds for a rerun.
#[test]
fn a_check_that_failed_in_a_run_the_pool_holds_for_a_rerun_is_not_one_that_failed() {
    let s = serve(|h| match h.path.split('?').next().unwrap_or("") {
        "/repos/o/r/commits/abc/check-runs" => (
            200,
            vec![],
            json!({"check_runs": [
                {"name": "unit", "status": "completed", "conclusion": "failure", "details_url": "https://github.com/o/r/actions/runs/77/job/1"},
                {"name": "lint", "status": "completed", "conclusion": "failure", "details_url": "https://github.com/o/r/actions/runs/78/job/2"}
            ]})
            .to_string(),
        ),
        _ => (404, vec![], "{\"message\":\"Not Found\"}".into()),
    });
    let mut r = reader(&s, "main");
    assert_eq!(r.failures("abc").unwrap(), ["lint", "unit"], "nobody holds anything");
    r.held = Some(std::sync::Arc::new(|repo, id| repo == "o/r" && id == 77));
    assert_eq!(r.failures("abc").unwrap(), ["lint"], "the run the pool is about to run again says nothing yet");
}

#[test]
fn a_merge_made_on_a_branch_that_someone_moved_is_not_the_commit_that_was_asked_for() {
    // Another writer advanced the helper branch to the base plus something never tested before the merge of the tested
    // tip: GitHub answers 201 with a commit whose first parent is not the base the queue read, and the queue must not
    // take its sha for a merge of the base.
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    let s = serve(move |h| {
        log.lock().unwrap().push(format!("{} {}", h.method, h.path));
        match (h.method.as_str(), h.path.as_str()) {
            ("POST", "/repos/o/r/git/refs") => (201, vec![], "{}".into()),
            ("POST", "/repos/o/r/merges") => (201, vec![], json!({"sha": "m1", "parents": [{"sha": "b0-and-more"}, {"sha": "tip123456789"}]}).to_string()),
            ("DELETE", "/repos/o/r/git/refs/heads/merge-queue/land/main") => (204, vec![], String::new()),
            _ => (404, vec![], "{\"message\":\"Not Found\"}".into()),
        }
    });
    let mut r = reader(&s, "main");
    r.names.land_branch = "merge-queue/land/main".into();
    let mut w = Writer(r);
    let err = w.merge_off_to_the_side("b0", "tip123456789", &[12]).unwrap_err();
    assert!(err.contains("b0-and-m") && err.contains("parents"), "{err}");
    assert!(seen.lock().unwrap().iter().any(|l| l == "DELETE /repos/o/r/git/refs/heads/merge-queue/land/main"), "the helper branch is let go");
}

#[test]
fn a_401_on_the_read_of_the_pull_request_is_said_as_401_and_a_request_not_sent_is_held_not_refused() {
    use crate::core::Wrote;
    let s = serve(|_| (401, vec![], "{\"message\":\"Bad credentials\"}".into()));
    let mut w = Writer(reader(&s, "main"));
    match w.show_ok(7, "pending", "why") {
        Wrote::Refused { status, why } => assert!(status == 401 && why.contains("401"), "{status} {why}"),
        other => panic!("{other:?}"),
    }
    // A request the process's own limit holds is never sent, and is not a refusal.
    let s = serve(|_| (429, vec![("retry-after", "120".to_string())], "{\"message\":\"slow down\"}".into()));
    let mut w = Writer(reader(&s, "main"));
    assert!(matches!(w.show_ok(7, "pending", "why"), Wrote::Refused { .. }), "the 429 itself is an answer");
    let hits = s.hits.lock().unwrap().len();
    assert_eq!(w.show_ok(7, "pending", "why"), Wrote::Held, "held by the limit: not sent, not a refusal");
    assert_eq!(s.hits.lock().unwrap().len(), hits, "nothing was sent");
}

#[test]
fn a_403_that_comes_with_a_limit_is_the_repositorys_and_one_without_is_the_pull_requests_own_first() {
    use crate::core::{about, failing, About, Wrote};
    let _ = failing::Kind::Other;
    // A 403 with `Retry-After` is a secondary limit: said as 429, which holds the repository at once.
    let s = serve(|h| if h.method == "GET" { (200, vec![], "{\"head\":{\"sha\":\"abc\"}}".into()) } else { (403, vec![("retry-after", "120".to_string())], "{\"message\":\"secondary rate limit\"}".into()) });
    let mut w = Writer(reader(&s, "main"));
    match w.show_ok(7, "pending", "why") {
        Wrote::Refused { status, .. } => assert_eq!((status, about(status)), (429, About::Repository)),
        other => panic!("{other:?}"),
    }
    // (The limit just heard is this thread's record: a clean one for the next case.)
    let _ = crate::gh::limit::Limits::for_test();
    // A plain 403 on one write is doubtful: the pull request's own first.
    let s = serve(|h| if h.method == "GET" { (200, vec![], "{\"head\":{\"sha\":\"abc\"}}".into()) } else { (403, vec![], "{\"message\":\"Resource not accessible\"}".into()) });
    let mut w = Writer(reader(&s, "main"));
    match w.show_ok(7, "pending", "why") {
        Wrote::Refused { status, .. } => assert_eq!((status, about(status)), (403, About::Doubtful)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_404_on_the_read_of_a_pull_request_is_doubtful_and_not_the_repositorys_at_once() {
    use crate::core::{about, About, Wrote};
    let s = serve(|_| (404, vec![], "{\"message\":\"Not Found\"}".into()));
    let mut w = Writer(reader(&s, "main"));
    match w.show_ok(7, "pending", "why") {
        Wrote::Refused { status, .. } => assert_eq!((status, about(status)), (404, About::Doubtful)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn every_reader_of_the_process_holds_the_same_record_of_limits_whether_it_was_told_to_share_or_not() {
    // `open` makes the main reader, the surface's, the scopes' and a one-off for the default branch
    // from `Reader::new`; none of them can hold a record of its own.
    let s = serve(|h| if h.path.contains("/first") { (429, vec![], "{\"message\":\"slow down\"}".into()) } else { (200, vec![], "{}".into()) });
    let (mut main, mut scopes, mut one_off) = (reader(&s, "main"), reader(&s, "main"), reader(&s, ""));
    assert_eq!(main.answer(&Path::lit("/repos/o/r/first")).status, 429);
    for (who, r) in [("the scopes' reader", &mut scopes), ("a one-off reader", &mut one_off)] {
        let a = r.answer(&Path::lit("/repos/o/r/next"));
        assert!(a.status == 0 && a.body["message"].as_str().unwrap_or("").contains("not sent"), "{who} was held by what the main reader heard: {a:?}");
    }
    assert_eq!(s.count(), 1, "nothing but the first request went out");
}

#[test]
fn what_a_member_receives_when_the_queue_cannot_work_is_whole_after_githubs_cut() {
    use crate::core::failing::{status_words, Details, Kind, STATUS_MAX};
    let s = serve(|h| if h.method == "GET" { (200, vec![], "{\"head\":{\"sha\":\"abc\"}}".into()) } else { (201, vec![], "{}".into()) });
    let mut w = Writer(reader(&s, "main"));
    for k in [Kind::LabelMissing, Kind::Unreachable, Kind::Other] {
        assert_eq!(w.show_ok(7, "pending", status_words(k, Details::Comment)), crate::core::Wrote::Done);
    }
    let hits = s.hits.lock().unwrap();
    let posted: Vec<String> = hits.iter().filter(|h| h.method == "POST").map(|h| serde_json::from_str::<Value>(&h.body).unwrap()["description"].as_str().unwrap().to_string()).collect();
    assert_eq!(posted.len(), 3);
    for (d, k) in posted.iter().zip([Kind::LabelMissing, Kind::Unreachable, Kind::Other]) {
        assert_eq!(d, status_words(k, Details::Comment), "GitHub shows at most {STATUS_MAX} characters: the sentence is whole");
        assert!(d.chars().count() <= STATUS_MAX && d.ends_with("on this pull request."), "{d}");
    }
}

#[test]
fn webhook_obeys_a_secondary_hold_before_posting() {
    let s = serve(|_| (429, vec![], String::new()));
    let mut r = reader(&s, "main");
    assert_eq!(r.answer(&Path::lit("/first")).status, 429);
    let hook = crate::webhook::hook(std::time::Duration::from_secs(5));
    let err = crate::notify::post_json(&hook, &format!("{}/hook", s.api), &json!({"event":"entered"})).unwrap_err();
    assert_eq!(s.count(), 1, "only the first GET may leave");
    assert!(err.contains("not sent"), "{err}");
}

#[test]
fn webhook_retry_after_holds_a_github_reader() {
    let s = serve(|_| (429, vec![("Retry-After", "120".into())], String::new()));
    let hook = crate::webhook::hook(std::time::Duration::from_secs(5));
    let mut r = reader(&s, "main");
    assert_eq!(crate::notify::post_json(&hook, &format!("{}/hook", s.api), &json!({"event":"entered"})), Err("HTTP 429".into()));
    assert_eq!(r.answer(&Path::lit("/next")).status, 0);
    let hits = s.hits.lock().unwrap();
    assert_eq!(hits.len(), 1);
    assert!(!hits[0].headers.contains_key("authorization"));
    assert!((118..=120).contains(&r.shared().waiting(Mono::now()).unwrap().secs_left(Mono::now())));
}

#[test]
fn limit_body_plain_text_403_stops_the_next_request() {
    let s = serve(|_| (403, vec![], "You have exceeded a secondary rate limit".into()));
    let mut r = reader(&s, "main");
    assert_eq!(r.answer(&Path::lit("/first")).status, 403);
    assert_eq!(r.answer(&Path::lit("/next")).status, 0);
    assert_eq!(s.count(), 1);
}

#[test]
fn limit_body_successful_commit_message_does_not_hold_readers() {
    let s = serve(|_| (200, vec![], json!({"tree":{"sha":"tree"},"message":"fix rate limit"}).to_string()));
    let mut r = reader(&s, "main");
    assert_eq!(r.tree("one").unwrap(), "tree");
    assert_eq!(r.tree("two").unwrap(), "tree");
    assert_eq!(s.count(), 2);
}
