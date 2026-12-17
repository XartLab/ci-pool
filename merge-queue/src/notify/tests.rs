use super::*;
use crate::events::{Outcome, Reason};
use std::io::{Read, Write};
use std::sync::mpsc::channel;
use std::time::Instant;

fn ev(t: u64, kind: Kind) -> Event {
    Event { t, queue: "o/r@main".into(), kind }
}

#[test]
fn every_event_has_a_sentence_and_the_payload_carries_it_with_the_log_line() {
    let all = [
        (Kind::Entered { pr: 7 }, "o/r@main: #7 entered the merge queue"),
        (Kind::Started { batch: "t".into(), prs: vec![1, 2], cap: 4, parallel: 1, retest: false }, "o/r@main: testing #1, #2"),
        (Kind::Started { batch: "t".into(), prs: vec![1], cap: 4, parallel: 1, retest: true }, "o/r@main: testing #1 (a smaller batch of a failed one)"),
        (Kind::Ended { batch: "t".into(), prs: vec![1, 2], outcome: Outcome::TimedOut }, "o/r@main: the batch #1, #2: did not finish in time"),
        (Kind::Retried { batch: "t".into(), prs: vec![1], failed: true, attempt: 2 }, "o/r@main: CI failed on #1, running the failed jobs again (attempt 2)"),
        (Kind::Retried { batch: "t".into(), prs: vec![1], failed: false, attempt: 2 }, "o/r@main: CI was cancelled on #1, running it again (attempt 2)"),
        (Kind::Flaky { batch: "t".into(), prs: vec![1] }, "o/r@main: the batch #1: it failed and passed when its failed jobs ran again, so the failure was not real"),
        (Kind::Split { prs: vec![1, 2], first: vec![1], second: vec![2], sub_batches: 0 }, "o/r@main: the batch failed, testing #1 then #2"),
        (Kind::Landed { prs: vec![1, 2], tested: true }, "o/r@main: merged #1, #2"),
        (Kind::Landed { prs: vec![3], tested: false }, "o/r@main: merged #3 without a test of its own: CI had passed on this content"),
        (Kind::Left { pr: 4, reason: Reason::Withdrawn, why: String::new() }, "o/r@main: #4 left the merge queue (withdrawn)"),
        (Kind::Frozen, "o/r@main: merging is frozen"),
        (Kind::Thawed, "o/r@main: merging is unfrozen"),
        (Kind::Conflict { pr: 6, lands: crate::conflict::Lands::Batch, settled: crate::conflict::activity::Settled::Resolved, files: Vec::new() }, "o/r@main: #6: its conflict was settled by rule in its batch"),
        (Kind::FreezeEnded { id: "f1".into(), reason: "release".into(), ended: 10 }, "o/r@main: a freeze reached its end and was removed: release"),
        (Kind::HoldsReset { who: "ops".into(), why: "incident over".into(), dropped: "1 pause".into() }, "o/r@main: ops dropped every pause and freeze made by command (incident over): 1 pause"),
    ];
    for (k, want) in all {
        assert_eq!(sentence(&ev(0, k), false), want);
    }
    let e = ev(1_797_235_200, Kind::Left { pr: 4, reason: Reason::CiFailed, why: "CI failed on the merged result".into() });
    assert_eq!(
        payload(&e),
        json!({
            "v": 1, "source": "ci-pool merge queue", "event": "left", "queue": "o/r@main", "repo": "o/r", "base": "main",
            "t": 1_797_235_200u64, "time": "2026-12-14T08:00:00Z", "prs": [4],
            "text": "o/r@main: #4 left the merge queue (ci_failed): CI failed on the merged result",
            "data": {"t": 1_797_235_200u64, "queue": "o/r@main", "e": "left", "pr": 4, "reason": "ci_failed", "why": "CI failed on the merged result"}
        })
    );
    assert_eq!(payload(&ev(0, Kind::Frozen))["prs"], json!([]));
}

#[test]
fn slack_gets_links_and_text_it_does_not_read_as_markup() {
    let e = ev(0, Kind::Left { pr: 4, reason: Reason::Other, why: "a <b> & c".into() });
    assert_eq!(slack(&e), json!({"text": "o/r@main: <https://github.com/o/r/pull/4|#4> left the merge queue (other): a &lt;b&gt; &amp; c"}));
}

/// The reference's CI-insight failure family is `ended` (and `retried`, `stopped_early`) here: a batch's CI failure
/// reaches Slack as one line with the pull requests and the outcome.
#[test]
fn slack_gets_ci_insights_failure_notification() {
    let e = ev(0, Kind::Ended { batch: "t".into(), prs: vec![1, 2], outcome: Outcome::Failed });
    assert_eq!(slack(&e), json!({"text": "o/r@main: the batch <https://github.com/o/r/pull/1|#1>, <https://github.com/o/r/pull/2|#2>: failed"}));
    let set = Settings { notify_events: vec![NotifyEvent::Ended], ..Settings::default() };
    assert!(wanted(&set, &e));
    assert!(!wanted(&set, &ev(0, Kind::Landed { prs: vec![1], tested: true })));
}

