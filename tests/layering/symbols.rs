//! A symbol the `.ael` files name is a function that exists. `impl.Bind(ref.invariant("x")) {
//! verified_by = [impl.symbol("a_test")] }` says which test fails when the guarantee breaks; a test
//! that was renamed leaves a name that points at nothing, and `ael` is not run everywhere (there is no
//! Windows build), so nothing else notices. Each symbol must name exactly one function in the files
//! the components in the invariant's `scope` own (`impl.glob` in `.ael/system.k`).

use std::collections::BTreeMap;

use crate::bindings::glob_match;
use crate::rusttext::{blank_noncode, fn_spans};
use crate::sources::Source;

/// The top-level blocks of a `.k` text: each starts at a line that begins with `ael.` or `impl.` and
/// ends where its braces close (a brace in a string or a `#` comment does not count).
fn blocks(text: &str) -> Vec<String> {
    let (b, mut out) = (text.as_bytes(), Vec::new());
    let (mut depth, mut start, mut i) = (0i32, None::<usize>, 0);
    while i < b.len() {
        let line_start = i == 0 || b[i - 1] == b'\n';
        if depth == 0 && start.is_none() && line_start && (text[i..].starts_with("ael.") || text[i..].starts_with("impl.")) {
            start = Some(i);
        }
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'#' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start.take() {
                        out.push(text[s..=i].to_string());
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Every `<prefix>"name"` in `text`, the names.
fn quoted(text: &str, prefix: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    let open = format!("{prefix}\"");
    while let Some(p) = rest.find(&open) {
        rest = &rest[p + open.len()..];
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

/// The patterns each component owns: `impl.Bind(ref.component("x")) { owns = [impl.glob("..")] }`.
pub fn component_globs(k: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for b in blocks(k).iter().filter(|b| b.starts_with("impl.Bind(ref.component(")) {
        if let Some(name) = quoted(b, "ref.component(").into_iter().next() {
            out.entry(name).or_default().extend(quoted(b, "impl.glob("));
        }
    }
    out
}

/// The components each invariant is about: `ael.Invariant("x") { scope = [ref.component("a")] }`.
pub fn invariant_scopes(k: &str) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for b in blocks(k).iter().filter(|b| b.starts_with("ael.Invariant(")) {
        if let Some(name) = quoted(b, "ael.Invariant(").into_iter().next() {
            out.insert(name, quoted(b, "ref.component("));
        }
    }
    out
}

/// `(invariant, symbol)` of every `impl.Bind(ref.invariant("x")) { verified_by = [impl.symbol("t")] }`.
pub fn symbols(k: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for b in blocks(k).iter().filter(|b| b.starts_with("impl.Bind(ref.invariant(")) {
        if let Some(inv) = quoted(b, "ref.invariant(").into_iter().next() {
            out.extend(quoted(b, "impl.symbol(").into_iter().map(|s| (inv.clone(), s)));
        }
    }
    out
}

/// Every symbol that does not name exactly one function in the files its invariant's components own,
/// said with what to do about it.
pub fn check(files: &[Source], k: &str) -> Vec<String> {
    let (globs, scopes) = (component_globs(k), invariant_scopes(k));
    let mut problems = Vec::new();
    let mut counted: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for f in files {
        let code = blank_noncode(&f.text);
        for span in fn_spans(&code) {
            counted.entry(f.path.as_str()).or_default().push(span.name);
        }
    }
    for (inv, symbol) in symbols(k) {
        let Some(scope) = scopes.get(&inv) else {
            problems.push(format!("`{symbol}`: bound to the invariant `{inv}`, which no `ael.Invariant(\"{inv}\")` declares | fix the name of the invariant"));
            continue;
        };
        let owned: Vec<&str> = files.iter().map(|f| f.path.as_str()).filter(|p| scope.iter().any(|c| globs.get(c).is_some_and(|g| g.iter().any(|g| glob_match(g, p))))).collect();
        let found: Vec<&str> = owned.iter().copied().flat_map(|p| counted.get(p).into_iter().flatten().filter(|n| **n == symbol).map(move |_| p)).collect();
        let (comps, here) = (scope.join(", "), if owned.is_empty() { "no file" } else { "the files" });
        match found.len() {
            1 => {}
            0 => problems.push(format!("`{symbol}` (invariant `{inv}`): no function of that name in {here} that the components [{comps}] own | the test was renamed or is not written yet: bind the name that exists, or add the component that owns it to the invariant's `scope`")),
            n => problems.push(format!("`{symbol}` (invariant `{inv}`): {n} functions of that name in the files of [{comps}] ({}) | a symbol must name one function: rename the others", found.join(", "))),
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::src;

    const K: &str = "# a comment with { a brace\nael.Invariant(\"inv\") {\n    statement = \"a } in a string\"\n    scope = [ref.component(\"a\")]\n}\nimpl.Bind(ref.component(\"a\")) { owns = [impl.glob(\"src/a.rs\")] }\nimpl.Bind(ref.component(\"b\")) { owns = [impl.glob(\"src/b.rs\")] }\nimpl.Bind(ref.invariant(\"inv\")) {\n    verified_by = [impl.symbol(\"one\"), impl.symbol(\"lost\"), impl.symbol(\"twice\"), impl.symbol(\"elsewhere\")]\n}\nimpl.Bind(ref.invariant(\"nobody\")) { verified_by = [impl.symbol(\"one\")] }\n";

    fn tree() -> Vec<Source> {
        vec![
            src("src/a.rs", "#[test]\nfn one() {}\nfn twice() {}\n// fn lost() {}\nconst S: &str = \"fn lost() {}\";\n"),
            src("src/b.rs", "fn twice() {}\nfn elsewhere() {}\n"),
            src("src/c.rs", "fn lost() {}\n"),
        ]
    }

    #[test]
    fn the_blocks_components_scopes_and_symbols_are_read_whatever_braces_a_string_or_a_comment_holds() {
        assert_eq!(blocks(K).len(), 5);
        assert_eq!(component_globs(K)["a"], vec!["src/a.rs"]);
        assert_eq!(invariant_scopes(K)["inv"], vec!["a"]);
        assert_eq!(symbols(K).iter().map(|s| s.1.as_str()).collect::<Vec<_>>(), ["one", "lost", "twice", "elsewhere", "one"]);
    }

    #[test]
    fn a_symbol_that_names_no_function_two_or_one_in_a_file_the_scope_does_not_own_is_caught() {
        let p = check(&tree(), K);
        assert_eq!(p.len(), 3, "{p:#?}");
        assert!(p.iter().any(|m| m.starts_with("`lost` (invariant `inv`): no function of that name") && m.contains("bind the name that exists")), "{p:#?}");
        assert!(p.iter().any(|m| m.starts_with("`elsewhere`") && m.contains("[a]")), "a function in b.rs does not count for a scope of a: {p:#?}");
        assert!(p.iter().any(|m| m.starts_with("`one`") && m.contains("`nobody`") && m.contains("no `ael.Invariant(\"nobody\")`")), "{p:#?}");
        assert!(!p.iter().any(|m| m.starts_with("`twice`")), "one function of that name in the files of the scope is the rule: {p:#?}");
        let both = K.replace("scope = [ref.component(\"a\")]", "scope = [ref.component(\"a\"), ref.component(\"b\")]");
        assert!(check(&tree(), &both).iter().any(|m| m.starts_with("`twice` (invariant `inv`): 2 functions") && m.contains("src/a.rs") && m.contains("src/b.rs")), "{:#?}", check(&tree(), &both));
        let mut two = tree();
        two[0].text.push_str("fn one() {}\n");
        assert!(check(&two, K).iter().any(|m| m.starts_with("`one` (invariant `inv`): 2 functions")), "{:#?}", check(&two, K));
    }

    #[test]
    fn a_symbol_that_names_one_function_in_the_files_its_scope_owns_is_fine() {
        let k = "ael.Invariant(\"inv\") { scope = [ref.component(\"a\")] }\nimpl.Bind(ref.component(\"a\")) { owns = [impl.glob(\"src/**\")] }\nimpl.Bind(ref.invariant(\"inv\")) { verified_by = [impl.symbol(\"twice\")] }\n";
        let mut files = tree();
        files.remove(1);
        assert!(check(&files, k).is_empty(), "{:#?}", check(&files, k));
    }
}
