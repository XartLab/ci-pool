use super::*;
use crate::events::{Kind, Outcome};

fn ev(t: u64, queue: &str, kind: Kind) -> Event {
    Event { t, queue: queue.into(), kind }
}

#[test]
fn every_number_is_a_gauge_tagged_by_its_queue() {
    let evs = vec![
        ev(0, "o/r@main", Kind::Entered { pr: 1 }),
        ev(10, "o/r@main", Kind::Started { batch: "a".into(), prs: vec![1], cap: 4, parallel: 1, retest: false }),
        ev(130, "o/r@main", Kind::Ended { batch: "a".into(), prs: vec![1], outcome: Outcome::Passed }),
        ev(130, "o/r@main", Kind::Landed { prs: vec![1], tested: true }),
        ev(5, "o/s@rel|1", Kind::Entered { pr: 2 }),
    ];
    let per = per_queue(&evs, 0, 86400);
    assert_eq!(per.iter().map(|(q, s)| (q.as_str(), s.merged)).collect::<Vec<_>>(), vec![("o/r@main", 1), ("o/s@rel|1", 0)]);
    let text = dogstatsd(&per, 1);
    let r: Vec<&str> = text.lines().filter(|l| l.ends_with("#repo:o/r,base:main,window_days:1")).collect();
    for want in ["ci_pool.queue.merged:1|g|", "ci_pool.queue.merged_rate:1|g|", "ci_pool.queue.breakdown.queue_time.max:130|g|", "ci_pool.queue.ci_runtime.avg:120|g|", "ci_pool.queue.ci_runs.by_outcome.passed:1|g|", "ci_pool.queue.max_queue_size.value:1|g|"] {
        assert!(r.iter().any(|l| l.starts_with(want)), "{want} in\n{text}");
    }
    // Names, the window, the trend and values not known are not numbers about the queue.
    assert!(!text.contains(".from:") && !text.contains(".days:") && !text.contains(".trend") && !text.contains(".queue:") && !text.contains("null"), "{text}");
    // A character that is syntax in the line does not reach the tag.
    assert!(text.contains("#repo:o/s,base:rel_1,window_days:1"), "{text}");
    assert!(text.lines().all(|l| l.matches('|').count() == 2), "{text}");
}

#[test]
fn fractions_are_short_and_integers_stay_integers() {
    let n = |v: Value| match v {
        Value::Number(n) => number(&n),
        _ => unreachable!(),
    };
    assert_eq!((n(serde_json::json!(3)), n(serde_json::json!(0.5)), n(serde_json::json!(1.0 / 3.0)), n(serde_json::json!(2.0))), ("3".into(), "0.5".into(), "0.3333".into(), "2".into()));
}

/// Datagrams that reach `rx` until one holds `want` or `secs` pass.
fn until(rx: &UdpSocket, want: &str, secs: u64) -> String {
    let (t0, mut buf, mut got) = (Instant::now(), [0u8; 2048], String::new());
    rx.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    while !got.contains(want) && t0.elapsed() < Duration::from_secs(secs) {
        if let Ok(n) = rx.recv(&mut buf) {
            got.push_str(&String::from_utf8_lossy(&buf[..n]));
            got.push('\n');
        }
    }
    got
}

fn quiet(_: &str) {}

