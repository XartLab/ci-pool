//! The wrapper guard: a hub that holds another hub writes every method of `Hub` itself.
//!
//! The queue's `Hub` (`merge-queue/src/core/hub.rs`) has methods with a default body that does
//! nothing (`in_flight`, `repo_lost`, `landed`, `holds`, `scopes`, ...): a hub that has no use for
//! one leaves it out. A hub that wraps another (`Scoped` holds a `Box<dyn Hub>` and passes calls
//! on) must not: the compiler accepts the missing method, the default runs, and the call never
//! reaches the hub inside. That happened once (a queue behind `Scoped` never told the reader what it
//! had in flight) and nothing said so. This guard reads the trait and every `impl Hub for T` outside
//! test code; when `T` holds another hub, each method of the trait must be written in that impl.
//!
//! Which types hold another hub: the `impl` header names `Hub` besides the one it implements
//! (`impl<H: Hub> Hub for T<H>`, `impl Hub for Box<dyn Hub>`), or `struct T` mentions `Hub` anywhere
//! in its definition (`inner: Box<dyn Hub>`, `H: Hub`). There is no ratchet list: a wrapper that
//! really means to do nothing for a method writes it with that body.

use std::collections::BTreeSet;

use crate::rusttext::{blank_noncode, is_ident, line_of, matching, without_tests};
use crate::sources::Source;

/// Where the trait is.
pub const TRAIT_FILE: &str = "merge-queue/src/core/hub.rs";

/// One `impl Hub for T` outside test code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubImpl {
    pub path: String,
    pub line: usize,
    /// The first name of the type (`Scoped`, `Box`).
    pub ty: String,
    /// Whether the type holds another hub.
    pub wraps: bool,
    /// The methods written in the impl.
    pub methods: Vec<String>,
}

/// Test code by where it lives: the folders and files that exist for tests only.
fn is_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.split('/').any(|p| p == "tests") || name == "tests.rs" || name.ends_with("_tests.rs")
}

/// The index of the next whole word `word` at or after `from`.
fn find_word(code: &str, word: &str, from: usize) -> Option<usize> {
    let b = code.as_bytes();
    let mut at = from;
    while let Some(i) = code.get(at..)?.find(word) {
        let (s, e) = (at + i, at + i + word.len());
        if (s == 0 || !is_ident(b[s - 1])) && (e >= b.len() || !is_ident(b[e])) {
            return Some(s);
        }
        at = e;
    }
    None
}

fn has_word(code: &str, word: &str) -> bool {
    find_word(code, word, 0).is_some()
}

