//! Config keys that are being retired, one table. A deprecated key still works and is warned
//! about wherever the file is read (`config validate`, `doctor`); a removed key is refused with
//! the change to make, not only the nearest known key. The same entry goes into `CHANGELOG.md`
//! (Deprecated, then Removed) with its replacement and its earliest removal date, which is at
//! least `MIN_NOTICE_DAYS` after the day it was deprecated.

use super::Problem;

/// Days a deprecated key keeps working, at least.
pub const MIN_NOTICE_DAYS: i64 = 90;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Works until `removed_from` (`YYYY-MM-DD`, the earliest day it may go); `since` is the day it was deprecated.
    Deprecated { since: &'static str, removed_from: &'static str },
    Removed,
    /// Sunset: still there, only bugs are fixed, nothing replaces it. `instead` says what to know.
    Maintenance,
}

/// `key` is a dotted path as the schema writes it (`queue.old`, `class[].old`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retired {
    pub key: &'static str,
    pub stage: Stage,
    /// What to write instead.
    pub instead: &'static str,
}

/// What is retired now. An entry is added here and to `CHANGELOG.md` together.
pub const TABLE: &[Retired] = &[];

fn days(date: &str) -> Option<i64> {
    let mut p = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (p.next()??, p.next()??, p.next()??);
    if p.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    Some(era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy)
}

/// What is wrong with an entry itself: a deprecation must give at least `MIN_NOTICE_DAYS` of notice.
pub fn entry_problem(r: &Retired) -> Option<String> {
    let Stage::Deprecated { since, removed_from } = r.stage else { return None };
    match (days(since), days(removed_from)) {
        (Some(a), Some(b)) if b - a >= MIN_NOTICE_DAYS => None,
        (Some(_), Some(_)) => Some(format!("`{}` is removed less than {MIN_NOTICE_DAYS} days after it is deprecated", r.key)),
        _ => Some(format!("`{}` has a date that is not YYYY-MM-DD", r.key)),
    }
}

/// `a[1].b` as `a[].b`, the way the table names a key inside an array of tables.
fn generic(path: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for c in path.chars() {
        match c {
            '[' => {
                skipping = true;
                out.push('[');
            }
            ']' => {
                skipping = false;
                out.push(']');
            }
            _ if skipping => {}
            c => out.push(c),
        }
    }
    out
}

fn find<'a>(table: &'a [Retired], path: &str) -> Option<&'a Retired> {
    let g = generic(path);
    table.iter().find(|r| r.key == g)
}

/// The change a removed key needs, when `path` is one.
pub fn removed_fix(table: &[Retired], path: &str) -> Option<String> {
    let r = find(table, path).filter(|r| r.stage == Stage::Removed)?;
    Some(format!("`{}` was removed: {} (CHANGELOG.md, Removed)", r.key, r.instead))
}

/// Every key written in `text` as a concrete path (`class[1].mem_mb`).
fn written(v: &toml::Value, path: &str, out: &mut Vec<String>) {
    match v {
        toml::Value::Table(t) => {
            for (k, v) in t {
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                out.push(p.clone());
                written(v, &p, out);
            }
        }
        toml::Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| written(v, &format!("{path}[{i}]"), out)),
        _ => {}
    }
}

/// A warning for each deprecated key (and a note for each key in maintenance) the file still writes:
/// what to write instead and the earliest day it stops working. Keys that already are removed are not here: they are refused.
pub fn deprecations(table: &[Retired], text: &str) -> Vec<Problem> {
    let Ok(t) = text.parse::<toml::Table>() else { return Vec::new() };
    let mut paths = Vec::new();
    written(&toml::Value::Table(t), "", &mut paths);
    let mut out = Vec::new();
    for p in paths {
        match find(table, &p) {
            Some(Retired { key, stage: Stage::Deprecated { removed_from, .. }, instead }) => out.push(Problem {
                at: super::line_of(text, &p),
                key: p,
                message: format!("deprecated: `{key}` stops working on {removed_from} at the earliest"),
                fix: format!("{instead} (CHANGELOG.md, Deprecated)"),
            }),
            Some(Retired { key, stage: Stage::Maintenance, instead }) => out.push(Problem {
                at: super::line_of(text, &p),
                key: p,
                message: format!("in maintenance: `{key}` gets bug fixes only and nothing new"),
                fix: format!("{instead} (docs/stability.md, Sunset)"),
            }),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: Retired = Retired { key: "queue.old_limit", stage: Stage::Removed, instead: "use `queue.limit` instead" };
    const SOON: Retired = Retired { key: "class[].old_mem", stage: Stage::Deprecated { since: "2026-01-01", removed_from: "2026-04-15" }, instead: "use `mem_mb`" };

    #[test]
    fn a_removed_key_is_told_the_change_to_make_and_a_key_in_an_array_of_tables_is_found() {
        assert_eq!(removed_fix(&[OLD], "queue.old_limit").as_deref(), Some("`queue.old_limit` was removed: use `queue.limit` instead (CHANGELOG.md, Removed)"));
        assert_eq!(removed_fix(&[OLD], "queue.other"), None);
        assert_eq!(removed_fix(&[SOON], "class[3].old_mem"), None, "a deprecated key is not refused");
        let removed_in_array = Retired { key: "class[].gone", ..OLD };
        assert!(removed_fix(&[removed_in_array], "class[2].gone").is_some());
    }

    #[test]
    fn a_deprecated_key_still_written_is_warned_with_its_line_its_date_and_its_replacement() {
        let text = "owners = [\"a\"]\n\n[[class]]\nrepo = \"x\"\nold_mem = 5\n";
        let w = deprecations(&[SOON], text);
        assert_eq!(w.len(), 1, "{w:?}");
        assert_eq!((w[0].key.as_str(), w[0].at), ("class[0].old_mem", Some(5)));
        assert!(w[0].message.contains("2026-04-15") && w[0].fix.contains("use `mem_mb`"), "{:?}", w[0]);
        assert!(deprecations(&[SOON], "owners = [\"a\"]\n").is_empty());
        assert!(deprecations(&[OLD], "[queue]\nold_limit = 1\n").is_empty(), "a removed key is refused elsewhere, not warned");
    }

    #[test]
    fn a_key_in_maintenance_is_said_to_get_fixes_only() {
        let m = Retired { key: "queue.old", stage: Stage::Maintenance, instead: "no replacement; write nothing new with it" };
        let w = deprecations(&[m], "[queue]\nold = 1\n");
        assert_eq!(w.len(), 1);
        assert!(w[0].message.contains("bug fixes only") && w[0].fix.contains("Sunset") && w[0].at == Some(2), "{:?}", w[0]);
        assert_eq!(removed_fix(&[m], "queue.old"), None);
    }

    #[test]
    fn every_entry_gives_ninety_days_of_notice_and_the_table_itself_is_sound() {
        assert_eq!(entry_problem(&SOON), None, "104 days");
        let short = Retired { stage: Stage::Deprecated { since: "2026-01-01", removed_from: "2026-03-31" }, ..SOON };
        assert!(entry_problem(&short).unwrap().contains("less than 90 days"));
        let bad = Retired { stage: Stage::Deprecated { since: "soon", removed_from: "2026-03-31" }, ..SOON };
        assert!(entry_problem(&bad).unwrap().contains("YYYY-MM-DD"));
        assert!(TABLE.iter().filter_map(entry_problem).next().is_none());
    }
}
