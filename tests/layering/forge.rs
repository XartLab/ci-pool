//! The forge ratchet: GitHub stays one implementation. Outside the forge part, the program's own
//! code (comments left out, string literals counted, test code left out) may not name GitHub or
//! one of its REST paths, check runs, scale sets or ETags. The lines that do today are counted per
//! file in `tools/forge-words-baseline.txt`; a file may name it on fewer lines (its number must then
//! be lowered), on no more, and a file that is not listed may not name it at all.
//!
//! This is the first step of the forge seam: a second forge is added by writing one more
//! implementation of the forge traits, not by editing the files that use them.

use std::collections::BTreeMap;

use crate::rusttext::{blank_noncode, test_ranges};
use crate::sources::{Line, Source};

pub const BASELINE: &str = "tools/forge-words-baseline.txt";

/// The forge parts: where GitHub's words belong. A file is in one when its path is the entry plus
/// `.rs`, or starts with the entry and a `/`. The same modules as the `github` part and the
/// queue's `protect` and `gh` in `fn parts` of `tests/layering/layering.rs`. A future `forge/`
/// directory replaces this list with one entry per crate.
pub const FORGE_PARTS: [&str; 7] = ["src/gh", "src/scaleset", "src/discover", "src/onboard", "src/token", "merge-queue/src/gh", "merge-queue/src/protect"];

/// The composition roots: the places that choose the forge and so may name it. File level: the
/// queue's `open` in `merge-queue/src/lib.rs` and the supervisor's run loop.
pub const COMPOSITION_ROOTS: [&str; 2] = ["merge-queue/src/lib.rs", "src/supervisor/run.rs"];

/// What a line may not say, whatever its case.
const WORDS_ANY_CASE: [&str; 16] = [
    "github",
    "/repos/",
    "/pulls",
    "/issues/",
    "/actions/",
    "/git/refs",
    "/statuses/",
    "check-runs",
    "check_run",
    "check run",
    "graphql",
    "scale set",
    "scaleset",
    "runs-on",
    "etag",
    "ruleset",
];

/// What a line may not say, in exactly this case: the client's module and type, and its name in a string.
const WORDS_EXACT: [&str; 3] = ["gh::", "crate::gh", "\"gh\""];

/// The type name `Gh`, as a whole word.
const WORD_GH: &str = "Gh";

/// One line that names the forge, with the words it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub line: usize,
    pub words: Vec<&'static str>,
}

fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

fn under(path: &str, entry: &str) -> bool {
    path.strip_prefix(entry).is_some_and(|rest| rest == ".rs" || rest.starts_with('/'))
}

/// Test code on disk: a `tests` folder, or a file named `tests.rs`.
fn is_test_file(path: &str) -> bool {
    path.split('/').any(|part| part == "tests" || part == "tests.rs")
}

/// Is this file looked at: not a forge part, not a composition root, not test code.
pub fn is_checked(path: &str) -> bool {
    !FORGE_PARTS.iter().any(|e| under(path, e)) && !COMPOSITION_ROOTS.contains(&path) && !is_test_file(path)
}

/// The words of the table that a line of code names, in table order.
pub fn words_in(line: &str) -> Vec<&'static str> {
    let lower = line.to_ascii_lowercase();
    let mut out: Vec<&'static str> = WORDS_ANY_CASE.iter().copied().filter(|w| lower.contains(w)).collect();
    out.extend(WORDS_EXACT.iter().copied().filter(|w| line.contains(w)));
    let b = line.as_bytes();
    let mut from = 0;
    while let Some(p) = line[from..].find(WORD_GH).map(|p| from + p) {
        let end = p + WORD_GH.len();
        if (p == 0 || !is_ident(b[p - 1])) && (end >= b.len() || !is_ident(b[end])) {
            out.push(WORD_GH);
            break;
        }
        from = end;
    }
    out
}

