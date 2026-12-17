//! The ways a file is cut into units (`units`): by line, by TOML table, by blank-line block, by
//! indentation (YAML, Gemfile.lock), by top-level statement (Python). Each `merge_*` takes the three
//! versions of a file and returns the merged text, or why it cannot be.
use super::merge3::{merge_text, Mode};
use super::units::{join, merge_units, three, Inner, Split, Unit};

fn unit(key: impl Into<String>, text: impl Into<String>) -> Unit {
    Unit { key: key.into(), text: text.into() }
}

fn both_changed(_: &Unit, _: &Unit, _: &Unit) -> Result<String, String> {
    Err("both sides changed it".into())
}

fn run(base: &Split, ours: &Split, theirs: &Split, inner: Inner) -> Result<String, String> {
    merge_units(base, ours, theirs, inner).map(|(head, texts)| join(&head, &texts))
}

fn text_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

// ---- by line --------------------------------------------------------------------------------

fn split_lines(text: &str, key_of: fn(&str) -> String) -> Split {
    // One unit for each line: counted before a unit is made, so that a file of a million short lines
    // never becomes a million units.
    if text.bytes().filter(|b| *b == b'\n').count() > super::units::MAX_UNITS {
        return Split::too_many();
    }
    Split::new(String::new(), text_lines(text).into_iter().map(|l| unit(key_of(l), l)).collect())
}

/// Each line is an entry with a key (`go.sum`, `requirements.txt`, `go.mod`, `Gemfile`): what both
/// added stays, a line both changed is left.
pub fn merge_keyed_lines(base: &str, ours: &str, theirs: &str, key_of: fn(&str) -> String) -> Result<String, String> {
    run(&split_lines(base, key_of), &split_lines(ours, key_of), &split_lines(theirs, key_of), &both_changed)
}

