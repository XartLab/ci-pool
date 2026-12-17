//! `ci-pool queue pause|resume|freeze|holds|zones`: what a person tells the merge queue to stop
//! doing, and what is in force. The decisions are the queue's (`merge_queue::holds`, with the
//! clock passed in); this is the commands around them and the lines the overview shows.
use super::*;
use crate::config::Needs;
use crate::cmd::holds::{Freeze, FreezeArgs, Hold, Scope, Show};
use merge_queue::core::rules::Scope as Who;
use merge_queue::holds::{self as store, NewFreeze, Overview};
use serde_json::{json, Value};

/// What the commands need of the config at `path`: where the queue keeps its state, and its
/// settings as the file says them now.
struct Ctx {
    dir: String,
    set: queue_settings::Settings,
}

fn dir_of(path: &str) -> Result<Ctx, String> {
    let cfg = load_cfg(path)?;
    cfg.check_queue()?;
    let q = cfg.merge_queue();
    Ok(Ctx { dir: q.state_dir, set: cfg.queue })
}

/// What a hold command does with the config it takes: the listings only read it, the others write the queue's files.
pub fn holds_needs(h: &Hold) -> Needs {
    match h {
        Hold::Zones | Hold::Freeze(Freeze::List(_)) => Needs::Reads,
        Hold::Holds(h) if !h.reset => Needs::Reads,
        _ => Needs::Changes,
    }
}

pub fn holds_cmd(h: &Hold) -> i32 {
    let at = crate::util::now();
    let out = match h {
        Hold::Zones => return zones(),
        Hold::Pause(p) => pause(&p.scope, &p.reason, p.force, at),
        Hold::Resume(s) => resume(s, at),
        Hold::Holds(h) if h.reset => reset(&h.show, h.reason.as_deref(), h.state_dir.as_deref(), at),
        Hold::Holds(h) => show(&h.show, at),
        Hold::Freeze(Freeze::List(s)) => show(s, at),
        Hold::Freeze(Freeze::Create(a)) => dir_of(&a.conf.path(Needs::Changes)).and_then(|c| store::freeze_create(&c.dir, &new_freeze(a), at)),
        Hold::Freeze(Freeze::Update { id, args }) => dir_of(&args.conf.path(Needs::Changes)).and_then(|c| store::freeze_update(&c.dir, id, &new_freeze(args), at)),
        Hold::Freeze(Freeze::Delete { id, reason, conf }) => dir_of(&conf.path(Needs::Changes)).and_then(|c| store::freeze_delete(&c.dir, id, reason.as_deref(), at)),
    };
    match out {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(e) => {
            eprintln!("queue: {e}");
            2
        }
    }
}

fn new_freeze(a: &FreezeArgs) -> NewFreeze {
    NewFreeze {
        reason: a.reason.clone(),
        start: a.start.clone(),
        end: a.end.clone(),
        timezone: a.timezone.clone(),
        repos: a.repo.clone(),
        scope: Who { base: a.base.clone(), labels: a.label.clone(), without_labels: a.without_label.clone(), authors: a.author.clone(), without_authors: a.without_author.clone() },
        except: Who { base: a.except_base.clone(), labels: a.except_label.clone(), without_labels: a.except_without_label.clone(), authors: a.except_author.clone(), without_authors: a.except_without_author.clone() },
    }
}

/// A repository or a branch the queue does not serve is refused, with what it serves: a pause on
/// a misspelt name would pause nothing and say it did. `owners` are the accounts whose
/// repositories it serves, `open` the (repository, base branch) queues open now.
pub(super) fn served_check(owners: &[String], open: &[(String, String)], repo: Option<&str>, base: Option<&str>) -> Result<(), String> {
    let Some(repo) = repo else { return Ok(()) };
    let owner = repo.split('/').next().unwrap_or("");
    let bases: Vec<&str> = open.iter().filter(|(r, _)| r.eq_ignore_ascii_case(repo)).map(|(_, b)| b.as_str()).collect();
    if !owners.iter().any(|o| o.eq_ignore_ascii_case(owner)) && bases.is_empty() {
        let serves = if owners.is_empty() { "no account".to_string() } else { format!("the repositories of {}", owners.join(", ")) };
        let queues: Vec<String> = open.iter().map(|(r, b)| format!("{r} ({b})")).collect();
        return Err(format!("`{repo}` is not a repository this queue serves: it serves {serves}{}. Check the name, or add --force to set the pause anyway", if queues.is_empty() { String::new() } else { format!("; queues open now: {}", queues.join(", ")) }));
    }
    if let Some(b) = base {
        if !bases.is_empty() && !bases.iter().any(|x| *x == b) {
            return Err(format!("`{repo}` has its queue on {} and none on `{b}`. Check the branch, or add --force to set the pause anyway", bases.iter().map(|x| format!("`{x}`")).collect::<Vec<_>>().join(", ")));
        }
    }
    Ok(())
}

