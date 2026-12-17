//! The queue's numbers (`stats`) as metrics another system keeps: one DogStatsD gauge per number,
//! per queue, for a Datadog agent or any StatsD server that reads DogStatsD tags.
//! `ci-pool queue --stats --dogstatsd [--to HOST:PORT]` prints them, or sends them over UDP;
//! with `[queue] dogstatsd` set, the queue sends them itself every minute, from a thread of its
//! own that keeps the numbers from the events as they are written (`start`, `post`, `Pusher`).
//!
//! Every number of `Stats` is a gauge named by its place in the JSON of `--stats --json`
//! (`ci_pool.queue.breakdown.ci.p95`, `ci_pool.queue.exits.ci_failed`), so a number added to
//! `Stats` is exported without a change here. Strings, lists (the per-day trend) and missing
//! values are left out. Tags: `repo`, `base` and `window_days`.
use crate::events::{Event, Kind};
use crate::stats::{compute, Stats};
use serde_json::Value;
use std::collections::BTreeMap;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const PREFIX: &str = "ci_pool.queue";

/// Keys that are not numbers about the queue: the window and the names.
const SKIP: [&str; 4] = ["from", "to", "days", "queues"];

/// A tag value with the characters DogStatsD reads as syntax (`|`, `,`, `#`, spaces) made `_`.
fn tag(v: &str) -> String {
    v.chars().map(|c| if c.is_ascii_alphanumeric() || "_-:./".contains(c) { c } else { '_' }).collect()
}

fn number(v: &serde_json::Number) -> String {
    match v.as_u64() {
        Some(n) => n.to_string(),
        None => {
            let s = format!("{:.4}", v.as_f64().unwrap_or(0.0));
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        }
    }
}

fn walk(name: &str, v: &Value, tags: &str, out: &mut String) {
    match v {
        Value::Number(n) => out.push_str(&format!("{name}:{}|g|#{tags}\n", number(n))),
        Value::Object(m) => {
            for (k, x) in m {
                walk(&format!("{name}.{}", tag(k)), x, tags, out);
            }
        }
        _ => {}
    }
}

/// The gauges of each queue's numbers, one line each. Pure.
pub fn dogstatsd(per_queue: &[(String, Stats)], days: u64) -> String {
    let mut out = String::new();
    for (queue, s) in per_queue {
        let (repo, base) = queue.split_once('@').unwrap_or((queue, ""));
        let tags = format!("repo:{},base:{},window_days:{days}", tag(repo), tag(base));
        let Ok(Value::Object(m)) = serde_json::to_value(s) else { continue };
        for (k, v) in &m {
            if !SKIP.contains(&k.as_str()) {
                walk(&format!("{PREFIX}.{k}"), v, &tags, &mut out);
            }
        }
    }
    out
}

/// The numbers of each queue in the events, over `[from, to)`. Pure.
pub fn per_queue(events: &[Event], from: u64, to: u64) -> Vec<(String, Stats)> {
    let mut by: BTreeMap<&str, Vec<Event>> = BTreeMap::new();
    for e in events {
        by.entry(e.queue.as_str()).or_default().push(e.clone());
    }
    by.into_iter().map(|(q, evs)| (q.to_string(), compute(&evs, from, to))).collect()
}

/// The address of a DogStatsD server (`HOST:PORT`), looked up.
pub fn resolve(addr: &str) -> Result<SocketAddr, String> {
    let mut all = addr.to_socket_addrs().map_err(|e| format!("{addr} does not resolve: {e}"))?;
    all.next().ok_or_else(|| format!("{addr} resolves to no address"))
}

/// Send the lines to a DogStatsD server, several per datagram but none over 1400 bytes (what one
/// packet carries without being split). Returns how many lines went out.
pub fn send(to: SocketAddr, lines: &str) -> Result<usize, String> {
    let sock = UdpSocket::bind(if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).map_err(|e| format!("udp: {e}"))?;
    let (mut packet, mut sent) = (String::new(), 0);
    let flush = |packet: &mut String| -> Result<(), String> {
        if !packet.is_empty() {
            sock.send_to(packet.trim_end().as_bytes(), to).map_err(|e| format!("send to {to}: {e}"))?;
            packet.clear();
        }
        Ok(())
    };
    for l in lines.lines() {
        if packet.len() + l.len() + 1 > 1400 {
            flush(&mut packet)?;
        }
        packet.push_str(l);
        packet.push('\n');
        sent += 1;
    }
    flush(&mut packet)?;
    Ok(sent)
}