pub fn key_go_sum(line: &str) -> String {
    line.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

pub fn key_requirement(line: &str) -> String {
    let l = line.trim();
    if l.is_empty() || l.starts_with(['#', '-']) {
        return l.to_string();
    }
    let name: String = l.chars().take_while(|c| !"=<>~!;[ @,#".contains(*c)).collect();
    name.to_lowercase().replace('_', "-")
}

pub fn key_go_mod(line: &str) -> String {
    let mut w = line.split_whitespace();
    match (w.next(), w.next()) {
        (Some(d @ ("require" | "replace" | "exclude" | "retract")), Some(m)) if m != "(" => format!("{d} {m}"),
        (Some(d), _) => d.to_string(),
        _ => String::new(),
    }
}

pub fn key_gemfile(line: &str) -> String {
    line.split_whitespace().take(2).collect::<Vec<_>>().join(" ").trim_end_matches(',').to_string()
}

// ---- by TOML table --------------------------------------------------------------------------

fn toml_value(unit: &str, key: &str) -> Option<String> {
    unit.lines().find_map(|l| l.trim().strip_prefix(key)?.trim_start().strip_prefix('=').map(|v| v.trim().trim_matches('"').to_string()))
}

/// Cargo.lock, poetry.lock, Cargo.toml, pyproject.toml: a table starts at a line that begins with
/// `[`. A `[[package]]` is named by its `name` (and its `version` where the name comes twice).
fn split_toml(text: &str) -> Split {
    let lines = text_lines(text);
    let starts: Vec<usize> = (0..lines.len()).filter(|i| lines[*i].starts_with('[')).collect();
    let head: String = lines[..starts.first().copied().unwrap_or(lines.len())].concat();
    let pieces: Vec<(&str, String)> = starts.iter().enumerate().map(|(n, s)| (lines[*s].trim(), lines[*s..starts.get(n + 1).copied().unwrap_or(lines.len())].concat())).collect();
    let name_of = |h: &str, t: &str| if h.starts_with("[[") { toml_value(t, "name") } else { None };
    let mut count: std::collections::BTreeMap<String, usize> = Default::default();
    for (h, t) in &pieces {
        if let Some(n) = name_of(h, t) {
            *count.entry(format!("{h} {n}")).or_insert(0) += 1;
        }
    }
    let units = pieces
        .iter()
        .map(|(h, t)| match name_of(h, t) {
            Some(n) if count[&format!("{h} {n}")] > 1 => unit(format!("{h} {n}@{}", toml_value(t, "version").unwrap_or_default()), t.clone()),
            Some(n) => unit(format!("{h} {n}"), t.clone()),
            None => unit(*h, t.clone()),
        })
        .collect();
    Split::new(head, units)
}

/// The key of a line that starts a `key = value` entry (not a comment, a continuation or a header).
fn entry_key(l: &str) -> Option<String> {
    if l.trim().is_empty() || l.starts_with(['#', ' ', '\t', '[', ']', '}', ')']) {
        return None;
    }
    let k = l.split_once('=')?.0.trim().trim_matches(['"', '\'']);
    (!k.is_empty()).then(|| k.to_string())
}

/// The `key = value` entries of one table: an entry runs to the next line that starts another.
fn split_entries(table: &str) -> Split {
    let lines = text_lines(table);
    let starts: Vec<usize> = (1..lines.len()).filter(|i| entry_key(lines[*i]).is_some()).collect();
    let units = starts.iter().enumerate().map(|(n, s)| unit(entry_key(lines[*s]).unwrap_or_default(), lines[*s..starts.get(n + 1).copied().unwrap_or(lines.len())].concat())).collect();
    Split::new(lines[..starts.first().copied().unwrap_or(lines.len())].concat(), units)
}

fn merge_entries(b: &Unit, o: &Unit, t: &Unit) -> Result<String, String> {
    run(&split_entries(&b.text), &split_entries(&o.text), &split_entries(&t.text), &both_changed)
}

/// A TOML file by table, a table both sides changed by its `key = value` entries (so two
/// dependencies added to one table both stay). With `by_entry` (a lockfile) a package both sides
/// changed is left whole instead.
pub fn merge_toml_tables(base: &str, ours: &str, theirs: &str, by_entry: bool) -> Result<String, String> {
    let whole = |_: &Unit, o: &Unit, _: &Unit| Err(format!("both sides changed {}", crate::conflict::code(o.key.strip_prefix("[[").and_then(|k| k.split_once("]] ")).map_or(o.key.as_str(), |x| x.1))));
    run(&split_toml(base), &split_toml(ours), &split_toml(theirs), if by_entry { &whole } else { &merge_entries })
}

// ---- by blank-line block --------------------------------------------------------------------

/// yarn.lock: a block is a run of lines up to the blank line after it; its first line names it.
fn split_blocks(text: &str) -> Split {
    let mut units: Vec<Unit> = Vec::new();
    let (mut cur, mut blank_seen) = (String::new(), false);
    for l in text_lines(text) {
        crate::conflict::guard::tick();
        let blank = l.trim().is_empty();
        if !blank && blank_seen {
            let key = cur.lines().next().unwrap_or("").trim().to_string();
            units.push(unit(key, std::mem::take(&mut cur)));
            blank_seen = false;
        }
        blank_seen |= blank;
        cur.push_str(l);
    }
    if !cur.is_empty() {
        let key = cur.lines().next().unwrap_or("").trim().to_string();
        units.push(unit(key, cur));
    }
    Split::new(String::new(), units)
}

pub fn merge_blocks(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    run(&split_blocks(base), &split_blocks(ours), &split_blocks(theirs), &both_changed)
}

// ---- by indentation -------------------------------------------------------------------------

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

fn is_comment(line: &str) -> bool {
    line.trim_start().starts_with('#')
}

pub fn key_yaml(line: &str) -> String {
    let t = line.trim();
    match t.find(':') {
        Some(i) if !t.starts_with('-') && (i + 1 == t.len() || t[i + 1..].starts_with(' ')) => t[..i].to_string(),
        _ => t.to_string(),
    }
}

pub fn key_gem_lock(line: &str) -> String {
    let t = line.trim();
    t.split(" (").next().unwrap_or(t).to_string()
}

/// The lines at the smallest indentation are the units; the lines under one (deeper, or blank) go
/// with it, and so do the comment lines just above it.
fn split_indent(text: &str, key_of: fn(&str) -> String) -> Split {
    let lines = text_lines(text);
    let stmt = |l: &str| !l.trim().is_empty() && !is_comment(l);
    let Some(min) = lines.iter().filter(|l| stmt(l)).map(|l| indent(l)).min() else { return Split::new(text.to_string(), Vec::new()) };
    let starts: Vec<usize> = (0..lines.len()).filter(|i| stmt(lines[*i]) && indent(lines[*i]) == min).collect();
    let mut from: Vec<usize> = Vec::new();
    for (n, s) in starts.iter().enumerate() {
        let floor = if n == 0 { 0 } else { starts[n - 1] + 1 };
        let mut f = *s;
        while f > floor && is_comment(lines[f - 1]) && indent(lines[f - 1]) <= min {
            f -= 1;
        }
        from.push(f);
    }
    let units = starts.iter().enumerate().map(|(n, s)| unit(key_of(lines[*s]), lines[from[n]..from.get(n + 1).copied().unwrap_or(lines.len())].concat())).collect();
    Split::new(lines[..from[0]].concat(), units)
}

/// A unit's first statement line (with the comments above it) and what comes under it.
fn lead(text: &str) -> (String, String) {
    let lines = text_lines(text);
    if lines.is_empty() {
        return (String::new(), String::new());
    }
    let at = lines.iter().position(|l| !l.trim().is_empty() && !is_comment(l)).unwrap_or(0);
    (lines[..=at.min(lines.len().saturating_sub(1))].concat(), lines[(at + 1).min(lines.len())..].concat())
}

fn merge_tree(base: &str, ours: &str, theirs: &str, key_of: fn(&str) -> String, levels: usize, depth: usize) -> Result<String, String> {
    let inner = |b: &Unit, o: &Unit, t: &Unit| {
        let ((lb, rb), (lo, ro), (lt, rt)) = (lead(&b.text), lead(&o.text), lead(&t.text));
        let l = three(&lb, &lo, &lt).ok_or("both sides changed its first line")?;
        // The units `levels` down are entries (a job, a package, a gem): kept whole, never
        // merged field by field, where a mix of the two sides' lines is neither side's entry.
        if depth >= levels {
            return Err("both sides changed it".into());
        }
        Ok(format!("{l}{}", merge_tree(&rb, &ro, &rt, key_of, levels, depth + 1)?))
    };
    run(&split_indent(base, key_of), &split_indent(ours, key_of), &split_indent(theirs, key_of), &inner)
}

/// A YAML file (a GitHub Actions workflow, pnpm-lock.yaml) or Gemfile.lock by its nesting: the
/// keys under a key both sides changed are merged on their own, `levels` deep. The entries at that
/// depth (a job, a package, a gem with what it needs) are the units: one both sides changed is left.
pub fn merge_indented(base: &str, ours: &str, theirs: &str, key_of: fn(&str) -> String, levels: usize) -> Result<String, String> {
    merge_tree(base, ours, theirs, key_of, levels, 0)
}

// ---- Python ---------------------------------------------------------------------------------

fn triple_quotes(line: &str) -> usize {
    line.matches("\"\"\"").count() + line.matches("'''").count()
}

fn python_key(stmt: &str) -> String {
    let t = stmt.trim();
    let named = |kw: &str| t.strip_prefix(kw).map(|r| format!("{} {}", kw.trim_end(), r.trim_start().split(['(', ':', ' ', '[']).next().unwrap_or("")));
    if let Some(k) = named("def ").or_else(|| named("async def ")).or_else(|| named("class ")) {
        return k;
    }
    if t.starts_with("import ") || t.starts_with("from ") {
        return t.to_string();
    }
    match t.split_once('=') {
        Some((l, r)) if !r.starts_with('=') && !l.contains(['(', '[', '"', '\'']) && !l.ends_with(['!', '<', '>']) => format!("assign {}", l.split(':').next().unwrap_or(l).trim()),
        _ => t.to_string(),
    }
}

/// Top-level statements: a line at column 0 that is not a comment, a closing bracket or part of a
/// triple-quoted string starts one; comments and decorators above it go with it.
fn split_python(text: &str) -> Split {
    let lines = text_lines(text);
    let (mut inside, mut starts) = (false, Vec::new());
    let mut decorating = false;
    for (i, l) in lines.iter().enumerate() {
        crate::conflict::guard::tick();
        let col0 = !inside && !l.trim().is_empty() && indent(l) == 0 && !l.starts_with(['#', ')', ']', '}']);
        if col0 {
            if !decorating {
                starts.push(i);
            }
            decorating = l.starts_with('@');
        }
        if triple_quotes(l) % 2 == 1 {
            inside = !inside;
        }
    }
    let mut from: Vec<usize> = Vec::new();
    for (n, s) in starts.iter().enumerate() {
        let floor = if n == 0 { 0 } else { starts[n - 1] + 1 };
        let mut f = *s;
        while f > floor && lines[f - 1].starts_with('#') {
            f -= 1;
        }
        from.push(f);
    }
    let key_of = |n: usize| {
        let end = starts.get(n + 1).copied().unwrap_or(lines.len());
        let stmt = lines[starts[n]..end].iter().find(|l| indent(l) == 0 && !l.starts_with(['@', '#'])).copied().unwrap_or(lines[starts[n]]);
        python_key(stmt)
    };
    let units = (0..starts.len()).map(|n| unit(key_of(n), lines[from[n]..from.get(n + 1).copied().unwrap_or(lines.len())].concat())).collect();
    Split::new(lines[..from.first().copied().unwrap_or(lines.len())].concat(), units)
}

/// A Python file by its imports and its top-level functions, classes and assignments: each is
/// merged on its own, and one both changed is merged by line.
pub fn merge_python(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    let by_line = |b: &Unit, o: &Unit, t: &Unit| merge_text(&b.text, &o.text, &t.text, Mode::Strict).map_err(|_| "both sides changed the same lines of it".to_string());
    run(&split_python(base), &split_python(ours), &split_python(theirs), &by_line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_sum_lines_added_on_both_sides_stay_and_a_changed_line_is_left() {
        let base = "a v1 h1:1\nc v1 h1:3\n";
        let ours = "a v1 h1:1\nb v1 h1:2\nc v1 h1:3\n";
        let theirs = "a v1 h1:1\nc v1 h1:3\nd v1 h1:4\n";
        assert_eq!(merge_keyed_lines(base, ours, theirs, key_go_sum).unwrap(), "a v1 h1:1\nb v1 h1:2\nc v1 h1:3\nd v1 h1:4\n");
        let changed = "a v1 h1:X\nc v1 h1:3\n";
        assert_eq!(merge_keyed_lines(base, changed, "a v1 h1:Y\nc v1 h1:3\n", key_go_sum).unwrap_err(), "`a v1`: both sides changed it");
    }

    #[test]
    fn requirements_are_keyed_by_package_name_so_two_bumps_of_one_package_conflict() {
        let base = "flask==2.0\nrequests==2.0\n";
        assert_eq!(merge_keyed_lines(base, "flask==2.1\nrequests==2.0\n", "flask==2.0\nrequests==2.1\n", key_requirement).unwrap(), "flask==2.1\nrequests==2.1\n");
        assert!(merge_keyed_lines(base, "Flask==2.1\nrequests==2.0\n", "flask==2.2\nrequests==2.0\n", key_requirement).is_err());
        assert_eq!(key_requirement("My_Pkg[extra]>=1.0 ; python_version < '3'"), "my-pkg");
    }

    #[test]
    fn go_mod_and_gemfile_lines_are_keyed_by_their_module_or_gem() {
        assert_eq!(key_go_mod("\tgithub.com/a/b v1.2.3"), "github.com/a/b");
        assert_eq!(key_go_mod("require github.com/a/b v1"), "require github.com/a/b");
        assert_eq!(key_go_mod("require ("), "require");
        assert_eq!(key_gemfile("gem 'rails', '~> 7.0'"), "gem 'rails'");
    }

    const CARGO_LOCK: &str = "# This file is automatically @generated by Cargo.\nversion = 3\n\n[[package]]\nname = \"aho\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"serde\"\nversion = \"1.0.1\"\n\n[[package]]\nname = \"zip\"\nversion = \"2.0.0\"\n";

    #[test]
    fn cargo_lock_entries_added_on_both_sides_land_in_name_order() {
        let ours = CARGO_LOCK.replace("[[package]]\nname = \"serde\"", "[[package]]\nname = \"bytes\"\nversion = \"1.5.0\"\n\n[[package]]\nname = \"serde\"");
        let theirs = CARGO_LOCK.replace("[[package]]\nname = \"zip\"", "[[package]]\nname = \"tokio\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"zip\"");
        let m = merge_toml_tables(CARGO_LOCK, &ours, &theirs, true).unwrap();
        let names: Vec<&str> = m.lines().filter_map(|l| l.strip_prefix("name = \"")).collect();
        assert_eq!(names, ["aho\"", "bytes\"", "serde\"", "tokio\"", "zip\""]);
        assert!(m.starts_with("# This file is automatically @generated by Cargo.\nversion = 3\n\n"));
    }

    #[test]
    fn cargo_lock_a_package_both_bumped_differently_conflicts_and_one_bump_lands() {
        let bump = |v: &str| CARGO_LOCK.replace("version = \"1.0.1\"", &format!("version = \"{v}\""));
        assert_eq!(merge_toml_tables(CARGO_LOCK, &bump("1.0.2"), CARGO_LOCK, true).unwrap(), bump("1.0.2"));
        assert_eq!(merge_toml_tables(CARGO_LOCK, &bump("1.0.2"), &bump("1.0.3"), true).unwrap_err(), "`[[package]] serde`: both sides changed `serde`");
    }

    #[test]
    fn a_toml_table_both_changed_is_merged_by_entry_in_a_manifest() {
        let base = "[package]\nname = \"x\"\n\n[dependencies]\na = \"1\"\nc = \"1\"\n\n[dev-dependencies]\nt = \"1\"\n";
        let ours = base.replace("a = \"1\"\n", "a = \"2\"\nb = \"1\"\n");
        let theirs = base.replace("c = \"1\"\n", "c = \"1\"\nd = \"1\"\ne = { version = \"1\", features = [\"x\"] }\n");
        let m = merge_toml_tables(base, &ours, &theirs, false).unwrap();
        assert_eq!(m, "[package]\nname = \"x\"\n\n[dependencies]\na = \"2\"\nb = \"1\"\nc = \"1\"\nd = \"1\"\ne = { version = \"1\", features = [\"x\"] }\n\n[dev-dependencies]\nt = \"1\"\n");
        let e = merge_toml_tables(base, &ours, &base.replace("a = \"1\"", "a = \"3\""), false).unwrap_err();
        assert_eq!(e, "`[dependencies]`: `a`: both sides changed it");
    }

    #[test]
    fn yarn_lock_blocks_added_on_both_sides_stay() {
        let base = "# yarn lockfile v1\n\n\na@^1:\n  version \"1.0.0\"\n\nc@^1:\n  version \"1.0.0\"\n";
        let ours = base.replace("c@^1:", "b@^1:\n  version \"1.0.0\"\n\nc@^1:");
        let theirs = format!("{base}\nd@^1:\n  version \"2.0.0\"\n");
        let m = merge_blocks(base, &ours, &theirs).unwrap();
        let heads: Vec<&str> = m.lines().filter(|l| l.ends_with(':') && !l.starts_with(' ')).collect();
        assert_eq!(heads, ["a@^1:", "b@^1:", "c@^1:", "d@^1:"], "{m}");
    }

    const WORKFLOW: &str = "name: ci\non: [push]\njobs:\n  test:\n    runs-on: cp\n    steps:\n      - uses: actions/checkout@v4\n      - run: cargo test\n  lint:\n    runs-on: cp\n    steps:\n      - run: cargo clippy\n";

    #[test]
    fn a_workflow_jobs_and_steps_added_by_each_side_are_merged_where_they_are() {
        let ours = WORKFLOW.replace("      - run: cargo test\n", "      - run: cargo test\n      - run: cargo doc\n");
        let theirs = format!("{WORKFLOW}  docs:\n    runs-on: cp\n    steps:\n      - run: mdbook build\n");
        let m = merge_indented(WORKFLOW, &ours, &theirs, key_yaml, 1).unwrap();
        assert!(m.contains("      - run: cargo doc\n") && m.contains("  docs:\n    runs-on: cp\n"), "{m}");
        assert!(m.find("cargo doc").unwrap() < m.find("lint:").unwrap() && m.find("lint:").unwrap() < m.find("docs:").unwrap(), "{m}");
    }

    #[test]
    fn a_workflow_key_both_sides_changed_differently_is_left() {
        let ours = WORKFLOW.replace("runs-on: cp\n    steps:\n      - uses", "runs-on: cp-docker\n    steps:\n      - uses");
        let theirs = WORKFLOW.replace("runs-on: cp\n    steps:\n      - uses", "runs-on: cp-win\n    steps:\n      - uses");
        // The job is the entry: it is left whole, and the error names it.
        let e = merge_indented(WORKFLOW, &ours, &theirs, key_yaml, 1).unwrap_err();
        assert_eq!(e, "`jobs`: `test`: both sides changed it");
    }

    #[test]
    fn gemfile_lock_specs_are_merged_by_gem_name() {
        let base = "GEM\n  remote: https://rubygems.org/\n  specs:\n    rack (2.0.1)\n    rake (13.0.0)\n";
        let ours = base.replace("rack (2.0.1)", "rack (2.0.2)");
        let theirs = format!("{base}    zeitwerk (2.6.0)\n");
        let m = merge_indented(base, &ours, &theirs, key_gem_lock, 2).unwrap();
        assert!(m.contains("rack (2.0.2)") && m.contains("zeitwerk (2.6.0)"), "{m}");
        assert!(merge_indented(base, &ours, &base.replace("rack (2.0.1)", "rack (2.0.3)"), key_gem_lock, 2).is_err());
    }

    const PY: &str = "\"\"\"Doc.\"\"\"\nimport os\nimport sys\n\nLIMIT = 1\n\n\ndef a():\n    return 1\n\n\n@cache\ndef b(x):\n    y = x\n    return y\n\n\nclass C:\n    pass\n";

    #[test]
    fn python_imports_and_functions_each_side_added_or_edited_are_merged() {
        let ours = PY.replace("import sys\n", "import re\nimport sys\n").replace("    return 1\n", "    return 2\n");
        let theirs = PY.replace("    y = x\n    return y\n", "    y = x + 1\n    return y\n") + "\n\ndef d():\n    pass\n";
        let m = merge_python(PY, &ours, &theirs).unwrap();
        assert!(m.contains("import re\n") && m.contains("return 2\n") && m.contains("y = x + 1\n") && m.ends_with("def d():\n    pass\n"), "{m}");
        assert!(m.contains("@cache\ndef b(x):"), "{m}");
    }

    #[test]
    fn python_two_edits_of_one_function_in_different_places_merge_and_in_the_same_place_do_not() {
        let base = "def f():\n    a = 1\n    b = 2\n    c = 3\n    d = 4\n    return a\n";
        let (ours, theirs) = (base.replace("a = 1", "a = 10"), base.replace("d = 4", "d = 40"));
        assert_eq!(merge_python(base, &ours, &theirs).unwrap(), "def f():\n    a = 10\n    b = 2\n    c = 3\n    d = 40\n    return a\n");
        let e = merge_python(base, &ours, &base.replace("a = 1", "a = 11")).unwrap_err();
        assert!(e.starts_with("`def f`: "), "{e}");
    }

    #[test]
    fn python_keys_name_what_a_statement_defines() {
        assert_eq!(python_key("def run(x, y):"), "def run");
        assert_eq!(python_key("async def go():"), "async def go");
        assert_eq!(python_key("class Foo(Base):"), "class Foo");
        assert_eq!(python_key("LIMIT: int = 3"), "assign LIMIT");
        assert_eq!(python_key("if x == 1:"), "if x == 1:");
    }
}