fn blank(out: &mut [u8], from: usize, to: usize) {
    let (from, to) = (from.min(out.len()), to.min(out.len()));
    for byte in &mut out[from..to] {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

/// The index after the closing quote of a string whose body starts at `from`.
fn string_end(b: &[u8], from: usize) -> usize {
    let mut j = from;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return j + 1,
            _ => j += 1,
        }
    }
    b.len()
}

/// The index after the block comment that starts at `i` (they nest).
fn block_comment_end(b: &[u8], i: usize) -> usize {
    let mut depth = 1;
    let mut j = i + 2;
    while j < b.len() && depth > 0 {
        if b[j] == b'/' && b.get(j + 1) == Some(&b'*') {
            depth += 1;
            j += 2;
        } else if b[j] == b'*' && b.get(j + 1) == Some(&b'/') {
            depth -= 1;
            j += 2;
        } else {
            j += 1;
        }
    }
    j.min(b.len())
}

/// The index after a raw string (`r"`, `r#"`, `br#"`) that starts at `i`, when one does.
fn raw_string_end(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_ident(b[i - 1]) && (!matches!(b[i - 1], b'b' | b'c') || (i > 1 && is_ident(b[i - 2]))) {
        return None;
    }
    let mut j = i + 1;
    while b.get(j) == Some(&b'#') {
        j += 1;
    }
    if b.get(j) != Some(&b'"') {
        return None;
    }
    let mut closer = vec![b'"'];
    closer.extend(std::iter::repeat_n(b'#', j - i - 1));
    let body = j + 1;
    Some(b[body.min(b.len())..].windows(closer.len()).position(|w| w == closer.as_slice()).map_or(b.len(), |p| body + p + closer.len()))
}

/// The index after the character literal that starts at `i`; `None` for a lifetime or a label.
fn char_literal_end(src: &str, i: usize) -> Option<usize> {
    let b = src.as_bytes();
    match b.get(i + 1)? {
        b'\\' => {
            let mut j = i + 3; // past the escaped character, which may itself be a quote
            while j < b.len() && b[j] != b'\'' {
                j += 1;
            }
            Some((j + 1).min(b.len()))
        }
        _ => {
            let ch = src[i + 1..].chars().next()?;
            let close = i + 1 + ch.len_utf8();
            (ch != '\'' && b.get(close) == Some(&b'\'')).then_some(close + 1)
        }
    }
}

/// The text with its comments replaced by spaces. Strings and character literals stay, so a URL
/// in a string is read as text and not as the start of a comment. Line breaks and offsets stay.
pub fn strip_comments(src: &str) -> String {
    let b = src.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                let end = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p);
                blank(&mut out, i, end);
                i = end;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let end = block_comment_end(b, i);
                blank(&mut out, i, end);
                i = end;
            }
            b'"' => i = string_end(b, i + 1),
            b'r' if raw_string_end(b, i).is_some() => i = raw_string_end(b, i).unwrap_or(i + 1),
            b'\'' => i = char_literal_end(src, i).unwrap_or(i + 1),
            _ => i += 1,
        }
    }
    String::from_utf8(out).expect("only whole comments were replaced, by ASCII spaces")
}

/// The lines of one file that name the forge. Nothing for a forge part, a composition root and
/// test code (a `tests` folder, `#[cfg(test)]` items, `#[test]` functions).
pub fn hits(path: &str, text: &str) -> Vec<Hit> {
    if !is_checked(path) {
        return Vec::new();
    }
    let mut kept = strip_comments(text).into_bytes();
    for (from, to) in test_ranges(&blank_noncode(text)) {
        blank(&mut kept, from, to);
    }
    let kept = String::from_utf8(kept).expect("only whole items were replaced, by ASCII spaces");
    kept.lines()
        .enumerate()
        .filter_map(|(i, l)| {
            let words = words_in(l);
            (!words.is_empty()).then_some(Hit { line: i + 1, words })
        })
        .collect()
}

/// Every file that names the forge, with its lines, by path.
pub fn offenders(files: &[Source]) -> BTreeMap<String, Vec<Hit>> {
    files.iter().map(|f| (f.path.clone(), hits(&f.path, &f.text))).filter(|(_, h)| !h.is_empty()).collect()
}

