//! Every value that comes from outside (a path, an account, a distro or repository name, an address
//! GitHub sent) and goes into a command line a person or an agent will run goes through here: it
//! comes out quoted for PowerShell, or it is refused and the fix is words only. Nothing builds a
//! `Fix.command` by pasting such a value in.

/// Characters a value may have to be left as it is: nothing PowerShell reads as anything but text.
fn is_plain(v: &str) -> bool {
    !v.is_empty() && !v.starts_with('-') && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '\\' | '-'))
}

/// Quote marks PowerShell treats like `'` (typographic ones).
fn is_quote_like(c: char) -> bool {
    matches!(c, '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{201C}' | '\u{201D}' | '\u{201E}')
}

/// `v` as one PowerShell argument: as it is when it is plain, else in single quotes with each `'`
/// doubled (nothing inside single quotes is read: not `$`, not a backtick, not `;`). Refused: an empty
/// value, a control character (a line break would end the command), a typographic quote.
pub fn arg(v: &str) -> Result<String, String> {
    if v.is_empty() {
        return Err("an empty value".into());
    }
    if v.chars().any(|c| c.is_control() || is_quote_like(c)) {
        return Err(format!("a value with a control or typographic quote character: {v:?}"));
    }
    if v.contains('"') {
        return Err(format!("a value with a double quote, which Windows PowerShell 5.1 cannot hand to a program intact: {v:?}"));
    }
    if is_plain(v) {
        Ok(v.to_string())
    } else {
        // Windows PowerShell 5.1 wraps a value with a space in double quotes for the program it
        // starts, and a backslash before that closing quote would escape it: the trailing ones are doubled.
        let body = v.replace('\'', "''");
        let slashes = body.len() - body.trim_end_matches('\\').len();
        Ok(format!("'{body}{}'", "\\".repeat(slashes)))
    }
}

/// The program as a command: `& 'path'` (the call operator, so a path with spaces runs).
pub fn program(path: &str) -> Result<String, String> {
    Ok(format!("& {}", quoted(path)?))
}

/// Always in quotes.
pub fn quoted(v: &str) -> Result<String, String> {
    arg(v).map(|a| if a.starts_with('\'') { a } else { format!("'{a}'") })
}

/// The address GitHub gives to authorize a token for an organization: https, host exactly
/// `github.com`, a path and query of ordinary characters, and none of `' $ ( ) ; | &` nor a backtick,
/// a space or a quote of any kind.
pub fn sso_url(u: &str) -> Option<String> {
    let rest = u.strip_prefix("https://")?;
    let (host, tail) = rest.split_once('/')?;
    if host != "github.com" || tail.is_empty() {
        return None;
    }
    let ok = |c: char| c.is_ascii_alphanumeric() || "._~:/?#[]@!*+,=%-".contains(c);
    u.chars().all(ok).then(|| u.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::fake::{is_inert, HOSTILE};
    use super::*;

    #[test]
    fn a_value_survives_windows_powershell_5_1_handing_it_to_a_program() {
        assert_eq!(arg("\\\\h\\my dir\\").unwrap(), "'\\\\h\\my dir\\\\'");
        assert_eq!(arg("\\\\h\\my dir\\\\").unwrap(), "'\\\\h\\my dir\\\\\\\\'");
        assert_eq!(arg("\\\\h\\plain\\").unwrap(), "\\\\h\\plain\\");
        assert_eq!(arg("it's here\\").unwrap(), "'it''s here\\\\'");
        assert!(arg("say \"hi\"").unwrap_err().contains("double quote"));
        assert!(arg("\\\\h\\a b\\\"").is_err());
    }

    #[test]
    fn a_value_from_outside_is_quoted_so_that_nothing_in_it_is_read() {
        assert_eq!(arg("/pool/ci-pool.toml").unwrap(), "/pool/ci-pool.toml");
        assert_eq!(arg("a b").unwrap(), "'a b'");
        assert_eq!(arg("a'b").unwrap(), "'a''b'");
        assert_eq!(arg("-x").unwrap(), "'-x'");
        for h in HOSTILE {
            if h.contains('"') {
                assert!(arg(h).is_err(), "a double quote is refused: {h}");
                continue;
            }
            let a = arg(h).unwrap();
            assert!(is_inert(&format!("run {a}")), "{h} -> {a}");
        }
        for bad in ["", "a\nb", "a\u{0}b", "\u{2018}x"] {
            assert!(arg(bad).is_err(), "{bad:?}");
        }
        assert_eq!(program("/p q/ci-pool.exe").unwrap(), "& '/p q/ci-pool.exe'");
        assert_eq!(program("/p/ci-pool.exe").unwrap(), "& '/p/ci-pool.exe'");
        assert!(!is_inert("run a;b") && !is_inert("run $(x)") && !is_inert("run 'a' | calc") && !is_inert("run 'a''") );
    }

    #[test]
    fn only_an_address_on_github_itself_with_ordinary_characters_is_followed() {
        assert!(sso_url("https://github.com/orgs/acme/sso?authorization_request=ABC").is_some());
        for bad in [
            "https://github.com/a'|calc|echo'x",
            "https://github.com/a;b",
            "https://github.com/$(x)",
            "https://github.com/a b",
            "https://github.com/a`b",
            "https://github.com.evil.example/x",
            "https://evil.example/github.com/x",
            "https://user@github.com/x",
            "https://github.com:444/x",
            "http://github.com/x",
            "https://github.com",
            "https://github.com/a|b",
            "https://github.com/a&b",
            "https://github.com/a(b)",
            "https://github.com/a\"b",
        ] {
            assert!(sso_url(bad).is_none(), "{bad}");
        }
    }
}
