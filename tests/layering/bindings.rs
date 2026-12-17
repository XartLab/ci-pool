//! Every source file is part of the program (a `mod` declaration reaches it) and is owned by a
//! component in `.ael/system.k` (an `impl.glob` matches it). Without the second, `ael check` does
//! not look at the file, so the directions it enforces do not apply to it. The files that are not
//! bound today are in `tools/ael-unbound-baseline.txt`, which only shrinks.

use std::collections::BTreeSet;

use crate::rusttext::{blank_noncode, mod_decls};
use crate::sources::{Line, Source};

pub const BASELINE: &str = "tools/ael-unbound-baseline.txt";
pub const SYSTEM: &str = ".ael/system.k";

/// The roots of the crates: the files cargo starts from.
fn is_root(path: &str) -> bool {
    ["src", "merge-queue/src"].iter().any(|dir| {
        path.strip_prefix(dir).and_then(|r| r.strip_prefix('/')).is_some_and(|r| r == "main.rs" || r == "lib.rs" || r.starts_with("bin/"))
    })
}

/// The files that `mod name;` declarations reach from the crate roots, by the rules of Rust: a
/// module of a root, `mod.rs` or `lib.rs`/`main.rs` file lives beside it; a module of any other
/// file `a.rs` lives in the folder `a/`.
pub fn reachable(files: &[Source]) -> BTreeSet<String> {
    let mut reached: BTreeSet<String> = BTreeSet::new();
    let mut todo: Vec<&Source> = files.iter().filter(|f| is_root(&f.path)).collect();
    for f in &todo {
        reached.insert(f.path.clone());
    }
    while let Some(file) = todo.pop() {
        let (dir, stem) = file.path.rsplit_once('/').map_or(("", file.path.as_str()), |(d, n)| (d, n));
        let stem = stem.strip_suffix(".rs").unwrap_or(stem);
        let folder = if matches!(stem, "main" | "lib" | "mod") { dir.to_string() } else { format!("{dir}/{stem}") };
        for name in mod_decls(&blank_noncode(&file.text)) {
            for candidate in [format!("{folder}/{name}.rs"), format!("{folder}/{name}/mod.rs")] {
                let found = files.iter().find(|f| f.path == candidate).filter(|_| reached.insert(candidate.clone()));
                if let Some(f) = found {
                    todo.push(f);
                }
            }
        }
    }
    reached
}

/// Files that no `mod` declaration reaches: cargo does not build them.
pub fn unreachable_files(files: &[Source]) -> Vec<String> {
    let reached = reachable(files);
    files
        .iter()
        .filter(|f| !reached.contains(&f.path))
        .map(|f| {
            format!("{}: no `mod` declaration reaches this file, so cargo never builds it | declare it with `mod <name>;` in its parent, or delete it", f.path)
        })
        .collect()
}

/// The patterns of every `impl.glob("...")` in a `.ael` file.
pub fn ael_globs(system: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = system;
    while let Some(p) = rest.find("impl.glob(\"") {
        rest = &rest[p + "impl.glob(\"".len()..];
        match rest.find('"') {
            Some(end) => {
                out.push(rest[..end].to_string());
                rest = &rest[end..];
            }
            None => break,
        }
    }
    out
}

/// `*` is any run of characters but `/`, `**` any run at all, `?` one character but `/`.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    fn go(p: &[u8], s: &[u8]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') if p.get(1) == Some(&b'*') => {
                let rest = &p[2..];
                let rest = if rest.first() == Some(&b'/') { &rest[1..] } else { rest };
                (0..=s.len()).any(|i| go(rest, &s[i..]))
            }
            Some(b'*') => (0..=s.len()).take_while(|&i| i == 0 || s[i - 1] != b'/').any(|i| go(&p[1..], &s[i..])),
            Some(b'?') => s.first().is_some_and(|&c| c != b'/') && go(&p[1..], &s[1..]),
            Some(&c) => s.first() == Some(&c) && go(&p[1..], &s[1..]),
        }
    }
    go(pattern.as_bytes(), path.as_bytes())
}

/// The files no glob matches.
pub fn unbound(files: &[Source], globs: &[String]) -> Vec<String> {
    files.iter().filter(|f| !globs.iter().any(|g| glob_match(g, &f.path))).map(|f| f.path.clone()).collect()
}

