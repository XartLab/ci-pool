//! The client against a server on this machine: no redirect is followed, the limit is asked before
//! and told after, and a test build refuses any host that is not this machine.
use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

type Said = (u16, Vec<(&'static str, String)>, String);

struct Server {
    api: String,
    hits: Arc<Mutex<Vec<String>>>,
}

fn serve(mut script: impl FnMut(&str) -> Said + Send + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = vec![0u8; 8192];
            let mut got = 0;
            while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf[got..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got += n,
                }
            }
            let line = String::from_utf8_lossy(&buf[..got]).lines().next().unwrap_or("").to_string();
            let (status, headers, body) = script(&line);
            seen.lock().unwrap().push(line);
            let mut out = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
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

impl Server {
    fn count(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

#[test]
fn a_redirect_is_not_followed_it_is_the_answer() {
    let s = serve(|line| if line.contains("/moved") { (301, vec![("location", "/elsewhere".into())], "{\"url\":\"x\"}".into()) } else { (200, vec![], "{}".into()) });
    let c = Client::new("t").at_local(&s.api);
    let r = c.get("/moved", None);
    assert_eq!((r.status, s.count()), (301, 1), "one request, and the 301 is what comes back");
}

#[test]
fn the_limit_is_asked_before_a_request_and_told_after_it() {
    let reset = epoch() + 100;
    let s = serve(move |_| (403, vec![("x-ratelimit-remaining", "0".into()), ("x-ratelimit-reset", reset.to_string()), ("x-ratelimit-resource", "core".into())], "{}".into()));
    let limits = Limits::for_test();
    let c = Client::new("t").at_local(&s.api);
    assert!(limits.blocks("core", Mono::now()).is_none());
    let first = c.get("/a", None);
    assert!(first.sent && first.status == 403);
    assert!(limits.blocks("core", Mono::now()).is_some(), "told after: the answer used the allowance up");
    let second = c.get("/b", None);
    assert!(!second.sent && second.status == 0 && second.body["message"].as_str().unwrap().contains("not sent"), "asked before: {second:?}");
    assert_eq!(s.count(), 1, "the second request never went out");
    // The same record holds a write and another client made from it, and not another resource.
    assert!(c.send("POST", "/c", Some(json!({}))).0.is_err());
    assert!(Client::new("t").at_local(&s.api).get("/d", None).status == 0);
    assert!(limits.blocks("graphql", Mono::now()).is_none());
    assert_eq!(s.count(), 1);
}

#[test]
fn a_429_and_a_secondary_limit_hold_the_next_request() {
    for (status, headers, body) in [(429u16, vec![], "{\"message\":\"slow down\"}"), (403, vec![("retry-after", "30".to_string())], "{\"message\":\"You have exceeded a secondary rate limit\"}")] {
        let (h, b) = (headers.clone(), body.to_string());
        let s = serve(move |_| (status, h.iter().map(|(k, v)| (*k, v.clone())).collect(), b.clone()));
        let _limits = Limits::for_test();
        let c = Client::new("t").at_local(&s.api);
        assert_eq!(c.get("/a", None).status, status);
        let next = c.get("/b", None);
        assert!(!next.sent, "{status}: the next request is held: {next:?}");
        // A secondary limit holds every allowance, GraphQL too.
        if status == 403 {
            assert!(!c.graphql("{}", &json!({})).sent, "a secondary limit seen on core holds graphql");
        }
        assert_eq!(s.count(), 1, "{status}");
    }
}

#[test]
fn refusal_text_and_retry_after_hold_once_until_the_later_end() {
    for (status, retry, expected) in [(403, 30, 60), (403, 90, 90), (429, 30, 60), (429, 90, 90)] {
        let s = serve(move |_| (status, vec![("retry-after", retry.to_string())], "secondary rate limit".into()));
        let limits = Limits::for_test();
        let c = Client::new("t").at_local(&s.api);
        let before = Mono::now();
        assert_eq!(c.get("/first", None).status, status);
        let after = Mono::now();
        let end = limits.blocks("graphql", after).unwrap().until;
        assert!((before.plus(expected)..=after.plus(expected)).contains(&end), "{status} Retry-After {retry}: {end:?}");
        assert!(limits.waiting(end).is_none());
    }
}

#[test]
fn a_call_of_the_queue_asks_the_limit_first_and_tells_it_the_answer_whatever_the_method() {
    let reset = epoch() + 100;
    let s = serve(move |line| if line.contains("/first") { (403, vec![("x-ratelimit-remaining", "0".into()), ("x-ratelimit-reset", reset.to_string()), ("x-ratelimit-resource", "core".into())], "{}".into()) } else { (200, vec![], "{}".into()) });
    let limits = Limits::for_test();
    let c = Client::new("t").at_local(&s.api);
    let Outcome::Sent(first) = c.call(Request::Api { method: "GET", path: "/repos/o/r/first", body: None, etag: None, version: None }) else { panic!("the first request must leave") };
    assert!(first.heads.heard, "the client has told the record: nobody tells it twice");
    assert!(limits.blocks("core", Mono::now()).is_some());
    for method in ["GET", "POST", "PATCH", "DELETE"] {
        let body = json!({});
        let Outcome::NotSent(err) = c.call(Request::Api { method, path: "/repos/o/r/next", body: matches!(method, "POST" | "PATCH").then_some(&body), etag: None, version: None }) else { panic!("{method} must be held") };
        assert!(err.contains("not sent"), "{method}: {err}");
    }
    assert_eq!(s.count(), 1, "no call of any method went out while the limit held");
}

#[test]
#[should_panic(expected = "tests talk to a server on this machine")]
fn a_test_build_refuses_a_host_that_is_not_this_machine() {
    let _ = Client::new("t").get("/repos/o/r", None);
}

#[test]
fn only_this_machine_counts_as_this_machine() {
    for ok in ["http://127.0.0.1:8080", "http://localhost:1", "http://[::1]:9", "127.0.0.1"] {
        assert!(is_loopback(ok), "{ok}");
    }
    for bad in ["https://api.github.com", "http://127.0.0.1.example.com", "http://localhost.evil.test", "http://10.0.0.1", "http://localhost:1@evil.test", "http://127.0.0.1@evil.test/x", "http://user:pw@evil.test:80", "http://[::1]@evil.test"] {
        assert!(!is_loopback(bad), "{bad}");
    }
}

/// A server that answers with whatever bytes `reply` writes after reading the request, or nothing.
fn raw(reply: impl Fn(&mut std::net::TcpStream) + Send + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = vec![0u8; 8192];
            let mut got = 0;
            while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf[got..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got += n,
                }
            }
            seen.lock().unwrap().push(String::from_utf8_lossy(&buf[..got]).lines().next().unwrap_or("").to_string());
            reply(&mut s);
        }
    });
    Server { api, hits }
}

