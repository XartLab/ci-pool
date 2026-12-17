use crate::config::{self, Config};
use crate::util::{now, parse_iso, run_timeout, used_mb};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: u64 = 86400;
const HOUR: u64 = 3600;
const DOCKER: &str = "/usr/bin/docker";
const DOCKER_PRUNE_WAIT_SECS: u64 = 300;
const DOCKER_QUERY_WAIT_SECS: u64 = 60;
const STALE_CONTAINER_GRACE_SECS: u64 = 900;
const TRASH_PREFIX: &str = "_work.trash.";
const RESERVED: [&str; 4] = ["_tool", "_actions", "_temp", "_PipelineMapping"];
const GIT_MARKERS: [&str; 3] = ["FETCH_HEAD", "HEAD", "index"];

#[derive(Clone, Debug, PartialEq, Eq)]
struct Item {
    path: PathBuf,
    lock: PathBuf,
    used: u64,
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn mtime(p: &Path) -> u64 {
    fs::metadata(p).and_then(|m| m.modified()).map(secs).unwrap_or(0)
}

fn try_lock(path: &Path) -> Option<File> {
    let f = OpenOptions::new().create(true).truncate(false).write(true).open(path).ok()?;
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

fn is_safe(root: &Path, p: &Path) -> bool {
    p.starts_with(root) && p != root && !p.components().any(|c| matches!(c, Component::ParentDir))
}

fn remove(root: &Path, p: &Path, dry: bool) -> bool {
    if !is_safe(root, p) {
        eprintln!("gc: refusing to remove {} outside {}", p.display(), root.display());
        return false;
    }
    if dry {
        return true;
    }
    let is_dir = fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false);
    let r = if is_dir { fs::remove_dir_all(p) } else { fs::remove_file(p) };
    if let Err(e) = &r {
        eprintln!("gc: remove {}: {e}", p.display());
    }
    r.is_ok()
}

fn drop_item(root: &Path, it: &Item, dry: bool) -> bool {
    let Some(_l) = try_lock(&it.lock) else { return false };
    // What the slot parked for this workspace (installed packages, build state) goes with it.
    if let (Some(work), Some(name)) = (it.path.parent().filter(|p| p.file_name().is_some_and(|n| n == "_work")), it.path.file_name()) {
        if let Some(kept) = work.parent().map(|r| r.join("_keep").join(name)).filter(|k| k.exists()) {
            remove(root, &kept, dry);
        }
    }
    remove(root, &it.path, dry)
}

fn slot_dirs(root: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(root).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
    v.sort();
    v
}

fn workspace_used(ws: &Path) -> u64 {
    let mut best = 0;
    if let Ok(rd) = fs::read_dir(ws) {
        for e in rd.flatten() {
            let git = e.path().join(".git");
            for f in GIT_MARKERS {
                best = best.max(mtime(&git.join(f)));
            }
        }
    }
    if best == 0 {
        mtime(ws)
    } else {
        best
    }
}

fn slot_workspaces(slot: &Path) -> Vec<Item> {
    let Ok(rd) = fs::read_dir(slot.join("runner/_work")) else { return Vec::new() };
    rd.flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            !n.starts_with('.') && !RESERVED.contains(&n.as_str())
        })
        .map(|e| Item { used: workspace_used(&e.path()), lock: slot.join("lock"), path: e.path() })
        .collect()
}

fn all_workspaces(root: &Path) -> Vec<Item> {
    slot_dirs(root).iter().flat_map(|s| slot_workspaces(s)).collect()
}

fn target_items(cache: &Path) -> Vec<Item> {
    let mut out = Vec::new();
    let Ok(repos) = fs::read_dir(cache.join("target")) else { return out };
    for r in repos.flatten() {
        let Ok(ds) = fs::read_dir(r.path()) else { continue };
        for d in ds.flatten() {
            let p = d.path();
            if p.is_dir() {
                out.push(Item { used: mtime(&p), lock: p.with_extension("lock"), path: p });
            }
        }
    }
    out
}

fn trim_diag(slot: &Path, t: u64, days: u64, dry: bool) -> usize {
    let dir = slot.join("runner/_diag");
    let Ok(rd) = fs::read_dir(&dir) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_file() && t.saturating_sub(mtime(&p)) > days * DAY && remove(&dir, &p, dry) {
            n += 1;
        }
    }
    n
}

fn docker(args: &[&str], dry: bool) {
    if dry {
        println!("gc: dry-run, would run docker {}", args.join(" "));
        return;
    }
    if run_timeout(DOCKER, args, DOCKER_PRUNE_WAIT_SECS).is_none() {
        eprintln!("gc: docker {} failed or timed out", args.join(" "));
    }
}

fn runner_labeled(labels_json: &str) -> bool {
    serde_json::from_str::<Option<BTreeMap<String, String>>>(labels_json)
        .ok()
        .flatten()
        .map(|m| m.keys().any(|k| k.len() == 6 && k.bytes().all(|b| b.is_ascii_hexdigit())))
        .unwrap_or(false)
}

fn started_secs(s: &str) -> Option<u64> {
    parse_iso(&format!("{}Z", s.get(..19)?))
}