/// What the commands that only stop the queue or lift a stop need: where the queue keeps its
/// state, the accounts it serves (None: not known, so a name is not checked), and what to say
/// when the config was not used as it is. They must work when the config has a mistake: a pause
/// is what is wanted at the moment something is wrong.
struct Stop {
    dir: String,
    owners: Option<Vec<String>>,
    said: Option<String>,
}

/// Where the queue keeps its state, for a command that must work without a usable config. With
/// `named` (the pool's `state_dir`, from `--state-dir`) that directory is used and the config is not
/// read. Without it, a config that cannot be used gives its directory to a queue only when that
/// queue has said it runs with this very file (`last-good.json` in the directory names the file and
/// the accounts); anything less is a guess, and the answer is a refusal that says how to name it.
fn stop_ctx(path: &str, named: Option<&str>) -> Result<Stop, String> {
    if let Some(pool_dir) = named {
        return named_dir(pool_dir);
    }
    let why = match load_cfg(path) {
        Ok(cfg) => {
            let q = cfg.merge_queue();
            return Ok(Stop { dir: q.state_dir, owners: Some(q.owners), said: None });
        }
        Err(e) => e,
    };
    match found_by_record(path) {
        Ok((dir, good)) => Ok(Stop { said: Some(format!("{path} cannot be used ({why}); going on with the state directory of the queue ({dir}): the queue's record of the config it last ran with (from {}) names this file and its accounts", crate::util::fmt_iso(good.at))), dir, owners: Some(good.owners) }),
        Err(refusal) => Err(format!("{path} cannot be used ({why}), and the queue's state directory cannot be told from it without guessing: {refusal}. Name it with `--state-dir DIR`: the `state_dir` of the config the pool runs with (the queue keeps its files in `queue` under it)")),
    }
}

/// The directory the user named: the pool's `state_dir`; the queue's files are in `queue` under it.
fn named_dir(pool_dir: &str) -> Result<Stop, String> {
    let dir = format!("{}/queue", pool_dir.trim_end_matches(['/', '\\']).replace('\\', "/"));
    if !std::path::Path::new(&dir).is_dir() {
        return Err(format!("{dir} does not exist: `--state-dir` names the `state_dir` of the config the pool runs with, and the queue keeps its files in `queue` under it"));
    }
    Ok(Stop { said: Some(format!("going on with the queue's state directory you named ({dir}); the config is not read, so the name of a repository is not checked")), dir, owners: None })
}

/// The state directory of the queue that runs with this config file, found by what the queue
/// recorded there and not by where the file says it should be: the directory the file names (read
/// leniently, a line at a time when the file does not even parse) holds a queue whose record names
/// this file and the accounts the file names. Why not, when it is not.
fn found_by_record(path: &str) -> Result<(String, merge_queue::keep::LastGood), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("the file cannot be read ({e}), so there is nothing to tell its queue by"))?;
    let named = lenient_state_dir(path, &text);
    let dir = format!("{named}/queue");
    if !std::path::Path::new(&dir).is_dir() {
        return Err(format!("no queue has run in {dir}, where the file says its state is"));
    }
    let Some(good) = merge_queue::keep::read_last_good(&dir) else {
        return Err(format!("{dir} holds no record of the config its queue runs with (the queue writes it when it starts or takes a config)"));
    };
    if !merge_queue::keep::same_file(&good.config, path) {
        let ran = if good.config.is_empty() { "a config it did not name (a record of an older version)".to_string() } else { good.config.clone() };
        return Err(format!("the queue in {dir} runs with {ran}, not with this file"));
    }
    let Some(file) = lenient_owners(&text) else {
        return Err(format!("the accounts the file names cannot be read from it, so they cannot be compared with those the queue in {dir} serves ({})", good.owners.join(", ")));
    };
    let lower = |v: &[String]| v.iter().map(|o| o.to_lowercase()).collect::<std::collections::BTreeSet<_>>();
    if lower(&file) != lower(&good.owners) {
        return Err(format!("the file names the accounts {}, the queue in {dir} serves {}", file.join(", "), good.owners.join(", ")));
    }
    Ok((dir, good))
}

