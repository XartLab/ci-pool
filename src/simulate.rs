//! `ci-pool config simulate owner/name#N`: what the pool would do for one pull request, read
//! from GitHub and the config, writing nothing. The judgement is a pure function of `Facts`.

/// What is known about one pull request and the pool's setting for it.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub repo: String,
    pub number: u64,
    pub open: bool,
    pub merged: bool,
    pub draft: bool,
    pub fork: bool,
    /// The branch the queue lands it on: the one the bottom of its stack is based on.
    pub base: String,
    /// The branch it is based on itself, when that is not the one above (it is stacked).
    pub stacked_on: Option<String>,
    pub head: String,
    pub labels: Vec<String>,
    pub label: String,
    pub served: bool,
    pub pool: String,
    pub allow_forks: bool,
    pub queue_enabled: bool,
    /// What the head commit's checks add up to, in the queue's own words.
    pub verdict: String,
    /// Required status checks of the base branch (protection and rulesets); None: not readable.
    pub required: Option<Vec<String>>,
    /// Names the last push to the default branch reported (check runs and commit statuses).
    pub reported: Vec<String>,
    /// What the base branch's protection and rulesets mean for the queue (`protect::landing`), as
    /// `doctor` words them.
    pub protection: Vec<String>,
    /// What one pass of the queue would do, per queue of this repository.
    pub plan: Vec<String>,
}

/// `owner/name#N`, `owner/name/N` or a pull request address.
pub fn parse_target(s: &str) -> Result<(String, u64), String> {
    let bad = || format!("`{s}` is not a pull request: write owner/name#N or its https://github.com/owner/name/pull/N address");
    let s = s.trim().trim_end_matches('/');
    let s = s.strip_prefix("https://github.com/").unwrap_or(s);
    let (repo, n) = if let Some((r, n)) = s.split_once('#') {
        (r.to_string(), n)
    } else {
        let parts: Vec<&str> = s.split('/').collect();
        match parts.as_slice() {
            [o, r, "pull", n] | [o, r, n] => (format!("{o}/{r}"), *n),
            _ => return Err(bad()),
        }
    };
    let n: u64 = n.parse().map_err(|_| bad())?;
    if repo.matches('/').count() != 1 || repo.starts_with('/') || repo.ends_with('/') {
        return Err(bad());
    }
    Ok((repo, n))
}

/// The lines of the answer: PASS / WARN / FAIL like `doctor`, then what the pool would do.
pub fn describe(f: &Facts) -> Vec<String> {
    let mut out = vec![format!("pull request {}#{}: {}, base {}{}, head {}{}", f.repo, f.number, if f.merged { "merged" } else if f.open { "open" } else { "closed" }, f.base, f.stacked_on.as_ref().map(|b| format!(" (stacked: it is based on {b})")).unwrap_or_default(), f.head.get(..7).unwrap_or(&f.head), if f.draft { ", draft" } else { "" })];
    if !f.open {
        out.push("would: nothing, the queue only looks at open pull requests".into());
        return out;
    }
    if f.served {
        out.push(format!("PASS {} is served: jobs with `runs-on: {}` run on the pool", f.repo, f.pool));
    } else {
        out.push(format!("WARN {} is not served | write `runs-on: {}` in a workflow on its default branch, or `ci-pool add {}`", f.repo, f.pool, f.repo));
    }
    if f.fork {
        out.push(format!("{} the pull request comes from a fork: its jobs {}", if f.allow_forks { "PASS" } else { "WARN" }, if f.allow_forks { "run in slots of their own (allow_forks = true)" } else { "are not run by the pool (allow_forks = false)" }));
    }
    let labelled = f.labels.iter().any(|l| l.eq_ignore_ascii_case(&f.label));
    out.push(if labelled { format!("PASS carries `{}`: the queue takes it up", f.label) } else { format!("WARN does not carry `{}` | add the label to put it in the queue", f.label) });
    if f.draft {
        out.push("WARN draft | mark it ready for review before queueing".into());
    }
    out.push(format!("checks on its head commit: {}", f.verdict));
    match &f.required {
        None => out.push(format!("WARN required status checks of {} cannot be read | needs admin rights on the repository; compare by hand", f.base)),
        Some(r) if r.is_empty() => out.push(format!("PASS {} requires no status check", f.base)),
        Some(r) => {
            // The same test as `merge_queue::protect::never_reported`: the Linux half is built without the queue's crate.
            let missing: Vec<String> = r.iter().filter(|x| !f.reported.contains(x)).cloned().collect();
            if missing.is_empty() {
                out.push(format!("PASS all {} required checks of {} are reported by a push: {}", r.len(), f.base, r.join(", ")));
            } else {
                out.push(format!("FAIL required on {} but not reported by the last push there: {} | the queue tests a branch of its own, so a check only a `pull_request` trigger runs never turns green there: add a `push` trigger for `merge-queue/test/**` to its workflow, or drop it from the required checks", f.base, missing.join(", ")));
            }
        }
    }
    out.extend(f.protection.iter().cloned());
    for p in &f.plan {
        out.push(format!("queue: {p}"));
    }
    out.push(
        if !labelled || f.draft {
            "would: nothing until it carries the label and is ready".to_string()
        } else if !f.queue_enabled {
            "would: nothing by itself, the queue is off ([queue] enabled = false); `ci-pool queue --write` would take it up".to_string()
        } else {
            "would: the supervisor's queue takes it up in its next pass (see the queue lines)".to_string()
        },
    );
    out
}