/// Every problem: a file no glob matches that the baseline does not list, and a baseline line
/// whose file is bound now or is gone.
pub fn check_bound(files: &[Source], system: &str, baseline: &[Line]) -> Vec<String> {
    let globs = ael_globs(system);
    let mut problems = Vec::new();
    if globs.is_empty() {
        problems.push(format!("{SYSTEM}: no `impl.glob(\"...\")` found | the check reads which files each component owns from there; has the file's format changed?"));
    }
    let loose: BTreeSet<String> = unbound(files, &globs).into_iter().collect();
    let listed: BTreeSet<&str> = baseline.iter().map(|l| l.text.as_str()).collect();
    for path in &loose {
        if !listed.contains(path.as_str()) {
            problems.push(format!(
                "{path}: no `impl.glob` in {SYSTEM} matches this file, so `ael check` does not see it | add it to the component that owns it (`impl.Bind(...) {{ owns = [impl.glob(\"{path}\")] }}`); old files are listed in {BASELINE}, a new one may not be added"
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for l in baseline {
        if !seen.insert(l.text.as_str()) {
            problems.push(format!("{BASELINE}:{}: `{}` is listed twice | remove one of them", l.no, l.text));
        } else if !files.iter().any(|f| f.path == l.text) {
            problems.push(format!("{BASELINE}:{}: `{}` is not a source file any more | remove the line", l.no, l.text));
        } else if !loose.contains(&l.text) {
            problems.push(format!("{BASELINE}:{}: `{}` is bound in {SYSTEM} now | remove the line: the baseline only shrinks", l.no, l.text));
        }
    }
    problems
}

/// Today's unbound files, the text of the baseline file.
pub fn baseline_text(files: &[Source], system: &str) -> String {
    unbound(files, &ael_globs(system)).into_iter().map(|p| format!("{p}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{baseline_lines, src};

    const SYSTEM_K: &str = "impl.Bind(ref.component(\"a\")) { owns = [impl.glob(\"src/a.rs\"), impl.glob(\"src/deep/**\")] }\nimpl.Bind(ref.component(\"b\")) { owns = [impl.glob(\"src/main.rs\")] }\n";

    fn tree() -> Vec<Source> {
        vec![
            src("src/main.rs", "mod a;\n#[cfg(unix)]\nmod deep;\nmod nested;\n"),
            src("src/a.rs", ""),
            src("src/deep/mod.rs", "mod leaf;\n"),
            src("src/deep/leaf.rs", ""),
            src("src/nested.rs", "mod inner;\n"),
            src("src/nested/inner.rs", ""),
        ]
    }

    #[test]
    fn files_are_reached_through_mod_declarations_in_both_layouts() {
        assert!(unreachable_files(&tree()).is_empty(), "{:?}", unreachable_files(&tree()));
    }

    #[test]
    fn a_file_no_mod_declares_is_caught() {
        let mut t = tree();
        t.push(src("src/orphan.rs", ""));
        t.push(src("src/deep/lost.rs", ""));
        let p = unreachable_files(&t);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].starts_with("src/orphan.rs: no `mod` declaration reaches this file"), "{p:?}");
        assert!(p[1].starts_with("src/deep/lost.rs: no `mod`"), "{p:?}");
    }

    #[test]
    fn a_mod_in_a_comment_does_not_reach_and_each_crate_has_its_own_root() {
        let t = vec![src("src/main.rs", "// mod a;\n"), src("src/a.rs", ""), src("merge-queue/src/lib.rs", "pub mod b;\n"), src("merge-queue/src/b.rs", "")];
        let p = unreachable_files(&t);
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/a.rs:"), "{p:?}");
    }

    #[test]
    fn globs_are_read_from_the_ael_text_and_matched() {
        assert_eq!(ael_globs(SYSTEM_K), vec!["src/a.rs", "src/deep/**", "src/main.rs"]);
        assert!(glob_match("src/a.rs", "src/a.rs"));
        assert!(!glob_match("src/a.rs", "src/ab.rs"));
        assert!(glob_match("src/*.rs", "src/a.rs"));
        assert!(!glob_match("src/*.rs", "src/deep/leaf.rs"));
        assert!(glob_match("src/**", "src/deep/leaf.rs"));
        assert!(glob_match("src/**/leaf.rs", "src/leaf.rs"));
        assert!(glob_match("src/**/leaf.rs", "src/deep/x/leaf.rs"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src//.rs"));
    }

    #[test]
    fn a_file_no_glob_matches_is_caught_with_the_line_to_add() {
        let p = check_bound(&tree(), SYSTEM_K, &[]);
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].starts_with("src/nested.rs: no `impl.glob` in .ael/system.k matches this file"), "{p:?}");
        assert!(p[0].contains("impl.glob(\"src/nested.rs\")"), "{p:?}");
        assert!(p[1].starts_with("src/nested/inner.rs: no `impl.glob`"), "{p:?}");
    }

    #[test]
    fn a_listed_unbound_file_passes_and_a_stale_line_is_caught() {
        let ok = check_bound(&tree(), SYSTEM_K, &baseline_lines("src/nested.rs\nsrc/nested/inner.rs\n"));
        assert!(ok.is_empty(), "{ok:?}");
        let stale = check_bound(&tree(), SYSTEM_K, &baseline_lines("src/nested.rs\nsrc/nested/inner.rs\nsrc/a.rs\nsrc/gone.rs\nsrc/nested.rs\n"));
        assert_eq!(stale.len(), 3, "{stale:?}");
        assert!(stale[0].contains("`src/a.rs` is bound in .ael/system.k now | remove the line"), "{stale:?}");
        assert!(stale[1].contains("`src/gone.rs` is not a source file any more"), "{stale:?}");
        assert!(stale[2].contains("`src/nested.rs` is listed twice"), "{stale:?}");
    }

    #[test]
    fn a_system_file_without_globs_is_reported_instead_of_binding_nothing_silently() {
        let p = check_bound(&tree(), "component only", &[]);
        assert!(p[0].starts_with(".ael/system.k: no `impl.glob"), "{p:?}");
    }

    #[test]
    fn the_baseline_text_is_what_the_check_accepts() {
        let text = baseline_text(&tree(), SYSTEM_K);
        assert_eq!(text, "src/nested.rs\nsrc/nested/inner.rs\n");
        assert!(check_bound(&tree(), SYSTEM_K, &baseline_lines(&text)).is_empty());
    }
}