/// Each queue's events that the last day's numbers still need, kept as the queue writes them:
/// nothing is read again from the logs after the start.
#[derive(Default)]
pub struct Window {
    per: BTreeMap<String, Vec<Event>>,
}

impl Window {
    /// Events in time order, as `events::read_dir` gives them and as a tick writes them.
    pub fn add(&mut self, evs: impl IntoIterator<Item = Event>) {
        for e in evs {
            self.per.entry(e.queue.clone()).or_default().push(e);
        }
    }

    /// Let go of the events that no longer change the numbers of `[from, ..)` (`needed`).
    pub fn trim(&mut self, from: u64) {
        for evs in self.per.values_mut() {
            let cut = needed(evs, from);
            let last = evs.iter().rposition(|e| matches!(e.kind, Kind::Started { .. }));
            let its_end = last.and_then(|i| match &evs[i].kind {
                Kind::Started { batch, .. } => evs[i..].iter().position(|e| matches!(&e.kind, Kind::Ended { batch: b, .. } if b == batch)).map(|n| i + n),
                _ => None,
            });
            let mut i = 0;
            evs.retain(|e| {
                i += 1;
                e.t >= cut || Some(i - 1) == last || Some(i - 1) == its_end
            });
        }
    }

    /// The numbers of each queue it has seen, over `[from, to)`.
    pub fn stats(&self, from: u64, to: u64) -> Vec<(String, Stats)> {
        self.per.iter().map(|(q, evs)| (q.clone(), compute(evs, from, to))).collect()
    }