/// The test-engine health family is `flaky`: a batch that failed and passed on the retry of its failed jobs.
#[test]
fn slack_gets_test_engine_health_change_notification() {
    let e = ev(0, Kind::Flaky { batch: "t".into(), prs: vec![1] });
    let s = slack(&e)["text"].as_str().unwrap().to_string();
    assert!(s.contains("not real") && s.contains("<https://github.com/o/r/pull/1|#1>"), "{s}");
    let set = Settings { notify_events: vec![NotifyEvent::Flaky], ..Settings::default() };
    assert!(wanted(&set, &e));
}

/// The PR-activity family is `entered`, `landed` and `left`: what a queued pull request does.
#[test]
fn slack_gets_pr_activity_notification() {
    let set = Settings { notify_events: vec![NotifyEvent::Entered, NotifyEvent::Landed, NotifyEvent::Left], ..Settings::default() };
    for e in [
        ev(0, Kind::Entered { pr: 7 }),
        ev(0, Kind::Landed { prs: vec![7], tested: true }),
        ev(0, Kind::Left { pr: 7, reason: Reason::Withdrawn, why: String::new() }),
    ] {
        let s = slack(&e)["text"].as_str().unwrap_or_default().to_string();
        assert!(s.contains("<https://github.com/o/r/pull/7|#7>"), "{s}");
        assert!(wanted(&set, &e));
    }
}

#[test]
fn notify_events_chooses_which_and_empty_means_every_one() {
    let mut set = Settings::default();
    assert!(!configured(&set));
    let (landed, entered) = (ev(0, Kind::Landed { prs: vec![1], tested: true }), ev(0, Kind::Entered { pr: 1 }));
    assert!(wanted(&set, &landed) && wanted(&set, &entered));
    set.notify_events = vec![NotifyEvent::Landed, NotifyEvent::Left];
    assert!(wanted(&set, &landed) && !wanted(&set, &entered));
    let s: Settings = toml::from_str("notify_events = [\"landed\", \"frozen\"]\nnotify_command = \"x\"").unwrap();
    assert_eq!((configured(&s), s.notify_events), (true, vec![NotifyEvent::Landed, NotifyEvent::Frozen]));
    assert!(toml::from_str::<Settings>("notify_events = [\"merged\"]").is_err());
}

/// A webhook's path is its password (Slack's is), so doctor and the log name an address by its
/// scheme and host only.
#[test]
fn an_address_that_does_not_parse_is_named_for_doctor_by_its_scheme_and_host_only() {
    let mut set = Settings { notify_url: "https://hooks.example.com/q?x=1".into(), notify_slack_url: "http://127.0.0.1:9/s".into(), ..Settings::default() };
    assert!(problems(&set).is_empty());
    set.notify_url = "ftp://hooks.example.com/services/T0/B0/SECRET".into();
    set.notify_slack_url = "https://exa mple.com/services/SECRET".into();
    let p = problems(&set);
    assert_eq!(p.len(), 2, "{p:?}");
    assert_eq!(p[0], "queue.notify_url (ftp://hooks.example.com) is not an http:// or https:// address with a host");
    assert!(p[1].starts_with("queue.notify_slack_url does not read as an address: "), "{p:?}");
    set.notify_slack_url.clear();
    for bad in ["hooks.example.com/SECRET", "https:///SECRET", "/SECRET", "https://hooks.example.com/a b/SECRET", "mailto:SECRET@example.com"] {
        set.notify_url = bad.into();
        let p = problems(&set);
        assert!(p[0].starts_with("queue.notify_url "), "{bad}: {p:?}");
        assert!(p.iter().all(|l| !l.contains("SECRET")), "{bad}: {p:?}");
    }
}

#[test]
fn a_failure_in_the_log_names_an_address_by_its_scheme_and_host_only() {
    let e = ev(0, Kind::Entered { pr: 8 });
    let mut last = String::new();
    report(&mut last, "notify_slack_url", &e, Err("error for url (https://hooks.slack.com/services/T0/B0/SECRET?x=1): boom, see http://h.example:8/SECRET".into()), keep);
    let all = SAID.lock().unwrap().clone();
    let line = all.iter().find(|l| l.contains("boom")).unwrap_or_else(|| panic!("{all:?}"));
    assert!(line.contains("(https://hooks.slack.com): boom, see http://h.example") && !line.contains("SECRET"), "{line}");
    let r = post_json(&agent(Duration::from_secs(5)), "http://127.0.0.1:1/services/SECRET", &json!({}));
    assert!(!r.clone().unwrap_err().contains("SECRET"), "{r:?}");
    assert_eq!(shown("https://user:pw@hooks.example.com:8443/a/SECRET?t=1"), "https://hooks.example.com");
}

