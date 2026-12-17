//! A small lexer for Rust source, shared by the tests that read code (the guard over `setup` and the
//! rule about processes started by bare name). It knows comments (line, nested block), every string
//! form (`"..."`, `b"..."`, `c"..."`, `r#"..."#`, `br"..."`, `cr"..."`), characters against
//! lifetimes, raw identifiers, and numbers, so a check judges tokens and never the text of a
//! comment or a string. `items` cuts a file into its top-level items and says which are test code.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Ident,
    Punct,
    /// A string; `text` is what is between the quotes, as written.
    Str,
    Char,
    Life,
    Num,
}

#[derive(Debug, Clone)]
pub struct Tok {
    pub kind: Kind,
    pub text: String,
    /// Where it starts and ends, in characters of the source.
    pub at: usize,
    pub end: usize,
    #[cfg_attr(unix, allow(dead_code))]
    pub line: usize,
}

impl Tok {
    pub fn is(&self, kind: Kind, text: &str) -> bool {
        self.kind == kind && self.text == text
    }
    pub fn punct(&self, text: &str) -> bool {
        self.is(Kind::Punct, text)
    }
    pub fn ident(&self, text: &str) -> bool {
        self.is(Kind::Ident, text)
    }
}

pub fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// From the opening quote at `q`: the index after the closing quote, and the text between.
fn plain_string(b: &[char], q: usize, line: &mut usize) -> (usize, String) {
    let mut i = q + 1;
    let mut inner = String::new();
    while i < b.len() && b[i] != '"' {
        if b[i] == '\\' && i + 1 < b.len() {
            inner.push(b[i]);
            i += 1;
        }
        if b[i] == '\n' {
            *line += 1;
        }
        inner.push(b[i]);
        i += 1;
    }
    (i + 1, inner)
}

/// From the opening quote at `q`, with `hashes` marks: the index after the closing quote and marks.
fn raw_string(b: &[char], q: usize, hashes: usize, line: &mut usize) -> (usize, String) {
    let mut i = q + 1;
    let mut inner = String::new();
    while i < b.len() {
        if b[i] == '"' && (0..hashes).all(|k| b.get(i + 1 + k) == Some(&'#')) {
            return (i + 1 + hashes, inner);
        }
        if b[i] == '\n' {
            *line += 1;
        }
        inner.push(b[i]);
        i += 1;
    }
    (i, inner)
}

/// From the quote at `q`: the end of a character literal, or None when it is a lifetime.
fn char_end(b: &[char], q: usize) -> Option<usize> {
    if b.get(q + 1) == Some(&'\\') {
        let mut i = q + 3;
        while i < b.len() && i < q + 14 {
            if b[i] == '\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    (b.get(q + 2) == Some(&'\'') && b.get(q + 1) != Some(&'\'')).then_some(q + 3)
}

pub fn lex(src: &str) -> Vec<Tok> {
    let b: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let (mut i, mut line) = (0usize, 1usize);
    while i < b.len() {
        let c = b[i];
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '/' && b.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == '*' && b.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if b[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
            continue;
        }
        let (start, l0) = (i, line);
        let mut push = |kind: Kind, text: String, end: usize, i: &mut usize| {
            out.push(Tok { kind, text, at: start, end, line: l0 });
            *i = end;
        };
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < b.len() && is_ident_char(b[j]) {
                j += 1;
            }
            let word: String = b[i..j].iter().collect();
            if matches!(word.as_str(), "r" | "br" | "cr") {
                let mut k = j;
                while b.get(k) == Some(&'#') {
                    k += 1;
                }
                let hashes = k - j;
                if b.get(k) == Some(&'"') {
                    let (end, inner) = raw_string(&b, k, hashes, &mut line);
                    push(Kind::Str, inner, end, &mut i);
                    continue;
                }
                if word == "r" && hashes == 1 && b.get(k).is_some_and(|c| c.is_alphabetic() || *c == '_') {
                    let mut e = k;
                    while e < b.len() && is_ident_char(b[e]) {
                        e += 1;
                    }
                    let name: String = b[k..e].iter().collect();
                    push(Kind::Ident, name, e, &mut i);
                    continue;
                }
            }
            if matches!(word.as_str(), "b" | "c") && b.get(j) == Some(&'"') {
                let (end, inner) = plain_string(&b, j, &mut line);
                push(Kind::Str, inner, end, &mut i);
                continue;
            }
            if word == "b" && b.get(j) == Some(&'\'') {
                if let Some(end) = char_end(&b, j) {
                    push(Kind::Char, b[start..end].iter().collect(), end, &mut i);
                    continue;
                }
            }
            push(Kind::Ident, word, j, &mut i);
        } else if c == '"' {
            let (end, inner) = plain_string(&b, i, &mut line);
            push(Kind::Str, inner, end, &mut i);
        } else if c == '\'' {
            match char_end(&b, i) {
                Some(end) => push(Kind::Char, b[i..end].iter().collect(), end, &mut i),
                None => {
                    let mut j = i + 1;
                    while j < b.len() && is_ident_char(b[j]) {
                        j += 1;
                    }
                    push(Kind::Life, b[i..j].iter().collect(), j.max(i + 1), &mut i);
                }
            }
        } else if c.is_ascii_digit() {
            let mut j = i;
            while j < b.len() && (is_ident_char(b[j]) || (b[j] == '.' && b.get(j + 1).is_some_and(|d| d.is_ascii_digit()))) {
                j += 1;
            }
            push(Kind::Num, b[i..j].iter().collect(), j, &mut i);
        } else {
            let two: String = b[i..(i + 2).min(b.len())].iter().collect();
            let len = if matches!(two.as_str(), "::" | "!=" | "->" | "=>") { 2 } else { 1 };
            push(Kind::Punct, b[i..i + len].iter().collect(), i + len, &mut i);
        }
    }
    out
}