fn stale_containers(max_age: u64, t: u64, dry: bool) -> usize {
    let Some((0, ids)) = run_timeout(DOCKER, &["ps", "-q", "--no-trunc"], DOCKER_QUERY_WAIT_SECS) else { return 0 };
    let ids: Vec<&str> = ids.split_whitespace().collect();
    if ids.is_empty() {
        return 0;
    }
    let mut args = vec!["inspect", "-f", "{{.Id}} {{.State.StartedAt}} {{json .Config.Labels}}"];
    args.extend(ids.iter().copied());
    let Some((0, out)) = run_timeout(DOCKER, &args, DOCKER_QUERY_WAIT_SECS) else { return 0 };
    let mut n = 0;
    for l in out.lines() {
        let mut it = l.splitn(3, ' ');
        let (Some(id), Some(started), Some(labels)) = (it.next(), it.next(), it.next()) else { continue };
        let Some(at) = started_secs(started) else { continue };
        if !runner_labeled(labels) || t.saturating_sub(at) < max_age {
            continue;
        }
        if dry {
            println!("gc: dry-run, would remove stale container {id}");
            n += 1;
        } else if run_timeout(DOCKER, &["rm", "-f", "-v", id], DOCKER_QUERY_WAIT_SECS).map(|r| r.0 == 0).unwrap_or(false) {
            println!("gc: removed stale container {id}");
            n += 1;
        }
    }
    n
}

fn drop_oldest(items: Vec<Item>, root: &Path, used: &mut u64, goal: u64, dry: bool, what: &str, measure: &dyn Fn() -> u64, protect_secs: u64, t: u64) {
    let mut items: Vec<Item> = items.into_iter().filter(|i| t.saturating_sub(i.used) >= protect_secs).collect();
    items.sort_by_key(|i| i.used);
    for it in items {
        if *used <= goal {
            break;
        }
        if drop_item(root, &it, dry) {
            println!("gc: {what} removed {}", it.path.display());
            *used = measure();
        }
    }
}

fn purge_trash(slots: &Path, dry: bool) -> usize {
    let mut n = 0;
    for s in slot_dirs(slots) {
        let Some(_l) = try_lock(&s.join("lock")) else { continue };
        let Ok(rd) = fs::read_dir(s.join("runner")) else { continue };
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with(TRASH_PREFIX) && remove(slots, &e.path(), dry) {
                println!("gc: trash removed {}", e.path().display());
                n += 1;
            }
        }
    }
    n
}

fn lock_all_slots(slots: &Path) -> Option<Vec<File>> {
    slot_dirs(slots).iter().map(|s| try_lock(&s.join("lock"))).collect()
}

fn wipe_caches(root: &Path, dir: &Path, keep: &[String], dry: bool) -> usize {
    let mut n = 0;
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "target" || keep.contains(&name) {
            continue;
        }
        if name == "public" && dir == root {
            n += wipe_caches(root, &e.path(), keep, dry);
        } else if remove(root, &e.path(), dry) {
            println!("gc: cache removed {}", e.path().display());
            n += 1;
        }
    }
    n
}

fn root_used() -> u64 {
    used_mb("/")
}

fn target_roots(cache: &Path) -> Vec<PathBuf> {
    vec![cache.to_path_buf(), cache.join("public")]
}

fn exec(cfg: &Config, dry: bool) -> i32 {
    let g = &cfg.gc;
    let slots = PathBuf::from(&cfg.wsl.slots_dir);
    let cache = PathBuf::from(&cfg.wsl.cache_dir);
    let t = now();
    let warm = g.warm_hours * HOUR;
    let before = used_mb("/");
    let mut diag = 0;
    for s in slot_dirs(&slots) {
        diag += trim_diag(&s, t, g.diag_days, dry);
    }
    let outside = PathBuf::from(&cfg.wsl.outside_dir);
    for s in slot_dirs(&outside) {
        diag += trim_diag(&s, t, g.diag_days, dry);
        // An outside slot nobody used for that long gives back everything: work, caches, home.
        if t.saturating_sub(mtime(&s.join("repo"))) > g.workspace_idle_days * DAY {
            if let Some(_l) = try_lock(&s.join("lock")) {
                if !dry {
                    if let Err(e) = crate::door::close(&s.join("cache")) {
                        eprintln!("gc: kept {}: {e}", s.display());
                        continue;
                    }
                }
                for sub in ["runner/_work", "runner/_keep", "cache", "cache.pr", "home", "tmp"] {
                    let p = s.join(sub);
                    if p.exists() && remove(&outside, &p, dry) {
                        println!("gc: idle outside slot: removed {}", p.display());
                    }
                }
            }
        }
    }
    let trash = purge_trash(&slots, dry);
    for it in all_workspaces(&slots).iter().filter(|w| t.saturating_sub(w.used) > g.workspace_idle_days * DAY) {
        if drop_item(&slots, it, dry) {
            println!("gc: idle workspace removed {}", it.path.display());
        }
    }
    let longest = cfg.class.iter().map(|c| c.max_secs).max().unwrap_or(0);
    let stale = stale_containers(longest + STALE_CONTAINER_GRACE_SECS, t, dry);
    docker(&["container", "prune", "-f", "--filter", "until=24h"], dry);
    let mut used = used_mb("/");
    if used > g.max_used_mb {
        println!("gc: pressure used_mb={used} max_used_mb={}", g.max_used_mb);
        docker(&["image", "prune", "-f"], dry);
        docker(&["builder", "prune", "-f", "--keep-storage", &format!("{}MB", g.builder_keep_mb)], dry);
        docker(&["volume", "prune", "-f"], dry);
        used = used_mb("/");
        for root in target_roots(&cache) {
            drop_oldest(target_items(&root), &root, &mut used, g.resume_used_mb, dry, "target pool", &root_used, warm, t);
        }
        drop_oldest(all_workspaces(&slots), &slots, &mut used, g.resume_used_mb, dry, "workspace", &root_used, warm, t);
        drop_oldest(all_workspaces(&outside), &outside, &mut used, g.resume_used_mb, dry, "workspace of a fork's pull requests", &root_used, warm, t);
    }
    if used > g.emergency_used_mb {
        println!("gc: emergency used_mb={used} emergency_used_mb={}", g.emergency_used_mb);
        docker(&["system", "prune", "-f"], dry);
        match lock_all_slots(&slots) {
            Some(_held) => {
                wipe_caches(&cache, &cache, &g.keep_cache, dry);
                // What pull requests wrote over the caches. No job runs, and the next slot
                // mounts the overlay again.
                let pr = PathBuf::from(format!("{}.pr", cache.display()));
                for upper in [pr.join("upper"), pr.join("public/upper")] {
                    for e in fs::read_dir(&upper).into_iter().flatten().flatten() {
                        if remove(&pr, &e.path(), dry) {
                            println!("gc: cache removed {}", e.path().display());
                        }
                    }
                }
            }
            None => println!("gc: caches kept, a job is running"),
        }
        for s in slot_dirs(&slots) {
            if let Some(_l) = try_lock(&s.join("lock")) {
                for sub in ["_tool", "_actions"] {
                    let p = s.join("runner/_work").join(sub);
                    if p.exists() && remove(&slots, &p, dry) {
                        println!("gc: removed {}", p.display());
                    }
                }
            }
        }
        for root in target_roots(&cache) {
            drop_oldest(target_items(&root), &root, &mut used, g.resume_used_mb, dry, "target pool", &root_used, 0, t);
        }
        drop_oldest(all_workspaces(&slots), &slots, &mut used, g.resume_used_mb, dry, "workspace", &root_used, 0, t);
        used = used_mb("/");
    }
    println!("gc: used_before_mb={before} used_after_mb={used} diag_removed={diag} trash_removed={trash} stale_containers={stale} dry={dry}");
    if used > g.max_used_mb {
        eprintln!("gc: still above max_used_mb after cleaning: base usage exceeds the cap");
        return 3;
    }
    0
}