#[cfg(windows)]
pub fn run(target: &str, config: &str) -> i32 {
    match gather(target, config) {
        Ok(f) => {
            let lines = describe(&f);
            lines.iter().for_each(|l| println!("{l}"));
            i32::from(lines.iter().any(|l| l.starts_with("FAIL")))
        }
        Err(e) => {
            eprintln!("simulate: {e}");
            2
        }
    }
}

#[cfg(windows)]
fn gather(target: &str, config: &str) -> Result<Facts, String> {
    use crate::gh::Gh;
    use serde_json::Value;
    let (repo, number) = parse_target(&target)?;
    let path = config.to_string();
    let program = crate::config::gh_of(config);
    let gh = Gh::for_program(crate::gh::token(&program)?, &program);
    let json = |p: &str| -> Result<Value, String> { serde_json::from_slice(gh.fresh(p)?.body()).map_err(|e| format!("{p}: {e}")) };
    let (cfg, _) = crate::settings::load_full(&path, &gh)?;
    let pr = json(&format!("/repos/{repo}/pulls/{number}"))?;
    // The queue lands a stacked pull request on the branch the bottom of its stack is based on, not on
    // the branch of the pull request below it: protection and required checks are those of that branch.
    let own_base = pr["base"]["ref"].as_str().unwrap_or("").to_string();
    let base = merge_queue::gh::label_io::Roots::new(&crate::gh::token(&cfg.host.gh)?).queue_base(&repo, number).unwrap_or_else(|_| own_base.clone());
    let stacked_on = (base != own_base).then_some(own_base);
    let head = pr["head"]["sha"].as_str().unwrap_or("").to_string();
    let names = |v: &Value, list: &str, key: &str| -> Vec<String> { v[list].as_array().map(|a| a.iter().filter_map(|x| x[key].as_str().map(str::to_string)).collect()).unwrap_or_default() };
    let runs = json(&format!("/repos/{repo}/commits/{head}/check-runs?per_page=100"))?;
    let list = runs["check_runs"].as_array().cloned().unwrap_or_default();
    let verdict = format!("{:?} ({} check runs)", merge_queue::gh::verdict_of(&list), list.len());
    // Branch protection and rulesets; either may be unreadable without admin rights.
    let mut reader = merge_queue::gh::Reader::new(
        merge_queue::gh::Names { repo: repo.clone(), base: base.clone(), label: cfg.queue.label.clone(), build_branch: cfg.queue.build_branch(&base), test_branch: cfg.queue.test_branch(&base), land_branch: cfg.queue.land_branch(&base) },
        &crate::gh::token(&cfg.host.gh)?,
    );
    let required = reader.base_demands().required();
    let reported = reader.reported().unwrap_or_default();
    // The checks have their own lines above; the rest is what the rules mean for the queue.
    let protection = reader.landing().iter().filter(|x| !x.what.starts_with("required on")).map(|x| crate::supervisor::Check { level: x.level.into(), what: x.what.clone(), fix: x.fix.clone() }.line()).collect();
    let owner = repo.split('/').next().unwrap_or("");
    let served = cfg.repos.iter().any(|r| r.eq_ignore_ascii_case(&repo)) || cfg.orgs.iter().any(|o| o.eq_ignore_ascii_case(owner));
    let plan = crate::supervisor::queue_plan(&path)?.into_iter().filter(|p| p.queue.to_lowercase().contains(&repo.to_lowercase())).map(|p| format!("{}: {}", p.queue, p.would)).collect();
    Ok(Facts {
        open: pr["state"] == "open",
        merged: pr["merged"] == true,
        draft: pr["draft"] == true,
        fork: pr["head"]["repo"]["full_name"].as_str().is_some_and(|h| !h.eq_ignore_ascii_case(&repo)),
        labels: names(&pr, "labels", "name"),
        label: cfg.queue.label.clone(),
        served,
        pool: cfg.wsl.scale_set.clone(),
        allow_forks: cfg.allow_forks,
        queue_enabled: cfg.queue.enabled,
        base,
        stacked_on,
        head,
        verdict,
        required,
        reported,
        protection,
        plan,
        repo,
        number,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts { repo: "o/n".into(), number: 7, open: true, base: "main".into(), head: "abcdef0123".into(), label: "ready-to-merge".into(), served: true, pool: "cp".into(), queue_enabled: true, verdict: "Green (3 check runs)".into(), required: Some(vec![]), ..Default::default() }
    }

    #[test]
    fn targets_in_every_written_form() {
        for s in ["o/n#7", "o/n/7", "https://github.com/o/n/pull/7", "https://github.com/o/n/pull/7/"] {
            assert_eq!(parse_target(s), Ok(("o/n".into(), 7)), "{s}");
        }
        for s in ["o/n", "o#7", "n#x", "a/b/c/d"] {
            assert!(parse_target(s).is_err(), "{s}");
        }
    }

    #[test]
    fn a_stacked_pull_request_is_said_to_land_on_the_branch_of_its_stack() {
        let l = describe(&Facts { stacked_on: Some("b2".into()), ..facts() });
        assert!(l[0].contains("base main (stacked: it is based on b2)"), "{}", l[0]);
        assert!(!describe(&facts())[0].contains("stacked"));
    }

    #[test]
    fn a_closed_pull_request_is_ignored() {
        let l = describe(&Facts { open: false, ..facts() });
        assert_eq!(l.len(), 2);
        assert!(l[1].starts_with("would: nothing"));
    }

    #[test]
    fn without_the_label_nothing_happens_and_with_it_the_queue_takes_over() {
        let l = describe(&facts());
        assert!(l.iter().any(|x| x.starts_with("WARN does not carry `ready-to-merge`")));
        assert!(l.last().unwrap().starts_with("would: nothing until"));
        let l = describe(&Facts { labels: vec!["Ready-To-Merge".into()], ..facts() });
        assert!(l.last().unwrap().contains("takes it up"));
        let l = describe(&Facts { labels: vec!["ready-to-merge".into()], queue_enabled: false, ..facts() });
        assert!(l.last().unwrap().contains("queue is off"));
    }

    #[test]
    fn a_required_check_no_push_reports_fails() {
        let f = Facts { required: Some(vec!["build".into(), "lint".into()]), reported: vec!["build".into()], ..facts() };
        let l = describe(&f);
        assert!(l.iter().any(|x| x.starts_with("FAIL required on main but not reported by the last push there: lint")), "{l:?}");
        let f = Facts { reported: vec!["build".into(), "lint".into()], ..f };
        assert!(describe(&f).iter().any(|x| x.starts_with("PASS all 2 required checks")));
        assert!(describe(&Facts { required: None, ..facts() }).iter().any(|x| x.starts_with("WARN required status checks")));
    }

    #[test]
    fn an_unserved_fork_says_what_to_do() {
        let l = describe(&Facts { served: false, fork: true, ..facts() });
        assert!(l.iter().any(|x| x.contains("ci-pool add o/n")));
        assert!(l.iter().any(|x| x.starts_with("WARN the pull request comes from a fork")));
    }
}
