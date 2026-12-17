//! A small reader of Rust source, as text.
//!
//! The guards read the program's own files; they must not depend on a parser crate, and they only
//! need four things: the code with comments and literals taken out, which parts are test code, the
//! `crate::<module>` paths, and where each function starts and ends. Every function that takes
//! `code` expects the output of [`blank_noncode`]: comments, strings and character literals are
//! spaces there (line breaks are kept), so a brace or a `crate::` inside them is never seen.

/// Replaces every comment, string literal and character literal with spaces. Line breaks stay, so
/// a byte offset and a line number in the result are the same as in the source.
pub fn blank_noncode(src: &str) -> String {
    let b = src.as_bytes();
    let n = b.len();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < n {
        match b[i] {
            b'/' if i + 1 < n && b[i + 1] == b'/' => {
                let end = b[i..].iter().position(|&c| c == b'\n').map_or(n, |p| i + p);
                blank(&mut out, i, end);
                i = end;
            }
            b'/' if i + 1 < n && b[i + 1] == b'*' => {
                let mut depth = 1;
                let mut j = i + 2;
                while j < n && depth > 0 {
                    if b[j] == b'/' && j + 1 < n && b[j + 1] == b'*' {
                        depth += 1;
                        j += 2;
                    } else if b[j] == b'*' && j + 1 < n && b[j + 1] == b'/' {
                        depth -= 1;
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                blank(&mut out, i, j);
                i = j;
            }
            b'"' => {
                let end = string_end(b, i + 1);
                blank(&mut out, i, end);
                i = end;
            }
            b'r' if raw_string_hashes(b, i).is_some() => {
                let hashes = raw_string_hashes(b, i).unwrap_or(0);
                let mut closer = vec![b'"'];
                closer.extend(std::iter::repeat_n(b'#', hashes));
                let body = i + 2 + hashes;
                let end = find(b, body, &closer).map_or(n, |p| p + closer.len());
                blank(&mut out, i, end);
                i = end;
            }
            b'\'' => {
                i = match char_literal_end(src, i) {
                    Some(end) => {
                        blank(&mut out, i, end);
                        end
                    }
                    None => i + 1, // a lifetime or a label
                };
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).expect("only whole comments and literals were replaced, by ASCII spaces")
}

fn blank(out: &mut [u8], from: usize, to: usize) {
    let to = to.min(out.len());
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

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from > b.len() {
        return None;
    }
    b[from..].windows(needle.len()).position(|w| w == needle).map(|p| from + p)
}

pub fn is_ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// `Some(number of #)` when a raw string (`r"`, `r#"`, `br#"`) starts at `i`.
fn raw_string_hashes(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && is_ident(b[i - 1]) {
        let prefix = matches!(b[i - 1], b'b' | b'c');
        if !prefix || (i > 1 && is_ident(b[i - 2])) {
            return None;
        }
    }
    let mut j = i + 1;
    while j < b.len() && b[j] == b'#' {
        j += 1;
    }
    (j < b.len() && b[j] == b'"').then_some(j - i - 1)
}

/// The index after a character literal that starts at `i`, or `None` when the quote starts a
/// lifetime or a label (`'a`, `'static`, `'outer:`).
fn char_literal_end(src: &str, i: usize) -> Option<usize> {
    let b = src.as_bytes();
    if i + 1 >= b.len() {
        return None;
    }
    if b[i + 1] == b'\\' {
        let mut j = i + 3; // past the escaped character, which may itself be a quote
        while j < b.len() && b[j] != b'\'' {
            j += 1;
        }
        return Some((j + 1).min(b.len()));
    }
    let ch = src[i + 1..].chars().next()?;
    let close = i + 1 + ch.len_utf8();
    (ch != '\'' && close < b.len() && b[close] == b'\'').then_some(close + 1)
}

/// The index of the bracket that closes the one at `open`.
pub fn matching(b: &[u8], open: usize) -> usize {
    let (up, down) = match b[open] {
        b'{' => (b'{', b'}'),
        b'[' => (b'[', b']'),
        _ => (b'(', b')'),
    };
    let mut depth = 0usize;
    for (j, &c) in b.iter().enumerate().skip(open) {
        if c == up {
            depth += 1;
        } else if c == down {
            depth -= 1;
            if depth == 0 {
                return j;
            }
        }
    }
    b.len().saturating_sub(1)
}

/// The 1-based line of a byte offset.
pub fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())].iter().filter(|&&c| c == b'\n').count() + 1
}

fn skip_space(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Is this attribute (the text between `#[` and `]`) one that makes its item test-only: `test`,
/// `cfg(test)`, `cfg(all(test, ...))`. `cfg(not(test))` and `cfg(any(test, ...))` are not.
fn is_test_attr(content: &str) -> bool {
    let s: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    if s == "test" || s == "cfg(test)" {
        return true;
    }
    let Some(inner) = s.strip_prefix("cfg(all(").and_then(|r| r.strip_suffix("))")) else {
        return false;
    };
    let mut depth = 0;
    let mut item = String::new();
    let mut items = Vec::new();
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                items.push(std::mem::take(&mut item));
                continue;
            }
            _ => {}
        }
        item.push(c);
    }
    items.push(item);
    items.iter().any(|i| i == "test")
}