/// What `f` returns, or a failure when it has not returned within `secs`.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(secs)).unwrap_or_else(|_| panic!("still waiting after {secs}s"))
}

/// A file a command's leftover writes when it is not stopped; it starts out absent.
fn marker(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("merge-queue-notify-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Wait until `secs` after `t0`, then: the leftover that would have written `m` was stopped.
fn stopped(m: &std::path::Path, t0: Instant, secs: u64) {
    std::thread::sleep(Duration::from_secs(secs).saturating_sub(t0.elapsed()));
    assert!(!m.exists(), "a process the command started was still running: it wrote {m:?}");
}

#[test]
fn a_command_that_never_reads_its_input_is_stopped_at_the_limit() {
    #[cfg(windows)]
    let cmd = "ping -n 30 127.0.0.1 >NUL";
    #[cfg(not(windows))]
    let cmd = "sleep 30";
    let e = ev(0, Kind::Entered { pr: 1 });
    let big = json!({"pad": "x".repeat(4 << 20)});
    let t0 = Instant::now();
    let r = within(6, move || run_command(cmd, &e, &big, Duration::from_secs(1)));
    assert_eq!(r, Err("still running after 1s, stopped".into()));
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
}

#[test]
fn a_command_that_hangs_is_stopped_with_everything_it_started() {
    let m = marker("hangs");
    #[cfg(windows)]
    let cmd = format!("start /b cmd /c ping -n 4 127.0.0.1 ^>NUL ^& type NUL ^> \"{}\" & ping -n 30 127.0.0.1 >NUL", m.display());
    #[cfg(not(windows))]
    let cmd = format!("(sleep 3; touch '{}') & sleep 30", m.display());
    let e = ev(0, Kind::Entered { pr: 1 });
    let t0 = Instant::now();
    let r = within(6, move || run_command(&cmd, &e, &json!({}), Duration::from_secs(1)));
    assert_eq!(r, Err("still running after 1s, stopped".into()));
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    stopped(&m, t0, 6);
}

#[test]
fn a_command_that_leaves_a_process_holding_its_stderr_is_not_waited_for_past_the_limit() {
    let m = marker("leftover");
    #[cfg(windows)]
    let cmd = format!("start /b cmd /c ping -n 4 127.0.0.1 ^>NUL ^& type NUL ^> \"{}\" ^& ping -n 30 127.0.0.1 ^>NUL & exit 0", m.display());
    #[cfg(not(windows))]
    let cmd = format!("(sleep 3; touch '{}'; sleep 30) & exit 0", m.display());
    let e = ev(0, Kind::Entered { pr: 1 });
    let t0 = Instant::now();
    let r = within(6, move || run_command(&cmd, &e, &json!({}), Duration::from_secs(1)));
    assert_eq!(r, Ok(()), "the command itself ended well");
    assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", t0.elapsed());
    stopped(&m, t0, 6);
}

/// A server that takes connections and never answers.
fn stalling() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/services/T0/B0/SECRET", l.local_addr().unwrap());
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for s in l.incoming() {
            held.push(s);
        }
    });
    url
}

#[test]
fn a_webhook_that_never_answers_is_given_up_at_the_limit_and_the_queue_never_waits() {
    let _one = STARTS.lock().unwrap_or_else(|e| e.into_inner());
    let url = stalling();
    let (u, t0) = (url.clone(), Instant::now());
    let r = within(6, move || post_json(&agent(Duration::from_secs(1)), &u, &json!({"v": 1})));
    assert!(r.is_err() && t0.elapsed() < Duration::from_secs(4), "{r:?} after {:?}", t0.elapsed());
    start_with(&Settings { notify_url: url, ..Settings::default() }, keep, Duration::from_secs(1));
    let t0 = Instant::now();
    for n in 0..50 {
        post(&[Event { t: n, queue: "slow/hook@main".into(), kind: Kind::Entered { pr: n } }]);
    }
    assert!(t0.elapsed() < Duration::from_millis(500), "posting waited {:?}", t0.elapsed());
    let gave_up = |l: &String| l.starts_with("queue notifications: notify_url failed on the `entered` event of slow/hook@main");
    while !SAID.lock().unwrap().iter().any(gave_up) {
        assert!(t0.elapsed() < Duration::from_secs(4), "{:?}", SAID.lock().unwrap());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(SAID.lock().unwrap().iter().all(|l| !l.contains("SECRET")), "{:?}", SAID.lock().unwrap());
    start(&Settings::default(), keep);
}

/// A server on this machine that answers every request with `status` and hands over each body.
fn server(status: u16) -> (String, std::sync::mpsc::Receiver<String>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", l.local_addr().unwrap());
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let Ok(mut s) = s else { break };
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
            loop {
                let n = s.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
                let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                let len = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(0);
                if buf.len() >= i + 4 + len {
                    let _ = tx.send(String::from_utf8_lossy(&buf[i + 4..i + 4 + len]).to_string());
                    break;
                }
            }
            let _ = s.write_all(format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").as_bytes());
        }
    });
    (url, rx)
}