/// One thing the pool keeps in the distro, as `ci-pool clean` lists it.
#[derive(Debug, PartialEq)]
pub struct Kept {
    pub path: PathBuf,
    pub what: String,
    /// Set when nothing needs it any more: why.
    pub leftover: Option<String>,
    /// The lock that says a job is using it; `None` for what all slots share.
    lock: Option<PathBuf>,
    /// The caches whose pull request overlays must be unmounted before this can go.
    overlays_of: Vec<PathBuf>,
}

/// Users named `<prefix><number>` in a passwd file.
pub fn outside_users(passwd: &str, prefix: &str) -> Vec<(String, usize)> {
    passwd.lines().filter_map(|l| l.split(':').next()).filter_map(|n| Some((n.to_string(), n.strip_prefix(prefix)?.parse().ok()?))).collect()
}

/// Everything under the pool's directories. `served` says whether a repository still names
/// the pool; an outside slot whose repository left is a leftover.
pub fn kept(cfg: &Config, served: &dyn Fn(&str) -> bool) -> Vec<Kept> {
    let w = &cfg.wsl;
    let cache = PathBuf::from(&w.cache_dir);
    let pr = PathBuf::from(format!("{}.pr", w.cache_dir));
    let mut out = vec![
        Kept { path: PathBuf::from(&w.slots_dir), what: "work directories of the repositories' own jobs".into(), leftover: None, lock: None, overlays_of: vec![] },
        Kept { path: cache.clone(), what: "caches".into(), leftover: None, lock: None, overlays_of: vec![] },
        Kept { path: pr, what: "what pull requests wrote over the caches".into(), leftover: None, lock: None, overlays_of: vec![cache] },
    ];
    for s in slot_dirs(Path::new(&w.outside_dir)) {
        let repo = fs::read_to_string(s.join("repo")).map(|r| r.trim().to_string()).unwrap_or_default();
        let leftover = (!repo.is_empty() && !served(&repo)).then(|| format!("{repo} no longer names the pool"));
        out.push(Kept { what: format!("slot of pull requests from forks, last used by {}", if repo.is_empty() { "nothing" } else { &repo }), leftover, lock: Some(s.join("lock")), overlays_of: vec![s.join("cache")], path: s });
    }
    out.retain(|k| k.path.exists());
    out
}

fn du_mb(p: &Path) -> u64 {
    run_timeout("/usr/bin/du", &["-sxm", &p.to_string_lossy()], 600).and_then(|(_, o)| o.split_whitespace().next()?.parse().ok()).unwrap_or(0)
}