fn parse(l: &Line) -> Option<(&str, usize)> {
    let (path, n) = l.text.rsplit_once(' ')?;
    Some((path.trim(), n.trim().parse().ok()?))
}

fn words_text(hit: &Hit) -> String {
    hit.words.iter().map(|w| format!("`{w}`")).collect::<Vec<_>>().join(", ")
}

/// Names the file, the lines and the words, then what to do.
fn too_many(path: &str, found: &[Hit], listed: Option<(usize, usize)>) -> String {
    let first = &found[0];
    let lines = found.iter().map(|h| format!("line {} {}", h.line, words_text(h))).collect::<Vec<_>>().join("; ");
    let allowed = match listed {
        None => format!("the file is not in {BASELINE}, so it may name the forge on no line"),
        Some((base, no)) => format!("{BASELINE}:{no} allows {base}"),
    };
    format!(
        "{path}:{} names the forge ({}) outside the forge part; {} line(s) in all, {allowed}: {lines} | move the code behind the forge trait or into the forge part; {BASELINE} may only go down",
        first.line,
        words_text(first),
        found.len()
    )
}

/// Every problem: a file that names the forge on more lines than its baseline allows (or on any,
/// when it is not listed), a baseline number that is no longer exact, and a baseline line whose
/// file is gone, is clean now, or became a forge part.
pub fn check(files: &[Source], baseline: &[Line]) -> Vec<String> {
    let found = offenders(files);
    let mut problems = Vec::new();
    let mut listed: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for l in baseline {
        match parse(l) {
            None => problems.push(format!("{BASELINE}:{}: `{}` is not `<path> <lines>` | write the file and the number of its lines that name the forge, e.g. `src/note.rs 4`", l.no, l.text)),
            Some((path, n)) => {
                if let Some((_, first)) = listed.insert(path, (n, l.no)) {
                    problems.push(format!("{BASELINE}:{}: `{path}` is listed twice (first on line {first}) | remove one of them", l.no));
                }
            }
        }
    }
    for (path, hit_lines) in &found {
        let n = hit_lines.len();
        match listed.get(path.as_str()) {
            None => problems.push(too_many(path, hit_lines, None)),
            Some(&(base, no)) if n > base => problems.push(too_many(path, hit_lines, Some((base, no)))),
            Some(&(base, no)) if n < base => problems.push(format!("{BASELINE}:{no}: `{path}` names the forge on {n} line(s) now, the baseline says {base} | lower the number in {BASELINE} to {n}: the ratchet only tightens")),
            Some(_) => {}
        }
    }
    for (path, (base, no)) in &listed {
        if found.contains_key(*path) {
            continue;
        }
        problems.push(if files.iter().any(|f| f.path == *path) {
            format!("{BASELINE}:{no}: `{path}` names the forge on no line now (it was {base}), or is a forge part, a composition root or test code | remove the line: the baseline only shrinks")
        } else {
            format!("{BASELINE}:{no}: `{path}` is not a source file any more (removed or renamed) | remove the line")
        });
    }
    problems
}

/// Entries of the two lists above that name no file: a rename that left the guard looking at
/// nothing would otherwise count the forge's own code as an offender, or hide a root.
pub fn stale_lists(files: &[Source]) -> Vec<String> {
    let mut problems = Vec::new();
    for entry in FORGE_PARTS {
        if !files.iter().any(|f| under(&f.path, entry)) {
            problems.push(format!("tests/layering/forge.rs: forge part `{entry}` matches no source file | the module was renamed or removed: update FORGE_PARTS (and `fn parts` in tests/layering/layering.rs)"));
        }
    }
    for root in COMPOSITION_ROOTS {
        if !files.iter().any(|f| f.path == root) {
            problems.push(format!("tests/layering/forge.rs: composition root `{root}` is not a source file | the file was renamed or removed: update COMPOSITION_ROOTS"));
        }
    }
    problems
}

