//! Which merge methods (`queue_settings::MergeMethod`) the rules of a base branch let the queue
//! use, and who besides the queue may get past those rules. Pure, over a `Protection` built from
//! recorded answers; `doctor` says it per queue in use (`gh::Reader::landing`).
use super::*;

/// Whether one merge method can land under the rules of a base branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fit {
    /// Nothing read stops it.
    Fits,
    /// A rule the queue's account may not get past stops it: why.
    Refused(String),
    /// It turns on what is not read here: what.
    Unknown(String),
}

/// What makes the commits a method lands, as the words about signatures say it.
pub fn made_by(m: MergeMethod) -> &'static str {
    match m {
        MergeMethod::Merge => "the queue's merge commits are made by GitHub's merge API",
        MergeMethod::MergeBatch => "the queue's merge commits are made by GitHub's merge API, and the batch's own by its git data API",
        MergeMethod::Squash => "the queue's squashed commits are made by GitHub's git data API",
        MergeMethod::Rebase => "the commits that land are the pull request's, rebased by GitHub",
        MergeMethod::FastForward => "the commits that land are the pull request's own when it holds the base already, else rebased by GitHub",
    }
}

/// GitHub's name, in `allowed_merge_methods`, for what a method lands.
fn github_name(m: MergeMethod) -> &'static str {
    match m {
        MergeMethod::Merge | MergeMethod::MergeBatch => "merge",
        MergeMethod::Squash => "squash",
        MergeMethod::Rebase | MergeMethod::FastForward => "rebase",
    }
}

/// Whether `method` fits the rules of the base branch `p` for the account `who`. A rule the
/// account may bypass (`Protection::passes`) stops nothing.
/// - linear history: refuses `merge` and `merge-batch`, which land merge commits;
/// - signed commits: the newest commit the queue landed on the branch is read for `verified`
///   (`Protection::landed_verified`): verified fits every method, not verified refuses every one;
///   with no such commit nothing is read, so no method is certain; `fast-forward` of a pull request that
///   holds the base lands its own commits, which the queue checks before taking it in;
/// - required deployments: the commit that lands is new (built for the test branch), and the queue
///   deploys nothing: only a workflow run on the test branch that deploys to those environments
///   meets it, and whether one does is not read.
pub fn method_fits(m: MergeMethod, p: &Protection, who: &Actor) -> Fit {
    let (mut refused, mut unknown) = (Vec::new(), Vec::new());
    for r in p.rules.iter().filter(|r| p.passes(r, who) != Pass::Yes) {
        let by_rule = p.passes(r, who) == Pass::No;
        match r.kind.as_str() {
            "required_linear_history" if m.merge_commits() => {
                let why = format!("{} requires linear history and `{}` lands merge commits", r.source.label(), m.name());
                if by_rule { refused.push(why) } else { unknown.push(format!("{why}, unless the queue's account may bypass it, which is not known")) }
            }
            "required_signatures" => match p.landed_verified {
                Some(true) => {}
                Some(false) => refused.push(format!("{} requires signed commits and the newest commit the queue landed is not verified ({})", r.source.label(), made_by(m))),
                None => unknown.push(format!("{} requires signed commits: {}, and whether GitHub signs them is not read: no commit of the queue's was found to look at", r.source.label(), made_by(m))),
            },
            "required_deployments" => {
                let envs: Vec<String> = r.params["required_deployment_environments"].as_array().into_iter().flatten().filter_map(|e| e.as_str().map(str::to_string)).collect();
                unknown.push(format!("{} requires a deployment to {} before a commit lands: the queue deploys nothing, so only a workflow run on the test branch that deploys there meets it (not read)", r.source.label(), if envs.is_empty() { "an environment".to_string() } else { envs.join(", ") }));
            }
            _ => {}
        }
    }
    match (refused.is_empty(), unknown.is_empty()) {
        (false, _) => Fit::Refused(refused.join("; ")),
        (true, false) => Fit::Unknown(unknown.join("; ")),
        (true, true) => Fit::Fits,
    }
}

/// `allowed_merge_methods` of a pull request rule leaves out what `method` lands: said, with the
/// methods that it allows. GitHub does not check the setting for the queue's push.
pub fn allowed(method: MergeMethod, base: &str, allowed: &[String]) -> Vec<Finding> {
    if allowed.iter().any(|x| x == github_name(method)) {
        return Vec::new();
    }
    let ours: Vec<&str> = MergeMethod::ALL.into_iter().filter(|m| allowed.iter().any(|x| x == github_name(*m))).map(MergeMethod::name).collect();
    let fix = format!("set queue.merge_method to one of {} to land what the rule allows, or allow `{}` in the pull request rule; the queue's push is not a pull request merge and GitHub does not check the setting for it", if ours.is_empty() { "none".to_string() } else { ours.join(", ") }, github_name(method));
    vec![finding("WARN", format!("{base} allows pull requests only the methods {}, but the queue lands `{}`", allowed.join(", "), method.name()), fix)]
}

