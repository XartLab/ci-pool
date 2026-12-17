//! The deployments of a pull request's head commit, read for `[queue.enter] deployments`.
use super::facts::Api;
use super::wire::Path;
use crate::core::facts::Facts;

/// The latest deployment of a commit in each of the environments, from its newest deployment's
/// newest status: two reads an environment. An environment never deployed to is left out.
pub fn fill_deployments(api: &mut dyn Api, f: &mut Facts, sha: &str, envs: &std::collections::BTreeSet<String>) {
    use crate::core::facts::Deployed;
    for env in envs {
        let list = Path::repo(&api.repo()).then("/deployments").query("sha", sha).query("environment", env).query("per_page", "1");
        let latest = api.get(&list).and_then(|l| match l.as_array().and_then(|a| a.first()).and_then(|d| d["id"].as_u64()) {
            Some(id) => api.get(&Path::repo(&api.repo()).then("/deployments").num(id).then("/statuses").query("per_page", "1")).map(|s| Some(s.as_array().and_then(|a| a.first()).map_or("pending", |x| x["state"].as_str().unwrap_or("pending")).to_string())),
            None => Ok(None),
        });
        match latest {
            Ok(Some(state)) => {
                let d = match state.as_str() {
                    "success" => Deployed::Success,
                    "failure" | "error" => Deployed::Failure,
                    _ => Deployed::Pending,
                };
                f.deployments.insert(env.clone(), d);
            }
            Ok(None) => {}
            Err(_) => {
                f.unread.insert("deployments".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::facts::tests::FakeApi;
    use serde_json::json;

    #[test]
    fn the_latest_deployment_status_of_the_head_commit_is_read_by_environment() {
        use crate::core::facts::Deployed;
        let mut api = FakeApi::default()
            .on("/repos/o/r/deployments?sha=h&environment=prod", json!([{"id": 5}]))
            .on("/repos/o/r/deployments/5/statuses", json!([{"state": "success"}]))
            .on("/repos/o/r/deployments?sha=h&environment=stage", json!([{"id": 6}]))
            .on("/repos/o/r/deployments/6/statuses", json!([{"state": "in_progress"}]))
            .on("/repos/o/r/deployments?sha=h&environment=qa", json!([{"id": 7}]))
            .on("/repos/o/r/deployments/7/statuses", json!([{"state": "error"}]))
            .on("/repos/o/r/deployments?sha=h&environment=never", json!([]));
        let mut f = Facts::default();
        let envs = ["prod", "stage", "qa", "never"].map(String::from).into_iter().collect();
        fill_deployments(&mut api, &mut f, "h", &envs);
        assert_eq!(f.deployments.get("prod"), Some(&Deployed::Success));
        assert_eq!(f.deployments.get("stage"), Some(&Deployed::Pending));
        assert_eq!(f.deployments.get("qa"), Some(&Deployed::Failure));
        assert!(!f.deployments.contains_key("never") && f.unread.is_empty());
        let mut broken = Facts::default();
        fill_deployments(&mut FakeApi::default(), &mut broken, "h", &envs);
        assert!(broken.unread.contains("deployments"));
    }
}
