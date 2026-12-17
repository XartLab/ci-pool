//! What the pool does to stay in order without anyone asking: follow GitHub's runner version,
//! take back what it created for repositories that left, and know the machine's real limits.
use crate::config::Config;
use crate::gh::Gh;
use crate::scaleset;
use serde_json::Value;

/// Where a distro's disk image lives, from the (name, BasePath) pairs registered under `Lxss`.
pub fn distro_dir(distros: &[(String, String)], distro: &str) -> Option<String> {
    distros.iter().find(|(n, _)| n.eq_ignore_ascii_case(distro)).map(|(_, p)| p.trim_start_matches(r"\\?\").to_string())
}

/// (directory, image size in MB, free MB on that drive) for the distro's disk.
pub fn distro_disk(distro: &str) -> Option<(String, u64, u64)> {
    let dir = distro_dir(&crate::winsys::wsl_distros(), distro)?;
    let size = std::fs::metadata(format!("{dir}/ext4.vhdx")).map(|m| m.len() / 1_048_576).unwrap_or(0);
    let free = crate::winsys::free_disk_mb(&dir)?;
    Some((dir, size, free))
}

/// The commands diskpart is given to compact an image: `attach` ends with it detached again.
pub fn diskpart_script(image: &str, compact: bool) -> String {
    let select = format!("select vdisk file=\"{image}\"\r\n");
    if compact {
        format!("{select}attach vdisk readonly\r\ncompact vdisk\r\ndetach vdisk\r\n")
    } else {
        format!("{select}detach vdisk\r\n")
    }
}

/// Runs `attempt` until it works, at most `tries` times. The image stays in use for a while
/// after WSL is told to stop (measured: about 75 s), so a failure is expected at first. After
/// each failure `undo` runs (an attach that got through must not stay), then `pause`. Ok is
/// the number of attempts it took; Err is the last failure.
fn compact_retrying(tries: u32, attempt: &mut dyn FnMut() -> Result<Result<(), String>, String>, undo: &mut dyn FnMut() -> Result<(), String>, pause: &mut dyn FnMut(), out_of_time: &mut dyn FnMut() -> bool) -> Result<u32, String> {
    let mut last = String::from("no attempt was made");
    for n in 1..=tries {
        if n > 1 && out_of_time() {
            return Err(format!("{last} (gave up after {n} attempts: the time allowed for compacting is over)"));
        }
        // Only a completed diskpart command can report an image still in use.
        match attempt() {
            Ok(Ok(())) => return Ok(n),
            Ok(Err(e)) => last = e,
            Err(e) => {
                undo().map_err(|detach| format!("{e}; detach failed: {detach}"))?;
                return Err(e);
            }
        }
        undo().map_err(|e| format!("{last}; detach failed: {e}"))?;
        if n < tries {
            pause();
        }
    }
    Err(last)
}

const COMPACT_TRIES: u32 = 13;
const COMPACT_PAUSE_SECS: u64 = 10;
/// The whole of compacting (the guest's removals, the stop, every try, each of which may take half an hour) is over after this long
/// from the moment the distro was closed to jobs (`wsl::Closed::held_for`), not from the moment `diskpart` began: the distro is not
/// kept stopped for hours with nothing said.
pub const COMPACT_DEADLINE_SECS: u64 = 7200;
/// What is left after the deadline for the last try (at least a minute is given it), the stop and the sync that opens the distro again.
/// A distro closed longer than the deadline and this is a matter for a person (`attend.rs`): a run within its limits never gets there.
pub const CLOSED_ATTENTION_SECS: u64 = COMPACT_DEADLINE_SECS + 600;

/// The longest the next `diskpart` may run: what is left of the deadline of `COMPACT_DEADLINE_SECS` (counted from the closing of the
/// distro, `held_secs`), at least a minute and at most half an hour.
pub fn diskpart_limit_secs(held_secs: u64) -> u64 {
    COMPACT_DEADLINE_SECS.saturating_sub(held_secs).clamp(60, 1800)
}

/// The whole time allowed for compacting is over.
pub fn compact_time_is_over(held_secs: u64) -> bool {
    held_secs >= COMPACT_DEADLINE_SECS
}

/// Gives the space freed inside the distro back to its drive: stops the distro (only it, never
/// `wsl --shutdown`, which would take other distros down) and compacts its image with diskpart,
/// which needs an elevated process. Returns the image size in MB before and after. `diskpart_started` hears the process id of every
/// `diskpart` before it runs: it may outlive this program, and what holds the image has to be written down first.
pub fn compact_image(cfg: &Config, stop: &crate::wsl::Stop, diskpart_started: &dyn Fn(u32) -> Result<(), String>) -> Result<(u64, u64), String> {
    let (dir, before, _) = distro_disk(&cfg.wsl.distro).ok_or_else(|| format!("cannot find the disk image of distro {}", cfg.wsl.distro))?;
    let image = format!("{dir}/ext4.vhdx").replace('/', "\\");
    crate::wsl::terminate_distro(cfg, stop)?;
    let files = [(format!("{}/compact.txt", cfg.state_dir), true), (format!("{}/compact-detach.txt", cfg.state_dir), false)];
    for (f, compact) in &files {
        std::fs::write(f, diskpart_script(&image, *compact)).map_err(|e| format!("cannot write {f}: {e}"))?;
    }
    let run = |file: &str| -> Result<Result<(), String>, String> {
        // The last try may not run past the whole time allowed.
        let left = diskpart_limit_secs(stop.held_for().as_secs());
        let o = crate::util::run_compaction(file, std::time::Duration::from_secs(left), diskpart_started)?;
        if o.code == Some(0) {
            return Ok(Ok(()));
        }
        let text = crate::wsl::decode(&o.stdout);
        let tail: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).rev().take(2).collect();
        Ok(Err(format!("diskpart exit {:?}: {}", o.code, tail.into_iter().rev().collect::<Vec<_>>().join(" "))))
    };
    let result = compact_retrying(COMPACT_TRIES, &mut || run(&files[0].0), &mut || {
        if let Err(e) = run(&files[1].0)? {
            crate::log!("detach: {e}");
        }
        Ok(())
    }, &mut || std::thread::sleep(std::time::Duration::from_secs(COMPACT_PAUSE_SECS)), &mut || compact_time_is_over(stop.held_for().as_secs()));
    for (f, _) in &files {
        let _ = std::fs::remove_file(f);
    }
    result?;
    let after = std::fs::metadata(&image).map(|m| m.len() / 1_048_576).unwrap_or(before);
    Ok((before, after))
}

/// (version, sha256) of the Linux x64 package in a runner release.
pub fn latest_runner(release: &Value) -> Option<(String, String)> {
    let v = release["tag_name"].as_str()?.trim_start_matches('v').to_string();
    let name = format!("actions-runner-linux-x64-{v}.tar.gz");
    let sha = release["assets"].as_array()?.iter().find(|a| a["name"].as_str() == Some(&name))?["digest"].as_str()?.strip_prefix("sha256:")?.to_string();
    let ok = !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') && sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit());
    ok.then_some((v, sha))
}

pub fn installed_runner(cfg: &Config) -> Result<String, String> {
    let out = crate::setup::root(&cfg.wsl.distro, &["readlink", "-f", &cfg.wsl.runner_dir], None, 60)?;
    Ok(out.trim().rsplit('/').next().unwrap_or("").to_string())
}

/// Bring the runner package to GitHub's latest. Returns what happened.
pub fn runner_update(cfg: &Config, gh: &Gh, apply: bool) -> Result<String, String> {
    let rel: Value = serde_json::from_slice(gh.get("/repos/actions/runner/releases/latest")?.body()).map_err(|e| e.to_string())?;
    let (v, sha) = latest_runner(&rel).ok_or("the latest runner release has no Linux x64 package with a sha256")?;
    let have = installed_runner(cfg)?;
    if have == v {
        return Ok(format!("runner {v} is installed and is the latest"));
    }
    if !apply {
        return Ok(format!("runner {have} is installed, {v} is the latest"));
    }
    let env = [format!("RUNNER_V={v}"), format!("RUNNER_SHA={sha}")];
    crate::setup::root(&cfg.wsl.distro, &["/usr/bin/env", &env[0], &env[1], "/bin/sh", "-s"], Some(crate::setup::RUNNER.as_bytes().to_vec()), 900)?;
    Ok(format!("runner updated {have} -> {v}"))
}

/// `ci-pool runner-update [--check] [--config FILE]`
pub fn runner_cmd(config: &str, check: bool) -> i32 {
    let step = crate::settings::load_cfg(config).and_then(|c| {
        let gh = Gh::for_program(crate::gh::token(&c.host.gh)?, &c.host.gh);
        Ok(format!("{}\n{}", runner_update(&c, &gh, !check)?, crate::winslot::runner_update(&c, &gh, !check)?))
    });
    match step {
        Ok(m) => {
            println!("{m}");
            0
        }
        Err(e) => {
            eprintln!("runner-update: {e}");
            1
        }
    }
}

/// The scale sets this install created, as (scope, name): the only record of what exists on
/// GitHub for a repository after it has left the config.
pub fn served_path(cfg: &Config) -> String {
    format!("{}/served.json", cfg.state_dir)
}

pub fn read_served(cfg: &Config) -> Vec<(String, String)> {
    std::fs::read_to_string(served_path(cfg)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn write_served(cfg: &Config, sets: &[(String, String)]) {
    let _ = crate::util::write_atomic(served_path(cfg), serde_json::to_string(sets).unwrap_or_default().as_bytes());
}

pub fn leftovers(recorded: &[(String, String)], wanted: &[(String, String)]) -> Vec<(String, String)> {
    recorded.iter().filter(|r| !wanted.contains(r)).cloned().collect()
}

pub fn wanted_sets(cfg: &Config) -> Vec<(String, String)> {
    crate::sched::scale_sets(cfg).into_iter().map(|d| (d.repo, d.name)).collect()
}

/// Delete recorded scale sets the config no longer asks for (`all`: every recorded one).
/// Returns one line per scale set. Without `apply` nothing is deleted.
pub fn sweep(cfg: &Config, token: &str, all: bool, apply: bool) -> Vec<String> {
    let recorded = read_served(cfg);
    let gone = if all { recorded.clone() } else { leftovers(&recorded, &wanted_sets(cfg)) };
    let mut kept: Vec<(String, String)> = recorded.iter().filter(|r| !gone.contains(r)).cloned().collect();
    let mut lines = Vec::new();
    for (scope, name) in gone {
        if !apply {
            lines.push(format!("would delete scale set {scope}/{name}"));
            kept.push((scope, name));
            continue;
        }
        let c = scaleset::Client::new(&scope, token);
        match c.find_scale_set(cfg.wsl.runner_group, &name).and_then(|s| s.map(|s| c.delete_scale_set(s.id)).transpose()) {
            Ok(found) => lines.push(format!("{scope}/{name}: {}", if found.is_some() { "scale set deleted" } else { "already gone" })),
            Err(e) => {
                lines.push(format!("{scope}/{name}: {e}"));
                kept.push((scope, name));
            }
        }
    }
    if apply {
        write_served(cfg, &kept);
    }
    lines
}

/// `ci-pool clean [--apply] [--all] [--config FILE]`: everything this install keeps, in every
/// place it keeps it, and what is left over. Deletes only with --apply; --all also takes back
/// what is still in use (for removing the pool from a machine).
/// `ci-pool enter owner/name [--slot N] [--fork] [--mem-mb M] [--cmd STR] [--config FILE]`:
/// a shell where the repository's last job ran, with that job's user, environment, view of
/// the files and limits. The slot is held meanwhile; the memory counts inside the pool's slice.
#[cfg(windows)]
pub fn enter_cmd(config: &str, repo: String, win: bool, slot: Option<usize>, mem_mb: Option<u64>, cmd: Option<String>, fork: bool) -> i32 {
    let Some(repo) = Some(&repo).filter(|r| !r.starts_with("--") && r.contains('/')).cloned() else {
        eprintln!("usage: ci-pool enter owner/name [--slot N] [--fork | --win] [--mem-mb M] [--cmd STR] [--config FILE]");
        return 2;
    };
    let path = config.to_string();
    let program = crate::config::gh_of(&path);
    let loaded = match crate::gh::token(&program) {
        Ok(t) => crate::settings::load_full(&path, &Gh::for_program(t, &program)).map(|x| x.0).or_else(|_| crate::settings::load_cfg(&path)),
        Err(_) => crate::settings::load_cfg(&path),
    };
    let cfg = match loaded {
        Ok(c) => c,
        Err(e) => {
            eprintln!("enter: {e}");
            return 2;
        }
    };
    if win {
        // The scene of a job that ran on Windows itself.
        let Some(class) = cfg.class.iter().find(|c| c.windows && (c.repo == "*" || c.repo.eq_ignore_ascii_case(&repo))) else {
            eprintln!("enter: no class runs on Windows");
            return 2;
        };
        return match crate::winslot::enter(&cfg, &repo, class, slot, mem_mb.unwrap_or(class.mem_mb).min(cfg.win.mem_budget_mb.max(1)), cmd.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("enter: {e}");
                70
            }
        };
    }
    let class = &cfg.class[crate::sched::pick_class(&cfg, &repo, &[])];
    let spec = crate::wsl::SlotSpec {
        id: crate::util::now_ms(),
        public: cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(&repo)),
        repo,
        mem_max_mb: mem_mb.unwrap_or(class.mem_mb).min(if cfg.host.mem_budget_mb == 0 { u64::MAX } else { cfg.host.mem_budget_mb }),
        threads: class.threads,
        targets: class.targets,
        max_secs: 8 * 3600,
        cpus: String::new(),
        real_paths: class.real_paths,
        outside: fork,
    };
    match crate::wsl::enter(&cfg, &spec, slot, cmd.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("enter: {e}");
            1
        }
    }
}

