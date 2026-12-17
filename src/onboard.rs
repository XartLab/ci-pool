//! Joining a repository to the pool is one pull request, written by the tool: self-hosted jobs
//! switch their `runs-on` to the pool, and the workflow also runs for the merge queue's test
//! branch. The edit is textual and line-based so the rest of the file stays byte for byte.

#[derive(Debug, Default, PartialEq)]
pub struct Edit {
    pub text: String,
    /// One line per change, for the pull request body.
    pub notes: Vec<String>,
    /// What a person has to look at because the tool would be guessing.
    pub open: Vec<String>,
}

fn indent(l: &str) -> usize {
    l.len() - l.trim_start().len()
}

/// The workflow with self-hosted jobs moved to `pool`. Jobs on GitHub's own runners stay there.
/// `queue` is the `on.push.branches` pattern of the merge queue's test branches
/// (`Settings::test_branches`), added where `push` filters by branch.
pub fn switch(workflow: &str, pool: &str, queue: &str) -> Edit {
    let mut e = Edit::default();
    let lines: Vec<&str> = workflow.split('\n').collect();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let l = lines[i];
        let Some(rest) = l.trim_start().strip_prefix("runs-on:") else {
            out.push(l.to_string());
            i += 1;
            continue;
        };
        let pad = &l[..indent(l)];
        let (value, comment) = match rest.find(" #") {
            Some(p) => {
                let keep = rest[..p].trim_end().len();
                (&rest[..keep], &rest[keep..])
            }
            None => (rest, ""),
        };
        // A block list under `runs-on:` belongs to it.
        let mut j = i + 1;
        let mut block = String::new();
        if value.trim().is_empty() {
            while j < lines.len() && lines[j].trim_start().starts_with('-') && indent(lines[j]) > indent(l) {
                block.push_str(lines[j]);
                block.push(' ');
                j += 1;
            }
        }
        let all = format!("{value} {block}").to_lowercase();
        let docker = all.contains("docker");
        if all.contains("${{") {
            e.open.push(format!("line {}: runs-on is an expression, left as it is: {}", i + 1, value.trim()));
            out.extend(lines[i..j].iter().map(|s| s.to_string()));
        } else if all.contains("self-hosted") {
            let target = if docker { format!("{pool}-docker") } else { pool.to_string() };
            out.push(format!("{pad}runs-on: {target}{comment}"));
            e.notes.push(format!("line {}: `runs-on:{}` -> `{target}`", i + 1, format!("{value} {block}").trim_end().replace("  ", " ")));
        } else {
            out.extend(lines[i..j].iter().map(|s| s.to_string()));
        }
        i = j;
    }
    if e.notes.is_empty() {
        e.text = workflow.to_string();
        return e;
    }
    e.text = add_queue_branch(&out.join("\n"), queue, &mut e.notes, &mut e.open);
    e
}

/// Make `on.push` cover the merge queue's test branch when it filters by branch.
fn add_queue_branch(text: &str, queue: &str, notes: &mut Vec<String>, open: &mut Vec<String>) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let Some(p) = lines.iter().position(|l| l.trim_end() == "  push:" || l.trim_end() == "push:" || l.trim_start().starts_with("push:") && indent(l) <= 2) else {
        if lines.iter().any(|l| l.trim_start().starts_with("on:") && l.contains("push")) {
            return text.to_string();
        }
        open.push(format!("no `push` trigger: add one for `{queue}` so the merge queue's test branch is checked"));
        return text.to_string();
    };
    let base = indent(lines[p]);
    let mut out: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    for k in p + 1..lines.len() {
        let l = lines[k];
        if !l.trim().is_empty() && indent(l) <= base {
            break;
        }
        let Some(rest) = l.trim_start().strip_prefix("branches:") else { continue };
        if text.contains(queue.trim_end_matches('*')) {
            return text.to_string();
        }
        if let Some(inner) = rest.trim().strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            out[k] = format!("{}branches: [{}, \"{queue}\"]", &l[..indent(l)], inner.trim());
        } else if rest.trim().is_empty() && k + 1 < lines.len() && lines[k + 1].trim_start().starts_with('-') {
            out.insert(k + 1, format!("{}- \"{queue}\"", &lines[k + 1][..indent(lines[k + 1])]));
        } else {
            open.push(format!("line {}: could not extend `branches`: add `{queue}`", k + 1));
            return text.to_string();
        }
        notes.push(format!("`on.push.branches` also covers `{queue}`"));
        return out.join("\n");
    }
    // `push:` without a branch filter already covers every branch.
    text.to_string()
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(windows)]
pub mod net {
    use super::*;
    use crate::gh::Gh;
    use serde_json::{json, Value};

