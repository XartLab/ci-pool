//! The files a queue keeps in the state directory: the state of each queue (`<repo>@<base>.json`) and the
//! list of the queues that are open (`open.json`). Both are written whole and renamed into place; a file
//! that cannot be read is moved aside as `.unread`, where `doctor` keeps finding it.

use crate::core::State;
use crate::keep::Keep;
use crate::Repo;

pub(crate) fn state_path(dir: &str, repo: &str, base: &str) -> String {
    format!("{dir}/{}.json", format!("{repo}@{base}").replace(['/', '\\', ':'], "_"))
}

/// The version of the state file this program writes. A file with no version is 0. A program
/// reads files of its own version or older, and refuses a newer one rather than empty it: what
/// a newer program wrote may hold batches in flight this one would not know to stop.
pub(crate) const STATE_VERSION: u32 = 1;

/// The state of a queue. No file is a queue with nothing in flight. A file written by a newer
/// program is an error (the queue is not opened: update this program). A file that cannot be read is
/// moved aside as `<file>.unread` (by a queue that writes: a dry run moves nothing, the file stays where it is and
/// the queue it shows starts empty), where `doctor` keeps finding it until a person has looked, and
/// the queue starts empty: what it knew of batches in flight is gone, so its test branches may stay,
/// and the pull requests that still carry the label are found again from GitHub.
pub(crate) fn load_state(path: &str, write: bool, say: &mut dyn FnMut(String)) -> Result<State, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        // No file: a first start, or a state that was wiped. Either way what a stopped queue left open is looked for once.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(State { recover: true, ..State::default() }),
        Err(e) => return Err(format!("{path} cannot be read: {e}")),
    };
    let value: Result<serde_json::Value, _> = serde_json::from_str(&text);
    if let Some(v) = value.as_ref().ok().and_then(|v| v["version"].as_u64()).filter(|v| *v > STATE_VERSION as u64) {
        return Err(format!("{path} was written by a newer merge queue (state version {v}; this one reads up to {STATE_VERSION}): update this program, or move the file away to start the queue empty"));
    }
    match value.and_then(serde_json::from_value) {
        Ok(s) => Ok(s),
        Err(e) => {
            let aside = format!("{path}.unread");
            let moved = if write { std::fs::rename(path, &aside).map(|()| format!("moved to {aside}")).unwrap_or_else(|e| format!("and could not be moved aside: {e}")) } else { format!("left where it is, a dry run moves nothing (a queue that writes moves it to {aside})") };
            say(format!("the state of this queue could not be read ({e}), {moved}; it starts empty, so branches of a batch that was under test may stay"));
            Ok(State::lost())
        }
    }
}

/// The state files a start could not read, moved aside.
pub fn unread_states(dir: &str) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path().to_string_lossy().replace('\\', "/")).filter(|p| p.ends_with(".json.unread") && !p.ends_with("/open.json.unread")).collect();
    found.sort();
    found
}

/// The state of every queue in the directory, by name (the state file's).
fn states(dir: &str) -> Vec<(String, State)> {
    let mut found: Vec<(String, State)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| Some((p.file_stem()?.to_string_lossy().into_owned(), serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?)))
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// The queues that go on one batch at a time because their base branch is red since a merge of pull requests
/// nothing tested together (`core::Doubt`), or a test of it said nothing: the queue name (the state file's) and what
/// to say. Nothing in the queue will mend that: a person has to, or the base has to change.
pub fn red_bases(dir: &str) -> Vec<(String, String)> {
    states(dir).into_iter().filter_map(|(name, s)| Some((name, s.doubt.red.map(|r| r.words()).or_else(|| s.doubt.unsure.map(|u| u.words()))?))).collect()
}

/// The queues whose base branch refuses the merge commits they make (`core::NoMerge`): the queue name and what to
/// say, with what GitHub said and what to change.
pub fn merge_refused(dir: &str) -> Vec<(String, String)> {
    states(dir).into_iter().filter_map(|(name, s)| Some((name, s.no_merge?.words()))).collect()
}