/// The accounts a config names as the queue reads them (`owners`, `orgs`, and the owner of each
/// of `repos`), from a file that may have other mistakes. None when it is not TOML at all.
fn lenient_owners(text: &str) -> Option<Vec<String>> {
    let v: toml::Value = toml::from_str(text).ok()?;
    let list = |key: &str| v.get(key).and_then(|a| a.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default();
    let mut out: Vec<String> = list("owners");
    for o in list("orgs").into_iter().chain(list("repos").iter().filter_map(|r| r.split('/').next().map(str::to_string))) {
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&o)) {
            out.push(o);
        }
    }
    Some(out)
}

fn lenient_state_dir(path: &str, text: &str) -> String {
    let parsed = toml::from_str::<toml::Value>(text).ok().and_then(|v| v.get("state_dir")?.as_str().map(str::to_string));
    let by_line = || {
        text.lines().find_map(|l| {
            let rest = l.trim().strip_prefix("state_dir")?.trim_start().strip_prefix('=')?.trim();
            let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
            let inner = &rest[1..];
            Some(inner[..inner.find(quote)?].replace("\\\\", "\\"))
        })
    };
    match parsed.or_else(by_line).filter(|d| !d.is_empty()) {
        Some(d) => d.replace('\\', "/"),
        None => format!("{}/state", std::path::Path::new(path).parent().map(|p| p.to_string_lossy().replace('\\', "/")).filter(|p| !p.is_empty()).unwrap_or_else(|| ".".into())),
    }
}

fn pause(s: &Scope, reason: &str, force: bool, at: u64) -> Result<String, String> {
    let c = stop_ctx(&s.conf.path(Needs::Changes), s.state_dir.as_deref())?;
    if let Some(n) = &c.said {
        eprintln!("queue: {n}");
    }
    if !force {
        if let Some(owners) = &c.owners {
            served_check(owners, &merge_queue::open_queues(&c.dir), s.repo.as_deref(), s.base.as_deref())?;
        }
    }
    store::pause(&c.dir, s.repo.as_deref(), s.base.as_deref(), reason, at)
}

fn resume(s: &Scope, at: u64) -> Result<String, String> {
    let c = stop_ctx(&s.conf.path(Needs::Changes), s.state_dir.as_deref())?;
    if let Some(n) = &c.said {
        eprintln!("queue: {n}");
    }
    store::resume(&c.dir, s.repo.as_deref(), s.base.as_deref(), at)
}

fn reset(s: &Show, why: Option<&str>, state_dir: Option<&str>, at: u64) -> Result<String, String> {
    let c = stop_ctx(&s.conf.path(Needs::Changes), state_dir)?;
    if let Some(n) = &c.said {
        eprintln!("queue: {n}");
    }
    let who = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "an unknown user".into());
    store::reset(&c.dir, at, &who, why)
}

/// A line for the overview when the queue loop runs with other `[queue]` settings than the file
/// says now (a file edited a moment ago is not a difference yet): the overview of a command reads
/// the file, what the queue does is what its loop took.
fn running_note(conf_path: &str, dir: &str, set: &queue_settings::Settings) -> Option<String> {
    let status: Value = serde_json::from_str(&std::fs::read_to_string(format!("{dir}/status.json")).ok()?).ok()?;
    let edited_ago = std::fs::metadata(conf_path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs());
    super::doctor::queue_config_line(&merge_queue::settings_signature(set), Some(&status), None, set.poll_secs, edited_ago).map(|(_, what, _)| what)
}

fn with_running_note(mut o: Overview, conf_path: &str, dir: &str, set: &queue_settings::Settings) -> Overview {
    if let Some(n) = running_note(conf_path, dir, set) {
        o.notice = Some(match o.notice.take() {
            Some(old) => format!("{old}; {n}"),
            None => n,
        });
    }
    o
}

fn show(s: &Show, at: u64) -> Result<String, String> {
    let path = s.conf.path(Needs::Reads);
    let c = dir_of(&path)?;
    let o = with_running_note(store::overview(&c.set, &c.dir, at)?, &path, &c.dir, &c.set);
    Ok(if s.json { serde_json::to_string_pretty(&o).unwrap_or_default() } else { render(&o) })
}

fn zones() -> i32 {
    println!("{}", merge_queue::schedule::zone_names().join("\n"));
    println!("\nThe names are those of the IANA database, written in any case. A fixed offset is a zone too: `+05:30`, `-0800` or `UTC+8` (it does not change with the season).");
    0
}

