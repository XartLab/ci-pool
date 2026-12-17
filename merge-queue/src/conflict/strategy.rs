//! What each strategy does with a file both sides changed: three texts in, the merged text or the
//! reason it is left out. Pure.
//!
//! The text is the author's, so everything that reads it (the mergers, the parsers that check a
//! merged file) runs behind the guard (`guard::run_in`: its own thread and stack, `catch_unwind`, a
//! time the caller waits for and no longer). `merge_file` is the only way in: the mergers are private
//! modules of this one and their functions are not reachable from anywhere else, which is the
//! guarantee (it does not depend on a person remembering; the compiler refuses a call from outside):
//!
//! ```compile_fail
//! // A merger cannot be named from outside: the one way in is `strategy::merge_file`.
//! use merge_queue::conflict::strategy::merge3::merge_text;
//! ```
//!
//! ```compile_fail
//! // Nor can the parts of this module that call them without the guard.
//! use merge_queue::conflict::strategy::markdown_blocks;
//! ```
mod diff;
mod formats;
mod jsonmerge;
mod merge3;
mod units;

use self::formats::*;
use self::jsonmerge::merge_json;
use self::merge3::{lines, merge3_with, merge_text, Block, Mode};
use super::guard;
use queue_settings::Strategy;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Merged {
    /// A plain line merge settled it (only when asked for) and the result is still what its name says.
    Clean(String),
    Done(String),
    /// The strategy gave up: both sides changed the same thing, or the file has no structure it knows.
    Declined(String),
    /// Settling it took longer than its time: left to its author, whatever the file was.
    TooSlow(String),
    /// Not tried: settlings that ran over their time are still running. A later pass tries it.
    Later(String),
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Merge the three versions of `path` with `strategy`. Ours is the base branch's side (in a
/// batch, with the pull requests ahead of it), theirs the pull request's. `by_line_first`: a plain
/// line merge that completes it and leaves a file that still parses is the answer (`Clean`), before
/// the strategy is asked.
///
/// This is the only way in to the mergers (they are private to this module), and it is guarded: the
/// text is the author's, so it is settled on a thread of its own with a stack and a time of its own,
/// which is not waited for past the time (`guard::run`), and anything that goes wrong there is a
/// file left, never a crash or a stall of the queue.
pub fn merge_file(strategy: Strategy, path: &str, base: &str, ours: &str, theirs: &str, by_line_first: bool, stuck: &std::sync::Arc<guard::Stuck>) -> Merged {
    settle_within(stuck, guard::file_time(), strategy, path, [base, ours, theirs], by_line_first)
}

fn settle_within(stuck: &std::sync::Arc<guard::Stuck>, budget: std::time::Duration, strategy: Strategy, path: &str, texts: [&str; 3], by_line_first: bool) -> Merged {
    let [base, ours, theirs] = texts;
    if !by_line_first && ours == theirs {
        return Merged::Done(ours.to_string());
    }
    let (path, base, ours, theirs) = (path.to_string(), base.to_string(), ours.to_string(), theirs.to_string());
    match guard::run_in(stuck, budget, guard::STACK, move || settle(strategy, &path, &base, &ours, &theirs, by_line_first)) {
        Ok(m) => m,
        Err(guard::Stop::Left(why)) => Merged::TooSlow(why),
        Err(guard::Stop::Busy(why)) => Merged::Later(why),
    }
}

fn settle(strategy: Strategy, path: &str, base: &str, ours: &str, theirs: &str, by_line_first: bool) -> Merged {
    for v in [base, ours, theirs] {
        if let Err(why) = structure_ok(path, v) {
            return Merged::Declined(why);
        }
    }
    if by_line_first {
        if let Some(text) = merge_text(base, ours, theirs, Mode::Strict).ok().filter(|x| still_parses(path, x).is_ok()) {
            return Merged::Clean(text);
        }
    }
    let merged = match strategy {
        Strategy::Manual => Err("a person has to settle it: its rule says `manual`, and both sides changed it differently".to_string()),
        Strategy::Ours => Ok(ours.to_string()),
        Strategy::Theirs => Ok(theirs.to_string()),
        Strategy::Text => merge_text(base, ours, theirs, Mode::Strict).map_err(|n| format!("both sides changed the same lines ({n} place{})", if n == 1 { "" } else { "s" })),
        Strategy::Union => merge_text(base, ours, theirs, Mode::Union).map_err(|_| "union gave up".to_string()),
        Strategy::Markdown => merge_markdown(base, ours, theirs),
        Strategy::Lockfile => lockfile(path, base, ours, theirs),
        Strategy::Manifest => manifest(path, base, ours, theirs),
        Strategy::Python => merge_python(base, ours, theirs),
        Strategy::GithubActions => merge_indented(base, ours, theirs, key_yaml, 1),
    };
    match merged.and_then(|text| still_parses(path, &text).map(|()| text)) {
        Ok(text) => Merged::Done(text),
        Err(why) => Merged::Declined(why),
    }
}

fn lockfile(path: &str, base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    match name_of(path) {
        "Cargo.lock" | "poetry.lock" => merge_toml_tables(base, ours, theirs, true),
        "yarn.lock" => merge_blocks(base, ours, theirs),
        "go.sum" => merge_keyed_lines(base, ours, theirs, key_go_sum),
        "package-lock.json" | "npm-shrinkwrap.json" | "Pipfile.lock" => merge_json(base, ours, theirs),
        "pnpm-lock.yaml" => merge_indented(base, ours, theirs, key_yaml, 1),
        "Gemfile.lock" => merge_indented(base, ours, theirs, key_gem_lock, 2),
        n => Err(format!("no structure is known for the lockfile {n}")),
    }
}

fn manifest(path: &str, base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    match name_of(path) {
        "package.json" | "composer.json" => merge_json(base, ours, theirs),
        "Cargo.toml" | "pyproject.toml" => merge_toml_tables(base, ours, theirs, false),
        n if n.starts_with("requirements") && n.ends_with(".txt") => merge_keyed_lines(base, ours, theirs, key_requirement),
        "go.mod" => merge_keyed_lines(base, ours, theirs, key_go_mod),
        "Gemfile" => merge_keyed_lines(base, ours, theirs, key_gemfile),
        n => Err(format!("no structure is known for the manifest {n}")),
    }
}

/// What a version of a file may look like before anything merges it: JSON and TOML no deeper than
/// the bound (the parsers stop at a depth of their own; this stops first, with a reason).
fn structure_ok(path: &str, text: &str) -> Result<(), String> {
    let name = name_of(path);
    if name.ends_with(".json") || ["Pipfile.lock"].contains(&name) {
        return guard::brackets_check(text, false);
    }
    if name.ends_with(".toml") || ["Cargo.lock", "poetry.lock"].contains(&name) {
        return guard::brackets_check(text, true);
    }
    Ok(())
}

/// A merged JSON, TOML or YAML file has to be one still: the merge cannot see what the format needs.
fn still_parses(path: &str, text: &str) -> Result<(), String> {
    let name = name_of(path);
    if name.ends_with(".yml") || name.ends_with(".yaml") {
        guard::yaml_check(text).map_err(|why| format!("the merged file is not YAML the queue can check: {why}"))?;
    }
    structure_ok(path, text)?;
    if name.ends_with(".json") && serde_json::from_str::<serde_json::Value>(text).is_err() {
        return Err("the merged file is no longer valid JSON".into());
    }
    if name.ends_with(".toml") && text.parse::<toml::Table>().is_err() {
        return Err("the merged file is no longer valid TOML".into());
    }
    Ok(())
}

// ---- Markdown -------------------------------------------------------------------------------

fn heading(l: &str) -> bool {
    l.starts_with('#') && l.trim_start_matches('#').starts_with(' ')
}

fn list_item(l: &str) -> bool {
    let t = l.trim_start();
    ["- ", "* ", "+ "].iter().any(|m| t.starts_with(m)) || t.split_once(". ").is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Paragraphs, headings, list items (with what is nested under them) and fenced code blocks.
fn markdown_blocks(text: &str) -> Vec<String> {
    let (mut out, mut cur): (Vec<String>, String) = (Vec::new(), String::new());
    let (mut fence, mut ended, mut item_indent): (Option<&str>, bool, Option<usize>) = (None, false, None);
    // Whether the block under way began with a heading: asked once, where it begins, and not by
    // reading its first line again for every line after it (one long first line would cost its
    // length for each of them).
    let mut opened_with_heading = false;
    for l in lines(text) {
        super::guard::tick();
        let t = l.trim_start();
        if let Some(f) = fence {
            cur.push_str(l);
            if t.starts_with(f) {
                fence = None;
                out.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let blank = t.trim().is_empty();
        let indent = l.len() - t.len();
        let new_item = list_item(l) && item_indent.is_none_or(|i| indent <= i);
        let opens = t.starts_with("```") || t.starts_with("~~~");
        if !blank && !cur.is_empty() && (ended || heading(l) || opens || new_item || (item_indent.is_none() && opened_with_heading)) {
            out.push(std::mem::take(&mut cur));
            ended = false;
            item_indent = None;
        }
        if opens {
            fence = Some(if t.starts_with("```") { "```" } else { "~~~" });
        }
        if new_item {
            item_indent = Some(indent);
        }
        ended |= blank;
        if cur.is_empty() {
            opened_with_heading = heading(l);
        }
        cur.push_str(l);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Markdown by block: blocks both sides added at the same place stay, ours first; a block both
/// changed is left.
fn merge_markdown(base: &str, ours: &str, theirs: &str) -> Result<String, String> {
    let (b, o, t) = (markdown_blocks(base), markdown_blocks(ours), markdown_blocks(theirs));
    let mut out = String::new();
    let mut stuck = 0;
    for block in merge3_with(&b, &o, &t, false) {
        match block {
            Block::Clean(c) => c.iter().for_each(|x| out.push_str(x)),
            Block::Conflict { base, ours, theirs } if base.is_empty() => {
                ours.iter().chain(&theirs).for_each(|x| {
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str(x);
                });
            }
            Block::Conflict { .. } => stuck += 1,
        }
    }
    if stuck > 0 {
        return Err(format!("both sides changed the same paragraph, heading, item or code block ({stuck} place{})", if stuck == 1 { "" } else { "s" }));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file settled by a strategy alone, as a rule names it.
    fn merge_file(strategy: Strategy, path: &str, base: &str, ours: &str, theirs: &str) -> Merged {
        super::merge_file(strategy, path, base, ours, theirs, false, &guard::Stuck::global().place("", guard::STUCK_MAX))
    }

    fn done(m: Merged) -> String {
        match m {
            Merged::Done(t) => t,
            other => panic!("not merged: {other:?}"),
        }
    }

    fn why(m: Merged) -> String {
        match m {
            Merged::Declined(w) => w,
            other => panic!("not declined: {other:?}"),
        }
    }

    #[test]
    fn ours_and_theirs_take_a_whole_side_and_manual_takes_none() {
        let (b, o, t) = ("a\n", "b\n", "c\n");
        assert_eq!(done(merge_file(Strategy::Ours, "x", b, o, t)), "b\n");
        assert_eq!(done(merge_file(Strategy::Theirs, "x", b, o, t)), "c\n");
        assert!(why(merge_file(Strategy::Manual, "x", b, o, t)).contains("`manual`"));
    }

    #[test]
    fn manual_leaves_a_file_even_where_the_changes_are_on_different_lines() {
        let base = "a\nb\nc\nd\ne\n";
        let (ours, theirs) = ("A\nb\nc\nd\ne\n", "a\nb\nc\nd\nE\n");
        assert_eq!(done(merge_file(Strategy::Text, "dist/sum.txt", base, ours, theirs)), "A\nb\nc\nd\nE\n");
        assert!(why(merge_file(Strategy::Manual, "dist/sum.txt", base, ours, theirs)).contains("manual"));
        assert_eq!(done(merge_file(Strategy::Manual, "x", base, ours, ours)), ours);
    }

    #[test]
    fn text_keeps_the_conflict_by_giving_up_and_union_keeps_both_sides() {
        let (b, o, t) = ("a\nb\nc\n", "a\nX\nc\n", "a\nY\nc\n");
        assert_eq!(why(merge_file(Strategy::Text, "x", b, o, t)), "both sides changed the same lines (1 place)");
        assert_eq!(done(merge_file(Strategy::Union, "CHANGELOG.md", b, o, t)), "a\nX\nY\nc\n");
    }

    #[test]
    fn markdown_merges_paragraphs_and_items_by_block_and_leaves_a_block_both_edited() {
        let base = "# Title\n\nFirst paragraph\nstill first.\n\nSecond paragraph.\n\n- one\n- two\n";
        let ours = base.replace("First paragraph\nstill first.", "First paragraph\nstill first, edited.");
        let theirs = base.replace("Second paragraph.", "Second paragraph, edited.") + "- three\n";
        let m = done(merge_file(Strategy::Markdown, "README.md", base, &ours, &theirs));
        assert_eq!(m, "# Title\n\nFirst paragraph\nstill first, edited.\n\nSecond paragraph, edited.\n\n- one\n- two\n- three\n");
        let clash = base.replace("First paragraph\nstill first.", "First paragraph\nother.");
        assert!(why(merge_file(Strategy::Markdown, "README.md", base, &ours, &clash)).starts_with("both sides changed the same paragraph"));
    }

    #[test]
    fn markdown_items_both_sides_add_at_the_same_place_stay_ours_first() {
        let base = "- one\n- two\n";
        let m = done(merge_file(Strategy::Markdown, "a.md", base, "- one\n- two\n- ours\n", "- one\n- two\n- theirs\n"));
        assert_eq!(m, "- one\n- two\n- ours\n- theirs\n");
    }

    #[test]
    fn markdown_blocks_keep_a_fenced_code_block_and_nested_items_whole() {
        let b = markdown_blocks("intro\n\n```\ncode\n\nmore\n```\n- a\n  - nested\n- b\n");
        assert_eq!(b, vec!["intro\n\n", "```\ncode\n\nmore\n```\n", "- a\n  - nested\n", "- b\n"]);
    }

    #[test]
    fn a_lockfile_is_chosen_by_its_name_and_an_unknown_one_is_left() {
        let w = why(merge_file(Strategy::Lockfile, "deps/mystery.lock", "a\n", "b\n", "c\n"));
        assert_eq!(w, "no structure is known for the lockfile mystery.lock");
        let (b, o, t) = ("a v1 h1:1\n", "a v1 h1:1\nb v1 h1:2\n", "a v1 h1:1\nc v1 h1:3\n");
        assert_eq!(done(merge_file(Strategy::Lockfile, "svc/go.sum", b, o, t)), "a v1 h1:1\nb v1 h1:2\nc v1 h1:3\n");
    }

    #[test]
    fn a_manifest_by_its_name_and_a_merge_that_is_no_longer_valid_json_is_left() {
        let (b, o, t) = ("flask==1\n", "flask==1\nrequests==2\n", "flask==1\nnumpy==3\n");
        assert_eq!(done(merge_file(Strategy::Manifest, "requirements-dev.txt", b, o, t)), "flask==1\nnumpy==3\nrequests==2\n");
        // Line merge of a JSON file that leaves two values side by side.
        let (b, o, t) = ("{\n  \"a\": 1\n}\n", "{\n  \"a\": 1,\n  \"b\": 2\n}\n", "{\n  \"a\": 1,\n  \"c\": 3\n}\n");
        assert_eq!(why(merge_file(Strategy::Union, "x.json", b, o, t)), "the merged file is no longer valid JSON");
        assert!(matches!(merge_file(Strategy::Manifest, "package.json", b, o, t), Merged::Done(_)));
    }

    #[test]
    fn a_toml_file_the_merge_breaks_is_left() {
        let (b, o, t) = ("[a]\nx = 1\n", "[a]\nx = 1\ny = 2\n", "[a]\nx = 1\ny = 3\n");
        assert_eq!(why(merge_file(Strategy::Union, "Cargo.toml", b, o, t)), "the merged file is no longer valid TOML");
    }

    #[test]
    fn a_lockfile_entry_both_sides_changed_is_left_whole_never_mixed_field_by_field() {
        let lock = |a: &str, b: &str| format!("{{\n  \"packages\": {{\n    \"node_modules/a\": {{\n      \"version\": \"{a}\",\n      \"integrity\": \"{b}\"\n    }}\n  }}\n}}\n");
        // One side moved the version, the other the hash: each line merges, the pair is neither side's.
        let r = merge_file(Strategy::Lockfile, "package-lock.json", &lock("1", "x"), &lock("2", "x"), &lock("1", "y"));
        assert!(matches!(r, Merged::Declined(_)), "{r:?}");
        // Two entries added by two sides are two entries.
        let with = |names: &[&str]| format!("{{\n  \"packages\": {{\n{}\n  }}\n}}\n", names.iter().map(|n| format!("    \"node_modules/{n}\": {{\"version\": \"1\"}}")).collect::<Vec<_>>().join(",\n"));
        let merged = done(merge_file(Strategy::Lockfile, "package-lock.json", &with(&["a"]), &with(&["a", "b"]), &with(&["a", "c"])));
        assert!(merged.contains("node_modules/b") && merged.contains("node_modules/c"), "{merged}");
        // The same in a manifest: a section is looked into, an entry in it is whole.
        let pkg = |dep: &str| format!("{{\n  \"jest\": {{\"a\": 1, \"b\": 1}},\n  \"dependencies\": {{\n    \"x\": \"{dep}\"\n  }}\n}}\n");
        let both = |a: &str, b: &str| format!("{{\n  \"jest\": {{\"a\": {a}, \"b\": {b}}},\n  \"dependencies\": {{\n    \"x\": \"1\"\n  }}\n}}\n");
        assert!(matches!(merge_file(Strategy::Manifest, "package.json", &pkg("1"), &pkg("2"), &pkg("3")), Merged::Declined(_)));
        assert!(matches!(merge_file(Strategy::Manifest, "package.json", &both("1", "1"), &both("2", "1"), &both("1", "2")), Merged::Done(_)), "two members of one section");
    }

    #[test]
    fn a_yaml_entry_both_sides_changed_is_left_whole_and_an_entry_added_by_each_stays() {
        let pnpm = |res: &str, dev: &str| format!("lockfileVersion: 6\n\npackages:\n  /a@1:\n    resolution: {res}\n    dev: {dev}\n");
        let r = merge_file(Strategy::Lockfile, "pnpm-lock.yaml", &pnpm("x", "false"), &pnpm("y", "false"), &pnpm("x", "true"));
        assert!(matches!(r, Merged::Declined(_)), "{r:?}");
        let more = |extra: &str| format!("lockfileVersion: 6\n\npackages:\n  /a@1:\n    resolution: x\n{extra}");
        let merged = done(merge_file(Strategy::Lockfile, "pnpm-lock.yaml", &more(""), &more("  /b@1:\n    resolution: y\n"), &more("  /c@1:\n    resolution: z\n")));
        assert!(merged.contains("/b@1") && merged.contains("/c@1"), "{merged}");
        // A workflow: a job is the entry; two jobs added to `jobs` stay, one job edited twice is left.
        let wf = |jobs: &str| format!("name: ci\non: push\njobs:\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: test\n{jobs}");
        let merged = done(merge_file(Strategy::GithubActions, ".github/workflows/ci.yml", &wf(""), &wf("  lint:\n    runs-on: ubuntu-latest\n"), &wf("  docs:\n    runs-on: ubuntu-latest\n")));
        assert!(merged.contains("lint:") && merged.contains("docs:"), "{merged}");
        let edit = |runs: &str, step: &str| format!("name: ci\non: push\njobs:\n  test:\n    runs-on: {runs}\n    steps:\n      - run: {step}\n");
        let r = merge_file(Strategy::GithubActions, ".github/workflows/ci.yml", &edit("a", "t"), &edit("b", "t"), &edit("a", "u"));
        assert!(matches!(r, Merged::Declined(_)), "{r:?}");
        // Gemfile.lock: gems under `specs:` are the entries.
        let gem = |extra: &str, rails_dep: &str| format!("GEM\n  remote: https://rubygems.org/\n  specs:\n    rails (7.0)\n      activesupport ({rails_dep})\n{extra}\nPLATFORMS\n  ruby\n");
        let merged = done(merge_file(Strategy::Lockfile, "Gemfile.lock", &gem("", "= 7.0"), &gem("    rack (3.0)\n", "= 7.0"), &gem("    puma (6.0)\n", "= 7.0")));
        assert!(merged.contains("rack (3.0)") && merged.contains("puma (6.0)"), "{merged}");
        let r = merge_file(Strategy::Lockfile, "Gemfile.lock", &gem("", "= 7.0"), &gem("", "= 7.1"), &gem("      zeitwerk (2.0)\n", "= 7.0"));
        assert!(matches!(r, Merged::Declined(_)), "{r:?}");
    }

    #[test]
    fn lines_whose_key_comes_twice_are_not_paired_by_their_place() {
        // Both lines are `foo` to the key. One side deleted the first, the other the second.
        let (b, o, t) = ("foo==1\nFoo==2\n", "Foo==2\n", "foo==1\n");
        let r = merge_keyed_lines(b, o, t, key_requirement);
        assert!(r.is_err(), "{r:?}");
        // Nothing but equal copies on both sides is still a merge.
        assert_eq!(merge_keyed_lines("\n\na==1\n", "\n\na==1\nb==1\n", "\n\na==1\n", key_requirement).unwrap(), "\n\na==1\nb==1\n");
    }

    #[test]
    fn a_merged_yaml_file_has_to_be_yaml() {
        assert!(still_parses(".github/workflows/ci.yml", "name: ci\non: push\n").is_ok());
        assert!(still_parses("pnpm-lock.yaml", "a: [1\n").is_err());
        assert!(still_parses("ci.yaml", "a: 1\n  b: 2\n").is_err());
        // A key twice is not YAML 1.2, and is what a merge that adds a key both sides added would make.
        assert!(still_parses("ci.yml", "jobs:\n  t:\n    x: 1\n    x: 2\n").is_err());
        assert!(still_parses("notes.txt", "a: [1\n").is_ok(), "only what is YAML by its name");
    }

    /// Settle a file whose theirs is `deep`, with a strategy that would take it whole: the answer must
    /// be "left", and quick, whatever the text is.
    fn left_quickly(strategy: Strategy, path: &str, base: &str, ours: &str, theirs: &str) -> String {
        let t = std::time::Instant::now();
        let m = merge_file(strategy, path, base, ours, theirs);
        assert!(t.elapsed() < std::time::Duration::from_secs(1), "{path}: {:?}", t.elapsed());
        match m {
            Merged::Declined(why) => why,
            other => panic!("{path} was not left as declined: {other:?}"),
        }
    }

    #[test]
    fn a_yaml_file_the_author_made_deep_or_aliased_is_left_and_never_takes_the_queue_down() {
        let (base, ours) = ("a: 1\n", "a: 2\n");
        let w = ".github/workflows/ci.yml";
        // 20000 dashes (a stack overflow in a parser that builds the tree), 700 levels of mapping, 100000 brackets.
        let why = left_quickly(Strategy::Theirs, w, base, ours, &format!("{}x\n", "- ".repeat(20_000)));
        assert!(why.contains("nests deeper than 64"), "{why}");
        let block: String = (0..700).map(|i| format!("{}a:\n", " ".repeat(i))).collect();
        assert!(left_quickly(Strategy::Theirs, "pnpm-lock.yaml", base, ours, &block).contains("nests deeper than 64"));
        assert!(left_quickly(Strategy::Theirs, w, base, ours, &format!("a: {}\n", "[".repeat(100_000))).contains("nests deeper than 64"));
        // Nine levels of aliases (3.6 GB when a loader expands them) in a few hundred bytes.
        let mut bomb = String::from("l0: &a0 [1, 1, 1, 1, 1, 1, 1, 1, 1]\n");
        for i in 1..10 {
            bomb.push_str(&format!("l{i}: &a{i} [{}]\n", vec![format!("*a{}", i - 1); 9].join(", ")));
        }
        assert!(bomb.len() < 700);
        assert!(left_quickly(Strategy::Theirs, w, base, ours, &bomb).contains("anchor or an alias"));
        // Even a file the strategy merges line by line is not taken when the result is such a file.
        let deep = format!("a: 1\n{}x\n", "- ".repeat(20_000));
        assert!(left_quickly(Strategy::GithubActions, w, "a: 1\n", "a: 2\n", &deep).contains("YAML the queue can check"));
    }

    #[test]
    fn json_and_toml_nested_without_end_are_left_by_every_strategy_that_reads_them() {
        let (base, ours) = ("{\"a\": 1}\n", "{\"a\": 2}\n");
        let deep = format!("{}\n", "[".repeat(100_000));
        for (strategy, path) in [(Strategy::Manifest, "package.json"), (Strategy::Lockfile, "package-lock.json"), (Strategy::Theirs, "x.json"), (Strategy::Union, "composer.json")] {
            assert!(left_quickly(strategy, path, base, ours, &deep).contains("nests deeper than 64"), "{path}");
        }
        let toml_deep = format!("a = {}\n", "[".repeat(100_000));
        for (strategy, path) in [(Strategy::Manifest, "Cargo.toml"), (Strategy::Lockfile, "Cargo.lock"), (Strategy::Theirs, "x.toml")] {
            assert!(left_quickly(strategy, path, "a = 1\n", "a = 2\n", &toml_deep).contains("nests deeper than 64"), "{path}");
        }
        // A file over the size the queue reads is left as well.
        let huge = format!("a = \"{}\"\n", "x".repeat(guard::MAX_TEXT));
        assert!(left_quickly(Strategy::Theirs, "x.toml", "a = 1\n", "a = 2\n", &huge).contains("bytes"));
    }

    #[test]
    fn a_strategy_that_panics_or_runs_over_its_time_is_a_file_left_and_the_next_file_is_settled() {
        // The thread of one file does not outlive it, and what one file did to its thread does not reach the next.
        let slow = guard::run(std::time::Duration::from_millis(20), guard::STACK, || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            guard::tick();
        });
        assert!(matches!(slow, Err(guard::Stop::Left(why)) if why.contains("took longer")));
        assert!(matches!(merge_file(Strategy::Theirs, "x", "a\n", "b\n", "c\n"), Merged::Done(t) if t == "c\n"));
    }

    // ---- the cost of a file the author made as bad as it can be ------------------------------------

    use std::time::{Duration, Instant};

    fn is_json(path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        name.ends_with(".json") || name == "Pipfile.lock"
    }

    /// A small file of this kind, with `v` where the three versions differ.
    fn small(path: &str, v: &str) -> String {
        let name = path.rsplit('/').next().unwrap_or(path);
        match name {
            _ if is_json(name) => format!("{{\n  \"a\": \"{v}\"\n}}\n"),
            "Cargo.lock" | "poetry.lock" | "Cargo.toml" | "pyproject.toml" => format!("[[package]]\nname = \"a\"\nversion = \"{v}\"\n"),
            "yarn.lock" => format!("a@1:\n  version \"{v}\"\n"),
            "go.sum" | "go.mod" => format!("example.com/a {v} h1:x\n"),
            "Gemfile" => format!("gem 'a', '{v}'\n"),
            "Gemfile.lock" => format!("    a ({v})\n"),
            n if n.ends_with(".yml") || n.ends_with(".yaml") => format!("a:\n  b: {v}\n"),
            n if n.ends_with(".py") => format!("a = {v}\n"),
            "requirements.txt" => format!("a=={v}\n"),
            _ => format!("a {v}\n"),
        }
    }

    /// `n` pairs of the same entry, in the way of a file of this kind: a key that comes twice.
    fn pairs(path: &str, n: usize) -> String {
        let name = path.rsplit('/').next().unwrap_or(path);
        if is_json(name) {
            let members: Vec<String> = (0..n).flat_map(|i| [format!("  \"p{i}\": 1"), format!("  \"p{i}\": 1")]).collect();
            return format!("{{\n  \"a\": \"1\",\n{}\n}}\n", members.join(",\n"));
        }
        let one = |i: usize| match name {
            "Cargo.lock" | "poetry.lock" | "Cargo.toml" | "pyproject.toml" => format!("[[package]]\nname = \"p{i}\"\nversion = \"1\"\n\n"),
            "yarn.lock" => format!("p{i}@1:\n  version \"1\"\n\n"),
            "go.sum" | "go.mod" => format!("example.com/p{i} v1 h1:x\n"),
            "Gemfile" => format!("gem 'p{i}'\n"),
            "Gemfile.lock" => format!("    p{i} (1)\n"),
            n if n.ends_with(".yml") || n.ends_with(".yaml") => format!("p{i}:\n  a: 1\n"),
            n if n.ends_with(".py") => format!("p{i} = 1\n"),
            _ => format!("p{i}==1\n"),
        };
        (0..n).map(|i| one(i).repeat(2)).collect()
    }

    /// Three versions of a file of about `bytes` bytes, in a shape that is the worst of one kind of cost.
    fn shaped(shape: &str, path: &str, bytes: usize) -> [String; 3] {
        let line = |c: char, i: usize| format!("{c}{i}\n");
        let n = bytes / (pairs(path, 8).len() / 8).max(1);
        match shape {
            // A key that comes twice, on the pull request's side only, and on all three.
            "repeated keys on theirs" => {
                let tail = if is_json(path) { pairs(path, n) } else { format!("{}{}", small(path, "1"), pairs(path, n)) };
                [small(path, "1"), small(path, "2"), tail]
            }
            "repeated keys on all three" => {
                let body = pairs(path, n);
                if is_json(path) {
                    return [body.clone(), body.replacen("\"a\": \"1\"", "\"a\": \"2\"", 1), body.replacen("\"a\": \"1\"", "\"a\": \"3\"", 1)];
                }
                [body.clone(), format!("{body}{}", line('o', 1)), format!("{body}{}", line('t', 1))]
            }
            // No line in common: the longest edit script there is.
            "no common lines" => {
                let side = |c| (0..bytes / 8).map(|i| line(c, i)).collect::<String>();
                [side('b'), side('o'), side('t')]
            }
            // One line as long as the file, and a block that begins with it.
            _ => {
                let long = |c: char| format!("{}\n{}", c.to_string().repeat(bytes / 2), (0..bytes / 16).map(|i| format!("{c}{i}\n")).collect::<String>());
                [long('b'), long('o'), long('t')]
            }
        }
    }

    const STRATEGIES: [(Strategy, &str); 16] = [
        (Strategy::Text, "a.txt"),
        (Strategy::Union, "CHANGELOG.md"),
        (Strategy::Markdown, "README.md"),
        (Strategy::Lockfile, "Cargo.lock"),
        (Strategy::Lockfile, "yarn.lock"),
        (Strategy::Lockfile, "go.sum"),
        (Strategy::Lockfile, "package-lock.json"),
        (Strategy::Lockfile, "pnpm-lock.yaml"),
        (Strategy::Lockfile, "Gemfile.lock"),
        (Strategy::Manifest, "package.json"),
        (Strategy::Manifest, "Cargo.toml"),
        (Strategy::Manifest, "requirements.txt"),
        (Strategy::Manifest, "go.mod"),
        (Strategy::Manifest, "Gemfile"),
        (Strategy::Python, "x.py"),
        (Strategy::GithubActions, ".github/workflows/ci.yml"),
    ];

    #[test]
    fn a_requirements_file_of_repeated_pairs_costs_in_proportion_to_its_size() {
        // 40 KB took 2.3 s, 142 KB 8.9 s and 378 KB 68.6 s (release) while the copies of a key were
        // found by a pass over the whole file for each of them; now each is found by name.
        let mut took = Vec::new();
        for (kb, on_all) in [(40, false), (142, false), (378, false), (100, true)] {
            let (base, ours, theirs) = if on_all {
                let body = pairs("requirements.txt", kb * 1000 / 18);
                (body.clone(), format!("{body}o==1\n"), format!("{body}t==1\n"))
            } else {
                ("a==1\n".to_string(), "a==2\n".to_string(), format!("a==1\n{}", pairs("requirements.txt", kb * 1000 / 18)))
            };
            let t = Instant::now();
            let m = merge_file(Strategy::Manifest, "requirements.txt", &base, &ours, &theirs);
            took.push((kb, on_all, t.elapsed()));
            assert!(matches!(m, Merged::Done(_)), "{kb} KB: {m:?}");
        }
        println!("pair-heavy requirements.txt (KB, pairs on all three sides, time): {took:?}");
        for (kb, _, d) in took {
            assert!(d < Duration::from_secs(3), "{kb} KB took {d:?}");
        }
    }

    /// The non-test text of every source file of this crate outside the guard and this module.
    fn other_sources() -> Vec<(String, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&root, &mut files);
        files
            .into_iter()
            .filter_map(|f| {
                let rel = f.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
                let text = std::fs::read_to_string(&f).unwrap();
                let code = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("").to_string();
                (!rel.starts_with("conflict/strategy") && rel != "conflict/guard.rs").then_some((rel, code))
            })
            .collect()
    }

    #[test]
    fn nothing_outside_the_guard_and_this_module_reaches_a_merger_or_a_parser_of_the_authors_text() {
        // The names of what merges or parses the text of a file, and the parsers' crates.
        const FORBIDDEN: [&str; 12] = ["merge_text(", "merge3_with(", "merge_units(", "merge_json(", "merge_python(", "merge_markdown(", "markdown_blocks(", "still_parses(", "yaml_check(", "brackets_check(", "yaml_rust2", "toml::Table"];
        let files = other_sources();
        assert!(files.len() > 20, "the walk found {} files", files.len());
        for (rel, code) in &files {
            for name in FORBIDDEN {
                assert!(!code.contains(name), "{rel} uses {name}: the text of a file is read only through `strategy::merge_file`, which runs it behind the guard");
            }
            // Of this module, only the one way in and its answer are named.
            for line in code.lines().filter(|l| l.contains("strategy::")) {
                assert!(line.contains("merge_file") || line.contains("Merged"), "{rel}: {line}");
            }
        }
    }

    #[test]
    fn a_line_that_ends_like_the_copy_of_another_is_not_taken_for_it_and_no_line_is_dropped() {
        // requirements.txt: `# a` twice beside a real `# a#2` (the second `# a` used to be called `# a#2`).
        let base = "# a\n# a\n# a#2\nflask==1\n";
        let m = merge_file(Strategy::Manifest, "requirements.txt", base, "# a\n# a\n# a#2\nflask==2\n", "# a\n# a\n# a#2\nflask==1\nnumpy==1\n");
        assert_eq!(done(m), "# a\n# a\n# a#2\nflask==2\nnumpy==1\n");
        // go.sum: `x v1#2` beside two copies of `x v1`; each side adds a line.
        let base = "x v1#2 h1:a\nx v1 h1:b\nx v1 h1:c\n";
        let m = merge_file(Strategy::Lockfile, "go.sum", base, &format!("{base}y v1 h1:d\n"), &format!("{base}z v1 h1:e\n"));
        let mut lines: Vec<String> = done(m).lines().map(str::to_string).collect();
        lines.sort();
        assert_eq!(lines, ["x v1 h1:b", "x v1 h1:c", "x v1#2 h1:a", "y v1 h1:d", "z v1 h1:e"]);
    }

    #[test]
    fn a_file_with_more_entries_than_the_cap_on_one_side_is_left_as_too_large() {
        let lines = |n: usize, v: &str| (0..n).map(|i| format!("p{i}=={v}\n")).collect::<String>();
        let (base, ours) = (lines(10, "1"), lines(10, "2"));
        let m = merge_file(Strategy::Manifest, "requirements.txt", &base, &ours, &lines(units::MAX_UNITS + 1, "1"));
        assert!(matches!(&m, Merged::Declined(why) if why.contains("more than 100000 entries")), "{m:?}");
    }

    #[test]
    fn a_markdown_file_whose_first_line_is_as_long_as_the_file_costs_in_proportion_to_its_size() {
        // The block under way was asked whether it began with a heading by reading its first line
        // again for every line after it: one long first line and many short ones cost their product.
        let body = format!("{}\n{}", "x".repeat(512 * 1024), "y\n".repeat(256 * 1024));
        let t = Instant::now();
        let m = merge_file(Strategy::Markdown, "README.md", &format!("{body}\n"), &format!("{body}\nours\n"), &format!("{body}\ntheirs\n"));
        let took = t.elapsed();
        assert!(matches!(m, Merged::Done(_)), "{m:?}");
        assert!(took < Duration::from_secs(3), "took {took:?}");
    }

    #[test]
    fn a_file_that_runs_over_its_time_is_left_at_the_budget_and_not_waited_for() {
        let stuck = guard::Stuck::new(2);
        let [base, ours, theirs] = shaped("repeated keys on all three", "requirements.txt", 1 << 20);
        let budget = Duration::from_millis(10);
        let t = Instant::now();
        let m = settle_within(&stuck, budget, Strategy::Manifest, "requirements.txt", [&base, &ours, &theirs], false);
        let took = t.elapsed();
        assert!(matches!(&m, Merged::TooSlow(why) if why.contains("took longer than 10ms")), "{m:?}");
        assert!(took < budget + Duration::from_millis(400), "answered after {took:?}");
    }

    #[test]
    fn whatever_the_author_writes_a_file_is_answered_within_its_time_and_nothing_is_left_running_for_long() {
        let budget = Duration::from_millis(600);
        let stuck = guard::Stuck::new(usize::MAX);
        let worst = std::sync::Mutex::new((Duration::ZERO, String::new()));
        // One thread for each shape: the cases of one are in a row, as a queue meets them.
        std::thread::scope(|s| {
            for shape in ["repeated keys on theirs", "repeated keys on all three", "no common lines", "one huge line"] {
                let (stuck, worst) = (&stuck, &worst);
                s.spawn(move || {
                    for (strategy, path) in STRATEGIES {
                        let [base, ours, theirs] = shaped(shape, path, 1 << 20);
                        let t = Instant::now();
                        let m = settle_within(stuck, budget, strategy, path, [&base, &ours, &theirs], false);
                        let took = t.elapsed();
                        {
                            let mut w = worst.lock().unwrap();
                            if took > w.0 {
                                *w = (took, format!("{shape} / {path}"));
                            }
                        }
                        // Merged, left, or too slow: any of them, and by the budget.
                        assert!(!matches!(m, Merged::Later(_)), "{shape} / {path}");
                        assert!(took < budget + Duration::from_millis(900), "{shape} / {path} answered after {took:?}");
                    }
                });
            }
        });
        let worst = worst.into_inner().unwrap();
        println!("the slowest answer: {:?} ({})", worst.0, worst.1);
        // What ran over its time ends by itself, soon: the work is bounded, not only the wait for it.
        let end = Instant::now();
        while stuck.alive() > 0 && end.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(stuck.alive(), 0, "settlings that ran over their time are still running after 20 s");
    }

    #[test]
    fn a_pull_request_whose_settlings_ran_over_is_not_settled_while_the_cap_is_reached() {
        let stuck = guard::Stuck::new(1);
        let (release, wait) = std::sync::mpsc::channel::<()>();
        // One settling that ignores the clock and is left running.
        let r = guard::run_in(&stuck, Duration::from_millis(10), guard::STACK, move || {
            let _ = wait.recv();
        });
        assert!(r.is_err());
        let m = settle_within(&stuck, guard::TIME, Strategy::Theirs, "x", ["a\n", "b\n", "c\n"], false);
        assert!(matches!(m, Merged::Later(_)), "{m:?}");
        drop(release);
        let end = Instant::now();
        while stuck.alive() > 0 && end.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(done(settle_within(&stuck, guard::TIME, Strategy::Theirs, "x", ["a\n", "b\n", "c\n"], false)), "c\n");
    }
}
