use super::*;

#[test]
fn a_second_green_attempt_cannot_start_another_series_when_the_first_was_lost() {
    let (fake, attempt) = green_api(false, 0);
    let (mut first, dir) = pool_for("green-first", &fake);
    first.cfg.tests.rerun_new = 1;
    green_round(&mut first, 77, "k", "new::t", "");
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/801/rerun"), 1);
    drop(first);
    std::fs::remove_dir_all(dir).unwrap();

    // Only the tracked history survives. The new attempt supplies the same passing PR test.
    let (mut restarted, dir) = pool_for("green-lost", &fake);
    restarted.cfg.tests.rerun_new = 1;
    attempt.store(2, Ordering::SeqCst);
    green_round(&mut restarted, 77, "k", "new::t", "");
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(fake.count("POST", "/repos/o/r/actions/jobs/"), 1, "{:?}", fake.calls());
}

#[test]
fn a_restart_at_the_disk_retry_post_cannot_reuse_that_reason_on_attempt_two() {
    const POST: &str = "/repos/o/r/actions/runs/77/rerun-failed-jobs";
    let second = listen(github(|id| run_json(id, 2, false)));
    let (mut pool, dir) = pool_for("disk-restart", &second);
    let (cfg, path, gh) = (pool.cfg.clone(), pool.conf.path.clone(), pool.gh.clone());
    let (tx, rx) = mpsc::channel();
    let ok = github(|id| run_json(id, 1, false));
    let first = listen(move |m, p, b| {
        if m == "POST" && p == POST {
            // Read exactly what a restart sees before the first supervisor receives the 201.
            let mut restarted = Pool::new(cfg.clone(), path.clone(), gh.clone());
            restarted.load_carry();
            tx.send(restarted).unwrap();
        }
        ok(m, p, b)
    });
    pool.gh = Arc::new(Gh::with_base("t".into(), &first.url));
    pool.reruns.list.push(Rerun::new("o/r".into(), 77, outcome::Next::Again(outcome::Why::DiskFull), 0));
    pool.save_carry();
    pool.rerun_due();
    assert_eq!(first.count("POST", POST), 1);
    drop(pool);

    let mut restarted = rx.try_recv().unwrap();
    restarted.rerun_due();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(second.count("POST", POST), 0, "{:?}", second.calls());
}

#[test]
fn a_deferred_retry_and_a_fresh_failure_share_the_same_minute_of_budget() {
    let ok = github(|id| run_json(id, 1, false));
    let limited = AtomicBool::new(false);
    let fake = listen(move |m, p, b| {
        // This lookup exhausts the allowance after run 77 was judged but before its POST.
        if m == "GET" && p == "/repos/o/r/actions/runs/79" {
            return if limited.swap(true, Ordering::SeqCst) { (404, "{}".into()) } else { (429, "{}".into()) };
        }
        ok(m, p, b)
    });
    let (mut pool, dir) = pool_for("deferred-budget", &fake);
    pool.cfg.tests.rerun_budget_mins = 1;
    add_run(&mut pool, 77);
    pool.reruns.list.push(Rerun::new("o/r".into(), 79, outcome::Next::Passed, 0));
    pool.rerun_due();
    assert!(pool.gh.waiting().is_some());
    assert_eq!(fake.count("POST", "/repos/o/r/actions/runs/"), 0);

    // Lift the client-side wait without sleeping or changing the pool's outstanding work.
    pool.gh = Arc::new(Gh::with_base("t".into(), &fake.url));
    add_run(&mut pool, 78);
    pool.reruns.try_at = 0;
    pool.rerun_due();
    let spent = pool.ledger.read(|l| l.spent_today("o/r", now()));
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!((fake.count("POST", "/repos/o/r/actions/runs/"), spent), (1, 60), "{:?}", fake.calls());
}