/// One top-level item with its attributes: the tokens `from..to`, the characters `at..end`, and
/// whether it is test code (`#[test]`, `#[cfg(test)]`, `#[cfg(all(test, ..))]`; not `not(test)`).
#[derive(Debug, Clone)]
pub struct Item {
    pub at: usize,
    pub end: usize,
    pub test: bool,
}

fn is_test_attr(inner: &[Tok]) -> bool {
    let idents: Vec<&str> = inner.iter().filter(|t| t.kind == Kind::Ident).map(|t| t.text.as_str()).collect();
    match idents.first() {
        Some(&"test") => idents.len() == 1,
        Some(&"cfg") => idents.contains(&"test") && !idents.contains(&"not"),
        _ => false,
    }
}

pub fn items(t: &[Tok]) -> Vec<Item> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < t.len() {
        let from = i;
        let mut test = false;
        while i + 1 < t.len() && t[i].punct("#") && (t[i + 1].punct("[") || (t[i + 1].punct("!") && t.get(i + 2).is_some_and(|x| x.punct("[")))) {
            let open = if t[i + 1].punct("[") { i + 1 } else { i + 2 };
            let (mut d, mut j) = (0i32, open);
            while j < t.len() {
                if t[j].punct("[") {
                    d += 1;
                } else if t[j].punct("]") {
                    d -= 1;
                    if d == 0 {
                        break;
                    }
                }
                j += 1;
            }
            test |= is_test_attr(&t[(open + 1).min(t.len())..j.min(t.len())]);
            i = j + 1;
        }
        let mut d = 0i32;
        while i < t.len() {
            let x = &t[i];
            i += 1;
            if x.kind != Kind::Punct {
                continue;
            }
            match x.text.as_str() {
                "(" | "[" | "{" => d += 1,
                ")" | "]" => d -= 1,
                "}" => {
                    d -= 1;
                    if d <= 0 {
                        if t.get(i).is_some_and(|n| n.punct(";")) {
                            i += 1;
                        }
                        break;
                    }
                }
                ";" if d <= 0 => break,
                _ => {}
            }
        }
        let to = i.min(t.len());
        if to > from {
            out.push(Item { at: t[from].at, end: t[to - 1].end, test });
        }
    }
    out
}

/// The source with the test items replaced by blanks (lines kept), so what is left is the code
/// that ships; a comment or a string that mentions `#[cfg(test)]` cuts nothing.
pub fn without_tests(src: &str) -> String {
    let toks = lex(src);
    let mut chars: Vec<char> = src.chars().collect();
    for it in items(&toks).iter().filter(|it| it.test) {
        for c in &mut chars[it.at..it.end.min(src.chars().count())] {
            if *c != '\n' {
                *c = ' ';
            }
        }
    }
    chars.into_iter().collect()
}

/// The test items only, the rest blanked.
pub fn only_tests(src: &str) -> String {
    let toks = lex(src);
    let mut chars: Vec<char> = src.chars().collect();
    let tests = items(&toks);
    let mut keep = vec![false; chars.len()];
    for it in tests.iter().filter(|it| it.test) {
        for k in it.at..it.end.min(keep.len()) {
            keep[k] = true;
        }
    }
    for (c, k) in chars.iter_mut().zip(keep) {
        if !k && *c != '\n' {
            *c = ' ';
        }
    }
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        lex(s).into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn every_string_form_is_one_token_and_comments_are_none() {
        assert_eq!(words("a // c \"x\n b"), ["a", "b"]);
        assert_eq!(words("a /* c /* #[cfg(test)] */ \" */ b"), ["a", "b"]);
        assert_eq!(words("f(br\"x\\\"), g(br#\"a\"b\"#), r\"y\", b\"z\", c\"w\", cr#\"v\"#)"), ["f", "(", "x\\", ")", ",", "g", "(", "a\"b", ")", ",", "y", ",", "z", ",", "w", ",", "v", ")"]);
        let t = lex("let x = 'a'; let y: &'a str = '\\n'; b'z'; r#fn");
        assert_eq!(t.iter().filter(|t| t.kind == Kind::Char).count(), 3);
        assert_eq!(t.iter().filter(|t| t.kind == Kind::Life).count(), 1);
        assert!(t.last().unwrap().ident("fn"));
    }

    #[test]
    fn a_test_item_is_found_by_its_attribute_and_a_comment_cuts_nothing() {
        let src = "// #[cfg(test)]\nfn a() {}\n/* #[cfg(test)] */\n#[cfg(test)]\nfn helper() { x }\nfn b() {}\n#[cfg(test)]\nmod tests { fn t() {} }\nfn after() {}\n#[cfg(not(test))]\nfn c() {}\nstruct S { a: u8 }\nconst K: S = S { a: 1 };\n#[cfg(test)]\nmod more;\n";
        let code = without_tests(src);
        for kept in ["fn a()", "fn b()", "fn after()", "fn c()", "struct S", "const K"] {
            assert!(code.contains(kept), "{kept} missing from {code}");
        }
        for gone in ["helper", "mod tests", "mod more"] {
            assert!(!code.contains(gone), "{gone} not removed");
        }
        assert_eq!(code.lines().count(), src.lines().count());
        assert!(only_tests(src).contains("helper") && !only_tests(src).contains("fn b()"));
    }
}