/// The end of the item that starts at `from` (after its attributes): the closing brace of its
/// body, or its `;`.
fn item_end(b: &[u8], from: usize) -> usize {
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    let mut i = skip_space(b, from);
    while at(i) == b'#' && at(skip_space(b, i + 1)) == b'[' {
        i = skip_space(b, matching(b, skip_space(b, i + 1)) + 1);
    }
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' if depth <= 0 => return matching(b, i) + 1,
            b';' if depth <= 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Byte ranges of the items that exist only for tests: from their attribute to the end of their
/// body. A `#![cfg(test)]` at the top makes the whole rest of the file one.
pub fn test_ranges(code: &str) -> Vec<(usize, usize)> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'#' {
            i += 1;
            continue;
        }
        let inner = i + 1 < b.len() && b[i + 1] == b'!';
        let open = skip_space(b, if inner { i + 2 } else { i + 1 });
        if open >= b.len() || b[open] != b'[' {
            i += 1;
            continue;
        }
        let close = matching(b, open);
        if is_test_attr(&code[open + 1..close.max(open + 1)]) {
            if inner {
                out.push((i, b.len()));
                break;
            }
            let end = item_end(b, close + 1);
            out.push((i, end));
            i = end;
        } else {
            i = close + 1;
        }
    }
    out
}

/// The code with its test items removed (spaces; line breaks kept).
pub fn without_tests(code: &str) -> String {
    let mut out = code.as_bytes().to_vec();
    for (from, to) in test_ranges(code) {
        blank(&mut out, from, to);
    }
    String::from_utf8(out).expect("only whole items were replaced, by ASCII spaces")
}

/// The first path segment after each `<prefix>` (`crate::`, `merge_queue::`, `$crate::`), with
/// its line. A group, `crate::{a, b::c}`, gives one entry per member.
pub fn path_uses(code: &str, prefix: &str) -> Vec<(usize, String)> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = find(b, from, prefix.as_bytes()) {
        from = p + prefix.len();
        if p > 0 && (is_ident(b[p - 1]) || b[p - 1] == b':') {
            continue;
        }
        let line = line_of(code, p);
        let start = skip_space(b, from);
        if start < b.len() && b[start] == b'{' {
            let end = matching(b, start);
            let mut depth = 0;
            let mut member_start = start + 1;
            for k in start + 1..=end {
                match b[k] {
                    b'{' | b'(' | b'[' => depth += 1,
                    b'}' | b')' | b']' if k != end => depth -= 1,
                    _ => {}
                }
                if (b[k] == b',' && depth == 0) || k == end {
                    let at = skip_space(b, member_start);
                    let ident = leading_ident(code, at);
                    if !ident.is_empty() {
                        out.push((line_of(code, at), ident));
                    }
                    member_start = k + 1;
                }
            }
        } else {
            let ident = leading_ident(code, start);
            if !ident.is_empty() {
                out.push((line, ident));
            }
        }
    }
    out
}

fn leading_ident(code: &str, from: usize) -> String {
    code[from..].bytes().take_while(|&c| is_ident(c)).map(|c| c as char).collect()
}

/// A function with a body: its name and the lines of its `fn` keyword and its closing brace.
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct FnSpan {
    pub name: String,
    pub start: usize,
    pub end: usize,
}

impl FnSpan {
    pub fn lines(&self) -> usize {
        self.end - self.start + 1
    }
}

