//! Where CI time goes, found by the pool itself. Step timings come from GitHub's job records, so
//! a repository needs to do nothing. Two kinds of finding: waste the pool recognises (and knows
//! the fix for), and plain numbers for what it does not recognise — a step that dominates a job,
//! or a job that got slower than its own past — so a new kind of problem still shows up.
use serde_json::Value;
use std::collections::BTreeMap;

use crate::util::parse_iso;

pub const MARKER: &str = "<!-- ci-pool-health -->";
pub const TITLE: &str = "CI 体检（ci-pool 自动维护）";

#[derive(Clone, Debug, PartialEq)]
pub struct StepT {
    pub name: String,
    pub secs: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JobT {
    pub repo: String,
    pub workflow: String,
    pub job: String,
    pub secs: u64,
    pub queue_secs: u64,
    pub ended: u64,
    pub steps: Vec<StepT>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Finding {
    /// Stable across reports: a comment is posted only when a new key appears.
    pub key: String,
    pub repo: String,
    pub group: String,
    pub what: String,
    /// Seconds per job this costs.
    pub secs: u64,
    pub weekly_min: u64,
    pub fix: String,
    /// How many other jobs of the repository share this finding.
    pub also: usize,
}

/// The jobs of one workflow run, from `GET /repos/{r}/actions/runs/{id}/jobs`.
pub fn parse_jobs(repo: &str, v: &Value) -> Vec<JobT> {
    let t = |x: &Value| x.as_str().and_then(parse_iso);
    let mut out = Vec::new();
    for j in v["jobs"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        if !matches!(j["conclusion"].as_str(), Some("success" | "failure")) {
            continue;
        }
        let (Some(start), Some(end)) = (t(&j["started_at"]), t(&j["completed_at"])) else { continue };
        if end <= start {
            continue;
        }
        let steps = j["steps"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|s| {
                let (a, b) = (t(&s["started_at"])?, t(&s["completed_at"])?);
                Some(StepT { name: s["name"].as_str()?.to_string(), secs: b.saturating_sub(a) })
            })
            .collect();
        out.push(JobT {
            repo: repo.to_string(),
            workflow: j["workflow_name"].as_str().unwrap_or("").to_string(),
            job: j["name"].as_str().unwrap_or("").to_string(),
            secs: end - start,
            queue_secs: t(&j["created_at"]).map(|c| start.saturating_sub(c)).unwrap_or(0),
            ended: end,
            steps,
        });
    }
    out
}

fn median(v: &mut [u64]) -> u64 {
    if v.is_empty() {
        return 0;
    }
    v.sort_unstable();
    v[v.len() / 2]
}

/// "Post Install uv" and "Run Install uv" are the same piece of work as "Install uv".
fn base_name(step: &str) -> &str {
    step.strip_prefix("Post ").or_else(|| step.strip_prefix("Run ")).unwrap_or(step)
}

struct Known {
    kind: &'static str,
    min_secs: u64,
    hit: fn(&str) -> bool,
    what: &'static str,
    fix: &'static str,
}

const KNOWN: &[Known] = &[
    Known {
        kind: "setup",
        min_secs: 20,
        hit: |n| {
            ["cache", "setup-", "set up ", "setup ", "install uv", "install pnpm", "install bun", "install node", "install python", "install rust", "toolchain"].iter().any(|k| n.contains(k)) && n != "set up job"
        },
        what: "安装工具或恢复缓存",
        fix: "本机已有共享缓存和工具目录，这一步不该花这么久：多半在从 GitHub 下载再解压远程缓存。关掉该步骤的远程缓存（例如 setup-uv 的 enable-cache: false）。",
    },
    Known {
        kind: "deps",
        min_secs: 30,
        hit: |n| ["pnpm install", "pnpm i ", "npm ci", "npm install", "yarn install", "bun install", "uv sync", "uv pip install", "pip install", "poetry install"].iter().any(|k| n.contains(k)),
        what: "安装依赖",
        fix: "包已在本机共享仓库里，安装应是秒级的克隆。超过半分钟说明在重新下载或逐个拷贝：确认没有覆盖缓存目录、没有每次删掉锁文件；工具侧会让安装走克隆。",
    },
    Known {
        kind: "checkout",
        min_secs: 10,
        hit: |n| n.contains("checkout"),
        what: "检出代码",
        fix: "每次都在整份拉取。工具侧修：每个仓库预置一份公共 git 数据（待做）；仓库侧：检查 fetch-depth 是否为 0、是否拉了 LFS 或子模块。",
    },
    Known {
        kind: "setup-job",
        min_secs: 10,
        hit: |n| n == "set up job",
        what: "任务准备（下载 action）",
        fix: "每个任务都在重新下载 action。工具侧修：action 共用一份本机缓存（待做）。",
    },
    Known {
        kind: "browsers",
        min_secs: 15,
        hit: |n| n.contains("playwright") && n.contains("install"),
        what: "安装浏览器",
        fix: "浏览器已在共享目录里，不该重装：去掉 --with-deps，或确认没有覆盖 PLAYWRIGHT_BROWSERS_PATH。",
    },
    Known {
        kind: "audit",
        min_secs: 20,
        hit: |n| n.contains("audit"),
        what: "依赖审计",
        fix: "锁文件没变时结果不会变：只在锁文件改动时跑，或挪到定时任务。",
    },
];

fn weekly(per_job_secs: u64, jobs: usize, span_secs: u64) -> u64 {
    let days = (span_secs as f64 / 86400.0).max(1.0);
    (per_job_secs as f64 * jobs as f64 / days * 7.0 / 60.0).round() as u64
}

/// Findings for all jobs, most expensive per week first.
pub fn analyse(jobs: &[JobT]) -> Vec<Finding> {
    let mut groups: BTreeMap<(String, String), Vec<&JobT>> = BTreeMap::new();
    for j in jobs {
        groups.entry((j.repo.clone(), format!("{} / {}", j.workflow, j.job))).or_default().push(j);
    }
    let mut out = Vec::new();
    for ((repo, group), mut js) in groups {
        if js.len() < 3 {
            continue;
        }
        js.sort_by_key(|j| j.ended);
        let span = js[js.len() - 1].ended - js[0].ended;
        let job_med = median(&mut js.iter().map(|j| j.secs).collect::<Vec<_>>());
        let mut per_step: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
        for j in &js {
            let mut sum: BTreeMap<&str, u64> = BTreeMap::new();
            for s in &j.steps {
                *sum.entry(base_name(&s.name)).or_default() += s.secs;
            }
            for (k, v) in sum {
                per_step.entry(k).or_default().push(v);
            }
        }
        let mut add = |kind: &str, step: &str, what: String, secs: u64, fix: &str| {
            out.push(Finding {
                key: format!("{repo}|{group}|{kind}|{step}"),
                repo: repo.clone(),
                group: group.clone(),
                what,
                secs,
                weekly_min: weekly(secs, js.len(), span),
                fix: fix.to_string(),
                also: 0,
            });
        };
        for (step, mut secs) in per_step {
            // A step only some jobs have (a matrix leg, a conditional) is judged on those.
            if secs.len() * 2 < js.len() {
                continue;
            }
            let med = median(&mut secs);
            let lower = step.to_lowercase();
            if let Some(k) = KNOWN.iter().find(|k| (k.hit)(&lower)) {
                if med >= k.min_secs {
                    add(k.kind, step, format!("{}「{step}」", k.what), med, k.fix);
                }
            } else if med >= 60 && med * 4 >= job_med {
                let share = med * 100 / job_med.max(1);
                add("largest", step, format!("最大的一步「{step}」占整个任务 {share}%"), med, "工具不认得这一步在做什么。看它是否每次都在重做输入没变的事（构建、下载、全量测试），能否只在相关文件改动时跑。");
            }
        }
        let queue = median(&mut js.iter().map(|j| j.queue_secs).collect::<Vec<_>>());
        if queue >= 120 {
            add("queue", "", "排队等 runner".into(), queue, "任务在等空位：看 ci-pool status 里是并发上限还是内存预算卡住。");
        }
        if js.len() >= 10 {
            let (old, new) = js.split_at(js.len() - 5);
            let (a, b) = (median(&mut old.iter().map(|j| j.secs).collect::<Vec<_>>()), median(&mut new.iter().map(|j| j.secs).collect::<Vec<_>>()));
            if b * 10 > a * 13 && b >= a + 30 {
                add("slower", "", format!("最近 5 次比之前慢：{a} 秒 → {b} 秒"), b - a, "对比变慢前后的提交和各步骤耗时，找出是哪一步变长。");
            }
        }
    }
    // The legs of a matrix and the jobs of one workflow usually share a problem: one row for it.
    let mut merged: Vec<Finding> = Vec::new();
    for f in out {
        let tail = f.key.splitn(3, '|').nth(2).unwrap_or("").to_string();
        match merged.iter_mut().find(|m| m.repo == f.repo && m.key.splitn(3, '|').nth(2) == Some(tail.as_str()) && !tail.starts_with("slower|")) {
            Some(m) => {
                m.weekly_min += f.weekly_min;
                m.secs = m.secs.max(f.secs);
                m.also += 1;
            }
            None => merged.push(f),
        }
    }
    let mut out = merged;
    for f in out.iter_mut().filter(|f| f.also > 0) {
        f.key = format!("{}|*|{}", f.repo, f.key.splitn(3, '|').nth(2).unwrap_or(""));
        f.group = format!("{} 等 {} 个任务", f.group, f.also + 1);
    }
    out.sort_by(|a, b| b.weekly_min.cmp(&a.weekly_min).then(b.secs.cmp(&a.secs)).then(a.key.cmp(&b.key)));
    out
}

fn mins(secs: u64) -> String {
    if secs >= 90 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{secs} 秒")
    }
}

/// Something the pool cannot put right by itself.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Need {
    /// Stable while the problem lasts: the line is announced once and reported gone once.
    pub key: String,
    pub what: String,
    pub fix: String,
}

