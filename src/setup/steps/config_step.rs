//! The config step: the file written or kept, the distro it keeps, the `gh` it was given (and the
//! copy of a `gh` that lies in the temporary folder). Part of the step code: the guard audits it
//! with its own `use` line.
use super::{fix, fp, plan, sso_words, Ctx, Fix, Gh, State};

/// The `gh` a run was given and where it is kept: a `gh` that lies in the temporary folder (the
/// install file unpacked it there) is copied into the home, `<home>/tools/gh/gh.exe`, and the copy is
/// what the config names. Returns (the path to write, the copy to make when there is one).
fn gh_kept(c: &Ctx) -> Option<(String, Option<(String, String)>)> {
    let g = c.o.gh.as_deref()?;
    // Both made canonical first: `%TEMP%` is often the `8.3` form of a long path.
    if plan::under_dir(&c.m.canonical(g), &c.m.canonical(&c.m.temp_dir())) {
        let to = format!("{}/tools/gh/gh.exe", fp(&c.home).replace('\\', "/"));
        Some((to.clone(), Some((g.to_string(), to))))
    } else {
        Some((g.to_string(), None))
    }
}

/// An existing config text with what this run puts in it: the distro it keeps, the `gh` it was told of.
fn edited(c: &Ctx, t: &str) -> Result<String, String> {
    let mut text = t.to_string();
    if c.named.pin {
        text = plan::pin_distro(&text, c.distro())?;
    }
    if let Some((g, _)) = gh_kept(c) {
        text = plan::pin_gh(&text, &g)?;
    }
    Ok(text)
}

pub(super) fn check_config(c: &mut Ctx) -> State {
    match &c.config_text {
        None => State::Todo(format!("writes {} (serves {})", c.path, c.cfg.owners.join(", "))),
        Some(t) => match edited(c, t) {
            Ok(text) if text == *t && gh_kept(c).and_then(|k| k.1).is_none_or(|(_, to)| c.m.is_file(&to)) => State::Done(format!("{} (kept)", c.path)),
            Ok(_) if gh_kept(c).is_some_and(|k| k.1.is_some()) && !c.m.is_file(&gh_kept(c).map(|k| k.0).unwrap_or_default()) => State::Todo(format!("copies the gh that lies in the temporary folder into {}/tools/gh and writes it into {}", fp(&c.home), c.path)),
            Ok(_) => State::Todo(format!("writes {} into {} (distro \"{}\"{})", if c.o.gh.is_some() { "the gh path and the distro name" } else { "the distro name" }, c.path, c.distro(), c.o.gh.as_deref().map(|g| format!(", gh {g}")).unwrap_or_default())),
            Err(e) => State::Blocked(format!("{} cannot be changed safely: {e}", c.path), Fix::by_hand(format!("add distro = \"{}\" under [wsl]{} in {}, then run setup again", c.distro(), c.o.gh.as_deref().map(|g| format!(" and gh = \"{g}\" under [host]")).unwrap_or_default(), c.path))),
        },
    }
}

pub(super) fn apply_config(c: &mut Ctx) -> Result<String, String> {
    let said = match &c.config_text {
        None => {
            let login = match &c.f.gh {
                Gh::In { login, .. } => Some(login.as_str()),
                _ => None,
            };
            let mut text = plan::new_config_text(super::super::TEMPLATE, c.distro(), plan::default_owner(false, login).as_deref());
            if let Some((g, copy)) = gh_kept(c) {
                if let Some((from, to)) = copy {
                    c.m.copy_file(&from, &to)?;
                }
                text = plan::pin_gh(&text, &g)?;
            }
            c.m.parse_config(&c.path, &text)?;
            c.m.write_config(&c.path, &text)?;
            format!("{} (new, serves {})", c.path, c.cfg.owners.join(", "))
        }
        Some(t) => {
            // Nothing is written unless the edited file is the old one plus these keys.
            if let Some((from, to)) = gh_kept(c).and_then(|k| k.1) {
                c.m.copy_file(&from, &to)?;
            }
            let text = edited(c, t).map_err(|e| format!("{} was not changed: {e}", c.path))?;
            if text == *t {
                format!("{} (kept)", c.path)
            } else {
                c.m.parse_config(&c.path, &text)?;
                c.m.write_config(&c.path, &text)?;
                format!("{} (kept; distro = \"{}\"{} written into it)", c.path, c.distro(), c.o.gh.as_deref().map(|g| format!(" and gh = \"{g}\"")).unwrap_or_default())
            }
        }
    };
    // The guest gets the config with discovered repositories written in.
    let (cfg, text) = match c.m.load_config(&c.path, c.o.gh.as_deref()) {
        Ok(x) => x,
        Err(e) => {
            // The address is the one GitHub's own answer carried, and only an https address on
            // github.com with ordinary characters is put in a command; any other leaves words.
            c.fix_now = Some(match e.sso.as_deref().and_then(fix::sso_url) {
                Some(url) => match fix::quoted(&url) {
                    Ok(q) => Fix::person(format!("Start-Process {q}")).noting("authorize the gh token for the organization in the browser page that opens, then run setup again"),
                    Err(_) => sso_words(),
                },
                None if e.sso.is_some() => sso_words(),
                None => return Err(e.message),
            });
            return Err(e.message);
        }
    };
    c.cfg = cfg;
    c.guest_text = text.into_bytes();
    c.config_text = c.m.read_file(&c.path);
    c.named.pin = false;
    Ok(said)
}