/// `guest-clean [--apply] [--all]`: lists what the pool keeps in the distro. With --apply it
/// removes the leftovers, with --apply --all everything (for taking the pool off a machine).
/// An overlay is unmounted before its directories go; anything a running job holds stays.
pub fn clean(config: String, apply: bool, all: bool) -> i32 {
    let cfg = match config::load(&config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("guest-clean: {e}");
            return 2;
        }
    };
    let (apply, all) = (apply, all);
    let served = |repo: &str| cfg.repos.iter().any(|r| r.eq_ignore_ascii_case(repo)) || repo.split('/').next().is_some_and(|o| cfg.orgs.iter().any(|x| x.eq_ignore_ascii_case(o)));
    let items = kept(&cfg, &served);
    // What all slots share can go only when no slot at all is in use.
    let idle = lock_all_slots(Path::new(&cfg.wsl.slots_dir)).is_some() && lock_all_slots(Path::new(&cfg.wsl.outside_dir)).is_some();
    for k in &items {
        let mut mounts = Vec::new();
        for cache in &k.overlays_of {
            match crate::door::mounts_of(cache) {
                Ok(paths) => mounts.extend(paths),
                Err(e) => {
                    eprintln!("guest-clean: {e}");
                    return 2;
                }
            }
        }
        let mut line = format!("{}: {} MB, {}", k.path.display(), du_mb(&k.path), k.what);
        if !mounts.is_empty() {
            line.push_str(&format!(", {} overlay mounted", mounts.len()));
        }
        if let Some(why) = &k.leftover {
            line.push_str(&format!("  <- leftover: {why}"));
        }
        if apply && (all || k.leftover.is_some()) {
            let free = match &k.lock {
                Some(l) => try_lock(l).is_some(),
                None => idle,
            };
            if !free {
                line.push_str("  (kept: a job is using it)");
            } else {
                if let Err(e) = k.overlays_of.iter().try_for_each(|c| crate::door::close(c)) {
                    eprintln!("guest-clean: kept {}: {e}", k.path.display());
                    return 2;
                }
                let root = k.path.parent().unwrap_or(Path::new("/")).to_path_buf();
                line.push_str(if remove(&root, &k.path, false) { "  (removed)" } else { "  (NOT removed)" });
            }
        }
        println!("{line}");
    }
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    for (name, idx) in outside_users(&passwd, &cfg.wsl.outside_user) {
        let has_slot = Path::new(&cfg.wsl.outside_dir).join(idx.to_string()).exists();
        let mut line = format!("user {name}: runs pull requests from forks in outside slot {idx}{}", if has_slot { "" } else { "  <- leftover: its slot is gone" });
        if apply && (all || !has_slot) && !Path::new(&cfg.wsl.outside_dir).join(idx.to_string()).exists() {
            let ok = run_timeout("/usr/sbin/userdel", &[&name], 60).map(|r| r.0 == 0).unwrap_or(false);
            line.push_str(if ok { "  (removed)" } else { "  (NOT removed)" });
        }
        println!("{line}");
    }
    0
}

/// The most entries looked at in one slot's `_keep`: a check that runs often must not walk a
/// whole `node_modules`. It goes level by level, so what a job's container left as root (whole
/// trees, from their top directories down) is met long before the budget is spent.
const FOREIGN_BUDGET: usize = 20_000;

/// For each idle slot, the first file under its `_keep` that does not belong to `uid`, the
/// job's user: such a tree comes back into a checkout and the job cannot change it.
pub fn foreign_kept(slots: &Path, uid: u32) -> Vec<(PathBuf, PathBuf)> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    for s in slot_dirs(slots) {
        let Some(_idle) = try_lock(&s.join("lock")) else { continue };
        let mut queue = std::collections::VecDeque::from([s.join("runner/_keep")]);
        let mut looked = 0;
        'slot: while let Some(dir) = queue.pop_front() {
            for e in fs::read_dir(&dir).into_iter().flatten().flatten() {
                looked += 1;
                let Ok(md) = fs::symlink_metadata(e.path()) else { continue };
                if md.uid() != uid {
                    out.push((s.clone(), e.path()));
                    break 'slot;
                }
                if md.is_dir() {
                    queue.push_back(e.path());
                }
                if looked >= FOREIGN_BUDGET {
                    break 'slot;
                }
            }
        }
    }
    out
}

/// What `forget` did: slots emptied of the repository, slots left because a job holds them.
#[derive(Debug, Default, PartialEq)]
pub struct Forgotten {
    pub emptied: usize,
    pub busy: usize,
}

/// Whose checkout a work directory holds, read from the checkout's own git settings: the
/// `owner/name` its remote points at, lower case. None when there is no checkout to ask.
fn checkout_of(ws: &Path) -> Option<String> {
    let name = ws.file_name()?;
    let text = fs::read_to_string(ws.join(name).join(".git/config")).ok()?;
    text.lines().filter_map(|l| l.trim().strip_prefix("url")).find_map(|l| {
        let url = l.trim_start().strip_prefix('=')?.trim().trim_end_matches('/');
        let url = url.strip_suffix(".git").unwrap_or(url);
        let mut parts = url.rsplit(['/', ':']);
        let (name, owner) = (parts.next()?, parts.next()?);
        (!name.is_empty() && !owner.is_empty()).then(|| format!("{owner}/{name}").to_ascii_lowercase())
    })
}

/// Removes what the slots keep of one repository: its directory under `_work` and under
/// `_keep` (installed packages and build state parked for the next job), both named after the
/// repository. Whose they are is asked of the checkout itself, not of the slot's marker: the
/// marker names only the slot's latest job, and a slot keeps the directories of the
/// repositories it served before, and of every repository of an account whose runners it
/// serves. Where no checkout is left to ask, the marker decides. Another owner's repository
/// of the same name stays. Only while no job holds the slot's lock. Caches, which many
/// repositories share, stay. A slot counts as emptied when something was there to remove.
pub fn forget(slots: &Path, repo: &str, dry: bool) -> Forgotten {
    let mut out = Forgotten::default();
    let Some((owner, name)) = repo.split_once('/') else { return out };
    let named = |base: &Path| fs::read_dir(base).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))).collect::<Vec<_>>();
    for s in slot_dirs(slots) {
        let (work, keep) = (named(&s.join("runner/_work")), named(&s.join("runner/_keep")));
        let marked = fs::read_to_string(s.join("repo")).is_ok_and(|r| r.trim().eq_ignore_ascii_case(repo) || r.trim().eq_ignore_ascii_case(owner));
        let serves = match work.iter().find_map(|w| checkout_of(w)) {
            Some(whose) => whose.eq_ignore_ascii_case(repo),
            None => marked && !(work.is_empty() && keep.is_empty()),
        };
        if !serves {
            continue;
        }
        let Some(_held) = try_lock(&s.join("lock")) else {
            out.busy += 1;
            continue;
        };
        let mut found = false;
        for p in work.iter().chain(&keep) {
            found |= remove(slots, p, dry);
        }
        out.emptied += found as usize;
    }
    out
}

