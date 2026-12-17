use super::*;

pub(super) const TAIL_LINES: usize = 40;

pub(super) struct End {
    pub(super) exit: i32,
    pub(super) busy: bool,
    pub(super) ws_mb: u64,
    pub(super) peak_mb: u64,
    pub(super) oom: u64,
    pub(super) high: u64,
    pub(super) secs: u64,
    pub(super) busy_secs: u64,
    pub(super) freed_mb: u64,
    pub(super) cpu_ms: u64,
    pub(super) ended: String,
}

pub(super) fn learned_mb(e: &End, mem_max_mb: u64) -> u64 {
    let base = if e.ws_mb > 0 { e.ws_mb } else { e.peak_mb };
    let own_oom = e.oom > 0 && e.peak_mb.saturating_mul(10) >= mem_max_mb.saturating_mul(9);
    if own_oom {
        base.saturating_mul(2)
    } else {
        base
    }
}

pub(super) fn should_learn(e: &End, learned: u64, estimate_mb: u64, learn_min_secs: u64) -> bool {
    e.busy && learned > 0 && (e.busy_secs >= learn_min_secs || learned >= estimate_mb)
}

pub(super) fn read_lines<R: Read>(r: R, mut f: impl FnMut(String)) {
    let mut br = BufReader::new(r);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // Keep protocol records whole, including the repair advice at the end of a refusal.
        match (&mut br).take(524_288).read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if buf.contains(&0) {
                    buf.retain(|b| *b != 0);
                }
                let text = String::from_utf8_lossy(&buf);
                let keep = if text.starts_with(crate::flaky::PREFIX) || text.starts_with(crate::domain::REFUSAL) { usize::MAX } else { 400 };
                f(text.trim_end().chars().take(keep).collect())
            }
        }
    }
}

pub(super) fn push_tail(t: &Mutex<VecDeque<String>>, l: String) {
    let mut g = t.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() >= TAIL_LINES {
        // The supervisor records the slot's marker failure at exit, even on a long job.
        let keep_first = g.front().is_some_and(|line| line.starts_with(sched::SLOT_ERROR));
        g.remove(usize::from(keep_first));
    }
    g.push_back(l);
}

pub(super) fn parse_end(s: &str) -> Option<End> {
    let mut e = End { exit: -1, busy: false, ws_mb: 0, peak_mb: 0, oom: 0, high: 0, secs: 0, busy_secs: 0, freed_mb: 0, cpu_ms: 0, ended: String::new() };
    for kv in s.split_whitespace() {
        let (k, v) = kv.split_once('=')?;
        match k {
            "exit" => e.exit = v.parse().ok()?,
            "busy" => e.busy = v == "1",
            "ws_mb" => e.ws_mb = v.parse().ok()?,
            "peak_mb" => e.peak_mb = v.parse().ok()?,
            "oom" => e.oom = v.parse().ok()?,
            "cpu_ms" => e.cpu_ms = v.parse().ok()?,
            "high" => e.high = v.parse().ok()?,
            "secs" => e.secs = v.parse().ok()?,
            "busy_secs" => e.busy_secs = v.parse().ok()?,
            "freed_mb" => e.freed_mb = v.parse().ok()?,
            "ended" => e.ended = v.to_string(),
            _ => {}
        }
    }
    Some(e)
}

/// What a slot's output came to.
pub(super) struct Watched {
    pub(super) code: i32,
    pub(super) end: Option<End>,
    pub(super) tests: Option<String>,
    pub(super) refusal: Option<String>,
}

/// What the thread of a watcher is given to read one slot with.
pub(super) struct Watch {
    pub(super) id: u64,
    pub(super) child: Child,
    pub(super) out: Option<std::process::ChildStdout>,
    pub(super) err: Option<std::process::ChildStderr>,
    pub(super) busy: Arc<AtomicBool>,
    pub(super) need: Sender<Event>,
    pub(super) tail: Arc<Mutex<VecDeque<String>>>,
}