#[derive(serde::Serialize, Debug, PartialEq)]
pub struct CleanFile {
    pub path: String,
    pub kb: u64,
    /// A stale temporary file or the test history of a repository the pool no longer serves.
    pub leftover: bool,
    #[serde(skip)]
    remove_error: Option<String>,
}

#[derive(serde::Serialize, Debug, PartialEq)]
pub struct CleanDisk {
    pub dir: String,
    pub image_mb: u64,
    pub free_mb: u64,
}

#[derive(serde::Serialize, Debug, PartialEq)]
pub struct CleanScaleSet {
    pub scope: String,
    pub name: String,
    /// The repository no longer names the pool, so the set is left over.
    pub repository_left: bool,
}

/// Everything this install keeps, in the places it keeps it. `apply` and `all` are what
/// `clean --apply --all` would do: without `apply` nothing is deleted and the lines say what would be.
#[derive(serde::Serialize, Debug, PartialEq)]
pub struct CleanList {
    pub state_dir: String,
    pub files: Vec<CleanFile>,
    pub windows_dir: String,
    pub windows: Vec<String>,
    pub distro: String,
    pub guest: Vec<String>,
    pub guest_error: Option<String>,
    pub disk: Option<CleanDisk>,
    pub scale_sets: Vec<CleanScaleSet>,
    pub sweep: Vec<String>,
}

