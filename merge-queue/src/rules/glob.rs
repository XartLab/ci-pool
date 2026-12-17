//! Path globs of the settings: `*` stays inside a directory, `**` crosses them, `?` is one
//! character, `[abc]` and `[!abc]` a class, `{a,b}` alternatives (nested too).
use regex::Regex;

/// A glob as a regular expression anchored on the whole path. Err names what is wrong.
pub fn compile(glob: &str) -> Result<Regex, String> {
    if glob.trim().is_empty() {
        return Err("an empty glob matches nothing: write a path such as `src/**`".into());
    }
    let cs: Vec<char> = glob.chars().collect();
    let (mut out, mut i, mut depth) = (String::from("(?s)^"), 0, 0usize);
    while i < cs.len() {
        match cs[i] {
            '*' if cs.get(i + 1) == Some(&'*') => {
                i += 1;
                if cs.get(i + 1) == Some(&'/') {
                    out.push_str("(?:.*/)?");
                    i += 1;
                } else {
                    out.push_str(".*");
                }
            }
            '*' => out.push_str("[^/]*"),
            '?' => out.push_str("[^/]"),
            '[' => {
                let Some(end) = cs[i + 1..].iter().position(|c| *c == ']') else { return Err(format!("`[` in `{glob}` is never closed: add `]` or write `\\[`")) };
                let inner: String = cs[i + 1..i + 1 + end].iter().collect();
                let inner = inner.strip_prefix('!').map(|r| format!("^{r}")).unwrap_or(inner);
                out.push('[');
                out.push_str(&inner.replace('\\', "\\\\"));
                out.push(']');
                i += end + 1;
            }
            '{' => {
                depth += 1;
                out.push_str("(?:");
            }
            '}' if depth > 0 => {
                depth -= 1;
                out.push(')');
            }
            ',' if depth > 0 => out.push('|'),
            '\\' if i + 1 < cs.len() => {
                i += 1;
                out.push_str(&regex::escape(&cs[i].to_string()));
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    if depth != 0 {
        return Err(format!("`{{` in `{glob}` is never closed: add `}}` or write `\\{{`"));
    }
    out.push('$');
    Regex::new(&out).map_err(|e| format!("`{glob}` is not a usable glob: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(g: &str, p: &str) -> bool {
        compile(g).unwrap().is_match(p)
    }

    #[test]
    fn stray_closing_brace_is_literal() {
        assert!(hit("a}", "a}"));
    }

    #[test]
    fn star_stays_in_a_directory_and_double_star_crosses() {
        assert!(hit("src/*.rs", "src/a.rs") && !hit("src/*.rs", "src/x/a.rs"));
        assert!(hit("src/**", "src/x/y/a.rs") && hit("**/a.rs", "a.rs") && hit("**/a.rs", "x/y/a.rs"));
        assert!(hit("a?c", "abc") && !hit("a?c", "a/c"));
    }

    #[test]
    fn a_newline_in_a_file_name_cannot_slip_past_a_pattern() {
        assert!(hit("secrets/**", "secrets/a\nb") && hit("*.lock", "a\n.lock") && hit("a?c", "a\nc"));
        assert!(!hit("src/**", "x\nsrc/a"), "still anchored at both ends");
    }

    #[test]
    fn classes_and_braces() {
        assert!(hit("f[0-9].txt", "f3.txt") && !hit("f[!0-9].txt", "f3.txt"));
        assert!(hit("{docs,src}/**", "docs/a.md") && hit("x.{rs,{toml,lock}}", "x.lock") && !hit("x.{rs,toml}", "x.md"));
    }

    #[test]
    fn what_is_wrong_is_named() {
        assert!(compile("src/{a,b").unwrap_err().contains("never closed"));
        assert!(compile("[abc").unwrap_err().contains("never closed"));
        assert!(compile(" ").unwrap_err().contains("empty"));
    }
}