    const BRANCH: &str = "ci-pool/join";
    const QUERY: &str = "query($o:String!,$n:String!){repository(owner:$o,name:$n){defaultBranchRef{name target{oid}} object(expression:\"HEAD:.github/workflows\"){... on Tree{entries{name object{... on Blob{text}}}}}}}";

    fn call(gh: &Gh, method: &str, path: &str, body: &Value) -> Result<Value, String> {
        let (status, raw) = gh.send(method, path, body)?;
        if !(200..300).contains(&status) {
            return Err(format!("{method} {path}: {status} {}", String::from_utf8_lossy(&raw).chars().take(200).collect::<String>()));
        }
        serde_json::from_slice(&raw).map_err(|e| format!("{method} {path}: {e}"))
    }

    /// Work out the edit for every workflow of `repo`; with `write`, push it to a branch and open
    /// the pull request. Returns what to tell the person.
    pub fn join(gh: &Gh, repo: &str, pool: &str, queue: &str, write: bool) -> Result<String, String> {
        let (o, n) = repo.split_once('/').ok_or("repository must be owner/name")?;
        let v = call(gh, "POST", "/graphql", &json!({"query": QUERY, "variables": {"o": o, "n": n}}))?;
        let r = &v["data"]["repository"];
        let (Some(base), Some(sha)) = (r["defaultBranchRef"]["name"].as_str(), r["defaultBranchRef"]["target"]["oid"].as_str()) else {
            return Err(format!("{repo}: cannot read the default branch ({})", v["errors"].to_string().chars().take(160).collect::<String>()));
        };
        let mut edits: Vec<(String, Edit)> = Vec::new();
        let mut already = false;
        for e in r["object"]["entries"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
            let (Some(name), Some(text)) = (e["name"].as_str(), e["object"]["text"].as_str()) else { continue };
            if !(name.ends_with(".yml") || name.ends_with(".yaml")) {
                continue;
            }
            already |= crate::discover::uses_pool(text, pool);
            let edit = switch(text, pool, queue);
            if !edit.notes.is_empty() || !edit.open.is_empty() {
                edits.push((format!(".github/workflows/{name}"), edit));
            }
        }
        let changed: Vec<&(String, Edit)> = edits.iter().filter(|(_, e)| !e.notes.is_empty()).collect();
        let mut report = String::new();
        for (path, e) in &edits {
            report.push_str(&format!("{path}\n"));
            for l in e.notes.iter() {
                report.push_str(&format!("  change: {l}\n"));
            }
            for l in e.open.iter() {
                report.push_str(&format!("  yours:  {l}\n"));
            }
        }
        if changed.is_empty() {
            return Ok(format!("{report}{repo}: {}", if already { "already names the pool, nothing to change" } else { "no self-hosted job to move; write `runs-on: cp` in a workflow by hand" }));
        }
        if !write {
            return Ok(format!("{report}{repo}: would open a pull request against {base} with {} file(s) changed (dry run)", changed.len()));
        }
        match gh.send("POST", &format!("/repos/{repo}/git/refs"), &json!({"ref": format!("refs/heads/{BRANCH}"), "sha": sha}))? {
            (201, _) => {}
            (422, _) => return Err(format!("{repo}: branch {BRANCH} already exists; merge or delete its pull request first")),
            (s, raw) => return Err(format!("create branch: {s} {}", String::from_utf8_lossy(&raw).chars().take(160).collect::<String>())),
        }
        for (path, e) in &changed {
            let cur: Value = serde_json::from_slice(gh.get(&format!("/repos/{repo}/contents/{path}?ref={BRANCH}"))?.body()).map_err(|e| e.to_string())?;
            call(gh, "PUT", &format!("/repos/{repo}/contents/{path}"), &json!({"message": format!("ci: run {} on the shared runner pool", path.rsplit('/').next().unwrap_or(path)), "content": base64_encode(e.text.as_bytes()), "sha": cur["sha"], "branch": BRANCH}))?;
        }
        let body = format!("Moves this repository's self-hosted jobs to the shared runner pool (`runs-on: {pool}`), written by `ci-pool add`.\n\n```\n{report}```\n\nLines marked `yours` were left alone because the tool would be guessing.\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)");
        let pr = call(gh, "POST", &format!("/repos/{repo}/pulls"), &json!({"title": "ci: run on the shared runner pool", "head": BRANCH, "base": base, "body": body}))?;
        Ok(format!("{report}{repo}: opened {}", pr["html_url"].as_str().unwrap_or("a pull request")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const Q: &str = "merge-queue/test/**";

    #[test]
    fn self_hosted_jobs_move_and_hosted_jobs_stay() {
        let w = "on:\n  push:\n    branches: [main, dev]\n  pull_request:\njobs:\n  a:\n    runs-on: [self-hosted, Linux, X64, alpha]  # ours\n    steps: []\n  b:\n    runs-on: ubuntu-latest\n  c:\n    runs-on:\n      - self-hosted\n      - docker\n    steps: []\n";
        let e = switch(w, "cp", Q);
        assert!(e.text.contains("    runs-on: cp  # ours\n") && e.text.contains("    runs-on: ubuntu-latest\n") && e.text.contains("    runs-on: cp-docker\n    steps: []\n"), "{}", e.text);
        assert!(!e.text.contains("- self-hosted"));
        assert!(e.text.contains("    branches: [main, dev, \"merge-queue/test/**\"]\n"));
        assert_eq!((e.notes.len(), e.open.len()), (3, 0));
        // Running it on its own output changes nothing more.
        assert_eq!(switch(&e.text, "cp", Q).notes.len(), 0);
    }

    #[test]
    fn branch_lists_in_block_form_and_unfiltered_pushes() {
        let w = "on:\n  push:\n    branches:\n      - master\n    paths: ['src/**']\njobs:\n  a:\n    runs-on: self-hosted\n";
        let e = switch(w, "cp", Q);
        assert!(e.text.contains("    branches:\n      - \"merge-queue/test/**\"\n      - master\n"), "{}", e.text);
        // Another `[queue] branch_prefix` is the pattern written.
        let e = switch(w, "cp", "mq-test/**");
        assert!(e.text.contains("      - \"mq-test/**\"\n") && !e.text.contains("merge-queue"), "{}", e.text);
        let e = switch("on:\n  push:\n  pull_request:\njobs:\n  a:\n    runs-on: self-hosted\n", "cp", Q);
        assert_eq!((e.notes.len(), e.open.len()), (1, 0));
        let e = switch("on: [push, pull_request]\njobs:\n  a:\n    runs-on: self-hosted\n", "cp", Q);
        assert_eq!((e.notes.len(), e.open.len()), (1, 0));
    }

    #[test]
    fn what_would_be_a_guess_is_left_for_a_person() {
        let e = switch("on:\n  pull_request:\njobs:\n  a:\n    runs-on: ${{ vars.RUNNER }}\n  b:\n    runs-on: self-hosted\n", "cp", Q);
        assert_eq!(e.notes.len(), 1);
        assert!(e.open.iter().any(|o| o.contains("expression")) && e.open.iter().any(|o| o.contains("no `push` trigger")), "{:?}", e.open);
        assert!(e.text.contains("runs-on: ${{ vars.RUNNER }}"));
        let hosted = "jobs:\n  a:\n    runs-on: ubuntu-latest\n";
        assert_eq!(switch(hosted, "cp", Q), Edit { text: hosted.into(), notes: vec![], open: vec![] });
    }

    #[test]
    fn base64_encodes_with_padding() {
        assert_eq!((base64_encode(b""), base64_encode(b"a"), base64_encode(b"ab"), base64_encode(b"abc")), (String::new(), "YQ==".into(), "YWI=".into(), "YWJj".into()));
        assert_eq!(base64_encode("runs-on: cp".as_bytes()), "cnVucy1vbjogY3A=");
    }
}