/// Reads the slot's output until it ends, and says what it ended with. The part that can fail.
pub(super) fn pump(w: &mut Watch) -> Watched {
    let tail = w.tail.clone();
    let err_thread = w.err.take().map(|e| {
        let t = tail.clone();
        thread::spawn(move || read_lines(e, |l| push_tail(&t, l)))
    });
    let (mut end, mut tests, mut refusal) = (None, None, None);
    if let Some(o) = w.out.take() {
        let (id, busy, need) = (w.id, w.busy.clone(), w.need.clone());
        read_lines(o, |l| {
            if let Some(why) = l.strip_prefix(crate::domain::REFUSAL) {
                refusal = Some(why.to_string());
                return;
            }
            if l.contains("Running job:") {
                busy.store(true, Ordering::Relaxed);
            }
            if let Some(rest) = l.strip_prefix("CIPOOL_END ") {
                end = parse_end(rest);
            }
            if let Some(rest) = l.strip_prefix(crate::flaky::PREFIX) {
                tests = Some(rest.to_string());
                return;
            }
            if let Some(used) = l.strip_prefix("CIPOOL_NEED ").and_then(|r| r.split_whitespace().find_map(|kv| kv.strip_prefix("used_mb=")?.parse().ok())) {
                let _ = need.send(Event::Need { id, used_mb: used });
            }
            push_tail(&tail, l);
        });
    }
    let code = w.child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    if let Some(h) = err_thread {
        let _ = h.join();
    }
    Watched { code, end, tests, refusal }
}

pub(super) fn watch(id: u64, child: Child, busy: Arc<AtomicBool>, tx: Sender<Event>) {
    watch_by(id, child, busy, tx, pump)
}

