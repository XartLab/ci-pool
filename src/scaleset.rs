//! GitHub runner scale set protocol: jobs are pushed over a long poll instead of being found by
//! listing workflow runs. Wire format follows actions/scaleset (MIT) at a7e9c70; no code copied.
use serde::Deserialize;

pub const API_VERSION: &str = "6.0-preview";
pub const ENDPOINT: &str = "_apis/runtime/runnerscalesets";
/// The server holds an idle poll for about 50 s; give it room before calling it dead.
pub const POLL_TIMEOUT_SECS: u64 = 120;
/// Refresh the admin token this long before its `exp`.
pub const TOKEN_SLACK_SECS: u64 = 300;

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Stats {
    pub total_available_jobs: u64,
    pub total_acquired_jobs: u64,
    pub total_assigned_jobs: u64,
    pub total_running_jobs: u64,
    pub total_registered_runners: u64,
    pub total_busy_runners: u64,
    pub total_idle_runners: u64,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct JobMsg {
    pub message_type: String,
    pub runner_request_id: i64,
    pub owner_name: String,
    pub repository_name: String,
    pub job_id: String,
    pub job_display_name: String,
    pub workflow_run_id: i64,
    pub event_name: String,
    pub request_labels: Vec<String>,
    pub queue_time: String,
    pub runner_assign_time: String,
    pub finish_time: String,
    pub runner_id: i64,
    pub runner_name: String,
    pub result: String,
}

#[derive(Debug, Default, PartialEq)]
pub struct Batch {
    pub id: u64,
    pub stats: Option<Stats>,
    pub available: Vec<JobMsg>,
    pub assigned: Vec<JobMsg>,
    pub started: Vec<JobMsg>,
    pub completed: Vec<JobMsg>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    message_id: u64,
    message_type: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    statistics: Option<Stats>,
}

/// One poll response carries a JSON string holding an array of job messages. Unknown inner
/// types are skipped so a new message kind on GitHub's side does not stop the pool.
pub fn parse_batch(raw: &[u8]) -> Result<Batch, String> {
    let env: Envelope = serde_json::from_slice(raw).map_err(|e| format!("message envelope: {e}"))?;
    if env.message_type != "RunnerScaleSetJobMessages" {
        return Err(format!("unsupported message type: {}", env.message_type));
    }
    let mut b = Batch { id: env.message_id, stats: env.statistics, ..Batch::default() };
    if env.body.is_empty() {
        return Ok(b);
    }
    let inner: Vec<JobMsg> = serde_json::from_str(&env.body).map_err(|e| format!("message body: {e}"))?;
    for m in inner {
        match m.message_type.as_str() {
            "JobAvailable" => b.available.push(m),
            "JobAssigned" => b.assigned.push(m),
            "JobStarted" => b.started.push(m),
            "JobCompleted" => b.completed.push(m),
            _ => {}
        }
    }
    Ok(b)
}

fn b64url(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// `exp` of a JWT, unverified: only used to decide when to ask for a new one.
pub fn jwt_exp(token: &str) -> Option<u64> {
    let payload = b64url(token.split('.').nth(1)?)?;
    serde_json::from_slice::<serde_json::Value>(&payload).ok()?.get("exp")?.as_u64()
}

/// Append a path segment to a URL that may already carry a query string.
pub fn with_segment(url: &str, seg: &str) -> String {
    match url.split_once('?') {
        Some((p, q)) => format!("{}/{seg}?{q}", p.trim_end_matches('/')),
        None => format!("{}/{seg}", url.trim_end_matches('/')),
    }
}

pub fn with_query(url: &str, kv: &str) -> String {
    format!("{url}{}{kv}", if url.contains('?') { '&' } else { '?' })
}

#[cfg(windows)]
pub use http::*;

#[cfg(windows)]
mod http {
    use super::*;
    use crate::util::now;
    use serde_json::{json, Value};
    use std::sync::Mutex;
    use std::time::Duration;
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

    const API: &str = "https://api.github.com";

    fn agent(timeout_secs: u64) -> ureq::Agent {
        let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(timeout_secs)))
            .user_agent("ci-pool")
            .build()
            .into()
    }

    fn clip(s: &str) -> String {
        s.chars().take(300).collect()
    }

    struct Admin {
        url: String,
        token: String,
        exp: u64,
    }

    #[derive(Deserialize, Clone, Debug)]
    #[serde(rename_all = "camelCase")]
    pub struct ScaleSet {
        pub id: u64,
        pub name: String,
        #[serde(default)]
        pub runner_group_name: String,
    }

    #[derive(Deserialize, Clone, Debug)]
    #[serde(rename_all = "camelCase")]
    pub struct Session {
        pub session_id: String,
        pub message_queue_url: String,
        pub message_queue_access_token: String,
        #[serde(default)]
        pub statistics: Option<Stats>,
    }

    pub struct Jit {
        pub runner_id: u64,
        pub encoded: String,
    }

    /// REST prefix for a scope: "owner/name" is a repository, a bare name an organization.
    pub fn scope_path(scope: &str) -> String {
        if scope.contains('/') {
            format!("/repos/{scope}")
        } else {
            format!("/orgs/{scope}")
        }
    }

    /// One repository's or organization's connection to the Actions service. api.github.com is only touched to
    /// trade the PAT for an admin token (about once an hour).
    pub struct Client {
        repo: String,
        /// The token the admin token is traded for: replaced when the pool reads a rotated one (`set_pat`).
        pat: Mutex<String>,
        short: ureq::Agent,
        long: ureq::Agent,
        admin: Mutex<Option<Admin>>,
    }

    impl Client {
        pub fn new(repo: &str, pat: &str) -> Client {
            Client { repo: repo.to_string(), pat: Mutex::new(pat.to_string()), short: agent(30), long: agent(POLL_TIMEOUT_SECS), admin: Mutex::new(None) }
        }

        /// A rotated token: the next trade of the admin token uses it.
        pub fn set_pat(&self, pat: &str) {
            *self.pat.lock().unwrap_or_else(|e| e.into_inner()) = pat.to_string();
        }

        fn connect(&self) -> Result<Admin, String> {
            let path = format!("{}/actions/runners/registration-token", scope_path(&self.repo));
            let mut r = self
                .short
                .post(format!("{API}{path}"))
                .header("Authorization", format!("Bearer {}", self.pat.lock().unwrap_or_else(|e| e.into_inner())))
                .header("Accept", "application/vnd.github+json")
                .send_empty()
                .map_err(|e| format!("POST {path}: {e}"))?;
            let text = r.body_mut().read_to_string().unwrap_or_default();
            if r.status().as_u16() != 201 {
                return Err(format!("POST {path}: {} {}", r.status().as_u16(), clip(&text)));
            }
            let reg = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["token"].as_str().map(str::to_string)).ok_or("registration token missing")?;
            let body = json!({"url": format!("https://github.com/{}", self.repo), "runner_event": "register"}).to_string();
            let mut r = self
                .short
                .post(format!("{API}/actions/runner-registration"))
                .header("Authorization", format!("RemoteAuth {reg}"))
                .header("Content-Type", "application/json")
                .send(body)
                .map_err(|e| format!("runner-registration: {e}"))?;
            let text = r.body_mut().read_to_string().unwrap_or_default();
            if !r.status().is_success() {
                return Err(format!("runner-registration: {} {}", r.status().as_u16(), clip(&text)));
            }
            let v: Value = serde_json::from_str(&text).map_err(|e| format!("runner-registration: {e}"))?;
            let (url, token) = (v["url"].as_str().unwrap_or(""), v["token"].as_str().unwrap_or(""));
            if url.is_empty() || token.is_empty() {
                return Err("runner-registration: url or token missing".into());
            }
            let exp = jwt_exp(token).ok_or("runner-registration: admin token has no exp")?;
            Ok(Admin { url: url.trim_end_matches('/').to_string(), token: token.to_string(), exp })
        }

        /// (service url, admin token), refreshed before it expires.
        fn admin(&self) -> Result<(String, String), String> {
            let mut g = self.admin.lock().unwrap_or_else(|e| e.into_inner());
            if g.as_ref().map(|a| a.exp <= now() + TOKEN_SLACK_SECS).unwrap_or(true) {
                *g = Some(self.connect()?);
            }
            let a = g.as_ref().ok_or("no admin connection")?;
            Ok((a.url.clone(), a.token.clone()))
        }

        pub fn service_host(&self) -> Result<String, String> {
            let (url, _) = self.admin()?;
            Ok(url.split('/').nth(2).unwrap_or("").to_string())
        }

        /// One call to the Actions service. `bearer` overrides the admin token (the acquire call
        /// wants the queue token). Returns status and body.
        fn svc(&self, method: &str, path_query: &str, body: Option<String>, bearer: Option<&str>) -> Result<(u16, String), String> {
            let (base, admin) = self.admin()?;
            let url = with_query(&format!("{base}/{path_query}"), &format!("api-version={API_VERSION}"));
            let auth = format!("Bearer {}", bearer.unwrap_or(&admin));
            let what = format!("{method} {}", path_query.split('?').next().unwrap_or(""));
            let sent = match (method, body) {
                ("GET", _) => self.short.get(&url).header("Authorization", auth).call(),
                ("DELETE", _) => self.short.delete(&url).header("Authorization", auth).call(),
                ("PATCH", _) => self.short.patch(&url).header("Authorization", auth).header("Content-Type", "application/json").send_empty(),
                (_, Some(b)) => self.short.post(&url).header("Authorization", auth).header("Content-Type", "application/json").send(b),
                (_, None) => self.short.post(&url).header("Authorization", auth).header("Content-Type", "application/json").send_empty(),
            };
            let mut r = sent.map_err(|e| format!("{what}: {e}"))?;
            let text = r.body_mut().read_to_string().unwrap_or_default();
            Ok((r.status().as_u16(), text))
        }

        fn expect<T: serde::de::DeserializeOwned>(what: &str, want: u16, got: (u16, String)) -> Result<T, String> {
            if got.0 != want {
                return Err(format!("{what}: {} {}", got.0, clip(&got.1)));
            }
            serde_json::from_str(&got.1).map_err(|e| format!("{what}: {e}"))
        }

        pub fn find_scale_set(&self, group: u64, name: &str) -> Result<Option<ScaleSet>, String> {
            #[derive(Deserialize)]
            struct List {
                value: Vec<ScaleSet>,
            }
            let got = self.svc("GET", &format!("{ENDPOINT}?runnerGroupId={group}&name={name}"), None, None)?;
            Ok(Self::expect::<List>("find scale set", 200, got)?.value.into_iter().find(|s| s.name == name))
        }

        pub fn create_scale_set(&self, group: u64, name: &str, labels: &[String]) -> Result<ScaleSet, String> {
            let names: Vec<&str> = if labels.is_empty() { vec![name] } else { labels.iter().map(String::as_str).collect() };
            let labels: Vec<Value> = names.iter().map(|l| json!({"name": l, "type": "System"})).collect();
            let body = json!({"name": name, "runnerGroupId": group, "labels": labels, "RunnerSetting": {"disableUpdate": true}}).to_string();
            Self::expect("create scale set", 200, self.svc("POST", ENDPOINT, Some(body), None)?)
        }

        pub fn ensure_scale_set(&self, group: u64, name: &str, labels: &[String]) -> Result<ScaleSet, String> {
            match self.find_scale_set(group, name)? {
                Some(s) => Ok(s),
                None => self.create_scale_set(group, name, labels),
            }
        }

        pub fn delete_scale_set(&self, id: u64) -> Result<(), String> {
            match self.svc("DELETE", &format!("{ENDPOINT}/{id}"), None, None)? {
                (204, _) => Ok(()),
                (s, t) => Err(format!("delete scale set: {s} {}", clip(&t))),
            }
        }

        pub fn open_session(&self, set: u64, owner: &str) -> Result<Session, String> {
            let body = json!({"ownerName": owner}).to_string();
            Self::expect("open session", 200, self.svc("POST", &format!("{ENDPOINT}/{set}/sessions"), Some(body), None)?)
        }

        pub fn refresh_session(&self, set: u64, s: &Session) -> Result<Session, String> {
            Self::expect("refresh session", 200, self.svc("PATCH", &format!("{ENDPOINT}/{set}/sessions/{}", s.session_id), None, None)?)
        }

        pub fn close_session(&self, set: u64, s: &Session) -> Result<(), String> {
            match self.svc("DELETE", &format!("{ENDPOINT}/{set}/sessions/{}", s.session_id), None, None)? {
                (204, _) => Ok(()),
                (st, t) => Err(format!("close session: {st} {}", clip(&t))),
            }
        }

        /// Long poll. `capacity` is how many more runners this pool would start right now: GitHub
        /// assigns no more than that. Ok(None) = nothing happened; Err("401…") = refresh the session.
        pub fn poll(&self, s: &Session, last_id: u64, capacity: usize) -> Result<Option<Batch>, String> {
            let url = if last_id > 0 { with_query(&s.message_queue_url, &format!("lastMessageId={last_id}")) } else { s.message_queue_url.clone() };
            let mut r = self
                .long
                .get(&url)
                .header("Authorization", format!("Bearer {}", s.message_queue_access_token))
                .header("Accept", format!("application/json; api-version={API_VERSION}"))
                .header("X-ScaleSetMaxCapacity", capacity.to_string())
                .call()
                .map_err(|e| format!("poll: {e}"))?;
            match r.status().as_u16() {
                202 => Ok(None),
                200 => parse_batch(&r.body_mut().read_to_vec().map_err(|e| format!("poll: {e}"))?).map(Some),
                st => Err(format!("{st} poll: {}", clip(&r.body_mut().read_to_string().unwrap_or_default()))),
            }
        }

        /// Acknowledge a batch; until then the same batch is delivered again.
        pub fn ack(&self, s: &Session, id: u64) -> Result<(), String> {
            let r = self
                .short
                .delete(with_segment(&s.message_queue_url, &id.to_string()))
                .header("Authorization", format!("Bearer {}", s.message_queue_access_token))
                .call()
                .map_err(|e| format!("ack: {e}"))?;
            match r.status().as_u16() {
                204 => Ok(()),
                st => Err(format!("{st} ack")),
            }
        }

        /// Claim jobs for this scale set. Only claim what will get a runner now: a claimed job
        /// that no runner picks up is put back in the queue by GitHub after a delay.
        pub fn acquire(&self, set: u64, s: &Session, request_ids: &[i64]) -> Result<Vec<i64>, String> {
            #[derive(Deserialize)]
            struct Resp {
                value: Vec<i64>,
            }
            let body = serde_json::to_string(request_ids).map_err(|e| e.to_string())?;
            let got = self.svc("POST", &format!("{ENDPOINT}/{set}/acquirejobs"), Some(body), Some(&s.message_queue_access_token))?;
            if got.0 == 401 {
                return Err("401 acquire".into());
            }
            Ok(Self::expect::<Resp>("acquire", 200, got)?.value)
        }

        pub fn jit(&self, set: u64, name: &str) -> Result<Jit, String> {
            let body = json!({"name": name, "workFolder": "_work"}).to_string();
            let v: Value = Self::expect("jit config", 200, self.svc("POST", &format!("{ENDPOINT}/{set}/generatejitconfig"), Some(body), None)?)?;
            let (id, enc) = (v["runner"]["id"].as_u64(), v["encodedJITConfig"].as_str());
            match (id, enc) {
                (Some(runner_id), Some(e)) if !e.is_empty() => Ok(Jit { runner_id, encoded: e.to_string() }),
                _ => Err("jit config: runner id or config missing".into()),
            }
        }

        pub fn remove_runner(&self, id: u64) -> Result<(), String> {
            match self.svc("DELETE", &format!("_apis/distributedtask/pools/0/agents/{id}"), None, None)? {
                (204 | 404, _) => Ok(()),
                (s, t) => Err(format!("remove runner: {s} {}", clip(&t))),
            }
        }
    }

    fn show(kind: &str, ms: &[JobMsg]) {
        for m in ms {
            println!("  {kind} request={} job={:?} labels={:?} runner={:?} result={:?}", m.runner_request_id, m.job_display_name, m.request_labels, m.runner_name, m.result);
        }
    }

    /// `ci-pool scaleset-e2e --repo o/r --name n [--distro d] [--secs 600]`: create a scale set,
    /// wait for one job whose `runs-on` is its name, start one runner for it inside the distro,
    /// and delete the scale set when the job completes or time runs out.
    pub fn e2e(repo: String, name: String, distro: String, secs: u64, gh: String) -> i32 {
        use std::os::windows::process::CommandExt;
        let (repo, name) = (repo.clone(), name.clone());
        let distro = distro.clone();
        let limit = secs;
        let pat = match crate::gh::token(&gh) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        };
        let c = Client::new(&repo, &pat);
        let run = || -> Result<bool, String> {
            if c.find_scale_set(1, &name)?.is_some() {
                return Err(format!("a scale set named {name} already exists: not touching it"));
            }
            let set = c.create_scale_set(1, &name, &[])?;
            println!("created scale set id={} name={}", set.id, set.name);
            let mut runner: Option<std::process::Child> = None;
            let body = |runner: &mut Option<std::process::Child>| -> Result<bool, String> {
                let mut s = c.open_session(set.id, "ci-pool-e2e")?;
                let t0 = std::time::Instant::now();
                let at = |t0: &std::time::Instant| format!("{:6.1}s", t0.elapsed().as_secs_f64());
                let (mut last, mut done) = (0u64, false);
                while !done && t0.elapsed().as_secs() < limit {
                    let cap = usize::from(runner.is_none());
                    let batch = match c.poll(&s, last, cap) {
                        Ok(b) => b,
                        Err(e) if e.starts_with("401") => {
                            s = c.refresh_session(set.id, &s)?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    let Some(b) = batch else {
                        println!("{} poll: nothing", at(&t0));
                        continue;
                    };
                    println!("{} batch id={} stats={:?}", at(&t0), b.id, b.stats);
                    show("available", &b.available);
                    show("assigned", &b.assigned);
                    show("started", &b.started);
                    show("completed", &b.completed);
                    if !b.available.is_empty() && runner.is_none() {
                        let ids: Vec<i64> = b.available.iter().take(1).map(|m| m.runner_request_id).collect();
                        println!("{} acquired {:?} of {:?}", at(&t0), c.acquire(set.id, &s, &ids)?, ids);
                    }
                    c.ack(&s, b.id)?;
                    last = b.id;
                    let assigned = b.stats.map(|x| x.total_assigned_jobs).unwrap_or(0);
                    if assigned > 0 && runner.is_none() {
                        let j = c.jit(set.id, &format!("{name}-r1"))?;
                        let script = "set -e; d=$HOME/cp-e2e; rm -rf $d; mkdir -p $d; cp -a /opt/ci/runner/current/. $d/; cd $d; exec ./run.sh --jitconfig \"$1\"";
                        let child = crate::prog::wsl()
                            .args(["-d", distro.as_str(), "-u", "runner", "--exec", "bash", "-c", script, "_", j.encoded.as_str()])
                            .creation_flags(0x0800_0000)
                            .spawn()
                            .map_err(|e| format!("start runner: {e}"))?;
                        println!("{} runner started id={} pid={}", at(&t0), j.runner_id, child.id());
                        *runner = Some(child);
                    }
                    done = !b.completed.is_empty();
                }
                c.close_session(set.id, &s)?;
                Ok(done)
            };
            let r = body(&mut runner);
            if let Some(mut ch) = runner {
                let t = std::time::Instant::now();
                while t.elapsed().as_secs() < 30 && matches!(ch.try_wait(), Ok(None)) {
                    std::thread::sleep(Duration::from_millis(500));
                }
                let _ = ch.kill();
                println!("runner process exit: {:?}", ch.wait().ok().and_then(|x| x.code()));
            }
            c.delete_scale_set(set.id)?;
            println!("scale set deleted; still listed: {}", c.find_scale_set(1, &name)?.is_some());
            r
        };
        match run() {
            Ok(true) => 0,
            Ok(false) => {
                eprintln!("scaleset-e2e: no job completed in time");
                1
            }
            Err(e) => {
                eprintln!("scaleset-e2e: {e}");
                1
            }
        }
    }

    /// `ci-pool scaleset-rm --repo o/r --name n`: delete one scale set by name.
    pub fn rm(repo: String, name: String, gh: String) -> i32 {
        let (repo, name) = (repo.clone(), name.clone());
        let step = crate::gh::token(&gh).and_then(|pat| {
            let c = Client::new(&repo, &pat);
            match c.find_scale_set(1, &name)? {
                Some(s) => c.delete_scale_set(s.id).map(|_| format!("deleted {name} id={}", s.id)),
                None => Ok(format!("no scale set named {name}")),
            }
        });
        match step {
            Ok(m) => {
                println!("{m}");
                0
            }
            Err(e) => {
                eprintln!("scaleset-rm: {e}");
                1
            }
        }
    }

    /// `ci-pool scaleset-check --repo o/r [--name n]`: create a scale set, hold one idle poll,
    /// mint and remove one runner, then delete everything it made.
    pub fn check(repo: String, name: String, gh: String) -> i32 {
        let (repo, name) = (repo.clone(), name.clone());
        let pat = match crate::gh::token(&gh) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        };
        let c = Client::new(&repo, &pat);
        let run = || -> Result<(), String> {
            println!("service host: {}", c.service_host()?);
            if c.find_scale_set(1, &name)?.is_some() {
                return Err(format!("a scale set named {name} already exists: not touching it"));
            }
            let set = c.create_scale_set(1, &name, &[])?;
            println!("created scale set id={} name={} group={}", set.id, set.name, set.runner_group_name);
            let body = || -> Result<(), String> {
                let s = c.open_session(set.id, "ci-pool-check")?;
                println!("session open, statistics={:?}", s.statistics);
                let inner = || -> Result<(), String> {
                    let t0 = std::time::Instant::now();
                    let got = c.poll(&s, 0, 0)?;
                    println!("poll returned {} after {:.1}s", if got.is_some() { "a batch" } else { "202 (nothing)" }, t0.elapsed().as_secs_f64());
                    let s2 = c.refresh_session(set.id, &s)?;
                    println!("session refreshed, same id: {}", s2.session_id == s.session_id);
                    let j = c.jit(set.id, &format!("{name}-r1"))?;
                    println!("jit config: runner_id={} len={}", j.runner_id, j.encoded.len());
                    c.remove_runner(j.runner_id)?;
                    println!("runner removed");
                    Ok(())
                };
                let r = inner();
                c.close_session(set.id, &s)?;
                println!("session closed");
                r
            };
            let r = body();
            c.delete_scale_set(set.id)?;
            println!("scale set deleted; still listed: {}", c.find_scale_set(1, &name)?.is_some());
            r
        };
        match run() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("scaleset-check: {e}");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_sorts_job_messages_by_kind() {
        let body = serde_json::json!([
            {"messageType": "JobAvailable", "runnerRequestId": 11, "ownerName": "o", "repositoryName": "r", "requestLabels": ["cp"], "queueTime": "2026-12-14T08:00:00Z", "acquireJobUrl": "https://x"},
            {"messageType": "JobStarted", "runnerRequestId": 11, "runnerId": 5, "runnerName": "cp-1"},
            {"messageType": "JobCompleted", "runnerRequestId": 11, "runnerId": 5, "result": "succeeded"},
            {"messageType": "SomethingNew", "runnerRequestId": 99}
        ])
        .to_string();
        let raw = serde_json::json!({"messageId": 7, "messageType": "RunnerScaleSetJobMessages", "body": body, "statistics": {"totalAvailableJobs": 1, "totalAssignedJobs": 2}}).to_string();
        let b = parse_batch(raw.as_bytes()).unwrap();
        assert_eq!(b.id, 7);
        assert_eq!((b.available.len(), b.assigned.len(), b.started.len(), b.completed.len()), (1, 0, 1, 1));
        assert_eq!((b.available[0].runner_request_id, b.available[0].request_labels.clone()), (11, vec!["cp".to_string()]));
        assert_eq!((b.started[0].runner_id, b.completed[0].result.as_str()), (5, "succeeded"));
        assert_eq!(b.stats.unwrap().total_assigned_jobs, 2);
    }

    #[test]
    fn batch_with_empty_body_keeps_statistics() {
        let raw = br#"{"messageId":3,"messageType":"RunnerScaleSetJobMessages","body":"","statistics":{"totalRunningJobs":4}}"#;
        let b = parse_batch(raw).unwrap();
        assert_eq!((b.id, b.stats.unwrap().total_running_jobs, b.available.len()), (3, 4, 0));
    }

    #[test]
    fn other_envelope_types_are_refused() {
        assert!(parse_batch(br#"{"messageId":1,"messageType":"Other","body":""}"#).is_err());
        assert!(parse_batch(b"not json").is_err());
    }

    #[test]
    fn jwt_exp_reads_the_payload() {
        // header {"alg":"none"} . payload {"exp":1765700000,"sub":"x"} . empty signature
        assert_eq!(jwt_exp("eyJhbGciOiJub25lIn0.eyJleHAiOjE3NjU3MDAwMDAsInN1YiI6IngifQ."), Some(1_765_700_000));
        assert_eq!(jwt_exp("eyJhbGciOiJub25lIn0.eyJzdWIiOiJ4In0."), None);
        assert_eq!(jwt_exp("garbage"), None);
    }

    #[cfg(windows)]
    #[test]
    fn scope_picks_the_repository_or_organization_api() {
        assert_eq!(scope_path("o/r"), "/repos/o/r");
        assert_eq!(scope_path("acme"), "/orgs/acme");
    }

    #[test]
    fn url_helpers_keep_the_query() {
        assert_eq!(with_segment("https://b/q?sessionId=1", "42"), "https://b/q/42?sessionId=1");
        assert_eq!(with_segment("https://b/q/", "42"), "https://b/q/42");
        assert_eq!(with_query("https://b/q?a=1", "lastMessageId=9"), "https://b/q?a=1&lastMessageId=9");
        assert_eq!(with_query("https://b/q", "api-version=6.0-preview"), "https://b/q?api-version=6.0-preview");
    }
}