/// What is in force, in words: a pause, the freezes (those in force first), the schedules and the
/// latest changes. One line per thing; a person who finds nothing is told so.
pub fn render(o: &Overview) -> String {
    let mut out: Vec<String> = Vec::new();
    if let Some(n) = &o.notice {
        out.push(format!("NOTICE {n}"));
    }
    for p in &o.pauses {
        out.push(format!("PAUSED {} since {}: {}", p.scope, p.since, p.reason));
    }
    let rank = |f: &&store::FreezeView| match f.state {
        "in force" => 0,
        "waiting" => 1,
        _ => 2,
    };
    let mut freezes: Vec<&store::FreezeView> = o.freezes.iter().collect();
    freezes.sort_by_key(|f| rank(&f));
    for f in freezes {
        let when = match (&f.starts, &f.ends) {
            (Some(s), Some(e)) => format!("{s} to {e}"),
            (Some(s), None) => format!("from {s}, until deleted"),
            (None, Some(e)) => format!("until {e}"),
            (None, None) => "until deleted".into(),
        };
        let state = match f.state {
            "in force" => "IN FORCE",
            other => other,
        };
        let mut line = format!("freeze {} [{}] {state}: {} ({when})", f.id, f.from, f.reason);
        if !f.scope.is_empty() {
            line.push_str(&format!(" holds back [{}]", f.scope.join("; ")));
        }
        if !f.except.is_empty() {
            line.push_str(&format!("; lets through [{}]", f.except.join("; ")));
        }
        if !f.repos.is_empty() {
            line.push_str(&format!("; in: {}", f.repos.join(", ")));
        }
        out.push(line);
    }
    for s in &o.schedules {
        let mut line = format!("schedule {}: merges only in its window [{}]", s.name, s.window.join("; "));
        if !s.governs.is_empty() {
            line.push_str(&format!("; for pull requests [{}]", s.governs.join("; ")));
        }
        if !s.repos.is_empty() {
            line.push_str(&format!("; in: {}", s.repos.join(", ")));
        }
        out.push(line);
    }
    if o.pauses.is_empty() && o.freezes.is_empty() && o.schedules.is_empty() {
        out.push("nothing is paused, frozen or on a merge schedule".into());
    }
    if !o.history.is_empty() {
        out.push("latest changes:".into());
        out.extend(o.history.iter().take(10).map(|h| format!("  {h}")));
    }
    if !o.freezes.is_empty() {
        out.push(store::FREEZE_CAUTION.to_string());
    }
    out.join("\n")
}

/// The part of status.json the overview reads: what is in force, or why that cannot be read.
/// `set` is what the queue runs with, not what the file says now.
pub(super) fn summary(set: &queue_settings::Settings, dir: &str, at: u64) -> Value {
    match store::overview(set, dir, at) {
        Ok(o) => json!({"pauses": o.pauses, "freezes": o.freezes.iter().filter(|f| f.active).collect::<Vec<_>>(), "schedules": o.schedules.len(), "notice": o.notice}),
        Err(e) => json!({"error": e}),
    }
}