/// The queues that cannot land at all, because even the fast-forward of their base branch is refused for a reason that
/// is a property of it (`core::State::no_land`): the queue name and what to say.
pub fn cannot_land(dir: &str) -> Vec<(String, String)> {
    states(dir).into_iter().filter_map(|(name, s)| Some((name, s.no_land?.words_land()))).collect()
}

/// The merge protections writes that failed so often they were given up, one sentence each, read
/// from the saved states of the queues in `dir` (for `doctor`).
pub fn protection_failures(dir: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (name, st) in states(dir).into_iter().filter(|(name, _)| name.contains('@')) {
        for (n, f) in st.failed.iter().filter(|(_, f)| f.given_up) {
            out.push(format!("{name}: #{n} after {} tries ({})", f.tries, f.why));
        }
        for (n, since) in crate::core::unread_needs(&st.unread_pending, crate::now()) {
            out.push(format!("{name}: #{n} left a batch for something that cannot be read, unread since {since}; a new commit or taking the label off and on starts over"));
        }
        // A comment that cannot be written does not hold the check run back; it is said here.
        for (n, w) in st.written.iter().filter(|(_, w)| !w.comment_why.is_empty()) {
            out.push(format!("{name}: #{n} comment not written, tried again hourly ({})", w.comment_why));
        }
    }
    out
}

/// What a state file holds: the state, with the version of this program.
pub(crate) fn state_text(s: &State) -> Result<String, String> {
    let mut v = serde_json::to_value(s).map_err(|e| e.to_string())?;
    v["version"] = STATE_VERSION.into();
    serde_json::to_string_pretty(&v).map_err(|e| e.to_string())
}

/// A state written whole, the way the queue writes it (`Keep::state`).
#[cfg(test)]
pub(crate) fn save_state(path: &str, s: &State) -> Result<(), String> {
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, state_text(s)?).map_err(|e| format!("write {tmp}: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp}: {e}"))
}

/// The queues that were open when the list was last written. After a restart they are opened
/// again: one whose pull requests all left while nothing was running would otherwise never be
/// found by the label search, and its branches and its batch in flight would stay.
///
/// No file is a first start. A file that cannot be read or understood is an error: it is moved
/// aside, where `unread_list` (and through it `doctor`) keeps finding it until a person has
/// looked, because the queues it named are not opened again.
pub(crate) fn load_open(dir: &str, keep: &dyn Keep) -> Result<Vec<Repo>, String> {
    let path = format!("{dir}/open.json");
    let why = match std::fs::read_to_string(&path) {
        Ok(t) => match serde_json::from_str(&t) {
            Ok(v) => return Ok(v),
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => e.to_string(),
    };
    let aside = format!("{path}.unread");
    let moved = keep.open_aside(&path, &aside).map(|()| format!("moved to {aside}")).unwrap_or_else(|e| format!("and could not be moved aside: {e}"));
    Err(format!("the list of queues open before this start could not be read ({why}), {moved}; their branches may stay"))
}

/// The list of open queues a start could not read, if one is lying there.
pub fn unread_list(dir: &str) -> Option<String> {
    let aside = format!("{dir}/open.json.unread");
    std::path::Path::new(&aside).exists().then_some(aside)
}

/// The (repository, base branch) queues that were open when the list was last written: read
/// only, nothing is moved aside. For commands that check a name against what the queue serves.
pub fn open_queues(dir: &str) -> Vec<(String, String)> {
    let list: Vec<Repo> = std::fs::read_to_string(format!("{dir}/open.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    list.into_iter().filter_map(|r| Some((r.name, r.base?))).collect()
}

/// A short stable text for the `[queue]` settings a loop works with, kept in its status file so
/// that `doctor` can tell a loop that runs with something other than the file says.
pub fn settings_signature(set: &crate::Settings) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in format!("{set:?}").bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}