/// `cfg` includes what discovery found. A private repository covered by an organization
/// scale set need not have its own entry in `repos`.
fn state_files(cfg: &Config, apply: bool) -> Vec<CleanFile> {
    let state_dir = &cfg.state_dir;
    let served: std::collections::HashSet<String> = cfg.repos.iter().map(|r| crate::flaky::seen::file_name(r)).collect();
    let mut files: Vec<CleanFile> = Vec::new();
    for dir in [state_dir.to_string(), format!("{state_dir}/queue")] {
        let stale: Vec<std::path::PathBuf> = crate::util::stale_temps(std::path::Path::new(&dir)).into_iter().map(|(p, _)| p).collect();
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten().filter(|e| e.path().is_file()) {
            let path = e.path();
            let name = path.strip_prefix(state_dir).expect("entry under the state directory").to_string_lossy().replace('\\', "/");
            let departed = name.strip_prefix("seen-").and_then(|s| s.strip_suffix(".bin")).and_then(|s| s.split_once("__")).is_some_and(|(owner, _)| {
                !served.contains(&name) && !cfg.orgs.iter().any(|org| org.eq_ignore_ascii_case(owner))
            });
            // A queue's saved state set aside when its repository was lost (`<file>.json.lost`) is
            // kept for the repository's return; once a newer state exists beside it, nothing uses it.
            let superseded = path.extension().is_some_and(|x| x == "lost") && path.with_extension("").is_file();
            let leftover = departed || superseded || stale.contains(&path);
            let kb = e.metadata().map(|m| m.len()).unwrap_or(0).div_ceil(1024);
            let remove_error = if leftover && apply { std::fs::remove_file(&path).err().map(|e| e.to_string()) } else { None };
            files.push(CleanFile { path: name, kb, leftover, remove_error });
        }
    }
    files
}