#[test]
fn the_queue_sends_the_last_day_once_a_minute_when_a_server_is_named() {
    let dir = std::env::temp_dir().join(format!("merge-queue-metrics-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_str().unwrap();
    let (q, now) = ("metrics/thread@main", unix_now());
    crate::events::append(&crate::events::path(d, "metrics_thread@main"), &[ev(now - 100, q, Kind::Entered { pr: 1 })], now).unwrap();
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    // The log is read once at the start; the thread sends at once, then every period.
    start_every(&rx.local_addr().unwrap().to_string(), d, quiet, Duration::from_millis(300));
    std::fs::remove_dir_all(&dir).unwrap();
    let got = until(&rx, "ci_pool.queue.entered:1|g|#repo:metrics/thread,base:main,window_days:1", 5);
    assert!(got.contains("ci_pool.queue.entered:1|g|#repo:metrics/thread,base:main,window_days:1"), "{got}");
    // An event the queue writes later counts without a file being read.
    let t0 = Instant::now();
    post(&[ev(now, q, Kind::Entered { pr: 2 })]);
    assert!(t0.elapsed() < Duration::from_millis(100), "post waited");
    let got = until(&rx, "ci_pool.queue.entered:2|g|#repo:metrics/thread", 5);
    assert!(got.contains("ci_pool.queue.entered:2|g|#repo:metrics/thread"), "{got}");
    // With no server named the thread ends.
    start("", d, quiet);
    assert!(FEED.lock().unwrap().is_none());
    std::thread::sleep(Duration::from_millis(400));
    let _ = until(&rx, "drain", 1);
    assert!(until(&rx, "entered", 1).is_empty(), "still sending");
}

#[test]
fn the_numbers_come_from_the_events_as_they_are_written_not_from_the_logs_each_time() {
    let dir = std::env::temp_dir().join(format!("merge-queue-metrics-kept-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_str().unwrap();
    crate::events::append(&crate::events::path(d, "o_r@main"), &[ev(1000, "o/r@main", Kind::Entered { pr: 1 })], 1000).unwrap();
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut p = Pusher::new(&rx.local_addr().unwrap().to_string(), resolve);
    p.kept.add(crate::events::read_dir(d).0);
    std::fs::remove_dir_all(&dir).unwrap();
    p.kept.add([ev(1500, "o/r@main", Kind::Entered { pr: 2 })]);
    p.push(2000, quiet);
    let got = until(&rx, "ci_pool.queue.entered:2|g|#repo:o/r,base:main", 5);
    assert!(got.contains("ci_pool.queue.entered:2|g|#repo:o/r,base:main"), "{got}");
}

static LOOKUPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static SERVER: Mutex<String> = Mutex::new(String::new());
static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A lookup that fails first, then names an address no datagram may be sent to (broadcast,
/// without the socket allowing it), then the real server.
fn scripted(addr: &str) -> Result<SocketAddr, String> {
    let mut l = LOOKUPS.lock().unwrap();
    l.push(addr.to_string());
    match l.len() {
        1 => Err(format!("{addr} does not resolve: no such host")),
        2 => Ok("255.255.255.255:9".parse().unwrap()),
        _ => Ok(SERVER.lock().unwrap().parse().unwrap()),
    }
}

fn keep(s: &str) {
    LOG.lock().unwrap().push(s.to_string());
}

#[test]
fn the_server_is_looked_up_once_and_again_only_after_a_failure() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    *SERVER.lock().unwrap() = rx.local_addr().unwrap().to_string();
    let mut p = Pusher::new("statsd.example:8125", scripted);
    p.kept.add([ev(1000, "o/r@main", Kind::Entered { pr: 1 })]);
    let mut lookups = Vec::new();
    for now in [2000, 2060, 2120, 2180, 2240] {
        p.push(now, keep);
        lookups.push(LOOKUPS.lock().unwrap().len());
    }
    // Failed lookup, failed send, then one lookup that holds for every later send.
    assert_eq!(lookups, vec![1, 2, 3, 3, 3]);
    let got = until(&rx, "never", 2);
    assert_eq!(got.matches("ci_pool.queue.entered:1|g|").count(), 3, "{got}");
    let said = LOG.lock().unwrap().clone();
    assert_eq!(said.len(), 3, "{said:?}");
    assert!(said[0].contains("does not resolve") && said[1].starts_with("queue metrics: send to 255.255.255.255:9") && said[2] == "queue metrics: sending to statsd.example:8125 works again", "{said:?}");
}

/// A deterministic stream of two queues' events over five days: pull requests that wait for
/// hours or days, tests that run across the window's edge, freezes, reruns, entries twice.
fn stream(seed: u64) -> Vec<Event> {
    let mut r = seed;
    let mut roll = |n: u64| {
        r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (r >> 33) % n
    };
    let mut out = Vec::new();
    for q in ["o/a@main", "o/b@rel"] {
        let (mut t, mut pr, mut n, mut frozen) = (0u64, 0u64, 0, false);
        let (mut waiting, mut batch): (Vec<u64>, Option<(String, Vec<u64>)>) = (Vec::new(), None);
        while t < 5 * DAY {
            t += 1 + roll(2 * 3600);
            match (roll(12), batch.clone()) {
                (0..=2, _) => {
                    pr += 1;
                    waiting.push(pr);
                    out.push(ev(t, q, Kind::Entered { pr }));
                }
                (3..=4, None) if !waiting.is_empty() => {
                    n += 1;
                    let take: Vec<u64> = waiting.drain(..waiting.len().min(1 + roll(4) as usize)).collect();
                    out.push(ev(t, q, Kind::Started { batch: format!("b{n}"), prs: take.clone(), cap: 1 + roll(4) as usize, parallel: 1, retest: false }));
                    batch = Some((format!("b{n}"), take));
                }
                (5..=6, Some((id, prs))) => {
                    let passed = roll(3) > 0;
                    out.push(ev(t, q, Kind::Ended { batch: id, prs: prs.clone(), outcome: if passed { Outcome::Passed } else { Outcome::Failed } }));
                    if passed {
                        out.push(ev(t, q, Kind::Landed { prs, tested: true }));
                    } else {
                        prs.iter().for_each(|p| out.push(ev(t, q, Kind::Left { pr: *p, reason: crate::events::Reason::CiFailed, why: String::new() })));
                    }
                    batch = None;
                }
                (7, Some((id, prs))) => out.push(ev(t, q, Kind::Retried { batch: id, prs, failed: roll(2) == 0, attempt: 1 })),
                (8, _) => {
                    frozen = !frozen;
                    out.push(ev(t, q, if frozen { Kind::Frozen } else { Kind::Thawed }));
                }
                (9, _) if !waiting.is_empty() => out.push(ev(t, q, Kind::Left { pr: waiting.remove(0), reason: crate::events::Reason::Withdrawn, why: String::new() })),
                (10, _) if !waiting.is_empty() => out.push(ev(t, q, Kind::Entered { pr: waiting[0] })),
                _ => {}
            }
        }
    }
    out.sort_by_key(|e| e.t);
    out
}

/// What a whole log gives, as JSON without the list of queue names (not a number).
fn numbers(per: &[(String, Stats)]) -> Vec<Value> {
    per.iter()
        .map(|(_, s)| {
            let mut v = serde_json::to_value(s).unwrap();
            v.as_object_mut().unwrap().remove("queues");
            v
        })
        .collect()
}

#[test]
fn a_day_kept_from_the_events_as_they_come_gives_the_numbers_of_the_whole_log() {
    for seed in [1, 2, 3, 7, 42] {
        let all = stream(seed);
        let mut w = Window::default();
        let mut fed = 0;
        for now in (DAY..=5 * DAY).step_by(1800) {
            let upto = all.iter().take_while(|e| e.t <= now).count();
            w.add(all[fed..upto].iter().cloned());
            fed = upto;
            let from = now - DAY;
            w.trim(from);
            let whole = per_queue(&all[..upto], from, now);
            let kept = w.stats(from, now);
            assert_eq!(dogstatsd(&kept, 1), dogstatsd(&whole, 1), "seed {seed} at {now}");
            assert_eq!(numbers(&kept), numbers(&whole), "seed {seed} at {now}");
        }
        assert!(w.len() < all.len() / 2, "seed {seed}: kept {} of {}", w.len(), all.len());
    }
}

#[test]
fn lines_are_sent_in_datagrams_a_packet_carries() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let addr = resolve(&rx.local_addr().unwrap().to_string()).unwrap();
    let lines: String = (0..40).map(|i| format!("ci_pool.queue.metric_number_{i:02}:{i}|g|#repo:o/r,base:main,window_days:7\n")).collect();
    assert_eq!(send(addr, &lines).unwrap(), 40);
    let (mut got, mut buf) = (Vec::new(), [0u8; 2048]);
    while got.len() < 40 {
        let n = rx.recv(&mut buf).unwrap();
        assert!(n <= 1400);
        got.extend(String::from_utf8_lossy(&buf[..n]).lines().map(str::to_string));
    }
    assert_eq!(got.join("\n") + "\n", lines);
}