/// Everyone a ruleset's record (`GET /rulesets/{id}`) names in its bypass list, as `Team 42
/// (always)`; None when the record does not show the list.
pub fn bypass_actors(ruleset: &Value) -> Option<Vec<String>> {
    let list = ruleset["bypass_actors"].as_array()?;
    Some(list.iter().map(|a| {
        let kind = a["actor_type"].as_str().unwrap_or("?");
        let mode = a["bypass_mode"].as_str().unwrap_or("?");
        match a["actor_id"].as_u64() {
            Some(id) if kind != "OrganizationAdmin" && kind != "DeployKey" => format!("{kind} {id} ({mode})"),
            _ => format!("{kind} ({mode})"),
        }
    }).collect())
}

/// What `doctor` says about the merge method of one queue: whether it fits, which methods fit,
/// and who besides the queue may get past each ruleset of the base branch.
pub fn findings(method: MergeMethod, update_rebase: bool, base: &str, p: &Protection, who: &Actor) -> Vec<Finding> {
    let fits: Vec<&str> = MergeMethod::ALL.into_iter().filter(|m| method_fits(*m, p, who) == Fit::Fits).map(MergeMethod::name).collect();
    let fitting = if fits.is_empty() { "none for certain".to_string() } else { fits.join(", ") };
    let named = if update_rebase && !method.rebases(false) { format!("`{}` with update_method_rebase", method.name()) } else { format!("`{}`", method.name()) };
    let mut out = vec![match method_fits(method, p, who) {
        Fit::Fits => finding("PASS", format!("merge method {named} fits the rules of {base} (methods that fit: {fitting})"), ""),
        Fit::Refused(why) => finding("FAIL", format!("merge method {named} cannot land on {base}: {why}"), format!("set queue.merge_method to one that fits ({fitting}; rebase and fast-forward need batch_max = 1), or let the queue's account bypass the rule")),
        Fit::Unknown(why) => finding("WARN", format!("merge method {named} on {base}: {why}"), format!("look at one commit the queue landed on {base} (GitHub shows whether it is verified and deployed); methods that fit for certain: {fitting}")),
    }];
    for (id, (name, list)) in &p.bypassers {
        let queue_bypasses = matches!(p.bypass.get(id), Some(Some(m)) if m == "always" || m == "exempt");
        out.push(match list {
            Some(l) if l.is_empty() => finding("PASS", format!("ruleset `{name}` of {base} lets nobody bypass it"), ""),
            Some(l) if l.len() == 1 && queue_bypasses => finding("PASS", format!("ruleset `{name}` of {base} may be bypassed only by {}, which is the queue's account: only the queue lands there", l[0]), ""),
            Some(l) => finding("WARN", format!("ruleset `{name}` of {base} may be bypassed by {}{}: more than the queue can land there", l.join(", "), if queue_bypasses { "" } else { " (the queue's account is not one of them)" }), format!("for exclusive mode keep only the queue's account in the bypass list of `{name}`")),
            None => finding("PASS", format!("who may bypass ruleset `{name}` of {base} is not read (GitHub shows the list only to a token that administers it), so whether only the queue lands there is not known"), ""),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(v: Value) -> Answer {
        Answer::new(200, v)
    }

    fn ruleset(rules: Value, can_bypass: &str, actors: Option<Value>) -> Protection {
        let mut detail = json!({"name": "main rules", "enforcement": "active", "current_user_can_bypass": can_bypass});
        if let Some(a) = actors {
            detail["bypass_actors"] = a;
        }
        let rules: Vec<Value> = rules.as_array().unwrap().iter().map(|r| json!({"type": r["type"], "parameters": r["parameters"], "ruleset_id": 7})).collect();
        Protection::build(&Answer::unprotected(), &ok(Value::Array(rules)), &BTreeMap::from([(7, ok(detail))]))
    }

    fn bot() -> Actor {
        Actor { login: "queue-bot".into(), admin: false }
    }

    #[test]
    fn linear_history_refuses_the_methods_that_land_merge_commits_unless_bypassed() {
        let p = ruleset(json!([{"type": "required_linear_history"}]), "never", None);
        for m in MergeMethod::ALL {
            assert_eq!(matches!(method_fits(m, &p, &bot()), Fit::Refused(_)), m.merge_commits(), "{m:?}");
        }
        assert_eq!(method_fits(MergeMethod::Squash, &p, &bot()), Fit::Fits);
        let exempt = ruleset(json!([{"type": "required_linear_history"}]), "exempt", None);
        assert_eq!(method_fits(MergeMethod::Merge, &exempt, &bot()), Fit::Fits);
        let f = findings(MergeMethod::Merge, false, "main", &p, &bot());
        assert_eq!(f[0].level, "FAIL");
        assert!(f[0].fix.contains("squash, rebase, fast-forward"), "{f:?}");
        assert!(landing_as(MergeMethod::Squash, "main", &p, &[], &bot(), Some(&[])).iter().all(|f| f.level != "FAIL"));
        assert!(landing_as(MergeMethod::Merge, "main", &p, &[], &bot(), Some(&[])).iter().any(|f| f.level == "FAIL"));
    }

    #[test]
    fn signatures_and_deployments_are_said_as_not_read_for_every_method() {
        let p = ruleset(json!([{"type": "required_signatures"}, {"type": "required_deployments", "parameters": {"required_deployment_environments": ["staging"]}}]), "never", None);
        for m in MergeMethod::ALL {
            let Fit::Unknown(why) = method_fits(m, &p, &bot()) else { panic!("{m:?}") };
            assert!(why.contains(made_by(m)) && why.contains("deployment to staging") && why.contains("deploys nothing"), "{why}");
        }
        let f = findings(MergeMethod::FastForward, false, "main", &p, &bot());
        assert!(f[0].level == "WARN" && f[0].fix.contains("methods that fit for certain: none for certain"), "{f:?}");
    }

    #[test]
    fn a_landed_commit_that_was_read_turns_the_signature_warning_into_a_pass_or_a_failure() {
        let mut p = ruleset(json!([{"type": "required_signatures"}]), "never", None);
        assert!(MergeMethod::ALL.into_iter().all(|m| matches!(method_fits(m, &p, &bot()), Fit::Unknown(_))));
        p.landed_verified = Some(true);
        assert!(MergeMethod::ALL.into_iter().all(|m| method_fits(m, &p, &bot()) == Fit::Fits));
        assert_eq!(findings(MergeMethod::Merge, false, "main", &p, &bot())[0].level, "PASS");
        let on_base = landing_as(MergeMethod::Merge, "main", &p, &[], &bot(), Some(&[]));
        assert!(on_base.iter().any(|f| f.level == "PASS" && f.what.contains("is verified")), "{on_base:?}");
        p.landed_verified = Some(false);
        assert!(MergeMethod::ALL.into_iter().all(|m| matches!(method_fits(m, &p, &bot()), Fit::Refused(_))));
        assert_eq!(findings(MergeMethod::Merge, false, "main", &p, &bot())[0].level, "FAIL");
        let on_base = landing_as(MergeMethod::Merge, "main", &p, &[], &bot(), Some(&[]));
        assert!(on_base.iter().any(|f| f.level == "FAIL" && f.what.contains("is not verified")), "{on_base:?}");
    }

    #[test]
    fn the_allowed_methods_are_compared_with_what_the_method_lands() {
        let only = ["squash".to_string(), "rebase".to_string()];
        assert!(allowed(MergeMethod::Squash, "main", &only).is_empty());
        assert!(allowed(MergeMethod::FastForward, "main", &only).is_empty());
        let w = allowed(MergeMethod::MergeBatch, "main", &only);
        assert!(w[0].what.contains("only the methods squash, rebase, but the queue lands `merge-batch`") && w[0].fix.contains("one of squash, rebase, fast-forward"), "{w:?}");
    }

    #[test]
    fn who_may_bypass_a_ruleset_is_named_when_github_shows_the_list() {
        let actors = json!([{"actor_type": "Integration", "actor_id": 123, "bypass_mode": "exempt"}, {"actor_type": "OrganizationAdmin", "actor_id": 1, "bypass_mode": "always"}]);
        let p = ruleset(json!([{"type": "update"}]), "exempt", Some(actors));
        let f = findings(MergeMethod::Merge, false, "main", &p, &bot());
        assert!(f.iter().any(|x| x.level == "WARN" && x.what == "ruleset `main rules` of main may be bypassed by Integration 123 (exempt), OrganizationAdmin (always): more than the queue can land there"), "{f:?}");
        let hidden = findings(MergeMethod::Merge, false, "main", &ruleset(json!([{"type": "update"}]), "exempt", None), &bot());
        assert!(hidden.iter().any(|x| x.what.starts_with("who may bypass ruleset `main rules` of main is not read")), "{hidden:?}");
        assert_eq!(bypass_actors(&json!({"bypass_actors": []})), Some(vec![]));
    }

    #[test]
    fn only_the_queue_may_land_when_it_is_the_one_actor_that_can_bypass() {
        let one = json!([{"actor_type": "Integration", "actor_id": 123, "bypass_mode": "exempt"}]);
        let said = |mode: &str, actors: Value| findings(MergeMethod::Merge, false, "main", &ruleset(json!([{"type": "update"}]), mode, Some(actors)), &bot()).into_iter().find(|x| x.what.starts_with("ruleset `main rules`")).unwrap();
        let f = said("exempt", one.clone());
        assert_eq!((f.level, f.what.contains("only the queue lands there")), ("PASS", true), "{f:?}");
        let f = said("never", one);
        assert!(f.level == "WARN" && f.what.contains("the queue's account is not one of them"), "{f:?}");
        let f = said("never", json!([]));
        assert_eq!((f.level, f.what.as_str()), ("PASS", "ruleset `main rules` of main lets nobody bypass it"));
    }
}