pub fn clean_list(cfg: &Config, token: &str, apply: bool, all: bool) -> Result<CleanList, String> {
    let mut files = state_files(cfg, apply);
    // What the update keeps: the previous program, and what a cut-short update left.
    files.extend(crate::update::kept(cfg, apply)?.into_iter().map(|(path, kb, leftover)| CleanFile { path, kb, leftover, remove_error: None }));
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let windows = crate::winslot::clean(cfg, apply, all);
    // The distro itself knows what is there, what is mounted and what a job holds.
    let (guest, guest_error) = match crate::wsl::guest_clean(cfg, apply, all) {
        Ok(t) => (t.lines().map(str::to_string).collect(), None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let disk = distro_disk(&cfg.wsl.distro).map(|(dir, image_mb, free_mb)| CleanDisk { dir, image_mb, free_mb });
    let recorded = read_served(cfg);
    let wanted = wanted_sets(cfg);
    let scale_sets = recorded.iter().map(|r| CleanScaleSet { scope: r.0.clone(), name: r.1.clone(), repository_left: !wanted.contains(r) }).collect();
    let sweep = sweep(cfg, token, all, apply);
    Ok(CleanList { state_dir: cfg.state_dir.clone(), files, windows_dir: cfg.win.dir.clone(), windows, distro: cfg.wsl.distro.clone(), guest, guest_error, disk, scale_sets, sweep })
}

pub fn clean_cmd(config: &str, apply: bool, all: bool, win: bool) -> i32 {
    let path = config.to_string();
    let (apply, all) = (apply, all);
    // `--win`: only what jobs on Windows keep. With `--all` the rest of this command takes
    // the pool off the machine; a full drive needs less than that.
    if win {
        return match crate::settings::load_cfg(&path) {
            Ok(cfg) => {
                println!("jobs on Windows: {}", cfg.win.dir);
                crate::winslot::clean(&cfg, apply, all).iter().for_each(|l| println!("  {l}"));
                if !apply {
                    println!("nothing was deleted (add --apply; with --all every slot and cache no job holds)");
                }
                0
            }
            Err(e) => {
                eprintln!("clean: {e}");
                2
            }
        };
    }
    let program = crate::config::gh_of(&path);
    let token = match crate::gh::token(&program) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("clean: {e}");
            return 3;
        }
    };
    let cfg = match crate::settings::load_full(&path, &Gh::for_program(token.clone(), &program)) {
        Ok((c, _)) => c,
        Err(e) => {
            eprintln!("clean: {e}");
            return 2;
        }
    };
    let l = match clean_list(&cfg, &token, apply, all) {
        Ok(list) => list,
        Err(e) => { eprintln!("blocked: clean: {e}"); return 1; }
    };
    println!("1. this machine: {}", l.state_dir);
    for f in &l.files {
        let note = if !f.leftover { "" } else if f.path.ends_with(".bin") { "  <- its repository left" } else if f.path.ends_with(".lost") { "  <- a saved state a newer one replaced" } else { "  <- left by a write that was killed" };
        println!("   {} ({} KB){note}", f.path, f.kb);
        if let Some(e) = &f.remove_error {
            eprintln!("clean: could not remove {}/{}: {e}", l.state_dir, f.path);
        }
    }
    println!("   jobs on Windows: {}", l.windows_dir);
    for line in &l.windows {
        println!("     {line}");
    }
    println!("2. the {} distro:", l.distro);
    for line in &l.guest {
        println!("   {line}");
    }
    if let Some(e) = &l.guest_error {
        println!("   cannot look: {e} | run `ci-pool setup` to install the current guest program");
    }
    if let Some(d) = &l.disk {
        println!("   disk image {}/ext4.vhdx: {} MB, {} MB free on that drive", d.dir, d.image_mb, d.free_mb);
    }
    println!("3. GitHub: scale sets this install created");
    for r in &l.scale_sets {
        println!("   {}/{}{}", r.scope, r.name, if r.repository_left { "  <- its repository left" } else { "" });
    }
    if l.scale_sets.is_empty() {
        println!("   none recorded (the supervisor has not created any)");
    }
    for line in &l.sweep {
        println!("   {line}");
    }
    println!("4. each repository: its workflows name the pool (`runs-on: {}`); the merge queue removes its own branches when a queue empties", cfg.wsl.scale_set);
    if !apply {
        println!("nothing was deleted (add --apply)");
    }
    i32::from(l.files.iter().any(|f| f.remove_error.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diskpart_is_given_what_is_left_of_the_time_since_the_closing_and_compacting_is_over_with_it() {
        assert_eq!((diskpart_limit_secs(0), diskpart_limit_secs(3_000), diskpart_limit_secs(7_000), diskpart_limit_secs(7_199), diskpart_limit_secs(9_000)), (1800, 1800, 200, 60, 60));
        assert_eq!((compact_time_is_over(7_199), compact_time_is_over(7_200), compact_time_is_over(70_000)), (false, true, true));
        // The attention entry is later than that by what follows the last try, so a run within its limits does not raise it.
        assert!(CLOSED_ATTENTION_SECS >= COMPACT_DEADLINE_SECS + 60 + 60 + 60);
    }

    #[test]
    fn compacting_is_tried_again_while_the_image_is_in_use_and_never_left_attached() {
        // (fails before it works, tries) -> (result, undo runs, pauses)
        let run = |fails: u32, tries: u32| {
            let (mut left, mut undone, mut paused) = (fails, 0, 0);
            let r = compact_retrying(tries, &mut || Ok(if left == 0 { Ok(()) } else { left -= 1; Err(format!("in use {left}")) }), &mut || { undone += 1; Ok(()) }, &mut || paused += 1, &mut || false);
            (r, undone, paused)
        };
        assert_eq!(run(0, 13), (Ok(1), 0, 0));
        assert_eq!(run(2, 13), (Ok(3), 2, 2));
        // Never works: the last failure comes back, every failure was undone, no pause after the last.
        assert_eq!(run(99, 3), (Err("in use 96".to_string()), 3, 2));
        // Before: 13 tries of up to half an hour each, hours with nothing said. Past the time allowed no further try is made.
        let (mut tried, over) = (0, std::cell::Cell::new(false));
        let r = compact_retrying(13, &mut || { tried += 1; over.set(true); Ok(Err("in use".into())) }, &mut || Ok(()), &mut || {}, &mut || over.get());
        assert_eq!(tried, 1);
        assert!(r.unwrap_err().contains("the time allowed for compacting is over"));
        let s = diskpart_script(r"E:\wsl\acme\ext4.vhdx", true);
        assert_eq!(s.lines().collect::<Vec<_>>(), ["select vdisk file=\"E:\\wsl\\acme\\ext4.vhdx\"", "attach vdisk readonly", "compact vdisk", "detach vdisk"]);
        assert_eq!(diskpart_script("X:\\i.vhdx", false).lines().last(), Some("detach vdisk"));
    }

    #[test]
    fn a_distro_is_found_among_the_registered_ones() {
        let reg = [("other".to_string(), "\\\\?\\C:\\a".to_string()), ("rocky10".to_string(), "E:\\wsl\\rocky10".to_string())];
        assert_eq!(distro_dir(&reg, "Rocky10").as_deref(), Some("E:\\wsl\\rocky10"));
        assert_eq!(distro_dir(&reg, "other").as_deref(), Some("C:\\a"));
        assert_eq!(distro_dir(&reg, "none"), None);
    }

    #[test]
    fn the_latest_runner_needs_a_package_and_a_checksum() {
        let sha = "f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599";
        let rel = serde_json::json!({"tag_name": "v2.339.0", "assets": [{"name": "actions-runner-osx-x64-2.339.0.tar.gz", "digest": "sha256:00"}, {"name": "actions-runner-linux-x64-2.339.0.tar.gz", "digest": format!("sha256:{sha}")}]});
        assert_eq!(latest_runner(&rel), Some(("2.339.0".into(), sha.into())));
        assert_eq!(latest_runner(&serde_json::json!({"tag_name": "v2.339.0", "assets": [{"name": "actions-runner-linux-x64-2.339.0.tar.gz"}]})), None);
        assert_eq!(latest_runner(&serde_json::json!({"tag_name": "v2;rm", "assets": [{"name": "actions-runner-linux-x64-2;rm.tar.gz", "digest": format!("sha256:{sha}")}]})), None);
    }

    #[test]
    fn leftovers_are_recorded_sets_nobody_asks_for() {
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(leftovers(&[s("o/a", "cp"), s("o/b", "cp"), s("o/b", "cp-docker")], &[s("o/a", "cp"), s("o/b", "cp")]), vec![s("o/b", "cp-docker")]);
    }

    #[test]
    fn clean_lists_departed_seen_files_and_removes_only_those_with_apply() {
        let dir = std::env::temp_dir().join(format!("cipool-clean-seen-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(dir.join("queue")).unwrap();
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        cfg.owners = vec!["me".into(), "Org".into()];
        cfg.repos.push("Me/Still.Here".into());
        cfg.orgs.push("Org".into());
        let gone = "seen-me__gone.bin";
        let kept = ["seen-o__a.bin", "seen-me__still.here.bin", "seen-org__private.bin", "seen-me__gone.bin.bad", "queue/seen-me__gone.bin"];
        for name in kept.into_iter().chain([gone]) {
            std::fs::write(dir.join(name), b"history").unwrap();
        }
        let listed = state_files(&cfg, false);
        assert_eq!(listed.len(), kept.len() + 1);
        assert_eq!(listed.iter().filter(|f| f.leftover).map(|f| f.path.as_str()).collect::<Vec<_>>(), [gone]);
        assert!(dir.join(gone).exists(), "listing deletes nothing");
        state_files(&cfg, true);
        assert!(!dir.join(gone).try_exists().unwrap());
        for name in kept {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"history", "{name}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn clean_lists_what_a_killed_write_left_and_removes_it_only_with_apply() {
        let dir = std::env::temp_dir().join(format!("cipool-clean-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        for (name, aged) in [("tests.json", false), ("tests.json.77-3.tmp", true), ("status.json.77-4.tmp", false)] {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            if aged {
                f.set_modified(old).unwrap();
            }
        }
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().replace('\\', "/");
        let listed = state_files(&cfg, false);
        let left: Vec<&str> = listed.iter().filter(|f| f.leftover).map(|f| f.path.as_str()).collect();
        assert_eq!((listed.len(), left), (3, vec!["tests.json.77-3.tmp"]), "a write in progress is not a leftover");
        assert!(dir.join("tests.json.77-3.tmp").exists(), "listing deletes nothing");
        state_files(&cfg, true);
        assert!(!dir.join("tests.json.77-3.tmp").exists() && dir.join("status.json.77-4.tmp").exists() && dir.join("tests.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_lists_a_lost_state_only_when_a_newer_one_replaced_it() {
        let dir = std::env::temp_dir().join(format!("cipool-clean-lost-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(dir.join("queue")).unwrap();
        for name in ["o_a@main.json.lost", "o_b@main.json.lost", "o_b@main.json"] {
            std::fs::File::create(dir.join("queue").join(name)).unwrap();
        }
        let d = dir.to_string_lossy().replace('\\', "/");
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = d;
        let mut left: Vec<String> = state_files(&cfg, false).into_iter().filter(|f| f.leftover).map(|f| f.path).collect();
        left.sort();
        assert_eq!(left, ["queue/o_b@main.json.lost"], "o/a may still come back and take its state; o/b has a newer one");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