/// How many passes in a row that could not read what pauses a queue make it worth a person's time.
const UNREAD_PASSES: u64 = 3;

/// How many failed starts in a row make a blocked job worth a person's time.
const NEED_STRIKES: u64 = 3;

/// The fix for a refused organisation runner registration: the token has to carry the scope, and
/// which token is used depends on whether `GH_TOKEN` is set (`gh_token_set`, read once by the caller
/// with `gh_token_in_env`): that variable wins over the login of the `gh` program. Pure.
pub fn admin_org_fix(gh_token_set: bool) -> &'static str {
    if gh_token_set {
        "the token in GH_TOKEN lacks the right to register runners for an organisation: give it admin:org (or replace it with one that has it) and restart the service"
    } else {
        "run: gh auth refresh -s admin:org (the token lacks the right to register runners for an organisation)"
    }
}

/// Whether `GH_TOKEN` is set to something, so that it is the token the pool uses.
pub fn gh_token_in_env() -> bool {
    std::env::var("GH_TOKEN").map(|t| !t.trim().is_empty()).unwrap_or(false)
}

/// One thing the supervisor could not read, as the overview and the health issue show it.
#[derive(Debug, PartialEq, Eq)]
pub struct ReadIssue {
    /// Where the supervisor looked (`<scope>/<name>`), one entry per failing place; several for one organisation.
    pub keys: Vec<String>,
    /// The organisation whose runner registration was refused, when that is the failure.
    pub org: Option<String>,
    pub msg: String,
}

impl ReadIssue {
    /// What to type: the scope fix for a refused organisation, `gh auth status` otherwise.
    pub fn fix(&self, gh_token_set: bool) -> &'static str {
        if self.org.is_some() { admin_org_fix(gh_token_set) } else { "gh auth status" }
    }
}

/// The failed reads of a status (`errors`: place to message), with every place of one organisation
/// whose registration was refused folded into one entry. Pure; order of first appearance.
pub fn read_issues<'a>(errors: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<ReadIssue> {
    let mut out: Vec<ReadIssue> = Vec::new();
    for (k, msg) in errors {
        match refused_org_registration(msg) {
            Some(org) => match out.iter_mut().find(|i| i.org.as_deref() == Some(org)) {
                Some(i) => i.keys.push(k.to_string()),
                None => out.push(ReadIssue { keys: vec![k.to_string()], org: Some(org.to_string()), msg: msg.to_string() }),
            },
            None => out.push(ReadIssue { keys: vec![k.to_string()], org: None, msg: msg.to_string() }),
        }
    }
    out
}

/// The organisation whose runner registration a read failure says was refused with 403 (the token
/// lacks the right to administer it): the text is `POST <path>: 403 ...` with the path
/// `orgs/<org>/actions/runners/registration-token`. Pure.
pub fn refused_org_registration(err: &str) -> Option<&str> {
    let (path, rest) = err.strip_prefix("POST /")?.split_once(": ")?;
    let seg: Vec<&str> = path.split('/').collect();
    let ok = matches!(seg.as_slice(), ["orgs", org, "actions", "runners", "registration-token"] if !org.is_empty()) && rest.starts_with("403");
    if ok { Some(seg[1]) } else { None }
}

fn read_issues_of(status: &Value) -> Vec<ReadIssue> {
    read_issues(status["errors"].as_object().into_iter().flatten().map(|(k, v)| (k.as_str(), v.as_str().unwrap_or(""))))
}

/// What needs a person, read from the supervisor's status. Everything listed here is
/// something the pool already tried, or cannot do, itself.
pub fn needs(status: &Value) -> Vec<Need> {
    needs_with(status, gh_token_in_env())
}

fn needs_with(status: &Value, gh_token_set: bool) -> Vec<Need> {
    let mut n = Vec::new();
    let mut add = |key: String, what: String, fix: &str| n.push(Need { key, what, fix: fix.to_string() });
    if status["guest_ok"].as_bool() == Some(false) && status["distro_rival"].is_object() {
        // Nothing is broken: another install serves the distro. `ci-pool setup` would not mend it.
        add("need|guest".into(), format!("另一个安装在服务这个发行版（{} / pid {}）：这一个不接发行版里的任务", status["distro_rival"]["state_dir"].as_str().unwrap_or("?"), status["distro_rival"]["pid"]), "停掉另一个安装，或让两者各用各的发行版（配置里的 `[wsl] distro`）；那个程序没了，这一个会自己接手");
    } else if status["guest_ok"].as_bool() == Some(false) {
        add("need|guest".into(), format!("发行版尚未同步：{}", status["guest_msg"].as_str().unwrap_or("")), "运行 `ci-pool doctor` 查看原因。若发行版无响应且池无法自动重启，确认其中没有任务后再运行 `wsl --terminate <distro>`");
    }
    if status["runner_outdated"].as_bool() == Some(true) {
        add("need|runner".into(), "GitHub 已拒绝当前的 runner 包，自动更新没有成功".into(), "运行 `ci-pool runner-update`；失败时看 `ci-pool doctor`");
    }
    for b in status["blocked"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let (repo, key, strikes) = (b["repo"].as_str().unwrap_or(""), b["key"].as_str().unwrap_or(""), b["strikes"].as_u64().unwrap_or(0));
        if strikes >= NEED_STRIKES {
            add(format!("need|blocked|{repo}|{key}"), format!("{repo} 的任务（{key}）连续 {strikes} 次没能启动，已暂停重试"), "运行 `ci-pool doctor`；日志在状态目录的 ci-pool.log");
        }
    }
    for i in read_issues_of(status) {
        let msg = i.msg.chars().take(160).collect::<String>();
        match &i.org {
            Some(org) => add(format!("need|read|org|{org}"), format!("组织 {org} 的 runner 注册被拒（{} 处），它的任务拿不到 runner：{msg}", i.keys.len()), if gh_token_set { "GH_TOKEN 里的令牌要有 admin:org：给它加上（或换一个有的），然后重启服务" } else { "运行 `gh auth refresh -s admin:org` 给令牌加上 admin:org" }),
            None => add(format!("need|read|{}", i.keys[0]), format!("读不到 {}：{msg}", i.keys[0]), "检查 `gh auth status` 和这个账号对它的权限"),
        }
    }
    n
}

