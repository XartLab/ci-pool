//! Which strategy merges a file: the rules of `conflict_resolvers` read in order, the last rule
//! that names the file wins, `auto` loses to any other rule. Pure: a path and the rules in, the
//! strategy out.
use queue_settings::{Resolver, Strategy};

/// What named a file's strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum By {
    /// The rule at this place in the list.
    Rule(usize),
    Auto,
    /// No rule covers the file: it is merged by line as git does, and left if that conflicts.
    Nobody,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pick {
    pub strategy: Strategy,
    pub by: By,
    /// A manifest and its lockfile (same package manager, same directory) are resolved together:
    /// one left keeps the other left too.
    pub group: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Manifest,
    Lockfile,
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn dir_of(path: &str) -> String {
    match path.rsplit_once('/') {
        Some((d, _)) => format!("/{d}"),
        None => "/".to_string(),
    }
}

/// What a package manager's manifest and lockfiles are called (Dependabot's names for the managers).
fn part_of(manager: &str, path: &str) -> Option<Part> {
    let n = name_of(path);
    let lock = |names: &[&str]| names.contains(&n).then_some(Part::Lockfile);
    let manifest = |names: &[&str]| names.contains(&n).then_some(Part::Manifest);
    match manager {
        "npm" => manifest(&["package.json"]).or_else(|| lock(&["package-lock.json", "npm-shrinkwrap.json", "yarn.lock", "pnpm-lock.yaml"])),
        "pip" => manifest(&["pyproject.toml"]).or_else(|| (n.starts_with("requirements") && n.ends_with(".txt")).then_some(Part::Manifest)).or_else(|| lock(&["poetry.lock", "Pipfile.lock"])),
        "cargo" => manifest(&["Cargo.toml"]).or_else(|| lock(&["Cargo.lock"])),
        "bundler" => manifest(&["Gemfile"]).or_else(|| lock(&["Gemfile.lock"])),
        "gomod" => manifest(&["go.mod"]).or_else(|| lock(&["go.sum"])),
        "github-actions" => workflow(path).then_some(Part::Manifest),
        _ => None,
    }
}

const MANAGERS: [&str; 6] = ["npm", "pip", "cargo", "bundler", "gomod", "github-actions"];

fn workflow(path: &str) -> bool {
    path.strip_prefix(".github/workflows/").is_some_and(|f| !f.contains('/') && (f.ends_with(".yml") || f.ends_with(".yaml")))
}

/// A changelog is prose: `CHANGELOG`, `History.md`, `NEWS`, `CHANGES.rst`. A source file that is
/// named like one (`src/history.rs`, `news.js`) is code, where both sides' lines staying would
/// not be a merge: only the extensions of text documents, or none, count.
fn is_changelog(path: &str) -> bool {
    let n = name_of(path).to_lowercase();
    let (stem, ext) = n.split_once('.').map_or((n.as_str(), ""), |(s, e)| (s, e));
    ["changelog", "changes", "history", "news"].contains(&stem) && ["", "md", "markdown", "rst", "txt", "adoc"].contains(&ext)
}

fn language_of(path: &str) -> Option<&'static str> {
    let n = name_of(path);
    if n.ends_with(".py") || n.ends_with(".pyi") {
        Some("python")
    } else if workflow(path) {
        Some("github-actions")
    } else if n.ends_with(".md") || n.ends_with(".markdown") {
        Some("markdown")
    } else {
        None
    }
}

fn strategy_of_language(language: &str, path: &str) -> Strategy {
    match language {
        "python" => Strategy::Python,
        "github-actions" => Strategy::GithubActions,
        _ if is_changelog(path) => Strategy::Union,
        _ => Strategy::Markdown,
    }
}

fn strategy_of_part(manager: &str, part: Part) -> Strategy {
    match (manager, part) {
        ("github-actions", _) => Strategy::GithubActions,
        (_, Part::Manifest) => Strategy::Manifest,
        (_, Part::Lockfile) => Strategy::Lockfile,
    }
}