#[test]
fn a_post_is_delivered_only_with_a_2xx_answer() {
    let (ok, got) = server(204);
    let body = payload(&ev(0, Kind::Entered { pr: 7 }));
    let agent = agent(Duration::from_secs(WAIT_SECS));
    assert_eq!(post_json(&agent, &ok, &body), Ok(()));
    assert_eq!(serde_json::from_str::<Value>(&got.recv().unwrap()).unwrap(), body);
    let (bad, _got) = server(500);
    assert_eq!(post_json(&agent, &bad, &body), Err("HTTP 500".into()));
    assert!(post_json(&agent, "http://127.0.0.1:1/none", &body).is_err());
}

#[test]
fn a_command_gets_the_json_on_its_input_and_the_event_in_its_environment() {
    let e = ev(0, Kind::Landed { prs: vec![1], tested: true });
    #[cfg(windows)]
    let (good, wrong, fails) = ("findstr /C:\"\\\"event\\\":\\\"landed\\\"\" >NUL && if \"%CI_POOL_EVENT%\"==\"landed\" (exit 0) else (exit 5)", "if \"%CI_POOL_EVENT%\"==\"left\" (exit 0) else (exit 5)", "echo nope 1>&2 && exit 3");
    #[cfg(not(windows))]
    let (good, wrong, fails) = ("grep -q '\"event\":\"landed\"' && test \"$CI_POOL_EVENT\" = landed", "test \"$CI_POOL_EVENT\" = left", "echo nope >&2; exit 3");
    let limit = Duration::from_secs(WAIT_SECS);
    assert_eq!(run_command(good, &e, &payload(&e), limit), Ok(()));
    assert!(run_command(wrong, &e, &payload(&e), limit).unwrap_err().starts_with("ended with"));
    let err = run_command(fails, &e, &payload(&e), limit).unwrap_err();
    assert!(err.starts_with("ended with") && err.ends_with(": nope"), "{err}");
}

static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Tests that start the sending thread take turns: there is one.
static STARTS: Mutex<()> = Mutex::new(());

fn keep(s: &str) {
    SAID.lock().unwrap().push(s.to_string());
}

#[test]
fn a_failure_is_said_once_and_its_end_too() {
    let e = ev(0, Kind::Entered { pr: 7 });
    let mut last = String::new();
    let mut said = Vec::new();
    for r in [Err("HTTP 500".to_string()), Err("HTTP 500".into()), Err("HTTP 502".into()), Ok(()), Ok(())] {
        let before = SAID.lock().unwrap().len();
        report(&mut last, "notify_url", &e, r, keep);
        said.push(SAID.lock().unwrap().len() - before);
    }
    assert_eq!(said, vec![1, 0, 1, 1, 0]);
    let all = SAID.lock().unwrap().clone();
    assert!(all.iter().any(|l| l.starts_with("queue notifications: notify_url failed on the `entered` event of o/r@main (HTTP 500)")), "{all:?}");
    assert!(all.iter().any(|l| l == "queue notifications: notify_url works again"), "{all:?}");
}

#[test]
fn events_go_out_on_their_own_thread_and_only_the_chosen_ones() {
    let _one = STARTS.lock().unwrap_or_else(|e| e.into_inner());
    // Before a start, and with nothing configured, posting does nothing.
    post(&[ev(0, Kind::Entered { pr: 1 })]);
    start(&Settings::default(), keep);
    assert!(OUTBOX.lock().unwrap().is_none());
    let (url, got) = server(200);
    let set = Settings { notify_url: url, notify_events: vec![NotifyEvent::Landed], ..Settings::default() };
    start(&set, keep);
    post(&[ev(0, Kind::Entered { pr: 1 }), ev(5, Kind::Landed { prs: vec![1], tested: true })]);
    let body: Value = serde_json::from_str(&got.recv_timeout(Duration::from_secs(20)).unwrap()).unwrap();
    assert_eq!((body["event"].clone(), body["prs"].clone()), (json!("landed"), json!([1])));
    assert!(got.recv_timeout(Duration::from_millis(300)).is_err());
    start(&Settings::default(), keep);
    assert!(OUTBOX.lock().unwrap().is_none());
}