/// `guest-forget <owner/name>`: `forget`, and one line saying what it did.
pub fn forget_cmd(config: String, repo: String) -> i32 {
    if repo.matches('/').count() != 1 || repo.contains("..") {
        eprintln!("guest-forget: {:?} is not owner/name", repo);
        return 2;
    }
    let cfg = match config::load(&config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("guest-forget: {e}");
            return 2;
        }
    };
    // The slots of its own jobs, and those of pull requests from its forks.
    let (mut emptied, mut busy) = (0, 0);
    for dir in [&cfg.wsl.slots_dir, &cfg.wsl.outside_dir] {
        let f = forget(Path::new(dir), &repo, false);
        emptied += f.emptied;
        busy += f.busy;
    }
    println!("guest-forget repo={} emptied={emptied} busy={busy}", repo);
    0
}

/// What one idle-or-held slot keeps of earlier jobs: its work directories (not the runner's
/// own `_tool`, `_temp` and the like) and what it parked beside them in `_keep`.
pub struct Parked {
    /// Seconds since 1970 of the slot's last acquisition (0: never recorded, so the oldest).
    pub last_used: u64,
    pub held: bool,
    pub parts: Vec<PathBuf>,
    /// Keeps the slot's lock while its parts are removed.
    _lock: Option<File>,
}

/// What `reclaim_kept` did: MB removed, idle slots emptied, held slots that had something.
#[derive(Debug, Default, PartialEq)]
pub struct Freed {
    pub mb: u64,
    pub slots: usize,
    pub busy: usize,
}

fn kept_in(slots: &Path) -> Vec<Parked> {
    slot_dirs(slots)
        .into_iter()
        .map(|s| {
            let dirs = |base: PathBuf, all: bool| -> Vec<PathBuf> {
                fs::read_dir(base).into_iter().flatten().flatten().filter(|e| all || (e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('_'))).map(|e| e.path()).collect()
            };
            let mut parts = dirs(s.join("runner/_work"), false);
            parts.extend(dirs(s.join("runner/_keep"), true));
            parts.sort();
            let lock = try_lock(&s.join("lock"));
            // The marker is rewritten at every acquisition, so its time is the last use.
            let last_used = fs::metadata(s.join("repo")).and_then(|m| m.modified()).map(secs).unwrap_or(0);
            Parked { held: lock.is_none(), last_used, parts, _lock: lock }
        })
        .collect()
}

/// Makes room in the distro: removes what idle slots keep, the slot used longest ago first,
/// until `need_mb` are removed. The next job of such a slot builds from nothing, so no slot
/// is touched once the goal is reached. A slot with nothing kept is skipped and not counted;
/// a held slot is left alone and counted when it had something.
pub fn reclaim_kept(mut slots: Vec<Parked>, need_mb: u64, size: &dyn Fn(&Path) -> u64, remove: &dyn Fn(&Path) -> bool) -> Freed {
    let mut out = Freed { busy: slots.iter().filter(|s| s.held && !s.parts.is_empty()).count(), ..Freed::default() };
    slots.retain(|s| !s.held && !s.parts.is_empty());
    slots.sort_by_key(|s| s.last_used);
    for s in slots {
        if out.mb >= need_mb {
            break;
        }
        let mut any = false;
        for p in &s.parts {
            let mb = size(p);
            if remove(p) {
                out.mb += mb;
                any = true;
            }
        }
        out.slots += any as usize;
    }
    out
}

fn sessions() -> Result<usize, String> {
    crate::session_scan::sessions(Path::new("/proc"), |path| fs::read_link(path))
}

/// `guest-reclaim --need-mb N`: `reclaim_kept` over the slots of its own jobs and those of
/// pull requests from forks, then `fstrim` so the freed blocks are given back to the image.
/// One line says what it did; a failed trim is said in it, not fatal.
pub fn reclaim_cmd(config: String, need_mb: u64) -> i32 {
    let cfg = match config::load(&config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("guest-reclaim: {e}");
            return 2;
        }
    };
    let roots = [PathBuf::from(&cfg.wsl.slots_dir), PathBuf::from(&cfg.wsl.outside_dir)];
    let mut all = Vec::new();
    for r in &roots {
        all.extend(kept_in(r));
    }
    let f = reclaim_kept(all, need_mb, &du_mb, &|p| roots.iter().find(|r| p.starts_with(r)).is_some_and(|r| remove(r, p, false)));
    let trim = run_timeout("/usr/sbin/fstrim", &["-a"], 900).is_some_and(|r| r.0 == 0);
    println!("guest-reclaim freed_mb={} slots={} busy={} {} trim={}", f.mb, f.slots, f.busy, crate::util::sessions_field(&sessions()), if trim { "ok" } else { "failed" });
    0
}

/// `guest-sessions`: the count of commands of someone else in the distro, and nothing else: it reads
/// `/proc` and removes nothing (the restart that waits for an idle distro asks this, not `guest-reclaim`).
pub fn sessions_cmd() -> i32 {
    let n = sessions();
    println!("{}", crate::util::sessions_text(&n));
    match n {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("guest-sessions: {e}");
            1
        }
    }
}