fn size(mb: u64) -> String {
    if mb >= 100_000 { format!("{:.0} GB", mb as f64 / 1024.0) } else { format!("{mb} MB") }
}

fn since(s: u64) -> String {
    if s >= 7200 { format!("{} h", s / 3600) } else if s >= 120 { format!("{} min", s / 60) } else { format!("{s} s") }
}

mod lines;
pub use lines::vitals;

/// What `ci-pool` with no arguments prints: whether the pool runs, what it is doing, and the
/// next command for what is wrong. `status` is the supervisor's status file, if there is one.
pub fn glance(status: Option<&Value>, now: u64) -> String {
    glance_with(status, now, None)
}

/// What to type when the pool is not running. `reason` is why the launcher says the supervisor
/// does not start, if it recorded one. Pure.
pub fn start_hint(reason: Option<&str>) -> &'static str {
    match reason {
        None => "start it: ci-pool setup",
        Some(r) if r.contains("gh auth token") => "log in: gh auth login (the launcher then starts the supervisor by itself on its next try)",
        Some(_) => "see why: ci-pool doctor",
    }
}

/// `glance`, given the recorded reason the supervisor does not start (`supervisor/fatal.rs`).
pub fn glance_with(status: Option<&Value>, now: u64, start_failure: Option<&str>) -> String {
    glance_for(status, now, start_failure, gh_token_in_env())
}

fn glance_for(status: Option<&Value>, now: u64, start_failure: Option<&str>, gh_token_set: bool) -> String {
    let Some(v) = status else {
        return "ci-pool: not running here (the supervisor has written no status)\n  install or repair: ci-pool setup\n  check the whole chain: ci-pool doctor\n".into();
    };
    let age = v["ts"].as_str().and_then(parse_iso).map(|t| now.saturating_sub(t));
    let span = |s: u64| if s >= 7200 { format!("{} h", s / 3600) } else if s >= 120 { format!("{} min", s / 60) } else { format!("{s} s") };
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    let (jobs, queue) = (list("jobs"), list("queue"));
    let stale = !matches!(age, Some(a) if a <= 120);
    let issues = read_issues_of(v);
    let hint = start_hint(start_failure);
    let mut s = match age {
        Some(a) if a <= 120 => format!("ci-pool: running{}\n", if v["paused"].as_bool() == Some(true) { " (paused)" } else if v["drain"].as_bool() == Some(true) { " (finishing its jobs, taking no new ones)" } else { "" }),
        Some(a) => format!("ci-pool: NOT running: its last status is {} old\n  {hint}\n", span(a)),
        None => format!("ci-pool: NOT running: its status has no time\n  {hint}\n"),
    };
    // Nothing runs when the status is stale: what it listed is only what it said when it stopped.
    let (jobs, queue) = if stale {
        s.push_str(&format!("  when it stopped: {} running, {} waiting\n", jobs.len(), queue.len()));
        (Vec::new(), Vec::new())
    } else {
        s.push_str(&format!("  jobs: {} running, {} waiting\n", jobs.len(), queue.len()));
        for org in issues.iter().filter_map(|i| i.org.as_deref()) {
            s.push_str(&format!("  no runner for organisation {org}: its jobs are not counted above and wait until the registration works\n"));
        }
        (jobs, queue)
    };
    for j in &jobs {
        s.push_str(&format!("    {:<28} {:>6} MB  {:>7}  {}\n", j["repo"].as_str().unwrap_or("?"), j["mem_mb"].as_u64().unwrap_or(0), span(j["age"].as_u64().unwrap_or(0)), if j["busy"].as_bool() == Some(true) { "running a job" } else { "waiting for its job" }));
    }
    for q in queue.iter().take(8) {
        s.push_str(&format!("    {:<28} waits {:>7}  {}\n", q["repo"].as_str().unwrap_or("?"), span(q["age"].as_u64().unwrap_or(0)), q["name"].as_str().unwrap_or("")));
        if let Some(why) = q["why"].as_str().filter(|w| !w.is_empty()) {
            s.push_str(&format!("      for {why}\n"));
        }
    }
    if queue.len() > 8 {
        s.push_str(&format!("    and {} more waiting\n", queue.len() - 8));
    }
    let (lines, held) = vitals(v);
    for l in lines {
        s.push_str(&l);
        s.push('\n');
    }
    let mut wrong: Vec<String> = Vec::new();
    if v["guest_ok"].as_bool() == Some(false) && v["distro_rival"].is_object() {
        wrong.push(format!("{} | {}", v["distro_rival"]["words"].as_str().unwrap_or(""), v["distro_rival"]["fix"].as_str().unwrap_or("")));
    } else if v["guest_ok"].as_bool() == Some(false) {
        wrong.push(format!("the guest is not synced: {} | ci-pool doctor", v["guest_msg"].as_str().unwrap_or("")));
        if let Some(why) = v["distro_stop_wait"].as_str() {
            wrong.push(format!("the pool cannot restart the distro: {why} | if it does not answer, use `wsl --terminate <distro>` only when no job runs in it"));
        }
    }
    if let Some(why) = v["distro_compact_wait"].as_str() {
        wrong.push(format!("compacting the distro's image waits: {why}"));
    }
    if let Some(tries) = v["leftover_look"]["tries"].as_u64() {
        wrong.push(format!("the look at the job units an earlier supervisor left failed {tries} times ({}): what they hold is not counted against the budget, and it is tried again every 30 min | ci-pool doctor", v["leftover_look"]["last"].as_str().unwrap_or("")));
    }
    if v["runner_outdated"].as_bool() == Some(true) {
        wrong.push("GitHub refuses the installed runner package | ci-pool runner-update".into());
    }
    for b in list("blocked") {
        wrong.push(format!("{} ({}) failed to start {} times, next try in {} | ci-pool doctor", b["repo"].as_str().unwrap_or("?"), b["key"].as_str().unwrap_or(""), b["strikes"].as_u64().unwrap_or(0), span(b["retry_in"].as_u64().unwrap_or(0))));
    }
    for i in &issues {
        let msg = i.msg.chars().take(120).collect::<String>();
        match &i.org {
            Some(org) => wrong.push(format!("organisation {org}: runner registration refused, its jobs get no runner until this is fixed ({} places): {msg} | {}", i.keys.len(), i.fix(gh_token_set))),
            None => wrong.push(format!("cannot read {}: {msg} | {}", i.keys[0], i.fix(gh_token_set))),
        }
    }
    // A part of the supervisor that failed and was held in check (`supervisor/contain.rs`).
    for p in list("parts") {
        let again = if p["failing"].as_bool() == Some(true) { "" } else { " (it works again)" };
        wrong.push(format!("the {} part failed {} times, last: {}{again} | ci-pool doctor", p["part"].as_str().unwrap_or("?"), p["failures"].as_u64().unwrap_or(0), p["last"].as_str().unwrap_or("")));
    }
    // A drive too short for jobs holds them for as long as nothing frees space; "nothing needs
    // you" would hide that. The pool reclaims by itself first, so this says what to do after.
    let short = queue.iter().filter_map(|q| q["why"].as_str()).find_map(|w| w.strip_prefix("the machine is short: "));
    if let Some(drive) = short {
        wrong.push(format!("{} job(s) wait because the machine is short: {drive} | the pool frees what idle slots keep and compacts the distro's image only when it can safely stop the distro. If the drive stays short, free space on it or move the distro's image", queue.iter().filter(|q| q["why"].as_str().is_some_and(|w| w.starts_with("the machine is short"))).count()));
    }
    if short.is_none() {
        wrong.extend(held.iter().cloned());
    } else {
        wrong.extend(held.iter().filter(|h| !h.starts_with("jobs are held")).cloned());
    }
    if wrong.is_empty() {
        s.push_str("  nothing needs you\n");
    } else {
        s.push_str("  needs you:\n");
        for w in wrong {
            s.push_str(&format!("    {w}\n"));
        }
    }
    s.push_str("  more: ci-pool doctor (every link, with fixes) | ci-pool report (where CI time goes) | ci-pool status (raw)\n");
    s
}

