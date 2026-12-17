use super::*;

pub fn selftest(a: &crate::cmd::supervisor::Selftest, needs: crate::config::Needs) -> i32 {
    let cfg = match load_cfg(&a.conf.path(needs)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let threads = a.threads;
    let cpus = if a.no_cpus {
        String::new()
    } else {
        match wsl::read_topo(&cfg) {
            Ok(t) => {
                let mut load = vec![0u32; t.l3.iter().map(|d| d.id).max().unwrap_or(0) + 1];
                topo::cpus_of(&t, topo::alloc(&t, &mut load, threads as usize, false))
            }
            Err(e) => {
                eprintln!("topo: {e}");
                String::new()
            }
        }
    };
    let mem = a.mem_mb;
    let id = now_ms() * 100;
    let repo = a.repo.clone().or_else(|| cfg.repos.first().cloned()).unwrap_or_else(|| "selftest/selftest".into());
    let spec = wsl::SlotSpec {
        id,
        public: cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(&repo)),
        repo,
        mem_max_mb: mem,
        threads,
        targets: 0,
        max_secs: a.max_secs,
        cpus: cpus.clone(),
        real_paths: a.real_paths,
        outside: false,
    };
    let t0 = Instant::now();
    let mut child = match wsl::spawn_slot(&cfg, &spec) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("spawn: {e}");
            return 3;
        }
    };
    let pid = child.id();
    let mut stdin = child.stdin.take();
    if let Some(w) = stdin.as_mut() {
        let _ = w.write_all(a.payload.as_bytes()).and_then(|_| w.write_all(b"\n")).and_then(|_| w.flush());
    }
    let (tx, rx) = mpsc::channel();
    watch(id, child, Arc::new(AtomicBool::new(false)), tx);
    println!("selftest id={id} pid={pid} cpus={cpus} spawn_ms={}", t0.elapsed().as_millis());
    let close_after = a.close_after;
    let kill_after = a.kill_after;
    let mut killed = false;
    loop {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Event::Exit { code, end, tail, .. }) => {
                let ms = t0.elapsed().as_millis();
                for l in &tail {
                    println!("  | {l}");
                }
                match end {
                    Some(e) => println!(
                        "selftest exit code={code} slot_exit={} ended={} busy={} busy_secs={} ws_mb={} peak_mb={} oom={} high={} secs={} total_ms={ms}",
                        e.exit, e.ended, e.busy, e.busy_secs, e.ws_mb, e.peak_mb, e.oom, e.high, e.secs
                    ),
                    None => println!("selftest exit code={code} no CIPOOL_END total_ms={ms}"),
                }
                return 0;
            }
            Ok(Event::Set { .. }) | Ok(Event::Job { .. }) | Ok(Event::Offered { .. }) | Ok(Event::Need { .. }) => {}
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return 4,
        }
        let el = t0.elapsed().as_secs_f64();
        if close_after > 0.0 && el >= close_after && stdin.take().is_some() {
            println!("selftest stdin closed at_ms={}", t0.elapsed().as_millis());
        }
        if kill_after > 0.0 && el >= kill_after && !killed {
            killed = true;
            winsys::kill_pid(pid);
            println!("selftest client killed at_ms={}", t0.elapsed().as_millis());
        }
    }
}