/// Watches `child` on a thread of its own, and always delivers its `Exit`: a pool that never hears of
/// an end keeps the job, its memory and its place for ever (a ghost). Should `read` panic, the child is
/// stopped, the panic is the `failed` of the event, and the job is accounted as ended, unknown.
pub(super) fn watch_by(id: u64, mut child: Child, busy: Arc<AtomicBool>, tx: Sender<Event>, read: impl FnOnce(&mut Watch) -> Watched + Send + 'static) {
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let need = tx.clone();
    thread::spawn(move || {
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let mut w = Watch { id, child, out, err, busy, need, tail: tail.clone() };
        let result = caught(|| read(&mut w));
        let (watched, failed) = match result {
            Ok(x) => (x, None),
            Err(p) => {
                // Its end is not known: the slot is stopped here, so that what the pool frees is free.
                let _ = w.child.kill();
                let _ = w.child.wait();
                (Watched { code: -1, end: None, tests: None, refusal: None }, Some(p))
            }
        };
        let tail: Vec<String> = tail.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
        let _ = tx.send(Event::Exit { id, code: watched.code, end: watched.end, tail, tests: watched.tests, refusal: watched.refusal, failed });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, pid: u32, busy: Arc<AtomicBool>) -> Job {
        Job::for_test(name, pid, busy)
    }

    fn slot(args: &[&str]) -> Child {
        crate::prog::other(crate::prog::system_tool(args[0])).args(&args[1..]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
    }

    #[test]
    fn a_watcher_that_panics_still_says_the_job_ended_and_stops_its_slot() {
        install_hook();
        // The end of a job makes the pool look at the distro (it drops the caches of a distro that is up): the distro says it is not.
        let _distro = crate::prog::fake::always(crate::prog::Prog::Wsl, crate::prog::fake::Answer::fail(1, "There is no distribution with the supplied name."));
        let dir = std::env::temp_dir().join(format!("cipool-watch-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        let gh = Gh::for_program("t".into(), "gh");
        gh.hold_every_request();
        let mut pool = Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(gh));
        let child = slot(&["ping", "-n", "60", "127.0.0.1"]);
        let pid = child.id();
        let busy = Arc::new(AtomicBool::new(true));
        pool.jobs.insert(7, job("cp-7", pid, busy.clone()));
        let tx = pool.tx.clone();
        // Before: a panic on this thread ended it with no `Exit`, and the pool kept the job for ever: its memory, its place, a ghost.
        watch_by(7, child, busy, tx, |_| panic!("a line of output nobody expected"));
        let ev = pool.rx.recv_timeout(Duration::from_secs(20)).expect("the end is delivered");
        let Event::Exit { id, code, end, failed, .. } = &ev else { panic!("not an exit") };
        assert_eq!((*id, *code, end.is_none()), (7, -1, true));
        assert_eq!(failed.as_ref().map(|p| p.message.as_str()), Some("a line of output nobody expected"));
        assert!(failed.as_ref().unwrap().at.contains("watch.rs:"), "{failed:?}");
        assert!(!crate::winsys::pid_alive(pid), "the slot is stopped, so what the pool frees is free");
        // The pool: the job is gone, counted as ended with no end known, and the fault is counted for the job (the item) that it is about.
        pool.on_event(ev);
        assert!(pool.jobs.is_empty());
        let a = pool.contain.items.get(Concern::Ends, "job 7").expect("counted for the job");
        assert_eq!((a.failures, a.last.as_str()), (1, "a line of output nobody expected"));
        assert_eq!(pool.contain.of(Concern::Ends).failures, 0, "and not for the part: the next job's end is handled as ever");
        assert!(!blame_of_a_failed_watcher(), "a watcher that failed is nobody's strike");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn blame_of_a_failed_watcher() -> bool {
        super::super::launch::blame(false, None, "watcher_failed", true)
    }

    #[test]
    fn a_note_marker_failure_reaches_exit_even_after_a_long_job() {
        let (tx, rx) = mpsc::channel();
        let command = format!("echo CIPOOL_NOTE_ERROR write NOTE: access denied& for /L %i in (1,1,{}) do @echo job line %i", TAIL_LINES + 1);
        watch(3, slot(&["cmd", "/C", &command]), Arc::new(AtomicBool::new(false)), tx);
        let Event::Exit { tail, .. } = rx.recv_timeout(Duration::from_secs(20)).unwrap() else { panic!("not an exit") };
        assert_eq!(tail.len(), TAIL_LINES);
        assert_eq!(tail.last(), Some(&format!("job line {}", TAIL_LINES + 1)));
        assert!(tail.iter().any(|l| l == "CIPOOL_NOTE_ERROR write NOTE: access denied"), "{tail:?}");
    }

    #[test]
    fn a_watcher_that_reads_fine_hands_over_the_end_the_slot_wrote() {
        let (tx, rx) = mpsc::channel();
        let child = slot(&["cmd", "/C", "echo CIPOOL_END exit=0 busy=1 ws_mb=5 peak_mb=6 oom=0 high=0 secs=1 busy_secs=1 ended=exit& echo the tail"]);
        watch(3, child, Arc::new(AtomicBool::new(false)), tx);
        let Event::Exit { id, code, end, tail, failed, .. } = rx.recv_timeout(Duration::from_secs(20)).unwrap() else { panic!("not an exit") };
        assert_eq!((id, code, failed.is_none()), (3, 0, true));
        let e = end.expect("the end line was read");
        assert_eq!((e.exit, e.busy, e.ws_mb, e.ended.as_str()), (0, true, 5, "exit"));
        assert!(tail.iter().any(|l| l.contains("the tail")), "{tail:?}");
    }

    #[test]
    fn a_slot_refusal_keeps_the_repair_advice_beyond_the_log_tail_limit() {
        let (tx, rx) = mpsc::channel();
        let why = format!("slot refuses the job: {} close held files", "x".repeat(450));
        let child = slot(&["cmd", "/C", &format!("echo {}{why}& exit /b 70", crate::domain::REFUSAL)]);
        watch(4, child, Arc::new(AtomicBool::new(false)), tx);
        let Event::Exit { code, refusal, .. } = rx.recv_timeout(Duration::from_secs(20)).unwrap() else { panic!("not an exit") };
        assert_eq!((code, refusal), (70, Some(why)));
    }

    fn end(extra: &str) -> End {
        parse_end(&format!("exit=0 busy=1 ws_mb=900 peak_mb=1234 oom=0 high=2 secs=55 busy_secs=40 ended=exit {extra}")).unwrap()
    }


    #[test]
    fn end_line_parses() {
        let e = parse_end("exit=0 busy=1 ws_mb=900 peak_mb=1234 oom=0 high=2 secs=55 busy_secs=40 ended=idle slot=3").unwrap();
        assert_eq!((e.exit, e.busy, e.ws_mb, e.peak_mb, e.oom, e.high, e.secs, e.busy_secs), (0, true, 900, 1234, 0, 2, 55, 40));
        assert_eq!(e.ended, "idle");
    }

    #[test]
    fn end_line_without_new_fields_still_parses() {
        let e = parse_end("exit=3 busy=0 ws_mb=0 peak_mb=0 oom=0 high=0 secs=1").unwrap();
        assert_eq!((e.busy_secs, e.ended.as_str()), (0, ""));
    }

    #[test]
    fn learned_memory_prefers_working_set_and_doubles_on_own_oom() {
        let mut e = parse_end("exit=0 busy=1 ws_mb=900 peak_mb=3000 oom=0 high=0 secs=1").unwrap();
        assert_eq!(learned_mb(&e, 3000), 900);
        e.oom = 1;
        assert_eq!(learned_mb(&e, 3000), 1800);
        e.ws_mb = 0;
        assert_eq!(learned_mb(&e, 3000), 6000);
    }

    #[test]
    fn oom_far_below_the_cap_is_not_blamed_on_the_job() {
        let mut e = parse_end("exit=0 busy=1 ws_mb=900 peak_mb=1000 oom=1 high=0 secs=1").unwrap();
        assert_eq!(learned_mb(&e, 3000), 900);
        e.peak_mb = 2700;
        assert_eq!(learned_mb(&e, 3000), 1800);
        e.peak_mb = 2699;
        assert_eq!(learned_mb(&e, 3000), 900);
    }

    #[test]
    fn short_or_small_samples_are_not_learned() {
        let mut e = end("");
        e.busy_secs = 10;
        assert!(!should_learn(&e, 500, 2000, 45));
        assert!(should_learn(&e, 2000, 2000, 45));
        assert!(should_learn(&e, 3000, 2000, 45));
        e.busy_secs = 45;
        assert!(should_learn(&e, 500, 2000, 45));
        e.busy = false;
        assert!(!should_learn(&e, 3000, 2000, 45));
        e.busy = true;
        assert!(!should_learn(&e, 0, 2000, 45));
    }

    #[test]
    fn malformed_end_line_rejected() {
        assert!(parse_end("exit=zero").is_none());
    }

    #[test]
    fn tail_is_bounded() {
        let t = Mutex::new(VecDeque::new());
        for i in 0..100 {
            push_tail(&t, i.to_string());
        }
        let g = t.lock().unwrap();
        assert_eq!(g.len(), TAIL_LINES);
        assert_eq!(g.back().unwrap(), "99");
    }

    #[test]
    fn lines_split_and_survive_invalid_utf8() {
        let mut got = Vec::new();
        read_lines(&b"a\nb\xff\nc"[..], |l| got.push(l));
        assert_eq!(got.len(), 3);
        assert_eq!(got[0], "a");
        assert_eq!(got[2], "c");
    }

    #[test]
    fn utf16_lines_from_wsl_exe_are_readable() {
        let raw: Vec<u8> = "wsl: bad thing\r\nsecond\r\n".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let mut got = Vec::new();
        read_lines(&raw[..], |l| got.push(l));
        assert!(got.iter().any(|l| l.contains("bad thing")), "{got:?}");
        assert!(got.iter().any(|l| l.contains("second")), "{got:?}");
    }
}