const TOKEN: &str = "sekret-token-123";

#[test]
fn a_request_that_takes_too_long_ends_and_a_write_that_timed_out_says_it_may_have_been_sent() {
    let s = raw(|_| std::thread::sleep(Duration::from_secs(3)));
    let c = Client::new(TOKEN).at_local(&s.api).bounded(Duration::from_millis(300), 1000);
    let started = std::time::Instant::now();
    let r = c.get("/slow", None);
    assert!(r.status == 0 && started.elapsed() < Duration::from_secs(2), "{r:?}");
    let (w, sent) = c.send("POST", "/slow", Some(json!({})));
    let words = w.unwrap_err();
    assert!(sent && words.contains("may have been sent"), "{words} (sent: {sent})");
    // A failure before anything left sent nothing and does not say so.
    // An address that is no address: refused before anything is made, whatever the system does about a closed port.
    let closed = Client::new(TOKEN).at_local("http://127.0.0.1:99999").bounded(Duration::from_millis(300), 1000);
    let (w, sent) = closed.send("POST", "/x", Some(json!({})));
    let words = w.unwrap_err();
    assert!(!sent && !words.contains("may have been sent"), "{words} (sent: {sent})");
}

#[test]
fn an_answer_larger_than_the_cap_is_not_read_and_what_its_headers_said_is_still_heard() {
    let reset = epoch() + 100;
    let big = "x".repeat(5000);
    let (b, r2) = (big.clone(), reset.to_string());
    let s = raw(move |s| {
        write!(s, "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: {r2}\r\nx-ratelimit-resource: core\r\nConnection: close\r\n\r\n{b}", b.len()).unwrap();
    });
    let _ = Limits::for_test();
    let c = Client::new(TOKEN).at_local(&s.api).bounded(Duration::from_secs(5), 1000);
    let r = c.get("/big", None);
    assert!(r.status == 0 && r.sent, "{r:?}");
    assert!(Limits::of_process().blocks("core", Mono::now()).is_some(), "the headers said the allowance is used up");
    assert_eq!(MAX_BODY_BYTES, 16 * 1024 * 1024, "the cap is set here, not the library's");
}

#[test]
fn a_body_that_breaks_off_after_the_headers_still_tells_the_limit_what_they_said() {
    let reset = epoch() + 100;
    let s = raw(move |s| {
        write!(s, "HTTP/1.1 403 Forbidden\r\nContent-Length: 500\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: {reset}\r\nx-ratelimit-resource: core\r\n\r\n{{\"a\":").unwrap();
        let _ = s.shutdown(std::net::Shutdown::Both);
    });
    let _ = Limits::for_test();
    let r = Client::new(TOKEN).at_local(&s.api).get("/cut", None);
    assert_eq!(r.status, 0);
    assert!(Limits::of_process().blocks("core", Mono::now()).is_some(), "told after, though the body failed");
}

#[test]
fn a_method_it_does_not_know_is_refused_not_turned_into_a_post() {
    let s = serve(|_| (200, vec![], "{}".into()));
    let c = Client::new(TOKEN).at_local(&s.api);
    for m in ["PUT", "GET", "post", "TRACE"] {
        let (r, sent) = c.send(m, "/x", Some(json!({})));
        assert!(!sent && r.unwrap_err().contains("POST, PATCH and DELETE only"), "{m}");
    }
    assert_eq!(s.count(), 0, "nothing went out");
}

#[test]
fn the_token_is_in_no_error_text() {
    let junk = serve(|_| (200, vec![], "not json".into()));
    let slow = raw(|_| std::thread::sleep(Duration::from_secs(2)));
    let cut = raw(|s| {
        let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\n{{");
        let _ = s.shutdown(std::net::Shutdown::Both);
    });
    let mut texts: Vec<String> = Vec::new();
    for api in [junk.api.as_str(), slow.api.as_str(), cut.api.as_str(), "http://127.0.0.1:1"] {
        let c = Client::new(TOKEN).at_local(api).bounded(Duration::from_millis(300), 1000);
        for r in [c.get("/a", None), c.graphql("{}", &json!({}))] {
            texts.push(r.body["message"].to_string());
        }
        let (w, _) = c.send("POST", "/a", Some(json!({})));
        texts.push(format!("{w:?}"));
        let _ = Limits::for_test();
    }
    assert!(texts.iter().all(|t| !t.contains(TOKEN)), "{texts:?}");
    assert!(texts.len() == 12);
}