    pub fn len(&self) -> usize {
        self.per.values().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// What is open at `at` in one queue's events, read as `stats` reads them: the stays by when
/// they began, the tests by when they started, and a freeze.
fn open_at(evs: &[Event], at: u64) -> (Vec<u64>, Vec<u64>, Option<u64>) {
    let (mut stays, mut tests, mut frozen) = (BTreeMap::<u64, u64>::new(), Vec::<(&str, u64)>::new(), None);
    for e in evs.iter().filter(|e| e.t < at) {
        match &e.kind {
            Kind::Entered { pr } => {
                stays.entry(*pr).or_insert(e.t);
            }
            Kind::Landed { prs, .. } => stays.retain(|p, _| !prs.contains(p)),
            Kind::Left { pr, .. } => {
                stays.remove(pr);
            }
            Kind::Started { batch, .. } => tests.push((batch.as_str(), e.t)),
            Kind::Ended { batch, .. } => {
                if let Some(i) = tests.iter().rposition(|(b, _)| *b == batch.as_str()) {
                    tests.remove(i);
                }
            }
            Kind::Frozen => {
                frozen.get_or_insert(e.t);
            }
            Kind::Thawed => frozen = None,
            // A flaky finding is a note about a batch that already ended: nothing open changes.
            Kind::Flaky { .. } => {}
            Kind::Retried { .. } | Kind::Split { .. } | Kind::StoppedEarly { .. } | Kind::Combined { .. } | Kind::Conflict { .. } | Kind::FreezeEnded { .. } | Kind::HoldsReset { .. } | Kind::WindowClosed | Kind::WindowOpened => {}
        }
    }
    (stays.into_values().collect(), tests.into_iter().map(|t| t.1).collect(), frozen)
}

/// The earliest time whose events still change the numbers of `[from, ..)`: a stay that ends
/// there began when it entered, and its time is split by the tests and freezes that ran during
/// it, which may have started before it. The last test started is kept besides (its size is what
/// `max_queue_size` names).
fn needed(evs: &[Event], from: u64) -> u64 {
    let start = open_at(evs, from).0.into_iter().min().unwrap_or(from).min(from);
    let (_, tests, frozen) = open_at(evs, start);
    tests.into_iter().chain(frozen).min().unwrap_or(start).min(start)
}

/// What the queue sends by itself when `[queue] dogstatsd` names a server: every minute, the
/// numbers of the last day of every queue. The server is looked up at the first send and again
/// only after a failure. A failure is said once until it changes, and never holds the queue: this
/// runs on a thread of its own (`start`).
pub struct Pusher {
    addr: String,
    at: Option<SocketAddr>,
    resolve: fn(&str) -> Result<SocketAddr, String>,
    pub kept: Window,
    err: String,
}

impl Pusher {
    pub fn new(addr: &str, resolve: fn(&str) -> Result<SocketAddr, String>) -> Pusher {
        Pusher { addr: addr.to_string(), at: None, resolve, kept: Window::default(), err: String::new() }
    }

    /// Send the numbers of the day up to `now`.
    pub fn push(&mut self, now: u64, say: fn(&str)) {
        let from = now.saturating_sub(DAY);
        self.kept.trim(from);
        let lines = dogstatsd(&self.kept.stats(from, now), 1);
        let to = match self.at {
            Some(a) => Ok(a),
            None => (self.resolve)(&self.addr).inspect(|a| self.at = Some(*a)),
        };
        let r = to.and_then(|a| send(a, &lines));
        if r.is_err() {
            self.at = None;
        }
        match r {
            Ok(_) if !self.err.is_empty() => {
                say(&format!("queue metrics: sending to {} works again", self.addr));
                self.err.clear();
            }
            Ok(_) => {}
            Err(e) if e != self.err => {
                say(&format!("queue metrics: {e}; the queue goes on, the same failure is not said again"));
                self.err = e;
            }
            Err(_) => {}
        }
    }
}

pub const EVERY_SECS: u64 = 60;
const DAY: u64 = 86400;
/// Ticks of events waiting for the thread; more are dropped.
const BACKLOG: usize = 1000;

struct Feed {
    tx: SyncSender<Vec<Event>>,
    say: fn(&str),
    full: bool,
}

static FEED: Mutex<Option<Feed>> = Mutex::new(None);

/// Send the numbers every minute when `addr` names a server: the event logs in `dir` are read
/// once, here, and from then on the events `post` hands over keep the numbers. Called again, it
/// replaces what was started before; with no server, it stops it.
pub fn start(addr: &str, dir: &str, say: fn(&str)) {
    start_every(addr, dir, say, Duration::from_secs(EVERY_SECS))
}

fn start_every(addr: &str, dir: &str, say: fn(&str), every: Duration) {
    let Ok(mut g) = FEED.lock() else { return };
    *g = None;
    if addr.is_empty() {
        return;
    }
    let mut p = Pusher::new(addr, resolve);
    p.kept.add(crate::events::read_dir(dir).0);
    p.kept.trim(unix_now().saturating_sub(DAY));
    let (tx, rx) = sync_channel(BACKLOG);
    match std::thread::Builder::new().name("queue-metrics".into()).spawn(move || run(rx, p, every, say)) {
        Ok(_) => *g = Some(Feed { tx, say, full: false }),
        Err(e) => say(&format!("queue metrics: could not start the thread that sends them: {e}")),
    }
}

fn run(rx: Receiver<Vec<Event>>, mut p: Pusher, every: Duration, say: fn(&str)) {
    let mut next = Instant::now();
    loop {
        if Instant::now() >= next {
            p.push(unix_now(), say);
            next = Instant::now() + every;
        }
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(evs) => p.kept.add(evs),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Hand the events of one tick over to the numbers. Never waits.
pub fn post(evs: &[Event]) {
    if evs.is_empty() {
        return;
    }
    let Ok(mut g) = FEED.lock() else { return };
    let Some(f) = g.as_mut() else { return };
    match f.tx.try_send(evs.to_vec()) {
        Ok(()) => f.full = false,
        Err(TrySendError::Full(_)) if !f.full => {
            (f.say)(&format!("queue metrics: {BACKLOG} ticks of events wait to be counted, later ones are left out until they are"));
            f.full = true;
        }
        Err(_) => {}
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests;