/// Every function that has a body, nested ones included (a nested function is counted inside its
/// outer one as well, since the outer one's lines contain it). Declarations without a body
/// (trait methods) and `fn(..)` types are not functions here.
pub fn fn_spans(code: &str) -> Vec<FnSpan> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = find(b, from, b"fn") {
        from = p + 2;
        let before_ok = p == 0 || !is_ident(b[p - 1]);
        if !before_ok || p + 2 >= b.len() || !b[p + 2].is_ascii_whitespace() {
            continue;
        }
        let name_at = skip_space(b, p + 2);
        let name = leading_ident(code, name_at);
        if name.is_empty() || name.as_bytes()[0].is_ascii_digit() {
            continue;
        }
        // The body is the first `{` outside parentheses and brackets; a `;` before it means none.
        let mut depth = 0i32;
        let mut k = name_at + name.len();
        let mut body = None;
        while k < b.len() {
            match b[k] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                b'{' if depth <= 0 => {
                    body = Some(k);
                    break;
                }
                b';' if depth <= 0 => break,
                _ => {}
            }
            k += 1;
        }
        if let Some(open) = body {
            let close = matching(b, open);
            out.push(FnSpan { name, start: line_of(code, p), end: line_of(code, close) });
        }
    }
    out
}

/// The names in `mod name;` declarations (file modules, not inline ones).
pub fn mod_decls(code: &str) -> Vec<String> {
    let b = code.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(p) = find(b, from, b"mod") {
        from = p + 3;
        if (p > 0 && is_ident(b[p - 1])) || p + 3 >= b.len() || !b[p + 3].is_ascii_whitespace() {
            continue;
        }
        let at = skip_space(b, p + 3);
        let name = leading_ident(code, at);
        if name.is_empty() {
            continue;
        }
        let after = skip_space(b, at + name.len());
        if after < b.len() && b[after] == b';' {
            out.push(name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(src: &str) -> String {
        without_tests(&blank_noncode(src))
    }

    #[test]
    fn comments_and_literals_become_spaces_and_keep_their_lines() {
        let src = "let a = \"{ crate::x }\"; // crate::y {\n/* crate::z\n{ */ let b = 1;\n";
        let out = blank_noncode(src);
        assert_eq!(out.len(), src.len());
        assert_eq!(out.matches('\n').count(), src.matches('\n').count());
        assert!(!out.contains("crate") && !out.contains('{'));
        assert!(out.contains("let a") && out.contains("let b = 1;"));
    }

    #[test]
    fn nested_block_comments_end_at_the_matching_close() {
        let out = blank_noncode("a /* x /* y */ crate::hidden */ crate::seen");
        assert!(!out.contains("hidden"));
        assert!(out.contains("crate::seen"));
    }

    #[test]
    fn braces_in_char_literals_and_raw_strings_are_not_code() {
        let src = "fn f() { let a = '{'; let b = '}'; let c = '\\''; let d = r#\"}{\"#; let e = b'{'; let q = '\"'; }";
        let spans = fn_spans(&blank_noncode(src));
        assert_eq!(spans.len(), 1);
        let out = blank_noncode(src);
        assert_eq!(out.matches('{').count(), 1);
        assert_eq!(out.matches('}').count(), 1);
    }

    #[test]
    fn a_lifetime_is_not_a_character_literal() {
        let src = "fn f<'a>(x: &'a str) -> &'a str { x } fn g() { 'outer: loop { break 'outer; } }";
        let out = blank_noncode(src);
        assert!(out.contains("&'a str { x }"), "{out}");
        assert_eq!(fn_spans(&out).len(), 2);
    }

    #[test]
    fn a_multibyte_character_and_text_in_a_string_do_not_break_offsets() {
        let src = "// 注释 { \nfn f() { let s = \"中文}\"; let c = '中'; }\n";
        let out = blank_noncode(src);
        assert_eq!(out.len(), src.len());
        let spans = fn_spans(&out);
        assert_eq!(spans, vec![FnSpan { name: "f".into(), start: 2, end: 2 }]);
    }

    #[test]
    fn a_function_ends_at_its_own_closing_brace_not_at_one_in_a_string() {
        let src = "fn long() {\n    let s = \"}\";\n    let t = format!(\"{}\", s);\n    let c = |x: u8| {\n        if x > 1 { '}' } else { '{' }\n    };\n}\nfn after() {}\n";
        let spans = fn_spans(&blank_noncode(src));
        assert_eq!(spans.len(), 2);
        assert_eq!((spans[0].name.as_str(), spans[0].start, spans[0].end), ("long", 1, 7));
        assert_eq!(spans[0].lines(), 7);
        assert_eq!((spans[1].name.as_str(), spans[1].start), ("after", 8));
    }

    #[test]
    fn nested_closures_and_nested_functions_are_each_measured() {
        let src = "fn outer() {\n    let f = || {\n        let g = || { 1 };\n        g()\n    };\n    fn inner() {\n        let x = 1;\n    }\n    f();\n}\n";
        let spans = fn_spans(&blank_noncode(src));
        let by: Vec<(&str, usize)> = spans.iter().map(|s| (s.name.as_str(), s.lines())).collect();
        assert_eq!(by, vec![("outer", 10), ("inner", 3)]);
    }

    #[test]
    fn a_declaration_without_a_body_and_a_fn_type_are_not_functions() {
        let src = "trait T { fn needs(&self) -> [u8; 3]; fn has(&self) { } }\nstruct S { f: fn(u8) -> u8, g: Box<dyn Fn() -> u8> }\nextern \"C\" { fn c(x: i32); }\n";
        let names: Vec<String> = fn_spans(&blank_noncode(src)).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["has".to_string()]);
    }

    #[test]
    fn a_signature_with_generics_where_and_array_lengths_finds_its_body() {
        let src = "pub(crate) async fn run<T, const N: usize>(a: [u8; N], f: impl Fn(u8) -> u8) -> Result<[u8; 4], String>\nwhere\n    T: Clone,\n{\n    Ok([0; 4])\n}\n";
        let spans = fn_spans(&blank_noncode(src));
        assert_eq!(spans, vec![FnSpan { name: "run".into(), start: 1, end: 6 }]);
    }

    #[test]
    fn a_name_that_contains_fn_is_not_the_keyword() {
        let src = "fn_name(); let defn = 1; fn real() {} struct Fn;";
        let names: Vec<String> = fn_spans(&blank_noncode(src)).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["real".to_string()]);
    }

    #[test]
    fn test_items_are_removed_and_other_cfgs_are_kept() {
        let src = "fn keep() {}\n#[cfg(test)]\nmod tests {\n    fn t() { let s = \"}\"; }\n}\n#[cfg(not(test))]\nfn also_kept() {}\n#[cfg(all(test, windows))]\nfn win_test() {}\n#[test]\nfn lone_test() {}\n#[cfg(any(test, unix))]\nfn maybe() {}\n#[cfg(test)]\nuse std::fmt;\nfn last() {}\n";
        let out = code(src);
        let names: Vec<String> = fn_spans(&out).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["keep", "also_kept", "maybe", "last"]);
        assert_eq!(out.matches('\n').count(), src.matches('\n').count());
        assert!(!out.contains("fmt"));
    }

    #[test]
    fn a_test_attribute_followed_by_more_attributes_takes_its_item() {
        let src = "#[cfg(test)]\n#[allow(dead_code)]\nmod tests { fn a() {} }\nfn kept() {}\n";
        let names: Vec<String> = fn_spans(&code(src)).into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["kept".to_string()]);
    }

    #[test]
    fn crate_paths_are_found_in_every_form_but_not_in_comments_or_strings() {
        let src = "use crate::config;\nuse crate::{winsys, wsl::{A, B},\n    util};\nfn f() { crate::log::write(\"crate::nope\"); } // crate::no\n/// crate::doc\nmacro_rules! m { () => { $crate::sha::x() } }\nuse other::crate::no;\n";
        let uses = path_uses(&code(src), "crate::");
        let got: Vec<(usize, &str)> = uses.iter().map(|(l, s)| (*l, s.as_str())).collect();
        assert_eq!(got, vec![(1, "config"), (2, "winsys"), (2, "wsl"), (3, "util"), (4, "log"), (6, "sha")]);
    }

    #[test]
    fn mod_declarations_are_the_ones_that_end_in_a_semicolon() {
        let src = "mod a;\n#[cfg(unix)]\npub mod b;\npub mod inline { pub mod deep; }\nmod c { }\nlet module = 1; // mod d;\n";
        assert_eq!(mod_decls(&code(src)), vec!["a", "b", "deep"]);
    }
}
