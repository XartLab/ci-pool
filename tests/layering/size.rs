//! The size ratchet: no file longer than [`MAX_FILE`] lines outside its tests, no function longer
//! than [`MAX_FN`] lines. Today's offenders are in `tools/size-baseline.txt` with their sizes; an
//! offender may shrink (its line must then be lowered) and may not grow, and no new one may appear.

use std::collections::BTreeMap;

use crate::rusttext::{blank_noncode, fn_spans, line_of, test_ranges, without_tests};
use crate::sources::{Line, Source};

pub const BASELINE: &str = "tools/size-baseline.txt";
pub const MAX_FILE: usize = 800;
pub const MAX_FN: usize = 150;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offender {
    /// `path` for a file, `path::name` for a function (`name#2` for a second one of that name).
    pub key: String,
    pub size: usize,
    pub limit: usize,
    /// For a function, the line it starts on.
    pub at: Option<usize>,
}

/// Lines of a file that are not part of a test item (`#[cfg(test)]` modules, `#[test]` functions).
pub fn non_test_lines(text: &str) -> usize {
    let code = blank_noncode(text);
    let total = text.lines().count();
    let mut in_test = vec![false; total + 2];
    for (from, to) in test_ranges(&code) {
        let first = line_of(&code, from);
        let last = line_of(&code, to.saturating_sub(1).max(from));
        for line in first..=last {
            if let Some(slot) = in_test.get_mut(line) {
                *slot = true;
            }
        }
    }
    (1..=total).filter(|&l| !in_test[l]).count()
}

/// Every file over the file limit and every function over the function limit.
pub fn offenders(files: &[Source]) -> Vec<Offender> {
    let mut out = Vec::new();
    for f in files {
        let lines = non_test_lines(&f.text);
        if lines > MAX_FILE {
            out.push(Offender { key: f.path.clone(), size: lines, limit: MAX_FILE, at: None });
        }
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for span in fn_spans(&without_tests(&blank_noncode(&f.text))) {
            if span.lines() <= MAX_FN {
                continue;
            }
            let n = seen.entry(span.name.clone()).or_insert(0);
            *n += 1;
            let key = if *n == 1 { format!("{}::{}", f.path, span.name) } else { format!("{}::{}#{}", f.path, span.name, n) };
            out.push(Offender { key, size: span.lines(), limit: MAX_FN, at: Some(span.start) });
        }
    }
    out
}

fn parse(l: &Line) -> Option<(&str, usize)> {
    let (key, n) = l.text.rsplit_once(' ')?;
    Some((key.trim(), n.trim().parse().ok()?))
}

/// Every problem: an offender that is new or grew, a baseline size that is no longer exact, and a
/// baseline line whose file or function is gone or is under its limit.
pub fn check(files: &[Source], baseline: &[Line]) -> Vec<String> {
    let found = offenders(files);
    let mut problems = Vec::new();
    let mut listed: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for l in baseline {
        match parse(l) {
            None => problems.push(format!("{BASELINE}:{}: `{}` is not `<path>[::<function>] <lines>` | write the file or function and its size in lines, e.g. `src/supervisor.rs 2995`", l.no, l.text)),
            Some((key, size)) => {
                if let Some((_, first)) = listed.insert(key, (size, l.no)) {
                    problems.push(format!("{BASELINE}:{}: `{key}` is listed twice (first on line {first}) | remove one of them", l.no));
                }
            }
        }
    }
    for o in &found {
        let (path, name) = o.key.split_once("::").unwrap_or((o.key.as_str(), ""));
        let (size, limit) = (o.size, o.limit);
        let is_new = match o.at {
            Some(line) => format!("{path}:{line} function `{name}` is {size} lines, over the limit of {limit}"),
            None => format!("{path} has {size} lines outside its tests, over the limit of {limit}"),
        };
        let grew = |base: usize| match o.at {
            Some(line) => format!("{path}:{line} function `{name}` grew from {base} to {size} lines (limit {limit})"),
            None => format!("{path} grew from {base} to {size} lines outside its tests (limit {limit})"),
        };
        match listed.get(o.key.as_str()) {
            None => problems.push(format!("{is_new} | split it by what it does and move a part with its own tests into a module of its own; an old offender is listed in {BASELINE} and may only shrink, a new one may not be added")),
            Some(&(base, no)) if size > base => problems.push(format!("{} | move what you added into another module or function; the size in {BASELINE}:{no} may only go down", grew(base))),
            Some(&(base, no)) if size < base => problems.push(format!("{BASELINE}:{no}: `{}` is now {size} lines, the baseline says {base} | lower the line to `{} {size}`: the ratchet only tightens", o.key, o.key)),
            Some(_) => {}
        }
    }
    for (key, (size, no)) in &listed {
        match found.iter().find(|o| o.key == *key) {
            Some(_) => {}
            None => {
                let now = measure(files, key);
                problems.push(match now {
                    Some(n) => format!("{BASELINE}:{no}: `{key}` is now {n} lines, under its limit | remove the line (it was {size}): the baseline only shrinks"),
                    None => format!("{BASELINE}:{no}: `{key}` is not in the source any more (removed or renamed) | remove the line"),
                });
            }
        }
    }
    problems
}