/// The body of the one issue all repositories report into.
pub fn render(jobs: &[JobT], findings: &[Finding], needs: &[Need], stamp: &str) -> String {
    let cell = |s: &str| s.replace('|', "\\|").replace('\n', " ");
    let mut repos: Vec<&str> = jobs.iter().map(|j| j.repo.as_str()).collect();
    repos.sort_unstable();
    repos.dedup();
    let total: u64 = findings.iter().filter(|f| ["|largest|", "|slower|", "|queue|"].iter().all(|k| !f.key.contains(k))).map(|f| f.weekly_min).sum();
    let mut s = format!("{MARKER}\n领域: infra\n\n更新于 {stamp}。依据 {} 个仓库最近 {} 个任务的各步骤耗时，由 ci-pool 自动生成；不用手工维护，问题消失后对应行会自己消失。有需要人处理的事时这张 issue 打开，没有时关着。\n\n", repos.len(), jobs.len());
    if !needs.is_empty() {
        s.push_str("## 需要人处理\n\n下面每一条都是池子自己修不了的；修好后这一行会自己消失。\n\n");
        for n in needs {
            s.push_str(&format!("- [ ] **{}** 怎么办：{}\n", cell(&n.what), cell(&n.fix)));
        }
        s.push_str("\n## 时间花在哪\n\n");
    }
    if findings.is_empty() {
        s.push_str("没有发现浪费。\n");
        return s;
    }
    s.push_str(&format!("认得的浪费合计约每周 **{total} 分钟**。按每周浪费从多到少：\n\n| 仓库 | 任务 | 问题 | 每次 | 每周约 | 怎么修 |\n|---|---|---|---|---|---|\n"));
    for f in findings {
        s.push_str(&format!("| {} | {} | {} | {} | {} 分钟 | {} |\n", cell(&f.repo), cell(&f.group), cell(&f.what), mins(f.secs), f.weekly_min, cell(&f.fix)));
    }
    s.push_str("\n「每周约」按观察期内的任务频率折算；合并了多个任务的行，「每次」取其中最长的。排队不计入浪费合计。「最大的一步」和「变慢」是工具不认得原因、只凭数字报出来的。\n");
    s
}

/// The one issue is open exactly while something needs a person; the timings in it are kept
/// current either way.
pub fn issue_state(needs: &[Need]) -> &'static str {
    if needs.is_empty() {
        "closed"
    } else {
        "open"
    }
}

/// What to say about the things that need a person: those that were not there at the last
/// report, and the words of those that are gone.
pub fn need_changes<'a>(before: &BTreeMap<String, String>, now: &'a [Need]) -> (Vec<&'a Need>, Vec<String>) {
    let opened = now.iter().filter(|n| !before.contains_key(&n.key)).collect();
    let closed = before.iter().filter(|(k, _)| now.iter().all(|n| &n.key != *k)).map(|(_, what)| what.clone()).collect();
    (opened, closed)
}

/// Keys in `now` that were not in `before`: what is worth a notification.
pub fn fresh<'a>(before: &[String], now: &'a [Finding]) -> Vec<&'a Finding> {
    now.iter().filter(|f| !before.contains(&f.key)).collect()
}