/// The doctor's lines for what stops the queue: (level, what, fix). A file or a config entry that
/// cannot be read stops the queue, so it is a FAIL; a pause in force is a WARN (it is easy to
/// forget), so is a freeze that has no end and a file that had to be restored from its copy; a
/// freeze with an end and the merge schedules are said and fine.
pub(super) fn doctor_lines(set: &queue_settings::Settings, dir: &str, at: u64) -> Vec<(&'static str, String, String)> {
    let o = match store::overview(set, dir, at) {
        Ok(o) => o,
        Err(e) => return vec![("FAIL", format!("merge queue: nothing is tested or merged, its pauses and freezes cannot be read: {e}"), "`ci-pool config validate` names a mistake in [[queue.freeze]] or [[queue.schedule]]; for a damaged holds.json whose copy is damaged too, `ci-pool queue holds --reset` starts again from nothing".to_string())],
    };
    let mut out: Vec<(&'static str, String, String)> = Vec::new();
    if let Some(n) = &o.notice {
        out.push(("WARN", format!("merge queue: {n}"), format!("the queue goes on with the copy kept at the last save; look at `ci-pool queue holds`, and at {} (the damaged file, removed after a day)", store::unread_path(dir))));
    }
    out.extend(o.pauses.iter().map(|p| ("WARN", format!("merge queue is paused ({}) since {}: {}", p.scope, p.since, p.reason), "`ci-pool queue resume` when it should go on".to_string())));
    for f in o.freezes.iter().filter(|f| f.active) {
        match &f.ends {
            Some(e) => out.push(("PASS", format!("merge queue: freeze {} in force ({}, until {e}): testing goes on, merging waits", f.id, f.reason), String::new())),
            None => out.push((
                "WARN",
                format!("merge queue: freeze {} ({}) has no end: it holds back merging until someone deletes it", f.id, f.reason),
                if f.from == "config" { "give it an `ends` in the config, or remove the entry when it is no longer needed".to_string() } else { format!("`ci-pool queue freeze update {} --end ...`, or `ci-pool queue freeze delete {} --reason ...` when it is no longer needed", f.id, f.id) },
            )),
        }
    }
    if o.pauses.is_empty() && o.freezes.iter().all(|f| !f.active) {
        out.push(("PASS", format!("merge queue: nothing is paused or frozen{}", if o.schedules.is_empty() { String::new() } else { format!("; {} merge schedule(s)", o.schedules.len()) }), String::new()));
    }
    out
}

/// The MCP tool: the same as `ci-pool queue holds --json`.
pub fn queue_holds(path: &str) -> Result<Overview, String> {
    let c = dir_of(path)?;
    Ok(with_running_note(store::overview(&c.set, &c.dir, crate::util::now())?, path, &c.dir, &c.set))
}

#[cfg(test)]
mod tests {
    use super::*;
    use merge_queue::holds::{FreezeView, PauseView, ScheduleView};

    fn freeze(id: &str, from: &'static str, state: &'static str) -> FreezeView {
        FreezeView { id: id.into(), from, reason: "release".into(), starts: Some("2026-12-24T17:00:00Z".into()), ends: Some("2026-12-25T05:00:00Z".into()), timezone: "Europe/Paris".into(), state, active: state == "in force", repos: vec![], scope: vec!["labels: release".into()], except: vec!["labels: hotfix".into(), "authors: bob".into()] }
    }

    #[test]
    fn nothing_in_force_is_said_so() {
        let o = Overview { pauses: vec![], freezes: vec![], schedules: vec![], history: vec![], notice: None };
        assert_eq!(render(&o), "nothing is paused, frozen or on a merge schedule");
    }

    #[test]
    fn what_is_in_force_comes_first_and_every_kind_has_its_line() {
        let o = Overview {
            pauses: vec![PauseView { scope: "o/r".into(), reason: "CI incident".into(), since: "2026-12-15T10:00:00Z".into() }],
            freezes: vec![freeze("f0", "command", "ended"), freeze("f1", "command", "waiting"), freeze("config-1", "config", "in force")],
            schedules: vec![ScheduleView { name: "deps".into(), repos: vec![], governs: vec!["authors: dependabot[bot]".into()], window: vec!["days: Mon-Fri".into(), "hours: 09:00-17:00".into()] }],
            history: vec!["2026-12-15T10:00:00Z paused o/r: CI incident".into()],
            notice: Some("holds.json cannot be read".into()),
        };
        let text = render(&o);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "NOTICE holds.json cannot be read");
        assert_eq!(lines[1], "PAUSED o/r since 2026-12-15T10:00:00Z: CI incident");
        assert_eq!(lines[2], "freeze config-1 [config] IN FORCE: release (2026-12-24T17:00:00Z to 2026-12-25T05:00:00Z) holds back [labels: release]; lets through [labels: hotfix; authors: bob]");
        assert!(lines[3].starts_with("freeze f1 [command] waiting: release"));
        assert!(lines[4].starts_with("freeze f0 [command] ended: release"), "an ended freeze is never shown as one that waits: {}", lines[4]);
        assert_eq!(lines[5], "schedule deps: merges only in its window [days: Mon-Fri; hours: 09:00-17:00]; for pull requests [authors: dependabot[bot]]");
        assert_eq!(lines[6..8], ["latest changes:", "  2026-12-15T10:00:00Z paused o/r: CI incident"]);
        assert!(text.ends_with(store::FREEZE_CAUTION), "a freeze says what it cannot stop");
    }

    fn cfg_in(dir: &str, extra: &str) -> Config {
        let text = crate::config::SAMPLE.replace("[env]", &format!("[queue]\nenabled = true\n{extra}\n[env]"));
        let mut c = crate::config::parse(&text).unwrap();
        c.state_dir = dir.to_string();
        c
    }

    #[test]
    fn the_doctor_fails_a_queue_it_cannot_read_warns_of_a_pause_and_passes_a_freeze() {
        let d = std::env::temp_dir().join(format!("cp-holds-doctor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.to_string_lossy().replace('\\', "/");
        let c = cfg_in(&dir, "[[queue.freeze]]\nreason = \"audit\"\nends = \"2099-01-01\"\n");
        let q = format!("{dir}/queue");
        let at = crate::util::now();
        let l = doctor_lines(&c.queue, &q, at);
        assert_eq!((l[0].0, l[0].1.as_str()), ("PASS", "merge queue: freeze config-1 in force (audit, until 2099-01-01T00:00:00Z): testing goes on, merging waits"));
        store::pause(&q, Some("o/r"), None, "CI incident", at).unwrap();
        let l = doctor_lines(&c.queue, &q, at);
        assert_eq!(l[0].0, "WARN");
        assert!(l[0].1.contains("paused (o/r)") && l[0].2.contains("queue resume"), "{l:?}");
        // A file that cannot be read is replaced by the copy kept at the last save, and the doctor says so.
        std::fs::write(format!("{q}/holds.json"), "{ no").unwrap();
        let l = doctor_lines(&c.queue, &q, at);
        assert!(l[0].0 == "WARN" && l[0].1.contains("cannot be understood") && l[0].2.contains("holds.json.unread"), "{l:?}");
        assert!(l.iter().any(|x| x.1.contains("paused (o/r)")), "the pause of the copy is still in force: {l:?}");
        // Neither readable: the queue cannot tell what is in force, and stops.
        std::fs::write(store::prev_path(&q), "").unwrap();
        let l = doctor_lines(&c.queue, &q, at);
        assert!(l.len() == 1 && l[0].0 == "FAIL" && l[0].1.contains("nothing is tested or merged") && l[0].2.contains("config validate") && l[0].2.contains("--reset"), "{l:?}");
        let _ = std::fs::remove_dir_all(&d);
        let none = doctor_lines(&cfg_in(&dir, "").queue, &q, at);
        assert_eq!((none[0].0, none[0].1.as_str()), ("PASS", "merge queue: nothing is paused or frozen"));
    }

    #[test]
    fn a_freeze_with_no_end_is_a_warning_like_a_pause_and_one_with_an_end_is_fine() {
        let d = std::env::temp_dir().join(format!("cp-holds-noend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.to_string_lossy().replace('\\', "/");
        let at = crate::util::now();
        let q = format!("{dir}/queue");
        let open = doctor_lines(&cfg_in(&dir, "[[queue.freeze]]\nreason = \"audit\"\n").queue, &q, at);
        assert_eq!(open[0].0, "WARN", "{open:?}");
        assert!(open[0].1.contains("no end") && open[0].2.contains("config"), "{open:?}");
        let ended = doctor_lines(&cfg_in(&dir, &format!("[[queue.freeze]]\nreason = \"audit\"\nends = \"{}\"\n", crate::util::fmt_iso(at + 3600))).queue, &q, at);
        assert_eq!(ended[0].0, "PASS", "{ended:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_pause_on_a_repository_or_branch_the_queue_does_not_serve_is_refused_with_what_it_serves() {
        let owners = vec!["acme".to_string()];
        let open = vec![("acme/web".to_string(), "main".to_string()), ("acme/web".to_string(), "release/1".to_string())];
        assert!(served_check(&owners, &open, None, None).is_ok(), "no repository: every one");
        assert!(served_check(&owners, &open, Some("ACME/api"), None).is_ok(), "an owner it serves, whatever the case");
        assert!(served_check(&owners, &open, Some("acme/web"), Some("main")).is_ok());
        let e = served_check(&owners, &open, Some("acne/web"), None).unwrap_err();
        assert!(e.contains("`acne/web` is not a repository this queue serves") && e.contains("the repositories of acme") && e.contains("acme/web (main), acme/web (release/1)") && e.contains("--force"), "{e}");
        let e = served_check(&owners, &open, Some("acme/web"), Some("mian")).unwrap_err();
        assert!(e.contains("`main`, `release/1`") && e.contains("none on `mian`") && e.contains("--force"), "{e}");
        assert!(served_check(&owners, &[], Some("acme/api"), Some("anything")).is_ok(), "a branch of a repository with no queue open is not known to be wrong");
        assert!(served_check(&[], &[], Some("o/r"), None).unwrap_err().contains("no account"));
    }

    #[test]
    fn the_overview_of_a_command_says_when_the_queue_runs_with_other_settings_than_the_file() {
        let d = std::env::temp_dir().join(format!("cp-holds-running-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let dir = d.to_string_lossy().replace('\\', "/");
        let conf = format!("{dir}/ci-pool.toml");
        std::fs::write(&conf, "x").unwrap();
        let set = cfg_in(&dir, "").queue;
        let o = |notice: Option<&str>| Overview { pauses: vec![], freezes: vec![], schedules: vec![], history: vec![], notice: notice.map(String::from) };
        // No status file yet: nothing to compare with.
        assert_eq!(with_running_note(o(None), &conf, &dir, &set).notice, None);
        std::fs::write(format!("{dir}/status.json"), r#"{"config": {"signature": "not-this-one", "freezes": 2, "schedules": 0}}"#).unwrap();
        // The file was just written: the supervisor has not handed it over yet, so it is not a difference.
        assert_eq!(with_running_note(o(None), &conf, &dir, &set).notice, None);
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        std::fs::File::options().write(true).open(&conf).unwrap().set_modified(old).unwrap();
        let n = with_running_note(o(Some("holds.json restored")), &conf, &dir, &set).notice.unwrap();
        assert!(n.starts_with("holds.json restored; merge queue runs with a [queue] config that differs from the file (2 freeze(s)"), "{n}");
        std::fs::write(format!("{dir}/status.json"), format!(r#"{{"config": {{"signature": "{}"}}}}"#, merge_queue::settings_signature(&set))).unwrap();
        assert_eq!(with_running_note(o(None), &conf, &dir, &set).notice, None, "the same settings: nothing to say");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A pool directory with a config of its own (its state in the directory: the sample's
    /// relative `state_dir` would put it in the working directory) and a queue directory the queue
    /// has run in.
    fn pool_dir(name: &str, queue: &str) -> (String, String, String) {
        let d = std::env::temp_dir().join(format!("cp-stop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.to_string_lossy().replace('\\', "/");
        std::fs::create_dir_all(format!("{dir}/state/queue")).unwrap();
        let path = format!("{dir}/ci-pool.toml");
        let text = crate::config::SAMPLE.replace("state_dir = \"state\"", &format!("state_dir = \"{dir}/state\"")).replace("[env]", &format!("[queue]\nenabled = true\n{queue}\n[env]"));
        assert!(text.contains(&format!("{dir}/state")), "the config keeps its state in the directory of the test");
        std::fs::write(&path, text).unwrap();
        (dir.clone(), path, format!("{dir}/state/queue"))
    }

    fn scope(path: &str, repo: Option<&str>) -> Scope {
        Scope { repo: repo.map(str::to_string), base: None, state_dir: None, conf: crate::cli::Conf { config: Some(path.to_string()) } }
    }

    /// What the queue loop leaves in its directory: the file it runs with and the accounts it serves.
    fn record(q: &str, config: &str, owners: &[&str]) {
        let rec = merge_queue::keep::LastGood { at: 1797235200, owners: owners.iter().map(|o| o.to_string()).collect(), signature: "x".into(), config: merge_queue::keep::absolute(config) };
        std::fs::write(merge_queue::keep::path_of_last_good(q), serde_json::to_string(&rec).unwrap()).unwrap();
    }

    #[test]
    fn a_pause_works_with_a_mistake_in_the_config_when_the_queue_says_it_runs_with_that_file_and_says_so() {
        let (d, path, q) = pool_dir("badfreeze", "[[queue.freeze]]\nreason = \"x\"\nstarts = \"whenever\"\n");
        assert!(load_cfg(&path).is_err(), "the config is wrong in what it says about a freeze");
        // The queue ran with this file (the sample serves the account `o`) and left its record.
        record(&q, &path, &["o"]);
        let c = stop_ctx(&path, None).unwrap();
        assert_eq!((c.dir.as_str(), c.owners.clone()), (q.as_str(), Some(vec!["o".to_string()])));
        assert!(c.said.as_deref().unwrap().contains("cannot be used") && c.said.as_deref().unwrap().contains("whenever") && c.said.as_deref().unwrap().contains("names this file"), "{:?}", c.said);
        assert!(pause(&scope(&path, None), "CI incident", false, crate::util::now()).is_ok());
        assert_eq!(store::read(&q).unwrap().pauses.len(), 1);
        // A repository of an account the queue does not serve is refused as with a good config.
        assert!(pause(&scope(&path, Some("other/repo")), "x", false, crate::util::now()).unwrap_err().contains("not a repository this queue serves"));
        assert!(resume(&scope(&path, None), crate::util::now()).is_ok());
        assert!(store::read(&q).unwrap().pauses.is_empty());
        // A good config says nothing of itself.
        std::fs::write(&path, crate::config::SAMPLE.replace("state_dir = \"state\"", &format!("state_dir = \"{d}/state\""))).unwrap();
        assert!(stop_ctx(&path, None).unwrap().said.is_none());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_config_that_cannot_be_used_does_not_give_the_queue_s_directory_without_the_queue_saying_it_is_its_own() {
        let (d, path, q) = pool_dir("noguess", "[[queue.freeze]]\nreason = \"x\"\nstarts = \"whenever\"\n");
        let refused = |why: &str| {
            let e = stop_ctx(&path, None).err().unwrap_or_else(|| panic!("it guessed ({why})"));
            assert!(e.contains("cannot be used") && e.contains("without guessing") && e.contains("--state-dir DIR"), "{why}: {e}");
            assert!(pause(&scope(&path, None), "CI incident", false, crate::util::now()).is_err() && store::read(&q).unwrap().pauses.is_empty(), "{why}: nothing was paused");
            e
        };
        // The directory is where the file says and a queue has run in it, but it left no record.
        let e = refused("no record");
        assert!(e.contains("holds no record") && e.contains("whenever"), "the error of the config is said too: {e}");
        // A record of a queue that runs with another file (another pool's, or a copy of this one).
        record(&q, &format!("{d}/elsewhere/ci-pool.toml"), &["o"]);
        let e = refused("another file");
        assert!(e.contains("runs with") && e.contains("elsewhere") && e.contains("not with this file"), "{e}");
        // The same file but other accounts than the file names now.
        record(&q, &path, &["acme"]);
        let e = refused("other accounts");
        assert!(e.contains("names the accounts o") && e.contains("serves acme"), "{e}");
        // A record from before the file was named in it.
        std::fs::write(merge_queue::keep::path_of_last_good(&q), r#"{"at":1797235200,"owners":["o"],"signature":"x"}"#).unwrap();
        assert!(refused("an older record").contains("did not name"));
        // A file that is not even TOML: its accounts cannot be read, so they cannot be compared.
        std::fs::write(&path, format!("this is not toml = = =\nstate_dir = '{d}/state'\n")).unwrap();
        record(&q, &path, &["o"]);
        assert!(refused("not toml").contains("cannot be read from it"));
        // A file that is gone, and no queue where it would say.
        std::fs::remove_file(&path).unwrap();
        assert!(refused("no file").contains("cannot be read"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_state_directory_named_by_hand_is_used_without_reading_the_config() {
        let (d, path, q) = pool_dir("named", "");
        std::fs::write(&path, "this is not toml = = =\n").unwrap();
        let state = format!("{d}/state");
        let named = |dir: &str| Scope { repo: None, base: None, state_dir: Some(dir.to_string()), conf: crate::cli::Conf { config: Some(path.clone()) } };
        assert!(pause(&named(&state), "CI incident", false, crate::util::now()).is_ok(), "the config is broken and the directory is named");
        assert_eq!(store::read(&q).unwrap().pauses[0].reason, "CI incident");
        assert!(stop_ctx(&path, Some(&state)).unwrap().said.unwrap().contains("you named"));
        // Said as the shell leaves it, with a trailing slash or backslashes: it is the same directory.
        assert_eq!(stop_ctx(&path, Some(&format!("{state}/"))).unwrap().dir, q);
        assert!(resume(&named(&state), crate::util::now()).is_ok());
        assert!(store::read(&q).unwrap().pauses.is_empty());
        let show = Show { conf: crate::cli::Conf { config: Some(path.clone()) }, json: false };
        // A file nobody can read is what a reset is for, and it needs no reason; naming where it is is enough.
        std::fs::write(store::path(&q), "{ no").unwrap();
        std::fs::write(store::prev_path(&q), "").unwrap();
        assert!(reset(&show, None, Some(&state), crate::util::now()).is_ok(), "an unreadable file can be reset by naming where it is");
        assert!(store::read(&q).unwrap().pauses.is_empty());
        // A directory with no queue in it is refused, and nothing is made there.
        let e = stop_ctx(&path, Some(&format!("{d}/nowhere"))).err().unwrap();
        assert!(e.contains("does not exist") && e.contains("`queue` under it"), "{e}");
        assert!(!std::path::Path::new(&format!("{d}/nowhere")).exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nothing_is_made_up_when_there_is_no_queue_where_the_config_says() {
        let (d, path, _) = pool_dir("nothere", "");
        std::fs::write(&path, "not toml = =\n").unwrap();
        std::fs::remove_dir_all(format!("{d}/state")).unwrap();
        let e = stop_ctx(&path, None).err().unwrap();
        assert!(e.contains("not toml") || e.contains("TOML") || e.contains("expected") || e.contains("key"), "the error of the config is said: {e}");
        assert!(e.contains("no queue has run in") && e.contains("--state-dir DIR"), "{e}");
        assert!(!std::path::Path::new(&format!("{d}/state")).exists(), "nothing was made");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_reset_of_a_file_that_can_be_read_asks_for_a_reason_and_says_who() {
        let (d, path, q) = pool_dir("reset", "");
        store::pause(&q, None, None, "CI incident", crate::util::now()).unwrap();
        let show = Show { conf: crate::cli::Conf { config: Some(path.clone()) }, json: false };
        assert!(reset(&show, None, None, crate::util::now()).unwrap_err().contains("needs a reason"));
        assert!(reset(&show, Some("old file"), None, crate::util::now()).unwrap().contains("dropped by"));
        let (evs, _) = merge_queue::events::read_dir(&q);
        assert!(matches!(&evs[0].kind, merge_queue::events::Kind::HoldsReset { why, .. } if why == "old file"), "{evs:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