pub fn run(config: String, dry_run: bool) -> i32 {
    match config::load(&config) {
        Ok(cfg) => exec(&cfg, dry_run),
        Err(e) => {
            eprintln!("gc: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("cipool-gc-{name}-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn age(p: &Path, secs_ago: u64) {
        let f = OpenOptions::new().write(true).open(p).unwrap();
        f.set_modified(SystemTime::now() - std::time::Duration::from_secs(secs_ago)).unwrap();
    }

    fn make_ws(slot: &Path, name: &str, secs_ago: u64) -> PathBuf {
        let ws = slot.join("runner/_work").join(name);
        let git = ws.join(name).join(".git");
        fs::create_dir_all(&git).unwrap();
        for f in GIT_MARKERS {
            fs::write(git.join(f), b"x").unwrap();
            age(&git.join(f), secs_ago);
        }
        ws
    }

    #[test]
    fn clean_lists_what_is_kept_and_marks_what_nothing_needs() {
        let d = tmp("kept");
        let mut cfg = config::parse(config::SAMPLE).unwrap();
        cfg.wsl.slots_dir = d.join("slots").display().to_string();
        cfg.wsl.cache_dir = d.join("cache").display().to_string();
        cfg.wsl.outside_dir = d.join("outside").display().to_string();
        for p in ["slots/0", "cache/npm", "cache.pr/upper", "outside/0/cache", "outside/1", "outside/2"] {
            fs::create_dir_all(d.join(p)).unwrap();
        }
        fs::write(d.join("outside/0/repo"), "o/a").unwrap();
        fs::write(d.join("outside/1/repo"), "gone/repo").unwrap();
        let k = kept(&cfg, &|r| r == "o/a");
        let at = |p: &str| k.iter().find(|x| x.path == d.join(p)).unwrap();
        assert_eq!(k.len(), 6);
        assert_eq!(at("cache.pr").overlays_of, vec![d.join("cache")], "its overlay is unmounted before it goes");
        assert!(at("cache.pr").leftover.is_none() && at("cache.pr").lock.is_none());
        assert!(at("outside/0").leftover.is_none());
        assert_eq!(at("outside/0").overlays_of, vec![d.join("outside/0/cache")]);
        assert_eq!(at("outside/1").leftover.as_deref(), Some("gone/repo no longer names the pool"));
        assert!(at("outside/2").leftover.is_none() && at("outside/2").what.contains("nothing"));
        // Nothing there yet: nothing listed.
        cfg.wsl.outside_dir = d.join("none").display().to_string();
        cfg.wsl.cache_dir = d.join("nocache").display().to_string();
        assert_eq!(kept(&cfg, &|_| true).len(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn outside_users_are_told_by_their_name_and_number() {
        let passwd = "root:x:0:0::/root:/bin/bash\nrunner:x:1000:1000::/home/runner:/bin/bash\ncp-out0:x:1001:1001::/x:/bin/bash\ncp-out12:x:1002:1002::/x:/bin/bash\ncp-outer:x:1003:1003::/x:/bin/bash\n";
        assert_eq!(outside_users(passwd, "cp-out"), vec![("cp-out0".to_string(), 0), ("cp-out12".to_string(), 12)]);
    }

    #[test]
    fn safety_check_rejects_escapes() {
        let root = Path::new("/var/ci/slots");
        assert!(is_safe(root, Path::new("/var/ci/slots/0/runner/_work/x")));
        assert!(!is_safe(root, root));
        assert!(!is_safe(root, Path::new("/var/ci")));
        assert!(!is_safe(root, Path::new("/var/ci/slots/../cache")));
        assert!(!is_safe(root, Path::new("/etc")));
    }

    #[test]
    fn workspace_age_follows_git_activity() {
        let slot = tmp("age");
        let ws = make_ws(&slot, "repo", 5000);
        let used = workspace_used(&ws);
        assert!(secs(SystemTime::now()) - used >= 4990);
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn reserved_and_hidden_dirs_are_not_workspaces() {
        let slot = tmp("res");
        make_ws(&slot, "repo", 10);
        for n in ["_tool", "_actions", "_temp", ".uv-envs"] {
            fs::create_dir_all(slot.join("runner/_work").join(n)).unwrap();
        }
        let names: Vec<String> = slot_workspaces(&slot).iter().map(|i| i.path.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["repo"]);
        let _ = fs::remove_dir_all(&slot);
    }

    #[test]
    fn kept_files_of_another_owner_are_found_in_idle_slots_only_and_one_per_slot() {
        use std::os::unix::fs::MetadataExt;
        let root = tmp("foreign");
        for i in 0..3 {
            let deep = root.join(format!("{i}/runner/_keep/app/app/node_modules/.pnpm/pkg/lib"));
            fs::create_dir_all(&deep).unwrap();
            fs::write(deep.join("a.js"), b"x").unwrap();
            fs::write(deep.join("b.js"), b"x").unwrap();
        }
        let me = fs::metadata(&root).unwrap().uid();
        assert!(foreign_kept(&root, me).is_empty(), "everything is the job user's");
        let other = me + 1;
        let busy = try_lock(&root.join("2/lock")).unwrap();
        let found = foreign_kept(&root, other);
        assert_eq!(found.len(), 2, "slot 2 is in use and is not looked at: {found:?}");
        assert_eq!(found.iter().map(|f| f.0.clone()).collect::<Vec<_>>(), [root.join("0"), root.join("1")]);
        assert!(found[0].1.starts_with(root.join("0/runner/_keep")));
        drop(busy);
        assert!(foreign_kept(&root.join("none"), other).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn forgetting_a_repository_empties_only_its_idle_slots_and_leaves_the_caches() {
        let root = tmp("forget");
        let slots = root.join("slots");
        let cache = root.join("cache/npm");
        fs::create_dir_all(&cache).unwrap();
        // Slot 4 serves the whole account and holds two of its repositories; slot 5 serves it
        // too and holds nothing of this one.
        for (i, repo) in ["acme/app", "other/app", "Acme/App", "acme/app", "acme", "acme"].iter().enumerate() {
            let slot = slots.join(i.to_string());
            if i != 5 {
                make_ws(&slot, "app", 10);
                fs::create_dir_all(slot.join("runner/_keep/app/app/node_modules/.bin")).unwrap();
            }
            fs::create_dir_all(slot.join("runner/_work/_tool/node")).unwrap();
            fs::create_dir_all(slot.join("runner/_work/site/site")).unwrap();
            fs::create_dir_all(slot.join("runner/_keep/site/site/node_modules")).unwrap();
            fs::write(slot.join("repo"), repo).unwrap();
        }
        let busy = try_lock(&slots.join("3/lock")).unwrap();
        let preview = forget(&slots, "acme/app", true);
        assert_eq!(preview, Forgotten { emptied: 3, busy: 1 });
        assert!(slots.join("0/runner/_keep/app").exists(), "a dry run removes nothing");
        assert_eq!(forget(&slots, "acme/app", false), Forgotten { emptied: 3, busy: 1 });
        for gone in [0, 2, 4] {
            let s = slots.join(gone.to_string());
            assert!(!s.join("runner/_keep/app").exists() && !s.join("runner/_work/app").exists(), "slot {gone}");
            assert!(s.join("runner/_work/_tool/node").exists(), "the runner's own tools stay");
            assert!(s.join("runner/_work/site/site").exists() && s.join("runner/_keep/site/site/node_modules").exists(), "another repository in the slot stays");
        }
        for stays in [1, 3] {
            let s = slots.join(stays.to_string());
            assert!(s.join("runner/_keep/app/app/node_modules").exists() && s.join("runner/_work/app").exists(), "slot {stays}");
        }
        assert_eq!(forget(&slots, "acme/app", false), Forgotten { emptied: 0, busy: 1 }, "nothing left to remove is not a repair");
        // The marker names only the latest job: a slot that went on to another repository
        // still keeps this one's directories, and the checkout says whose they are.
        let later = slots.join("6");
        let ws = make_ws(&later, "app", 10);
        fs::write(ws.join("app/.git/config"), "[remote \"origin\"]\n\turl = https://github.com/Acme/app\n").unwrap();
        fs::create_dir_all(later.join("runner/_keep/app/app/node_modules")).unwrap();
        fs::write(later.join("repo"), "acme/site").unwrap();
        // Another owner's repository of the same name, in a slot this account's runners used last.
        let theirs = slots.join("7");
        let ws = make_ws(&theirs, "app", 10);
        fs::write(ws.join("app/.git/config"), "[remote \"origin\"]\n\turl = git@github.com:other/app.git\n").unwrap();
        fs::write(theirs.join("repo"), "acme").unwrap();
        assert_eq!(forget(&slots, "acme/app", false), Forgotten { emptied: 1, busy: 1 });
        assert!(!later.join("runner/_work/app").exists() && !later.join("runner/_keep/app").exists());
        assert!(theirs.join("runner/_work/app").exists(), "another owner's repository of the same name stays");
        assert!(cache.exists());
        drop(busy);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reclaiming_empties_the_slot_used_longest_ago_first_and_stops_at_the_goal() {
        let root = tmp("reclaim");
        let slots = root.join("slots");
        // Slot 0 was used last, 1 longest ago, 2 in between, 3 never recorded (counts as oldest),
        // 4 is held, 5 keeps nothing.
        for (i, ago) in [(0, 10), (1, 300), (2, 100), (3, 0), (4, 500), (5, 200)] {
            let slot = slots.join(i.to_string());
            if i != 5 {
                make_ws(&slot, "app", 10);
                fs::create_dir_all(slot.join("runner/_keep/app/app/node_modules")).unwrap();
            }
            fs::create_dir_all(slot.join("runner/_work/_tool/node")).unwrap();
            fs::create_dir_all(slot.join("runner/_work/_temp")).unwrap();
            if ago > 0 {
                fs::write(slot.join("repo"), "acme/app").unwrap();
                age(&slot.join("repo"), ago);
            }
        }
        let held = try_lock(&slots.join("4/lock")).unwrap();
        let mb = |p: &Path| if p.ends_with("runner/_work/app") { 100 } else { 20 };
        let rm = |p: &Path| remove(&slots, p, false);
        // 120 MB per slot: a goal of 200 takes two slots, the oldest two (3 and 1), not the third.
        let f = reclaim_kept(kept_in(&slots), 200, &mb, &rm);
        assert_eq!(f, Freed { mb: 240, slots: 2, busy: 1 });
        for gone in [3, 1] {
            let s = slots.join(gone.to_string());
            assert!(!s.join("runner/_work/app").exists() && !s.join("runner/_keep/app").exists(), "slot {gone}");
        }
        for stays in [0, 2, 4] {
            assert!(slots.join(stays.to_string()).join("runner/_work/app").exists(), "slot {stays}");
        }
        for s in 0..6 {
            let s = slots.join(s.to_string());
            assert!(s.join("runner/_work/_tool/node").exists() && s.join("runner/_work/_temp").exists(), "the runner's own directories stay");
        }
        // A goal nothing can reach empties every idle slot that keeps something, and the slot
        // with nothing is not counted.
        assert_eq!(reclaim_kept(kept_in(&slots), 1_000_000, &mb, &rm), Freed { mb: 240, slots: 2, busy: 1 });
        assert!(!slots.join("0/runner/_work/app").exists() && slots.join("4/runner/_work/app").exists());
        assert_eq!(reclaim_kept(kept_in(&slots), 1_000_000, &mb, &rm), Freed { mb: 0, slots: 0, busy: 1 }, "nothing left to remove");
        drop(held);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn locked_items_survive() {
        let root = tmp("lock");
        let slot = root.join("0");
        let ws = make_ws(&slot, "repo", 10);
        let it = slot_workspaces(&slot).remove(0);
        let held = try_lock(&slot.join("lock")).unwrap();
        assert!(!drop_item(&root, &it, false));
        assert!(ws.exists());
        drop(held);
        assert!(drop_item(&root, &it, false));
        assert!(!ws.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dry_run_removes_nothing() {
        let root = tmp("dry");
        let slot = root.join("0");
        let ws = make_ws(&slot, "repo", 10);
        let it = slot_workspaces(&slot).remove(0);
        assert!(drop_item(&root, &it, true));
        assert!(ws.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oldest_victims_go_first_and_stop_at_goal() {
        let root = tmp("lru");
        let slot = root.join("0");
        let old = make_ws(&slot, "old", 90000);
        let mid = make_ws(&slot, "mid", 5000);
        let new = make_ws(&slot, "new", 10);
        let left = std::cell::Cell::new(100u64);
        let measure = || {
            left.set(left.get() - 30);
            left.get()
        };
        let mut used = 100;
        drop_oldest(slot_workspaces(&slot), &root, &mut used, 50, false, "workspace", &measure, 0, now());
        assert!(!old.exists() && !mid.exists() && new.exists());
        assert_eq!(used, 40);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nothing_removed_when_already_under_goal() {
        let root = tmp("goal");
        let slot = root.join("0");
        let ws = make_ws(&slot, "repo", 90000);
        let mut used = 10;
        drop_oldest(slot_workspaces(&slot), &root, &mut used, 50, false, "workspace", &|| 0, 0, now());
        assert!(ws.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn warm_workspaces_are_protected_unless_forced() {
        let root = tmp("warm");
        let slot = root.join("0");
        let old = make_ws(&slot, "old", 90000);
        let warm = make_ws(&slot, "warm", 600);
        let mut used = 100;
        drop_oldest(slot_workspaces(&slot), &root, &mut used, 0, false, "workspace", &|| 100, 6 * HOUR, now());
        assert!(!old.exists() && warm.exists());
        drop_oldest(slot_workspaces(&slot), &root, &mut used, 0, false, "workspace", &|| 100, 0, now());
        assert!(!warm.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trash_is_purged_only_from_unlocked_slots() {
        let root = tmp("trash");
        let (s0, s1) = (root.join("0"), root.join("1"));
        for s in [&s0, &s1] {
            fs::create_dir_all(s.join("runner/_work.trash.1700000000/x")).unwrap();
            fs::create_dir_all(s.join("runner/_work")).unwrap();
        }
        let held = try_lock(&s1.join("lock")).unwrap();
        assert_eq!(purge_trash(&root, true), 1);
        assert!(s0.join("runner/_work.trash.1700000000").exists());
        assert_eq!(purge_trash(&root, false), 1);
        assert!(!s0.join("runner/_work.trash.1700000000").exists());
        assert!(s1.join("runner/_work.trash.1700000000").exists());
        assert!(s0.join("runner/_work").exists());
        drop(held);
        assert_eq!(purge_trash(&root, false), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_wipe_keeps_target_and_listed_dirs_including_public() {
        let cache = tmp("wipe");
        for d in ["uv", "npm", "target/o_a/0", "public/uv", "public/npm", "public/target/x/0"] {
            fs::create_dir_all(cache.join(d)).unwrap();
        }
        let keep = vec!["uv".to_string()];
        assert_eq!(wipe_caches(&cache, &cache, &keep, true), 2);
        assert!(cache.join("npm").exists());
        assert_eq!(wipe_caches(&cache, &cache, &keep, false), 2);
        assert!(!cache.join("npm").exists() && !cache.join("public/npm").exists());
        assert!(cache.join("uv").exists() && cache.join("public/uv").exists());
        assert!(cache.join("target/o_a/0").exists() && cache.join("public/target/x/0").exists());
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn all_slots_must_be_free_to_wipe_caches() {
        let root = tmp("lockall");
        for i in 0..3 {
            fs::create_dir_all(root.join(i.to_string())).unwrap();
        }
        let one = try_lock(&root.join("1/lock")).unwrap();
        assert!(lock_all_slots(&root).is_none());
        drop(one);
        assert_eq!(lock_all_slots(&root).unwrap().len(), 3);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn runner_labels_are_six_hex_chars() {
        assert!(runner_labeled(r#"{"1a2b3c":""}"#));
        assert!(runner_labeled(r#"{"com.x":"y","ABCDEF":""}"#));
        assert!(!runner_labeled(r#"{"1a2b3":""}"#));
        assert!(!runner_labeled(r#"{"1a2b3g":""}"#));
        assert!(!runner_labeled("null"));
        assert!(!runner_labeled("{}"));
        assert!(!runner_labeled("garbage"));
    }

    #[test]
    fn container_start_times_parse_with_fractions() {
        assert_eq!(started_secs("2026-12-14T05:33:21.123456789Z"), parse_iso("2026-12-14T05:33:21Z"));
        assert!(started_secs("2026-12-14T05:33:21.123456789Z").is_some());
        assert!(started_secs("bad").is_none());
    }

    #[test]
    fn target_pool_lock_names() {
        let cache = tmp("tp");
        let d = cache.join("target/o_a/3");
        fs::create_dir_all(&d).unwrap();
        let items = target_items(&cache);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].lock, cache.join("target/o_a/3.lock"));
        let _ = fs::remove_dir_all(&cache);
    }

    #[test]
    fn diag_trim_keeps_recent_files() {
        let slot = tmp("diag");
        let d = slot.join("runner/_diag");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("old.log"), b"x").unwrap();
        fs::write(d.join("new.log"), b"x").unwrap();
        age(&d.join("old.log"), 10 * DAY);
        assert_eq!(trim_diag(&slot, now(), 3, false), 1);
        assert!(!d.join("old.log").exists() && d.join("new.log").exists());
        let _ = fs::remove_dir_all(&slot);
    }
}