/// `*` and `?` stay inside one path segment; a `**` segment is any number of segments. The time
/// is at most the length of the pattern times the length of the path, whatever the stars.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    // One segment: `*` takes as much as the next piece lets it; only the last star is retried.
    fn seg(p: &[u8], s: &[u8]) -> bool {
        let (mut i, mut j, mut star) = (0, 0, None);
        while j < s.len() {
            match p.get(i) {
                Some(b'*') => {
                    star = Some((i, j));
                    i += 1;
                }
                Some(b'?') => (i, j) = (i + 1, j + 1),
                Some(a) if *a == s[j] => (i, j) = (i + 1, j + 1),
                _ => match star {
                    Some((si, sj)) => (i, j, star) = (si + 1, sj + 1, Some((si, sj + 1))),
                    None => return false,
                },
            }
        }
        p[i..].iter().all(|c| *c == b'*')
    }
    // The segments: `ok[i][j]` is whether pattern segments `i..` match path segments `j..`.
    let (p, s): (Vec<&str>, Vec<&str>) = (pattern.split('/').collect(), path.split('/').collect());
    let mut ok = vec![vec![false; s.len() + 1]; p.len() + 1];
    ok[p.len()][s.len()] = true;
    for i in (0..p.len()).rev() {
        for j in (0..=s.len()).rev() {
            ok[i][j] = if p[i] == "**" { ok[i + 1][j] || (j < s.len() && ok[i][j + 1]) } else { j < s.len() && ok[i + 1][j + 1] && seg(p[i].as_bytes(), s[j].as_bytes()) };
        }
    }
    ok[0][0]
}

/// `dir` is a literal path starting with `/`; `/` is the whole repository.
fn under(dir: &str, path: &str) -> bool {
    let d = dir.trim_end_matches('/');
    d.is_empty() || path.starts_with(&format!("{}/", d.trim_start_matches('/')))
}

fn auto_pick(path: &str) -> (Strategy, Option<String>) {
    for m in MANAGERS {
        if let Some(part) = part_of(m, path) {
            return (strategy_of_part(m, part), Some(format!("{m} {}", dir_of(path))));
        }
    }
    match language_of(path) {
        Some(l) => (strategy_of_language(l, path), None),
        None if is_changelog(path) => (Strategy::Union, None),
        None => (Strategy::Text, None),
    }
}

/// The strategy `auto` would pick for a file, and whether it is any better than line by line.
pub fn auto_strategy(path: &str) -> Strategy {
    auto_pick(path).0
}

fn matched(rule: &Resolver, path: &str) -> Option<(Strategy, Option<String>)> {
    if let Some(globs) = &rule.paths {
        return globs.iter().any(|g| glob_match(g, path)).then(|| (rule.strategy.unwrap_or(Strategy::Text), None));
    }
    if let Some(l) = &rule.language {
        return (language_of(path) == Some(l.as_str())).then(|| (strategy_of_language(l, path), None));
    }
    let m = rule.package_manager.as_deref()?;
    let part = part_of(m, path)?;
    let dirs = rule.directories.clone().unwrap_or_else(|| vec!["/".to_string()]);
    let here = dir_of(path);
    dirs.iter().any(|d| d.trim_end_matches('/') == here.trim_end_matches('/')).then(|| (strategy_of_part(m, part), Some(format!("{m} {here}"))))
}

/// The strategy for `path`.
pub fn pick(rules: &[Resolver], path: &str) -> Pick {
    let winner = rules.iter().enumerate().filter(|(_, r)| r.auto != Some(true)).filter_map(|(i, r)| matched(r, path).map(|(s, g)| (i, s, g))).last();
    if let Some((i, strategy, group)) = winner {
        return Pick { strategy, by: By::Rule(i), group };
    }
    let on = rules.iter().any(|r| r.auto == Some(true) && r.directories.as_ref().is_none_or(|ds| ds.iter().any(|d| under(d, path))));
    if on {
        let (strategy, group) = auto_pick(path);
        return Pick { strategy, by: By::Auto, group };
    }
    Pick { strategy: Strategy::Text, by: By::Nobody, group: None }
}