#[cfg(windows)]
pub mod cmd;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job(repo: &str, at: u64, steps: &[(&str, u64)]) -> JobT {
        JobT {
            repo: repo.into(),
            workflow: "CI".into(),
            job: "test".into(),
            secs: steps.iter().map(|s| s.1).sum(),
            queue_secs: 5,
            ended: at,
            steps: steps.iter().map(|(n, s)| StepT { name: n.to_string(), secs: *s }).collect(),
        }
    }

    fn runs_of(n: u64) -> Vec<cmd::RunRef> {
        (1..=n).map(|id| cmd::RunRef { id, stamp: format!("t{id}#1") }).collect()
    }

    #[test]
    fn a_refresh_that_finds_the_same_runs_asks_for_the_list_and_for_no_job_at_all() {
        // Before: a fresh client every time, so every refresh asked for the 30 runs' jobs again:
        // 31 requests per repository, 3100 for a hundred repositories.
        let repos: Vec<String> = (0..100).map(|i| format!("o/r{i}")).collect();
        let mut memo = cmd::Memo::new(cmd::MEMO_RUNS);
        let (mut lists, mut fetched) = (0, 0);
        let mut pass = |memo: &mut cmd::Memo, bump: Option<u64>| {
            let (before_l, before_f) = (lists, fetched);
            let (jobs, errs) = cmd::collect_with(
                &repos,
                memo,
                |_| {
                    lists += 1;
                    Ok(runs_of(30).into_iter().map(|r| if Some(r.id) == bump { cmd::RunRef { stamp: format!("{}-again", r.stamp), ..r } } else { r }).collect())
                },
                |repo, id| {
                    fetched += 1;
                    Ok(vec![job(repo, id, &[("Build", 60)])])
                },
            );
            assert!(errs.is_empty());
            (jobs.len(), lists - before_l, fetched - before_f)
        };
        assert_eq!(pass(&mut memo, None), (3000, 100, 3000), "the first refresh reads everything once");
        assert_eq!(pass(&mut memo, None), (3000, 100, 0), "the second finds the same runs: the lists only, and the same jobs");
        assert_eq!(pass(&mut memo, Some(7)), (3000, 100, 100), "a run that was run again (a new stamp) is read again, in each repository");
    }

    #[test]
    fn what_the_health_report_remembers_of_runs_is_bounded() {
        let mut memo = cmd::Memo::new(50);
        let repos = vec!["o/a".to_string()];
        let mut asked = 0;
        for _ in 0..2 {
            cmd::collect_with(&repos, &mut memo, |_| Ok(runs_of(100)), |repo, id| {
                asked += 1;
                Ok(vec![job(repo, id, &[("Build", 60)])])
            });
        }
        // 100 runs do not fit a memory of 50: the oldest are asked for again, and the memory stays at 50.
        assert!(asked > 100 && memo.len() == 50, "{asked} {}", memo.len());
    }

    /// `n` issues of a repository served 100 to a page, newest-updated first; every third is a pull request
    /// and number `health` carries the marker.
    fn issues_page(n: u64, health: u64, cursor: Option<&str>, asked: &mut u32) -> Result<crate::gh::Page<Value>, String> {
        *asked += 1;
        let from: u64 = cursor.map(|c| c.parse().unwrap()).unwrap_or(0);
        let to = (from + 100).min(n);
        let items = (from..to)
            .map(|i| {
                if i == health {
                    json!({"number": 9000 + i, "title": "renamed by a person", "body": format!("{MARKER}\n领域: infra"), "pull_request": null})
                } else if i % 3 == 0 {
                    json!({"number": i, "title": "a pull request", "body": MARKER, "pull_request": {"url": "u"}})
                } else {
                    json!({"number": i, "title": format!("issue {i}"), "body": "text", "pull_request": null})
                }
            })
            .collect();
        Ok(crate::gh::Page { items, next: (to < n).then(|| to.to_string()) })
    }

    #[test]
    fn the_health_issue_is_found_by_its_marker_among_any_number_of_issues_so_a_lost_state_file_makes_no_second_one() {
        let mut asked = 0;
        // The old search read one page of the hundred most recently updated issues.
        let first_page_only = cmd::find_in(|c| issues_page(1500, 1234, c, &mut asked).map(|p| crate::gh::Page { next: None, ..p }));
        assert_eq!(first_page_only.unwrap(), None, "that is where a second issue was created");
        asked = 0;
        assert_eq!(cmd::find_in(|c| issues_page(1500, 1234, c, &mut asked)).unwrap(), Some(9000 + 1234), "found by the marker, whatever the title says");
        assert_eq!(asked, 13, "it is the 13th page");
        // A pull request that quotes the marker is not the issue.
        asked = 0;
        assert_eq!(cmd::find_in(|c| issues_page(300, 5_000, c, &mut asked)).unwrap(), None);
        // An issue written before the marker existed is still found by its title.
        let old = cmd::find_in(|_| Ok(crate::gh::Page { items: vec![json!({"number": 4, "title": TITLE, "body": "old", "pull_request": null})], next: None }));
        assert_eq!(old.unwrap(), Some(4));
    }

    #[test]
    fn an_issue_list_that_cannot_be_read_to_the_end_creates_nothing() {
        let r = cmd::find_in(|_| Ok(crate::gh::Page { items: vec![json!({"number": 1, "title": "x", "body": "y", "pull_request": null})], next: Some("p".into()) }));
        assert!(r.err().unwrap().contains("second health issue is not created"));
    }

    #[test]
    fn parses_github_job_records() {
        let v = json!({"jobs": [
            {"name": "CI", "workflow_name": "CI", "conclusion": "success", "created_at": "2026-12-01T00:00:00Z", "started_at": "2026-12-01T00:00:10Z", "completed_at": "2026-12-01T00:05:10Z",
             "steps": [{"name": "Set up job", "started_at": "2026-12-01T00:00:10Z", "completed_at": "2026-12-01T00:00:12Z"}, {"name": "Tests", "started_at": "2026-12-01T00:00:12Z", "completed_at": "2026-12-01T00:05:00Z"}, {"name": "Skipped", "started_at": null, "completed_at": null}]},
            {"name": "x", "conclusion": "cancelled", "started_at": "2026-12-01T00:00:10Z", "completed_at": "2026-12-01T00:05:10Z"},
            {"name": "y", "conclusion": "skipped", "started_at": "2026-12-01T00:00:10Z", "completed_at": "2026-12-01T00:00:10Z"}
        ]});
        let jobs = parse_jobs("o/a", &v);
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].secs, jobs[0].queue_secs, jobs[0].steps.len()), (300, 10, 2));
        assert_eq!(jobs[0].steps[1], StepT { name: "Tests".into(), secs: 288 });
    }

    #[test]
    fn a_remote_cache_restore_is_recognised_with_its_post_step() {
        let jobs: Vec<JobT> = (0..6).map(|i| job("o/a", i * 3600, &[("Install uv", 130), ("Tests", 90), ("Post Install uv", 16)])).collect();
        let f = analyse(&jobs);
        let uv = f.iter().find(|f| f.key == "o/a|CI / test|setup|Install uv").unwrap();
        assert_eq!(uv.secs, 146);
        assert!(uv.fix.contains("enable-cache"));
        // 6 jobs over under a day count as one day: 146 s x 6 x 7 / 60.
        assert_eq!(uv.weekly_min, 102);
        assert_eq!(f[0].key, uv.key);
    }

    #[test]
    fn an_unknown_dominant_step_is_reported_by_numbers_alone() {
        let jobs: Vec<JobT> = (0..4).map(|i| job("o/a", i, &[("Checkout", 3), ("Binary smoke", 300), ("Lint", 40)])).collect();
        let f = analyse(&jobs);
        assert_eq!(f.len(), 1);
        assert!(f[0].key.ends_with("|largest|Binary smoke") && f[0].what.contains("87%"), "{:?}", f[0]);
    }

    #[test]
    fn a_job_slower_than_its_own_past_is_reported() {
        let mut jobs: Vec<JobT> = (0..10).map(|i| job("o/a", i, &[("Tests", 50)])).collect();
        jobs.extend((10..15).map(|i| job("o/a", i, &[("Tests", 59)])));
        assert!(analyse(&jobs).iter().all(|f| !f.key.contains("|slower|")));
        jobs.extend((15..20).map(|i| job("o/a", i, &[("Tests", 110)])));
        let f = analyse(&jobs);
        let s = f.iter().find(|f| f.key.contains("|slower|")).unwrap();
        assert!(s.what.contains("110"), "{}", s.what);
    }

    #[test]
    fn matrix_legs_with_the_same_problem_become_one_row() {
        let mut jobs = Vec::new();
        for leg in ["shard 1/2", "shard 2/2"] {
            for i in 0..4 {
                let mut j = job("o/a", i * 3600, &[("pnpm install --frozen-lockfile", 70), ("Tests", 200)]);
                j.job = leg.into();
                jobs.push(j);
            }
        }
        let f = analyse(&jobs);
        let deps: Vec<_> = f.iter().filter(|f| f.key.contains("|deps|")).collect();
        assert_eq!(deps.len(), 1);
        assert!(deps[0].group.ends_with("等 2 个任务") && deps[0].key == "o/a|*|deps|pnpm install --frozen-lockfile", "{:?}", deps[0]);
        assert_eq!(deps[0].weekly_min, 2 * 33);
    }

    #[test]
    fn few_samples_fast_steps_and_rare_steps_stay_quiet() {
        assert!(analyse(&[job("o/a", 1, &[("Install uv", 500)]), job("o/a", 2, &[("Install uv", 500)])]).is_empty());
        let fast: Vec<JobT> = (0..5).map(|i| job("o/a", i, &[("Set up job", 2), ("Checkout", 4), ("Install uv", 3), ("Tests", 30)])).collect();
        assert!(analyse(&fast).is_empty());
        let mut rare: Vec<JobT> = (0..5).map(|i| job("o/a", i, &[("Tests", 30)])).collect();
        rare.push(job("o/a", 9, &[("Tests", 30), ("Deploy", 400)]));
        assert!(analyse(&rare).is_empty());
    }

    #[test]
    fn report_lists_findings_and_only_new_keys_notify() {
        let jobs: Vec<JobT> = (0..6).map(|i| job("o/a", i * 3600, &[("Checkout", 15), ("Install uv", 130), ("Tests", 90)])).collect();
        let f = analyse(&jobs);
        let body = render(&jobs, &f, &[], "2026-12-14T00:00:00Z");
        assert!(body.starts_with(MARKER) && body.contains("| o/a | CI / test | 安装工具或恢复缓存「Install uv」 | 2 分 10 秒 |"), "{body}");
        assert!(body.contains("检出代码"));
        let before = vec![f[0].key.clone()];
        assert_eq!(fresh(&before, &f).len(), f.len() - 1);
        assert!(render(&jobs, &[], &[], "t").contains("没有发现浪费"));
    }

    fn status() -> Value {
        serde_json::json!({"ts": "2026-12-14T00:00:00Z", "guest_ok": false, "guest_msg": "binary differs", "runner_outdated": true,
            "blocked": [{"repo": "o/a", "key": "default", "strikes": 4, "retry_in": 600}, {"repo": "o/b", "key": "default", "strikes": 1, "retry_in": 30}],
            "errors": {"o/c": "404 Not Found"},
            "jobs": [{"repo": "o/a", "mem_mb": 2000, "age": 200, "busy": true}], "queue": [{"repo": "o/b", "name": "test", "age": 45}]})
    }

    #[test]
    fn an_unanswered_distro_reports_why_restart_waits_and_when_a_person_can_stop_it() {
        let mut v = status();
        v["distro_stop_wait"] = serde_json::json!("earlier units unknown");
        let text = glance(Some(&v), parse_iso("2026-12-14T00:00:30Z").unwrap());
        assert!(text.contains("earlier units unknown") && text.contains("wsl --terminate <distro>") && text.contains("only when no job runs"), "{text}");
        assert!(!text.contains("ci-pool setup"));
    }

    #[test]
    fn a_distro_another_install_serves_is_said_so_in_the_overview_and_the_health_issue_and_not_as_a_broken_install() {
        let mut v = status();
        v["distro_rival"] = serde_json::json!({"state_dir": "D:/other-state", "pid": 4242, "since": "2026-12-14T00:00:00Z", "words": "another install serves this distro (D:/other-state, pid 4242): this one serves no distro job", "fix": "stop the other one"});
        v["guest_msg"] = serde_json::json!("another install serves this distro (D:/other-state, pid 4242): this one serves no distro job");
        let text = glance(Some(&v), parse_iso("2026-12-14T00:00:30Z").unwrap());
        // Before: "the half inside the distro is not installed ... | ci-pool setup".
        assert!(text.contains("another install serves this distro (D:/other-state, pid 4242): this one serves no distro job"), "{text}");
        assert!(!text.contains("is not installed"), "{text}");
        let n = needs(&v);
        let g = n.iter().find(|x| x.key == "need|guest").unwrap();
        assert!(g.what.contains("D:/other-state") && g.what.contains("4242") && !g.fix.contains("ci-pool setup"), "{g:?}");
    }

    #[test]
    fn a_look_for_leftover_units_that_gave_up_is_in_the_overview() {
        let mut v = status();
        v["guest_ok"] = serde_json::json!(true);
        v["leftover_look"] = serde_json::json!({"tries": 6, "last": "Wsl/Service/E_UNEXPECTED", "retry_in_secs": 900});
        let text = glance(Some(&v), parse_iso("2026-12-14T00:00:30Z").unwrap());
        assert!(text.contains("failed 6 times") && text.contains("not counted against the budget") && text.contains("ci-pool doctor"), "{text}");
    }

    #[test]
    fn what_needs_a_person_is_listed_once_and_reported_gone_once() {
        let n = needs(&status());
        let keys: Vec<&str> = n.iter().map(|x| x.key.as_str()).collect();
        // One failed start is the pool's own business; four in a row are not.
        assert_eq!(keys, ["need|guest", "need|runner", "need|blocked|o/a|default", "need|read|o/c"]);
        assert!(needs(&serde_json::json!({"guest_ok": true, "blocked": [], "errors": {}})).is_empty());
        let body = render(&[], &[], &n, "t");
        assert!(body.contains("## 需要人处理") && body.contains("- [ ] **GitHub 已拒绝当前的 runner 包") && body.contains("`ci-pool runner-update`"), "{body}");
        assert!(!render(&[], &[], &[], "t").contains("## 需要人处理"));
        let before: BTreeMap<String, String> = [("need|guest".to_string(), "旧的一条".to_string()), ("need|gone".to_string(), "磁盘满了".to_string())].into();
        let (opened, closed) = need_changes(&before, &n);
        assert_eq!(opened.iter().map(|x| x.key.as_str()).collect::<Vec<_>>(), ["need|runner", "need|blocked|o/a|default", "need|read|o/c"]);
        assert_eq!(closed, ["磁盘满了"]);
        assert_eq!(need_changes(&before, &[]).1.len(), 2);
        assert_eq!((issue_state(&n), issue_state(&[])), ("open", "closed"));
    }

    const REFUSED: &str = "POST /orgs/my-org/actions/runners/registration-token: 403 You must be an org admin";

    #[test]
    fn only_a_403_on_an_orgs_registration_is_a_refused_registration() {
        assert_eq!(refused_org_registration(REFUSED), Some("my-org"));
        assert_eq!(refused_org_registration("POST /orgs/my-org/actions/runners/registration-token: 404 x"), None);
        assert_eq!(refused_org_registration("POST /repos/o/r/actions/runners/registration-token: 403 x"), None);
        assert_eq!(refused_org_registration("404 Not Found"), None);
    }

    #[test]
    fn a_refused_org_registration_gets_the_scope_fix_and_other_reads_keep_theirs() {
        let issues = read_issues([("my-org/cp", REFUSED), ("o/c", "404 Not Found"), ("my-org/cp-docker", REFUSED), ("other-org/cp", "POST /orgs/other-org/actions/runners/registration-token: 500 boom")]);
        assert_eq!(issues.len(), 3, "{issues:?}");
        assert_eq!((issues[0].org.as_deref(), issues[0].keys.len(), issues[0].fix(false)), (Some("my-org"), 2, admin_org_fix(false)));
        assert_eq!(issues[0].fix(true), admin_org_fix(true));
        assert_eq!((issues[1].org.as_deref(), issues[1].fix(true)), (None, "gh auth status"));
        assert_eq!(issues[2].org, None, "only a 403 is a missing scope");
        assert!(admin_org_fix(false).contains("gh auth refresh -s admin:org"));
        let t = admin_org_fix(true);
        assert!(t.contains("GH_TOKEN") && t.contains("admin:org") && t.contains("restart") && !t.contains("gh auth refresh"), "{t}");
    }

    #[test]
    fn the_four_sets_of_one_org_are_one_line_and_the_jobs_are_said_to_get_no_runner() {
        let mut v = status();
        v["errors"] = serde_json::json!({"my-org/cp": REFUSED, "my-org/cp-docker": REFUSED, "my-org/cp-win": REFUSED, "my-org/x": REFUSED});
        let now = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let text = glance_for(Some(&v), now, None, false);
        assert_eq!(text.matches("gh auth refresh -s admin:org").count(), 1, "{text}");
        let with_var = glance_for(Some(&v), now, None, true);
        assert!(with_var.matches("GH_TOKEN").count() == 1 && !with_var.contains("gh auth refresh"), "{with_var}");
        let m: Vec<_> = needs_with(&v, true).into_iter().filter(|x| x.key.starts_with("need|read")).collect();
        assert!(m.len() == 1 && m[0].fix.contains("GH_TOKEN") && !m[0].fix.contains("gh auth refresh"), "{m:?}");
        assert!(!text.contains("cannot read") && text.contains("organisation my-org") && text.contains("no runner for organisation my-org"), "{text}");
        let n: Vec<_> = needs_with(&v, false).into_iter().filter(|x| x.key.starts_with("need|read")).collect();
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].key == "need|read|org|my-org" && n[0].what.contains("my-org") && n[0].fix.contains("gh auth refresh -s admin:org"), "{n:?}");
    }

    #[test]
    fn the_start_hint_follows_the_recorded_reason() {
        assert_eq!(start_hint(None), "start it: ci-pool setup");
        assert!(start_hint(Some("gh auth token returned nothing")).starts_with("log in: gh auth login"));
        assert_eq!(start_hint(Some("no token")), "see why: ci-pool doctor");
    }

    #[test]
    fn a_glance_says_whether_it_runs_what_it_does_and_what_to_type() {
        let at = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let g = glance(Some(&status()), at);
        assert!(g.starts_with("ci-pool: running\n") && g.contains("1 running, 1 waiting"), "{g}");
        assert!(g.contains("o/a") && g.contains("3 min") && g.contains("waits") && g.contains("45 s"), "{g}");
        assert!(g.contains("needs you:") && g.contains("| ci-pool runner-update") && g.contains("failed to start 4 times"), "{g}");
        let stale = glance(Some(&status()), at + 3 * 3600);
        assert!(stale.starts_with("ci-pool: NOT running: its last status is 3 h old"), "{stale}");
        let fine = glance(Some(&serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": []})), at);
        assert!(fine.contains("nothing needs you") && fine.contains("0 running, 0 waiting"), "{fine}");
        // Jobs held by a short drive are not "nothing needs you": it names the drive and what to do.
        let held = glance(Some(&serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [{"repo": "acme/app", "age": 60, "name": "build", "why": "the machine is short: disk D:\\w free 14431 MB < 15000"}]})), at);
        assert!(!held.contains("nothing needs you") && held.contains("needs you:") && held.contains("disk D:\\w free 14431 MB < 15000") && held.contains("free space on it or move the distro's image"), "{held}");
        assert!(glance(None, at).contains("ci-pool setup"));
        // A stale status is not live: its jobs are not listed as running.
        assert!(stale.contains("when it stopped: 1 running, 1 waiting") && !stale.contains("  jobs:") && !stale.contains("running a job") && !stale.contains("waits"), "{stale}");
        assert!(stale.contains("start it: ci-pool setup"), "{stale}");
        let nologin = glance_with(Some(&status()), at + 3 * 3600, Some("gh auth token returned nothing"));
        assert!(nologin.contains("gh auth login") && !nologin.contains("ci-pool setup"), "{nologin}");
        assert!(glance_with(Some(&status()), at + 3 * 3600, Some("ci-pool.toml: line 2")).contains("see why: ci-pool doctor"));
        // A part of the supervisor that failed is said with its count and what it said, failing or not any more.
        let parts = glance(Some(&serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "parts": [{"part": "reruns", "failures": 4, "failing": true, "last": "index out of bounds"}, {"part": "guest", "failures": 1, "failing": false, "last": "oops"}]})), at);
        assert!(parts.contains("needs you:") && parts.contains("the reruns part failed 4 times, last: index out of bounds | ci-pool doctor") && parts.contains("the guest part failed 1 times, last: oops (it works again)"), "{parts}");
        assert!(!glance(Some(&serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "parts": []})), at).contains("part failed"));
    }

    #[test]
    fn the_overview_says_what_to_do_for_each_kind_of_failing_queue_and_names_panics() {
        let at = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let base = |q: serde_json::Value| serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true, "merge_queue": [q]});
        let row = |e: &str, panics: u64| serde_json::json!({"name": "o/a@main", "testing": [], "retesting": [], "last": "", "error": e, "failing_secs": 700, "panics": panics, "panic": "boom at src/x.rs:9"});
        let g = glance(Some(&base(row("GitHub answers 404 for o/a: it does not exist, or this token cannot see it", 0))), at);
        assert!(g.contains("needs you:") && g.contains("repository access"), "{g}");
        let g = glance(Some(&base(row("the label `ready-to-merge` does not exist in o/a: x", 0))), at);
        assert!(g.contains("gh label create ready-to-merge --repo o/a") && !g.contains("needs you:"), "deleting the label on purpose is no problem: {g}");
        let g = glance(Some(&base(row("GitHub did not answer", 2))), at);
        assert!(g.contains("token, the network") && !g.contains("passes in a row panicked"), "{g}");
        let g = glance(Some(&base(serde_json::json!({"name": "o/a@main", "testing": [], "retesting": [], "last": "", "panics": 3, "panic": "boom at src/x.rs:9"}))), at);
        assert!(g.contains("3 passes in a row panicked: boom at src/x.rs:9"), "{g}");
    }

    #[test]
    fn the_overview_says_when_a_merge_queue_holds_its_pushes_for_a_memory_it_could_not_read() {
        let at = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let v = serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true,
            "merge_queue": [{"name": "o/a@main", "testing": [], "testing_secs": null, "retesting": [], "last": "", "notes": ["its pushes into pull requests are held for another 42 min: what the conflict passes remembered could not be read when it started"]}]});
        let g = glance(Some(&v), at);
        assert!(g.contains("merge queue o/a@main: nothing under test; its pushes into pull requests are held for another 42 min"), "{g}");
        assert!(!g.contains("needs you:"), "nobody has anything to do about it: {g}");
        let fine = serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true, "merge_queue": [{"name": "o/a@main", "testing": [], "testing_secs": null, "retesting": [], "last": ""}]});
        assert!(!glance(Some(&fine), at).contains("held for another"));
    }

    #[test]
    fn what_the_merge_queue_keeps_failing_at_is_in_needs_you_with_the_pull_request_and_the_fix() {
        let v = serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true,
            "merge_queue_needs": [{"pr": null, "what": "o: more than 1000 pull requests carry the label", "fix": "take the label off pull requests that are not to be queued"}],
            "merge_queue": [{"name": "o/a@main", "testing": [], "testing_secs": null, "retesting": [], "last": "",
                "needs": [{"pr": 7, "what": "#7 stands on b6 and pointing it at main failed: 502", "fix": "change the base branch of #7 to main on GitHub"}]}]});
        let g = glance(Some(&v), parse_iso("2026-12-14T00:00:30Z").unwrap());
        assert!(g.contains("needs you:") && g.contains("merge queue o/a@main: #7 stands on b6") && g.contains("| change the base branch of #7 to main on GitHub"), "{g}");
        assert!(g.contains("merge queue: o: more than 1000 pull requests carry the label | take the label off"), "{g}");
    }

    #[test]
    fn the_overview_has_a_line_each_for_memory_disk_the_merge_queue_and_the_day() {
        let at = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let mut v = serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [],
            "memory": [{"side": "distro", "budget_mb": 20000, "used_mb": 6000, "waiting_mb": null}],
            "disks": [{"what": "distro", "path": "D:\\w", "free_mb": 90000, "floor_mb": 20000, "held": false}],
            "merge_queue_on": true, "merge_queue": [{"name": "o/a@main", "testing": [4, 7], "testing_secs": 300, "retesting": [], "last": ""}],
            "day": {"covers_secs": 86400, "jobs": 57, "again": 3, "again_by_kind": {"the disk filled up": 2, "the slot ended without a result": 1}, "wait_median_secs": 12}});
        let g = glance(Some(&v), at);
        for want in ["memory: jobs hold 6000 MB of 20000 MB\n", "disk: D:\\w 90000 MB free (floor 20000 MB)\n", "merge queue o/a@main: #4 #7 under test for 5 min\n", "last 24 h: 57 jobs, 3 run again (2x the disk filled up; 1x the slot ended without a result), median wait for a runner 12 s\n", "nothing needs you"] {
            assert!(g.contains(want), "{want:?} not in\n{g}");
        }
        // Something held, something waiting for memory, a young ledger, a stuck batch.
        v["memory"] = serde_json::json!([{"side": "distro", "budget_mb": 20000, "used_mb": 19000, "waiting_mb": 4000}, {"side": "windows", "budget_mb": 6000, "used_mb": 0, "waiting_mb": null}]);
        v["disks"][0]["free_mb"] = serde_json::json!(14000);
        v["disks"][0]["held"] = serde_json::json!(true);
        v["merge_queue"][0]["testing_secs"] = serde_json::json!(8000);
        v["merge_queue"][0]["retesting"] = serde_json::json!([9]);
        v["day"] = serde_json::json!({"covers_secs": 3600, "jobs": 0, "again": 0, "again_by_kind": {}, "wait_median_secs": null});
        v["merge_queue"][0]["base_red"] = serde_json::json!({"prs": [3, 5], "secs": 60});
        let g = glance(Some(&v), at);
        for want in ["the base branch is red since the merge of #3 #5 that nothing tested together", "distro: jobs hold 19000 MB of 20000 MB; the largest job waiting for memory needs 4000 MB | windows: jobs hold 0 MB of 6000 MB", "JOBS HELD", "needs you:", "jobs are held: D:\\w has 14000 MB free", "1 still to retest (#9)", "under test for 2 h | ci-pool queue --once", "last 60 min (recording started then): 0 jobs, none run again\n"] {
            assert!(g.contains(want), "{want:?} not in\n{g}");
        }
        assert!(!g.contains("nothing needs you"), "{g}");
        // Off: one line says so; an old status without the fields has none of this.
        assert!(glance(Some(&serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true, "merge_queue": []})), at).contains("merge queue: on, no queue open"));
        assert!(!glance(Some(&serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": []})), at).contains("memory:"));
    }

    #[test]
    fn a_pause_a_freeze_and_a_schedule_are_in_the_overview_and_a_pause_needs_a_person() {
        let at = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let mut v = serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true, "merge_queue": [],
            "queue_holds": {"pauses": [], "freezes": [], "schedules": 0}});
        let g = glance(Some(&v), at);
        assert!(!g.contains("PAUSED") && !g.contains("FROZEN") && !g.contains("schedule"), "{g}");
        v["queue_holds"] = serde_json::json!({
            "pauses": [{"scope": "o/r", "reason": "CI incident", "since": "2026-12-13T10:00:00Z"}],
            "freezes": [{"id": "f1", "reason": "release", "ends": "2026-12-25T05:00:00Z"}, {"id": "config-1", "reason": "audit", "ends": null}],
            "schedules": 2});
        let g = glance(Some(&v), at);
        for want in [
            "merge queue PAUSED (o/r) since 2026-12-13T10:00:00Z: CI incident",
            "merge queue FROZEN (f1): release until 2026-12-25T05:00:00Z; testing goes on, merging waits",
            "merge queue FROZEN (config-1): audit until it is deleted",
            "merge queue: 2 merge schedule(s); outside their hours it tests and does not land",
            "merge queue is paused (o/r): CI incident | ci-pool queue resume",
        ] {
            assert!(g.contains(want), "{want:?} not in\n{g}");
        }
        assert!(!g.contains("nothing needs you"));
        // A holds file that cannot be read stops the queue, and the overview says that.
        v["queue_holds"] = serde_json::json!({"error": "state/queue/holds.json cannot be read (expected value)"});
        assert!(glance(Some(&v), at).contains("nothing is tested or merged, its pauses and freezes cannot be read: state/queue/holds.json"));
        // Off: the queue is not run, so nothing of it is said.
        v["merge_queue_on"] = serde_json::json!(false);
        assert!(!glance(Some(&v), at).contains("holds.json"));
    }

    #[test]
    fn a_queue_that_is_switched_on_but_not_running_and_one_that_cannot_read_its_pauses_need_a_person() {
        let at = parse_iso("2026-12-14T00:00:30Z").unwrap();
        let mut v = serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": false, "merge_queue": [],
            "queue_config": {"enabled": true, "running": false, "not_started": "batch_max and poll_secs must be > 0"}});
        let g = glance(Some(&v), at);
        assert!(g.contains("switched on in the config but NOT RUNNING") && g.contains("its loop is not running, nothing is tested or merged: batch_max and poll_secs"), "{g}");
        assert!(!g.contains("nothing needs you") && !g.contains("merge queue: on"), "{g}");
        v["queue_config"]["enabled"] = serde_json::json!(false);
        assert!(!glance(Some(&v), at).contains("NOT RUNNING"), "switched off in the file: nothing to say");
        let row = |n: u64| serde_json::json!({"name": "o/r@main", "testing": [], "testing_secs": null, "retesting": [], "last": "paused", "rules_unread": n});
        let on = |n: u64| serde_json::json!({"ts": "2026-12-14T00:00:00Z", "jobs": [], "queue": [], "merge_queue_on": true, "merge_queue": [row(n)]});
        assert!(!glance(Some(&on(2)), at).contains("could not read"), "two passes are not worth a person's time");
        let g = glance(Some(&on(3)), at);
        assert!(g.contains("for 3 passes in a row it could not read what pauses and freezes it") && g.contains("nothing starts and nothing lands"), "{g}");
    }

    #[test]
    fn the_overview_says_when_requests_are_held_for_a_rate_limit_and_which_lists_were_not_read_through() {
        let calm = serde_json::json!({"api_wait": null, "api_cuts": {}});
        assert!(vitals(&calm).0.iter().all(|l| !l.contains("github")), "all well: no line");
        let held = serde_json::json!({
            "api_wait": "GitHub's hourly allowance of requests is used up: nothing is requested until 2026-12-15T10:00:00Z (in 12 min); the pool goes on by itself",
            "api_cuts": {"runs queued of o/r": "runs queued of o/r: GitHub lists 1000 of its 4200, the rest cannot be read through this list", "repositories of big": "repositories of big: stopped after 2000 pages, the rest of the list is not read"},
        });
        let lines = vitals(&held).0;
        assert!(lines.iter().any(|l| l.contains("github: GitHub's hourly allowance") && l.contains("goes on by itself")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("2 list(s) not read to their end") && l.contains("ci-pool doctor")), "{lines:?}");
        let glanced = glance(Some(&{ let mut v = held.clone(); v["ts"] = serde_json::json!("2026-12-15T09:48:00Z"); v }), parse_iso("2026-12-15T09:48:30Z").unwrap());
        assert!(glanced.contains("github: GitHub's hourly allowance"), "{glanced}");
        // Background work that the reserve has kept waiting for a long time is said in minutes; a short wait is not.
        let starved = vitals(&serde_json::json!({"api_background_waited_secs": 2700})).0;
        assert!(starved.iter().any(|l| l.contains("background work has waited 45 minutes for quota") && l.contains("ci-pool doctor")), "{starved:?}");
        assert!(vitals(&serde_json::json!({"api_background_waited_secs": 30})).0.iter().all(|l| !l.contains("github")));
        // A test history the pool cannot read, and a set of repositories no look has confirmed for a day.
        let (lines, wrong) = vitals(&serde_json::json!({"tests_history_unread": {"cause": "tests.json cannot be read: Access is denied.", "since": "2026-12-15T10:00:00Z", "retry_in_secs": 200}, "discovery_looked": false, "discovery_found_age_secs": 100_000}));
        assert!(lines.iter().any(|l| l.contains("test history: kept in memory only since 2026-12-15T10:00:00Z") && l.contains("Access is denied") && l.contains("3 min")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("discovery: serving what a look found 27 h ago")), "{lines:?}");
        assert!(wrong.iter().any(|w| w.contains("the test history is not written") && w.contains("nothing is lost while the pool runs")), "{wrong:?}");
        let calm = vitals(&serde_json::json!({"tests_history_unread": null, "discovery_looked": true, "discovery_found_age_secs": 100_000}));
        assert!(calm.0.is_empty() && calm.1.is_empty(), "{calm:?}");
    }
}