/// The size of a file or function by key, when it exists at all.
fn measure(files: &[Source], key: &str) -> Option<usize> {
    match key.split_once("::") {
        None => files.iter().find(|f| f.path == key).map(|f| non_test_lines(&f.text)),
        Some((path, name)) => {
            let f = files.iter().find(|f| f.path == path)?;
            let (name, ordinal) = match name.split_once('#') {
                Some((n, o)) => (n, o.parse::<usize>().ok()?),
                None => (name, 1),
            };
            fn_spans(&without_tests(&blank_noncode(&f.text))).into_iter().filter(|s| s.name == name).nth(ordinal - 1).map(|s| s.lines())
        }
    }
}

/// Today's offenders, the text of the baseline file.
pub fn baseline_text(files: &[Source]) -> String {
    offenders(files).into_iter().map(|o| format!("{} {}\n", o.key, o.size)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{baseline_lines, src};

    /// A function body of `n` lines in all (the `fn` line and the closing brace included).
    fn function(name: &str, n: usize) -> String {
        let mut s = format!("fn {name}() {{\n");
        for i in 0..n - 2 {
            s.push_str(&format!("    let _x{i} = {i};\n"));
        }
        s.push_str("}\n");
        s
    }

    fn file(n: usize) -> String {
        (0..n).map(|i| format!("const C{i}: u8 = 0;\n")).collect()
    }

    #[test]
    fn the_limits_are_the_ones_the_design_names() {
        assert_eq!((MAX_FILE, MAX_FN), (800, 150));
    }

    #[test]
    fn a_function_is_over_the_limit_only_past_150_lines() {
        let at = [src("src/a.rs", &function("fits", 150)), src("src/b.rs", &function("long", 151))];
        let o = offenders(&at);
        assert_eq!(o, vec![Offender { key: "src/b.rs::long".into(), size: 151, limit: 150, at: Some(1) }]);
    }

    #[test]
    fn test_code_is_not_counted_in_a_file() {
        let text = format!("{}#[cfg(test)]\nmod tests {{\n{}}}\n", file(700), file(500));
        assert_eq!(non_test_lines(&text), 700);
        assert!(offenders(&[src("src/a.rs", &text)]).is_empty());
        assert_eq!(non_test_lines(&file(801)), 801);
    }

    #[test]
    fn a_long_test_function_is_not_an_offender() {
        let text = format!("#[cfg(test)]\nmod tests {{\n{}}}\n#[test]\n{}", function("t", 200), function("lone", 200));
        assert!(offenders(&[src("src/a.rs", &text)]).is_empty());
    }

    #[test]
    fn two_long_functions_of_one_name_get_their_own_lines() {
        let text = format!("{}{}", function("new", 160), function("new", 170));
        let o = offenders(&[src("src/a.rs", &text)]);
        let keys: Vec<(&str, usize)> = o.iter().map(|o| (o.key.as_str(), o.size)).collect();
        assert_eq!(keys, vec![("src/a.rs::new", 160), ("src/a.rs::new#2", 170)]);
    }

    fn files() -> Vec<Source> {
        vec![src("src/big.rs", &file(900)), src("src/ok.rs", &function("long", 160)), src("src/small.rs", &file(10))]
    }

    #[test]
    fn an_offender_that_matches_the_baseline_passes() {
        let p = check(&files(), &baseline_lines("src/big.rs 900\nsrc/ok.rs::long 160\n"));
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn a_new_offender_is_caught_with_its_size_and_the_fix() {
        let p = check(&files(), &baseline_lines("src/big.rs 900\n"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/ok.rs:1 function `long` is 160 lines, over the limit of 150 | split it"), "{p:?}");
    }

    #[test]
    fn an_offender_that_grew_is_caught() {
        let p = check(&files(), &baseline_lines("src/big.rs 899\nsrc/ok.rs::long 160\n"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/big.rs grew from 899 to 900 lines outside its tests (limit 800) | move what you added"), "{p:?}");
    }

    #[test]
    fn an_offender_that_shrank_must_have_its_line_lowered() {
        let p = check(&files(), &baseline_lines("src/big.rs 950\nsrc/ok.rs::long 160\n"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("tools/size-baseline.txt:1: `src/big.rs` is now 900 lines, the baseline says 950 | lower the line to `src/big.rs 900`"), "{p:?}");
    }

    #[test]
    fn an_offender_that_fell_under_its_limit_or_vanished_is_a_stale_line() {
        let p = check(&files(), &baseline_lines("src/big.rs 900\nsrc/ok.rs::long 160\nsrc/small.rs 900\nsrc/gone.rs::run 200\nsrc/ok.rs::renamed 200\n"));
        assert_eq!(p.len(), 3, "{p:?}");
        assert!(p[0].contains("`src/gone.rs::run` is not in the source any more"), "{p:?}");
        assert!(p[1].contains("`src/ok.rs::renamed` is not in the source any more"), "{p:?}");
        assert!(p[2].contains("`src/small.rs` is now 10 lines, under its limit | remove the line"), "{p:?}");
    }

    #[test]
    fn a_malformed_or_repeated_line_is_caught() {
        let p = check(&files(), &baseline_lines("src/big.rs lots\nsrc/big.rs 900\nsrc/big.rs 900\nsrc/ok.rs::long 160\n"));
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].contains("is not `<path>[::<function>] <lines>`") && p[1].contains("is listed twice"), "{p:?}");
    }

    #[test]
    fn the_baseline_text_is_what_the_check_accepts() {
        let text = baseline_text(&files());
        assert_eq!(text, "src/big.rs 900\nsrc/ok.rs::long 160\n");
        assert!(check(&files(), &baseline_lines(&text)).is_empty());
    }
}