/// What to tell a person whose file conflicted and no rule covers: the rule that would resolve it.
pub fn suggestion(path: &str) -> String {
    match auto_strategy(path) {
        Strategy::Text => format!("no strategy fits it by its name: {} with `strategy = \"union\"` (lines only added), `\"ours\"` or `\"theirs\"` (a generated file) would settle it", super::code(&format!("paths = [\"{path}\"]"))),
        s => format!("`auto = true` would merge it with the `{}` strategy", strategy_name(s)),
    }
}

pub fn strategy_name(s: Strategy) -> &'static str {
    match s {
        Strategy::Manual => "manual",
        Strategy::Ours => "ours",
        Strategy::Theirs => "theirs",
        Strategy::Union => "union",
        Strategy::Text => "text",
        Strategy::Markdown => "markdown",
        Strategy::Lockfile => "lockfile",
        Strategy::Manifest => "manifest",
        Strategy::Python => "python",
        Strategy::GithubActions => "github-actions",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auto() -> Resolver {
        Resolver { auto: Some(true), ..Resolver::default() }
    }
    fn paths(globs: &[&str], s: Strategy) -> Resolver {
        Resolver { paths: Some(globs.iter().map(|g| g.to_string()).collect()), strategy: Some(s), ..Resolver::default() }
    }
    fn strat(rules: &[Resolver], path: &str) -> (Strategy, By) {
        let p = pick(rules, path);
        (p.strategy, p.by)
    }

    #[test]
    fn auto_picks_by_the_kind_of_file_and_never_a_strategy_that_keeps_one_side() {
        let r = [auto()];
        assert_eq!(strat(&r, "Cargo.lock"), (Strategy::Lockfile, By::Auto));
        assert_eq!(strat(&r, "web/package.json"), (Strategy::Manifest, By::Auto));
        assert_eq!(strat(&r, "svc/pnpm-lock.yaml"), (Strategy::Lockfile, By::Auto));
        assert_eq!(strat(&r, "src/app/models.py"), (Strategy::Python, By::Auto));
        assert_eq!(strat(&r, ".github/workflows/ci.yml"), (Strategy::GithubActions, By::Auto));
        assert_eq!(strat(&r, "CHANGELOG.md"), (Strategy::Union, By::Auto));
        assert_eq!(strat(&r, "docs/History.rst"), (Strategy::Union, By::Auto));
        assert_eq!(strat(&r, "README.md"), (Strategy::Markdown, By::Auto));
        assert_eq!(strat(&r, "src/main.rs"), (Strategy::Text, By::Auto));
        for path in ["a.lock", "x.json", "docs/a.md", "b.py", "go.mod", "Gemfile.lock", "other"] {
            assert!(!matches!(pick(&r, path).strategy, Strategy::Ours | Strategy::Theirs), "{path}");
        }
    }

    #[test]
    fn without_a_rule_that_covers_the_file_nobody_does() {
        assert_eq!(strat(&[], "Cargo.lock"), (Strategy::Text, By::Nobody));
        assert_eq!(strat(&[paths(&["docs/*.md"], Strategy::Union)], "src/a.rs"), (Strategy::Text, By::Nobody));
    }

    #[test]
    fn directories_limit_auto_to_literal_paths_and_slash_is_everything() {
        let limited = Resolver { auto: Some(true), directories: Some(vec!["/frontend".into(), "/services/api".into()]), ..Resolver::default() };
        assert_eq!(strat(&[limited.clone()], "frontend/package-lock.json").1, By::Auto);
        assert_eq!(strat(&[limited.clone()], "services/api/go.sum").1, By::Auto);
        assert_eq!(strat(&[limited.clone()], "services/web/go.sum").1, By::Nobody);
        assert_eq!(strat(&[limited], "frontend-old/yarn.lock").1, By::Nobody);
        let all = Resolver { auto: Some(true), directories: Some(vec!["/".into()]), ..Resolver::default() };
        assert_eq!(strat(&[all], "anything/at/all.txt").1, By::Auto);
    }

    #[test]
    fn a_paths_rule_beats_auto_wherever_it_sits_and_the_last_other_rule_wins() {
        let rules = [paths(&["schema.json"], Strategy::Text), auto(), paths(&["dist/**"], Strategy::Theirs), paths(&["dist/manifest.json"], Strategy::Manual)];
        assert_eq!(strat(&rules, "schema.json"), (Strategy::Text, By::Rule(0)));
        assert_eq!(strat(&rules, "dist/a/b.js"), (Strategy::Theirs, By::Rule(2)));
        assert_eq!(strat(&rules, "dist/manifest.json"), (Strategy::Manual, By::Rule(3)));
        assert_eq!(strat(&rules, "package.json"), (Strategy::Manifest, By::Auto));
        let swapped = [paths(&["dist/manifest.json"], Strategy::Manual), paths(&["dist/**"], Strategy::Theirs)];
        assert_eq!(strat(&swapped, "dist/manifest.json"), (Strategy::Theirs, By::Rule(1)));
    }

    #[test]
    fn a_star_does_not_cross_a_slash_and_double_star_does() {
        assert!(glob_match("*.md", "README.md"));
        assert!(!glob_match("*.md", "docs/README.md"));
        assert!(glob_match("**/*.md", "docs/a/README.md"));
        assert!(glob_match("**/*.md", "README.md"));
        assert!(glob_match("docs/**", "docs/a/b.txt"));
        assert!(glob_match("src/?.rs", "src/a.rs"));
        assert!(!glob_match("src/?.rs", "src/ab.rs"));
        assert!(!glob_match("dist/manifest.json", "dist/manifest.json.bak"));
    }

    #[test]
    fn a_language_rule_resolves_only_that_language_and_without_auto_nothing_else() {
        let rules = [Resolver { language: Some("python".into()), ..Resolver::default() }, Resolver { language: Some("github-actions".into()), ..Resolver::default() }];
        assert_eq!(strat(&rules, "a/b.py"), (Strategy::Python, By::Rule(0)));
        assert_eq!(strat(&rules, ".github/workflows/x.yaml"), (Strategy::GithubActions, By::Rule(1)));
        assert_eq!(strat(&rules, "README.md").1, By::Nobody);
        let md = [Resolver { language: Some("markdown".into()), ..Resolver::default() }];
        assert_eq!(strat(&md, "CHANGES.md").0, Strategy::Union);
        assert_eq!(strat(&md, "docs/guide.md").0, Strategy::Markdown);
    }

    #[test]
    fn a_package_manager_rule_takes_the_manifest_and_the_lockfile_of_its_directories_together() {
        let r = [Resolver { package_manager: Some("npm".into()), directories: Some(vec!["/".into(), "/frontend".into()]), ..Resolver::default() }];
        let (a, b, c) = (pick(&r, "package.json"), pick(&r, "package-lock.json"), pick(&r, "frontend/yarn.lock"));
        assert_eq!((a.strategy, b.strategy, c.strategy), (Strategy::Manifest, Strategy::Lockfile, Strategy::Lockfile));
        assert!(a.group.is_some() && a.group == b.group && b.group != c.group);
        assert_eq!(strat(&r, "backend/package.json").1, By::Nobody);
        assert_eq!(strat(&r, "Cargo.lock").1, By::Nobody);
        let cargo = [Resolver { package_manager: Some("cargo".into()), ..Resolver::default() }];
        assert_eq!(strat(&cargo, "Cargo.toml").0, Strategy::Manifest);
        assert_eq!(strat(&cargo, "sub/Cargo.toml").1, By::Nobody);
    }

    #[test]
    fn what_a_person_should_write_for_a_file_no_rule_covers_is_named() {
        assert!(suggestion("Cargo.lock").contains("`auto = true`") && suggestion("Cargo.lock").contains("`lockfile`"));
        assert!(suggestion("generated/api.pb.go").contains("\"ours\""));
    }

    #[test]
    fn a_repositorys_rules_follow_the_shared_ones_an_empty_list_ignores_them_and_rebase_puts_none_in_force() {
        use queue_settings::{Settings, UpdateMethod};
        let theirs = paths(&["dist/*"], Strategy::Theirs);
        let mut s = Settings { conflict_resolvers: vec![auto()], ..Settings::default() };
        s.repo_conflict_resolvers.insert("acme/web".into(), vec![theirs.clone()]);
        s.repo_conflict_resolvers.insert("acme/none".into(), Vec::new());
        assert_eq!(s.rules_for("Acme/Web"), vec![auto(), theirs]);
        assert_eq!(s.rules_for("acme/other"), vec![auto()]);
        assert!(s.rules_for("acme/none").is_empty());
        s.conflict_update_method = UpdateMethod::Rebase;
        assert!(s.rules_for("acme/web").is_empty());
    }

    #[test]
    fn a_rule_that_cannot_work_is_refused_when_the_config_is_read() {
        use queue_settings::Settings;
        let with = |r: Resolver| Settings { conflict_resolvers: vec![r], ..Settings::default() }.check();
        assert!(with(auto()).is_ok() && with(Resolver { auto: Some(true), directories: Some(vec!["/web".into()]), ..Resolver::default() }).is_ok());
        // `directories` are literal paths from the root of the repository.
        assert!(with(Resolver { auto: Some(true), directories: Some(vec!["web".into()]), ..Resolver::default() }).unwrap_err().contains("literal path starting with `/`"));
        assert!(with(Resolver::default()).is_err(), "a rule that selects nothing");
        assert!(with(Resolver { paths: Some(vec!["a".into()]), ..Resolver::default() }).is_err(), "paths without a strategy");
        assert!(with(Resolver { language: Some("cobol".into()), ..Resolver::default() }).is_err());
        assert!(with(Resolver { package_manager: Some("make".into()), ..Resolver::default() }).is_err());
    }

    #[test]
    fn a_changelog_is_a_text_file_named_like_one_and_a_source_file_that_is_named_so_is_not() {
        let r = [auto()];
        for text in ["CHANGELOG.md", "docs/History.md", "NEWS", "CHANGES.rst", "changelog.txt", "HISTORY.adoc", "CHANGELOG.markdown", "pkg/changes"] {
            assert_eq!(strat(&r, text).0, Strategy::Union, "{text}");
        }
        // Both sides' lines stay in a union: that is for prose, never for code.
        for code in ["src/history.rs", "lib/news.js", "app/changes.json", "src/changelog.go", "history.py", "news.toml", "CHANGELOG.rs", "src/History.java"] {
            assert!(!matches!(strat(&r, code).0, Strategy::Union), "{code} is code, not a changelog");
        }
        assert_eq!(strat(&r, "src/history.rs"), (Strategy::Text, By::Auto));
        assert_eq!(strat(&r, "history.py").0, Strategy::Python);
    }

    #[test]
    fn a_pattern_with_many_stars_is_matched_in_polynomial_time() {
        let (done, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let path = format!("{}b", "a".repeat(60));
            let hit = glob_match("*a*a*a*a*a*a*a*a*a*a*a*a*c", &path);
            let deep = glob_match("**/a/**/a/**/a/**/a/**/a/**/a/**/x", &"a/".repeat(40));
            let _ = done.send((hit, deep));
        });
        let answer = rx.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(answer, Ok((false, false)), "the match did not end");
        assert!(glob_match("*a*b*c", "xaxbxc") && !glob_match("*a*b*c", "xaxbx") && glob_match("**/a/**/b", "a/x/y/b") && glob_match("a/**", "a") && glob_match("a?c", "abc"));
    }
}