/// The names of the `fn` items that sit directly in `body` (the text between the braces of a trait
/// or an impl), with or without a body of their own.
fn top_level_fns(body: &str) -> Vec<String> {
    let b = body.as_bytes();
    let (mut depth, mut out, mut i) = (0usize, Vec::new(), 0);
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            b'f' if depth == 0 && body[i..].starts_with("fn") && (i == 0 || !is_ident(b[i - 1])) => {
                let mut j = i + 2;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                let start = j;
                while j < b.len() && is_ident(b[j]) {
                    j += 1;
                }
                if j > start && start > i + 2 {
                    out.push(body[start..j].to_string());
                    i = j;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// The methods of `trait Hub`, from the file that declares it; `None` when it is not there.
pub fn trait_methods(files: &[Source]) -> Option<Vec<String>> {
    let file = files.iter().find(|f| f.path == TRAIT_FILE)?;
    let code = without_tests(&blank_noncode(&file.text));
    let at = trait_hub(&code)?;
    let open = at + code[at..].find('{')?;
    let close = matching(code.as_bytes(), open);
    Some(top_level_fns(&code[open + 1..close]))
}

/// The index of `Hub` in `trait Hub`.
fn trait_hub(code: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(t) = find_word(code, "trait", from) {
        let rest = &code[t + 5..];
        let skipped = rest.len() - rest.trim_start().len();
        if rest.trim_start().starts_with("Hub") && !is_ident(rest.trim_start().as_bytes().get(3).copied().unwrap_or(b' ')) {
            return Some(t + 5 + skipped);
        }
        from = t + 5;
    }
    None
}

/// The index just past the generics that start at `from` (`<H: Hub, F: Fn() -> u8>`), or `from`
/// when there are none.
fn skip_generics(code: &str, from: usize) -> usize {
    let b = code.as_bytes();
    let mut i = from;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    if b.get(i) != Some(&b'<') {
        return from;
    }
    let mut depth = 0usize;
    while i < b.len() {
        match b[i] {
            b'<' => depth += 1,
            b'>' if i > 0 && b[i - 1] == b'-' => {}
            b'>' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    from
}

/// Whether `struct <name>` is defined in `code` with the trait `Hub` named anywhere in its definition
/// (generics, where clause and fields).
fn struct_holds_hub(code: &str, name: &str) -> bool {
    let mut from = 0;
    while let Some(s) = find_word(code, "struct", from) {
        from = s + 6;
        let rest = code[from..].trim_start();
        let at = code.len() - rest.len();
        if !rest.starts_with(name) || rest.as_bytes().get(name.len()).is_some_and(|c| is_ident(*c)) {
            continue;
        }
        let after = skip_generics(code, at + name.len());
        let Some(d) = code[after..].find(['{', '(', ';']).map(|d| after + d) else { continue };
        let end = match code.as_bytes()[d] {
            b';' => d,
            b'{' => matching(code.as_bytes(), d),
            _ => {
                let p = matching(code.as_bytes(), d);
                code[p..].find(['{', ';']).map_or(p, |e| p + e)
            }
        };
        if has_word(&code[at..end.min(code.len())], "Hub") {
            return true;
        }
    }
    false
}

/// Every `impl Hub for T` in `files` outside test code.
pub fn hub_impls(files: &[Source]) -> Vec<HubImpl> {
    let code: Vec<(&Source, String)> = files.iter().filter(|f| !is_test_file(&f.path)).map(|f| (f, without_tests(&blank_noncode(&f.text)))).collect();
    let mut out = Vec::new();
    for (file, text) in &code {
        let mut from = 0;
        while let Some(i) = find_word(text, "impl", from) {
            from = i + 4;
            let Some(open) = text[from..].find('{').map(|o| from + o) else { break };
            let header = &text[i..open];
            let Some(h) = find_word(header, "Hub", 0) else { continue };
            // `Hub for T`: the first `Hub` that is followed by `for`.
            let mut at = h;
            let mut found = None;
            loop {
                let after = header[at + 3..].trim_start();
                if after.starts_with("for") && !after.as_bytes().get(3).is_some_and(|c| is_ident(*c)) {
                    found = Some(at);
                    break;
                }
                match find_word(header, "Hub", at + 3) {
                    Some(n) => at = n,
                    None => break,
                }
            }
            let Some(at) = found else { continue };
            let ty_text = header[at + 3..].trim_start()[3..].trim();
            let ty_text = ty_text[..find_word(ty_text, "where", 0).unwrap_or(ty_text.len())].trim();
            let ty: String = ty_text.trim_start_matches(|c: char| !(c.is_alphanumeric() || c == '_')).chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let others = format!("{}{}", &header[..at], &ty_text);
            let wraps = has_word(&others, "Hub") || code.iter().any(|(_, t)| struct_holds_hub(t, &ty));
            let close = matching(text.as_bytes(), open);
            out.push(HubImpl { path: file.path.clone(), line: line_of(text, i), ty, wraps, methods: top_level_fns(&text[open + 1..close]) });
            from = close;
        }
    }
    out
}

pub fn check(files: &[Source]) -> Vec<String> {
    let Some(methods) = trait_methods(files).filter(|m| !m.is_empty()) else {
        return vec![format!("{TRAIT_FILE}: `trait Hub` is not there or has no methods, so there is nothing to hold a wrapper against | if the trait moved, change `TRAIT_FILE` in tests/layering/hubs.rs")];
    };
    let impls = hub_impls(files);
    if impls.is_empty() {
        return vec!["no `impl Hub for T` found outside test code: the guard cannot read the sources any more | see tests/layering/hubs.rs".to_string()];
    }
    let mut problems = Vec::new();
    for imp in impls.iter().filter(|i| i.wraps) {
        let written: BTreeSet<&str> = imp.methods.iter().map(String::as_str).collect();
        let missing: Vec<&str> = methods.iter().map(String::as_str).filter(|m| !written.contains(m)).collect();
        if !missing.is_empty() {
            problems.push(format!("{}:{}: `{}` holds another hub and does not write {} | forward it to the inner hub: a default body here drops the call", imp.path, imp.line, imp.ty, missing.join(", ")));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::src;

    const TRAIT: &str = "pub trait Hub {\n    fn ready(&mut self) -> Result<Vec<Pr>, String>;\n    /// Told.\n    fn in_flight(&mut self, _numbers: &[u64]) {}\n    fn label_gone(&mut self) -> bool {\n        false\n    }\n    fn fresh(&mut self, n: &[u64]) -> Vec<u64>;\n}\n";

    fn files(rest: &[(&str, &str)]) -> Vec<Source> {
        let mut v = vec![src(TRAIT_FILE, &format!("{TRAIT}#[cfg(test)]\nmod tests {{\n    impl Hub for T {{ }}\n}}\n"))];
        v.extend(rest.iter().map(|(p, t)| src(p, t)));
        v
    }

    const WRAPPER: &str = "pub struct Scoped {\n    inner: Box<dyn Hub>,\n}\nimpl Hub for Scoped {\n    fn ready(&mut self) -> Result<Vec<Pr>, String> { self.inner.ready() }\n    fn in_flight(&mut self, n: &[u64]) { self.inner.in_flight(n) }\n    fn label_gone(&mut self) -> bool { self.inner.label_gone() }\n    fn fresh(&mut self, n: &[u64]) -> Vec<u64> { self.inner.fresh(n) }\n}\n";

    #[test]
    fn the_methods_of_the_trait_are_read_with_and_without_a_body() {
        assert_eq!(trait_methods(&files(&[])).unwrap(), ["ready", "in_flight", "label_gone", "fresh"]);
        assert_eq!(trait_methods(&[src("x.rs", TRAIT)]), None);
    }

    #[test]
    fn a_wrapper_that_writes_every_method_passes() {
        assert!(check(&files(&[("merge-queue/src/gh/scoped.rs", WRAPPER)])).is_empty());
    }

    #[test]
    fn a_wrapper_that_leaves_a_method_to_its_default_fails_naming_it_and_the_fix() {
        let text = WRAPPER.replace("    fn in_flight(&mut self, n: &[u64]) { self.inner.in_flight(n) }\n", "");
        let p = check(&files(&[("merge-queue/src/gh/scoped.rs", &text)]));
        assert_eq!(p, vec!["merge-queue/src/gh/scoped.rs:4: `Scoped` holds another hub and does not write in_flight | forward it to the inner hub: a default body here drops the call"]);
        let text = text.replace("    fn label_gone(&mut self) -> bool { self.inner.label_gone() }\n", "");
        let p = check(&files(&[("merge-queue/src/gh/scoped.rs", &text)]));
        assert!(p.len() == 1 && p[0].contains("does not write in_flight, label_gone |"), "{p:?}");
    }

    #[test]
    fn a_hub_that_holds_no_other_hub_may_leave_methods_to_their_defaults() {
        let leaf = "pub struct Writer(pub Reader);\nimpl Hub for Writer {\n    fn ready(&mut self) -> Result<Vec<Pr>, String> { self.0.ready() }\n    fn fresh(&mut self, n: &[u64]) -> Vec<u64> { Vec::new() }\n}\n";
        assert!(check(&files(&[("merge-queue/src/gh.rs", leaf)])).is_empty());
        let imps = hub_impls(&files(&[("merge-queue/src/gh.rs", leaf)]));
        assert_eq!(imps.len(), 1);
        assert!(!imps[0].wraps && imps[0].ty == "Writer" && imps[0].methods == ["ready", "fresh"]);
    }

    #[test]
    fn a_wrapper_is_known_by_its_struct_its_generics_or_its_type() {
        let none = "impl Hub for X {\n    fn ready(&mut self) -> Result<Vec<Pr>, String> { todo!() }\n}\n";
        for (what, text) in [
            ("a boxed hub", format!("struct X {{ inner: Box<dyn Hub> }}\n{none}")),
            ("a generic hub", format!("struct X<H> where H: Hub {{ inner: H }}\n{none}")),
            ("a hub behind a lock", format!("struct X(std::sync::Mutex<Box<dyn crate::core::Hub>>);\n{none}")),
            ("the impl's own generics", "struct X<H> { inner: H }\nimpl<H: Hub> Hub for X<H> {\n    fn ready(&mut self) -> Result<Vec<Pr>, String> { todo!() }\n}\n".to_string()),
            ("a type that is itself a hub", "impl Hub for Box<dyn Hub> {\n    fn ready(&mut self) -> Result<Vec<Pr>, String> { todo!() }\n}\n".to_string()),
        ] {
            let p = check(&files(&[("merge-queue/src/w.rs", &text)]));
            assert!(p.len() == 1 && p[0].contains("in_flight, label_gone, fresh"), "{what}: {p:?}");
        }
        // A type named like a hub, or a field of another kind, is not a wrapper.
        let p = check(&files(&[("merge-queue/src/w.rs", &format!("struct X {{ hubs: u32, name: HubName }}\n{none}"))]));
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn test_code_is_not_held_to_it_and_neither_is_text_in_comments_or_strings() {
        let text = WRAPPER.replace("    fn in_flight(&mut self, n: &[u64]) { self.inner.in_flight(n) }\n", "");
        // In a test file, and in a test module of a source file (a hub that is fine is there too, so that
        // the guard has something to read).
        let ok = ("merge-queue/src/gh/ok.rs", WRAPPER);
        for path in ["merge-queue/src/gh/scoped/tests.rs", "merge-queue/src/core/tests/mod.rs", "merge-queue/src/gh/labelled/doubt_tests.rs"] {
            assert!(check(&files(&[ok, (path, &text)])).is_empty(), "{path}");
        }
        assert!(check(&files(&[ok, ("merge-queue/src/a.rs", &format!("#[cfg(test)]\nmod tests {{\n{text}}}\n"))])).is_empty());
        let quiet = format!("// impl Hub for Z {{ }}\nconst S: &str = \"impl Hub for Y {{ }}\";\n{WRAPPER}");
        assert!(check(&files(&[("merge-queue/src/gh/scoped.rs", &quiet)])).is_empty());
    }

    #[test]
    fn a_guard_that_cannot_see_anything_says_so() {
        let p = check(&[src("merge-queue/src/a.rs", "fn main() {}")]);
        assert!(p.len() == 1 && p[0].contains("`trait Hub` is not there"), "{p:?}");
        let p = check(&files(&[("merge-queue/src/a.rs", "fn main() {}")]));
        assert!(p.len() == 1 && p[0].contains("no `impl Hub for T` found"), "{p:?}");
    }
}