/// Today's counts, the text of the baseline file: one `path N` line per file, sorted by path.
pub fn baseline_text(files: &[Source]) -> String {
    offenders(files).into_iter().map(|(path, h)| format!("{path} {}\n", h.len())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layering::parts;
    use crate::sources::{baseline_lines, src};

    fn lines(path: &str, text: &str) -> Vec<usize> {
        hits(path, text).iter().map(|h| h.line).collect()
    }

    fn words(path: &str, text: &str) -> Vec<Vec<&'static str>> {
        hits(path, text).into_iter().map(|h| h.words).collect()
    }

    #[test]
    fn a_comment_is_not_counted() {
        let text = "// GitHub says so\nlet a = 1; // /repos/ etag\n/* graphql\n runs-on */ let b = 2;\n/// check_run\n//! scaleset\n";
        assert!(hits("src/a.rs", text).is_empty(), "{:?}", hits("src/a.rs", text));
    }

    #[test]
    fn a_string_is_counted_and_a_url_in_it_is_not_taken_for_a_comment() {
        let text = "let u = \"https://api.github.com/repos/x\"; // note\nlet p = r#\"/pulls\"#;\nlet c = '\"'; let d = \"graphql\";\n";
        assert_eq!(words("src/a.rs", text), vec![vec!["github", "/repos/"], vec!["/pulls"], vec!["graphql"]]);
    }

    #[test]
    fn a_comment_after_a_string_or_a_lifetime_is_still_a_comment() {
        let text = "fn f<'a>(x: &'a str) -> &'a str { x } // github\nlet s = \"ok\"; /* etag */ let t = \"fine\";\nlet q = b'\"'; // ruleset\n";
        assert!(hits("src/a.rs", text).is_empty(), "{:?}", hits("src/a.rs", text));
    }

    #[test]
    fn a_test_module_and_a_test_function_are_not_counted() {
        let text = "fn real() { let a = \"github\"; }\n#[cfg(test)]\nmod tests {\n    fn t() { let a = \"github\"; }\n}\n#[test]\nfn lone() { let b = \"etag\"; }\nfn after() { let c = \"graphql\"; }\n";
        assert_eq!(lines("src/a.rs", text), vec![1, 8]);
    }

    #[test]
    fn a_tests_folder_and_a_tests_file_are_not_looked_at() {
        let text = "let a = \"github\";\n";
        assert!(hits("merge-queue/src/core/tests/gate.rs", text).is_empty());
        assert!(hits("src/foo/tests.rs", text).is_empty());
        assert_eq!(lines("src/foo/testrun.rs", text), vec![1]);
    }

    #[test]
    fn every_word_that_is_matched_whatever_its_case() {
        for w in WORDS_ANY_CASE {
            for text in [w.to_string(), w.to_uppercase(), format!("let x = \"a {w} b\";")] {
                assert_eq!(words("src/a.rs", &text), vec![vec![w]], "{text}");
            }
        }
    }

    #[test]
    fn the_case_sensitive_words_are_matched_only_in_their_case() {
        assert_eq!(words("src/a.rs", "use crate::gh::Client;"), vec![vec!["gh::", "crate::gh"]]);
        assert_eq!(words("src/a.rs", "let r = gh::get(x);"), vec![vec!["gh::"]]);
        assert_eq!(words("src/a.rs", "run(\"gh\", args);"), vec![vec!["\"gh\""]]);
        assert!(hits("src/a.rs", "let r = GH::get(x); run(\"GH\"); crate::GH;").is_empty());
    }

    #[test]
    fn gh_counts_as_a_whole_word_only() {
        assert_eq!(words("src/a.rs", "struct Gh;"), vec![vec!["Gh"]]);
        assert_eq!(words("src/a.rs", "fn f(g: &Gh) -> Vec<Gh> {}"), vec![vec!["Gh"]]);
        assert_eq!(words("src/a.rs", "let x = Foo::Gh(1);"), vec![vec!["Gh"]]);
        assert!(hits("src/a.rs", "struct GhClient; let a_Gh = 1; let Gh2 = 2; let high = 3;").is_empty());
        assert_eq!(words("src/a.rs", "struct GhClient; let x: Gh;"), vec![vec!["Gh"]]);
    }

    #[test]
    fn a_line_counts_once_however_many_words_it_names() {
        let text = "let u = \"github /repos/ etag\";\nlet v = 1;\nlet w = \"graphql\";\n";
        assert_eq!(lines("src/a.rs", text), vec![1, 3]);
        assert_eq!(hits("src/a.rs", text)[0].words, vec!["github", "/repos/", "etag"]);
    }

    #[test]
    fn the_forge_parts_and_the_composition_roots_may_name_the_forge() {
        let text = "let a = \"github\";\n";
        for path in ["src/gh.rs", "src/gh/rest.rs", "src/scaleset.rs", "src/discover.rs", "src/onboard.rs", "merge-queue/src/gh.rs", "merge-queue/src/gh/surface_io.rs", "merge-queue/src/protect.rs", "merge-queue/src/lib.rs", "src/supervisor/run.rs"] {
            assert!(hits(path, text).is_empty(), "{path}");
        }
        for path in ["src/ghost.rs", "src/cmd/scaleset.rs", "src/cmd/discover.rs", "src/supervisor/poll.rs", "merge-queue/src/main.rs", "merge-queue/src/core/mod.rs", "src/discovery.rs"] {
            assert_eq!(lines(path, text), vec![1], "{path}");
        }
    }

    #[test]
    fn strip_comments_keeps_offsets_lines_and_strings() {
        let text = "a // GONE1\nb /* GONE2\nGONE3 */ \"s // kept\" 'x' f<'a>\n";
        let out = strip_comments(text);
        assert_eq!(out.len(), text.len());
        assert_eq!(out.matches('\n').count(), text.matches('\n').count());
        assert!(out.contains("\"s // kept\"") && out.contains("'x'") && out.contains("f<'a>"));
        assert!(!out.contains("GONE"), "{out}");
    }

    #[test]
    fn what_it_blanks_is_only_what_the_program_s_own_reader_calls_a_comment_or_literal() {
        let text = "fn f() { let a = \"x // y\"; let b = r#\"/* z\"#; let c = '\\''; let d = '/'; } /* /* nested */ */ let e = 1; // tail\n";
        let (kept, code) = (strip_comments(text), blank_noncode(text));
        for (i, (k, c)) in kept.bytes().zip(code.bytes()).enumerate() {
            assert!(k == text.as_bytes()[i] || c == b' ', "byte {i} was blanked but is code");
        }
        assert!(kept.contains("\"x // y\"") && kept.contains("r#\"/* z\"#") && kept.contains("'/'"));
        assert!(!kept.contains("nested") && !kept.contains("tail"));
    }

    fn files() -> Vec<Source> {
        vec![
            src("src/a.rs", "let a = \"github\";\nlet b = \"etag\";\nlet c = 1;\n"),
            src("src/b.rs", "let a = \"graphql\";\n"),
            src("src/clean.rs", "let a = 1;\n"),
            src("src/gh.rs", "let a = \"github\";\n"),
        ]
    }

    #[test]
    fn a_file_that_matches_its_baseline_passes() {
        let p = check(&files(), &baseline_lines("src/a.rs 2\nsrc/b.rs 1\n"));
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn a_new_file_is_caught_with_its_line_its_word_and_the_fix() {
        let p = check(&files(), &baseline_lines("src/a.rs 2\n"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/b.rs:1 names the forge (`graphql`) outside the forge part; 1 line(s) in all, the file is not in tools/forge-words-baseline.txt"), "{p:?}");
        assert!(p[0].contains("line 1 `graphql`") && p[0].ends_with("| move the code behind the forge trait or into the forge part; tools/forge-words-baseline.txt may only go down"), "{p:?}");
    }

    #[test]
    fn a_file_that_grew_is_caught_with_every_line_to_look_at() {
        let p = check(&files(), &baseline_lines("src/a.rs 1\nsrc/b.rs 1\n"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/a.rs:1 names the forge (`github`) outside the forge part; 2 line(s) in all, tools/forge-words-baseline.txt:1 allows 1"), "{p:?}");
        assert!(p[0].contains("line 1 `github`; line 2 `etag`"), "{p:?}");
    }

    #[test]
    fn a_file_that_shrank_must_have_its_number_lowered() {
        let p = check(&files(), &baseline_lines("src/a.rs 5\nsrc/b.rs 1\n"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("tools/forge-words-baseline.txt:1: `src/a.rs` names the forge on 2 line(s) now, the baseline says 5 | lower the number in tools/forge-words-baseline.txt to 2"), "{p:?}");
    }

    #[test]
    fn a_stale_line_is_caught_whether_the_file_is_clean_a_forge_part_or_gone() {
        let p = check(&files(), &baseline_lines("src/a.rs 2\nsrc/b.rs 1\nsrc/clean.rs 3\nsrc/gh.rs 1\nsrc/gone.rs 2\n"));
        assert_eq!(p.len(), 3, "{p:?}");
        assert!(p[0].contains("`src/clean.rs` names the forge on no line now (it was 3)") && p[0].contains("| remove the line"), "{p:?}");
        assert!(p[1].contains("`src/gh.rs` names the forge on no line now (it was 1)"), "{p:?}");
        assert!(p[2].contains("`src/gone.rs` is not a source file any more"), "{p:?}");
    }

    #[test]
    fn a_malformed_or_repeated_line_is_caught() {
        let p = check(&files(), &baseline_lines("src/a.rs many\nsrc/a.rs 2\nsrc/a.rs 2\nsrc/b.rs 1\n"));
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].contains("is not `<path> <lines>`") && p[1].contains("is listed twice"), "{p:?}");
    }

    #[test]
    fn the_baseline_text_is_sorted_and_is_what_the_check_accepts() {
        let text = baseline_text(&files());
        assert_eq!(text, "src/a.rs 2\nsrc/b.rs 1\n");
        assert!(check(&files(), &baseline_lines(&text)).is_empty());
    }

    #[test]
    fn a_list_entry_that_names_no_file_is_caught() {
        let some = vec![src("src/gh.rs", ""), src("src/scaleset.rs", ""), src("src/discover.rs", ""), src("src/onboard.rs", ""), src("src/token.rs", ""), src("merge-queue/src/gh/x.rs", ""), src("merge-queue/src/protect.rs", ""), src("merge-queue/src/lib.rs", "")];
        let p = stale_lists(&some);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("composition root `src/supervisor/run.rs` is not a source file | the file was renamed or removed: update COMPOSITION_ROOTS"), "{p:?}");
        let p = stale_lists(&[src("src/supervisor/run.rs", ""), src("merge-queue/src/lib.rs", "")]);
        assert_eq!(p.len(), FORGE_PARTS.len(), "{p:?}");
    }

    /// The list here is the `github` part and the queue's `gh` and `protect` of the layering table:
    /// a module added to one of them and not to this list would be counted as an offender.
    #[test]
    fn the_forge_parts_are_the_github_modules_of_the_layering_table() {
        let all = parts();
        let github: Vec<&str> = all.iter().filter(|p| p.name == "github").flat_map(|p| p.modules.iter().copied()).collect();
        assert!(!github.is_empty());
        for m in github {
            assert!(FORGE_PARTS.contains(&format!("src/{m}").as_str()), "`{m}` is in the `github` part of tests/layering/layering.rs but not in FORGE_PARTS");
        }
        for m in ["merge-queue::gh", "merge-queue::protect"] {
            assert!(all.iter().any(|p| p.modules.contains(&m)), "`{m}` is not a module in tests/layering/layering.rs");
            assert!(FORGE_PARTS.contains(&m.replace("merge-queue::", "merge-queue/src/").as_str()), "`{m}` is not in FORGE_PARTS");
        }
        assert_eq!(FORGE_PARTS.len(), 7);
    }
}
