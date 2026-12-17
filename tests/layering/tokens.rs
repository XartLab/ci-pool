//! A token is taken from the `gh` the config names (`[host] gh`), so every call of a token
//! function passes the program: `token()` with nothing in the parentheses is unwritable. The same for the client that keeps a token:
//! `Gh::for_program(token, program)` is its only constructor, and `Gh::new(` (which would read the token again from the `gh` on `PATH`)
//! is refused wherever it is written.

use crate::sources::Source;

pub fn check(sources: &[Source]) -> Vec<String> {
    let mut out = Vec::new();
    for s in sources {
        for (n, line) in s.text.lines().enumerate() {
            let t = line.trim_start();
            if t.starts_with("//") {
                continue;
            }
            if line.contains("Gh::new") {
                out.push(format!("{}:{}: `Gh::new` reads the token again from the `gh` on `PATH` | use `Gh::for_program(token, program)` with the `[host] gh` of the config the caller holds", s.path, n + 1));
            }
            let mut from = 0;
            while let Some(i) = line[from..].find("token()") {
                let at = from + i;
                from = at + 7;
                let before = line[..at].chars().last();
                let name_part = before.is_some_and(|c| c.is_alphanumeric() || c == '_');
                if !name_part {
                    out.push(format!("{}:{}: `token()` takes no program | pass the `gh` of the config the caller holds: `gh::token(&config::gh_of(path))` or `token(&cfg.host.gh)`", s.path, n + 1));
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::src;

    #[test]
    fn a_call_without_a_program_is_refused_and_one_with_it_or_a_name_that_ends_in_token_is_not() {
        assert_eq!(check(&[src("src/a.rs", "fn f() { let t = gh::token()?; }\nfn g() { token()?; }")]).len(), 2);
        assert_eq!(check(&[src("src/a.rs", "let g = Gh::new(t);\nlet h = x.map(gh::Gh::new);")]).len(), 2);
        assert!(check(&[src("src/a.rs", "let g = Gh::for_program(t, &cfg.host.gh);")]).is_empty());
        assert!(check(&[src("src/a.rs", "fn f() { gh::token(&cfg.host.gh)?; }\n// token()\nfn the_actor_of_the_token() {}")]).is_empty());
    }
}
