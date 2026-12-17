//! A runner refused before assignment cannot write a step log. Report the failed
//! start on the waiting job's commit, without publishing paths from the slot.
use super::*;
use std::sync::OnceLock;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Run {
    repo: String,
    id: i64,
    name: String,
}

impl Run {
    pub(super) fn from_message(m: &scaleset::JobMsg, repo: &str) -> Arc<Self> {
        Arc::new(Self { repo: repo.into(), id: m.workflow_run_id, name: m.job_display_name.clone() })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    Poll,
    Set(Option<Arc<Run>>),
}

impl Source {
    pub(super) fn capture(scale: bool, waiting: &HashMap<u64, Arc<Run>>, id: u64) -> Self {
        if scale { Self::Set(waiting.get(&id).cloned()) } else { Self::Poll }
    }
}

pub(super) struct Refusal {
    pub(super) request: QueuedJob,
    pub(super) reason: String,
    pub(super) error: Arc<OnceLock<String>>,
    source: Source,
}

impl Refusal {
    pub(super) fn matches(&self, q: &QueuedJob, waiting: &HashMap<u64, Arc<Run>>, scale: bool) -> bool {
        match &self.source {
            Source::Set(Some(run)) => scale && waiting.get(&q.job_id) == Some(run) && self.request.repo == q.repo && self.request.name == q.name,
            Source::Set(None) => scale && !waiting.contains_key(&q.job_id) && self.request == *q,
            Source::Poll => !scale && self.request == *q,
        }
    }
}

impl Admission {
    pub(super) fn record_refusal(&mut self, gh: &Arc<Gh>, q: &QueuedJob, source: &Source, reason: String) {
        let previous = self.refusals.iter().position(|r| {
            &r.source == source && match source {
                Source::Set(Some(_)) => r.request.repo == q.repo && r.request.name == q.name,
                _ => r.request == *q,
            }
        });
        if let Some(i) = previous {
            if self.refusals[i].error.get().is_none() {
                self.refusals[i].reason = reason;
                return;
            }
            self.refusals.swap_remove(i);
        }
        let error = Arc::new(OnceLock::new());
        let cause = if reason.contains("cannot move _work") {
            "could not move or remove the previous `_work` directory"
        } else if reason.contains("domain-intent") || reason.contains("cannot write fault note") {
            "could not record slot cleanup on disk"
        } else {
            "could not safely prepare a clean working directory"
        };
        self.refusals.push(Refusal { request: q.clone(), source: source.clone(), reason, error: error.clone() });
        let (gh, q, source) = (gh.clone(), q.clone(), source.clone());
        let failed = |e: String| {
            log!("slot refusal: GitHub notice failed: {e}");
            e
        };
        let result = thread::Builder::new().name("slot-refusal".into()).spawn({
            let error = error.clone();
            move || {
                let _background = gh::background();
                if let Err(e) = publish(&gh, &q, &source, cause) {
                    error.get_or_init(|| failed(e));
                }
            }
        });
        if let Err(e) = result {
            error.get_or_init(|| failed(e.to_string()));
        }
    }
}

#[derive(serde::Deserialize)]
struct JobInfo {
    id: u64,
    run_id: u64,
    name: String,
    labels: Vec<String>,
    status: String,
    head_sha: String,
}

#[derive(serde::Deserialize)]
struct Page {
    jobs: Vec<JobInfo>,
}

fn waiting_job(gh: &Gh, q: &QueuedJob, source: &Source) -> Result<(String, JobInfo), String> {
    match source {
        Source::Poll => {
            let path = format!("/repos/{}/actions/jobs/{}", q.repo, q.job_id);
            let job: JobInfo = serde_json::from_slice(gh.fresh(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
            if job.id != q.job_id || job.name != q.name || job.labels != q.labels || job.status != "queued" {
                return Err(format!("{path} no longer matches the queued job"));
            }
            Ok((q.repo.clone(), job))
        }
        Source::Set(None) => Err("only a scale-set count is known, no workflow run".into()),
        Source::Set(Some(run)) => {
            let repo = &run.repo;
            let Some((owner, name)) = repo.split_once('/') else { return Err("missing scale-set repository".into()) };
            if run.id <= 0 || run.name.is_empty() || name.is_empty() || name.contains('/') || !(owner.eq_ignore_ascii_case(&q.repo) || repo.eq_ignore_ascii_case(&q.repo)) {
                return Err("workflow run does not identify a job of this scale set".into());
            }
            let path = format!("/repos/{repo}/actions/runs/{}/jobs?filter=latest&per_page=100", run.id);
            let (jobs, cut) = gh.list(&path, |bytes| serde_json::from_slice::<Page>(bytes).map(|p| p.jobs).map_err(|e| e.to_string()))?;
            gh.cut(&format!("jobs of run {} of {repo}", run.id), cut.as_ref());
            if cut.is_some() {
                return Err(format!("{path}: incomplete job list"));
            }
            let mut matches = jobs.into_iter().filter(|j| j.run_id == run.id as u64 && j.name == run.name && j.status == "queued" && j.labels.iter().any(|l| l.eq_ignore_ascii_case(&q.name)));
            match (matches.next(), matches.next()) {
                (Some(job), None) => Ok((repo.clone(), job)),
                _ => Err(format!("{path}: no unique queued job for this scale set")),
            }
        }
    }
}

fn publish(gh: &Gh, q: &QueuedJob, source: &Source, cause: &str) -> Result<(), String> {
    let (repo, job) = waiting_job(gh, q, source)?;
    let sha = job.head_sha;
    if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) || job.id == 0 || job.run_id == 0 {
        return Err("missing job, run or commit identity".into());
    }
    let link = format!("https://github.com/{repo}/actions/runs/{}/job/{}", job.run_id, job.id);
    let body = format!("ci-pool refused a runner start while [this job]({link}) was waiting. The runner {cause}. The pool operator should close open files and check slot permissions and free space before retrying.");
    let path = format!("/repos/{repo}/commits/{sha}/comments");
    let (status, _) = gh.send("POST", &path, &serde_json::json!({ "body": body }))?;
    if status != 201 {
        return Err(format!("POST {path}: {status}"));
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::supervisor) fn server(count: usize, post: &'static str, status: &'static str, duplicate: bool) -> (Arc<Gh>, Receiver<(String, String)>) {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gh = Gh::local_server(server.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        let sha = "a".repeat(40);
        thread::spawn(move || {
            for socket in server.incoming().take(count) {
                let mut stream = socket.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut input = BufReader::new(&stream);
                let mut line = String::new();
                input.read_line(&mut line).unwrap();
                let mut len = 0;
                for header in input.by_ref().lines() {
                    let header = header.unwrap().to_ascii_lowercase();
                    if header.is_empty() { break; }
                    if let Some(n) = header.strip_prefix("content-length: ") { len = n.parse().unwrap(); }
                }
                let mut body = vec![0; len];
                input.read_exact(&mut body).unwrap();
                let (code, answer) = if line.starts_with("GET /repos/o/a/actions/jobs/7 ") {
                    ("200 OK", format!(r#"{{"id":7,"run_id":42,"status":"{status}","head_sha":"{sha}","name":"build","labels":["k"]}}"#))
                } else if line.starts_with("GET /repos/o/a/actions/runs/42/jobs?filter=latest&per_page=100 ") {
                    let job = serde_json::json!({"id":7,"run_id":42,"status":status,"head_sha":sha,"name":"build","labels":["cp-win"]});
                    let mut jobs = vec![job.clone()];
                    if duplicate {
                        let mut other = job;
                        other["id"] = 8.into();
                        jobs.push(other);
                    }
                    ("200 OK", serde_json::json!({"jobs": jobs}).to_string())
                } else if line.starts_with("DELETE /repos/o/a/actions/runners/1 ") {
                    ("204 No Content", String::new())
                } else {
                    tx.send((line, String::from_utf8(body).unwrap())).unwrap();
                    (post, "{}".to_owned())
                };
                write!(stream, "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len()).unwrap();
            }
        });
        (Arc::new(gh), rx)
    }

    fn org_job() -> (QueuedJob, Source) {
        let q = QueuedJob { repo: "o".into(), job_id: 0, name: "cp-win".into(), labels: vec!["win".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() };
        let run = Run { repo: "o/a".into(), id: 42, name: "build".into() };
        (q, Source::Set(Some(Arc::new(run))))
    }

    #[test]
    fn an_org_set_uses_the_verified_job_in_the_original_run_and_reports_rejected_comments() {
        let (q, source) = org_job();
        for code in ["403 Forbidden", "429 Too Many Requests"] {
            let (gh, requests) = server(2, code, "queued", false);
            let error = publish(&gh, &q, &source, "could not clean").unwrap_err();
            assert!(error.ends_with(&code[..3]), "{error}");
            let (request, body) = requests.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(request.starts_with("POST /repos/o/a/commits/"), "{request}");
            assert!(body.contains("/actions/runs/42/job/7"), "{body}");
        }
    }

    #[test]
    fn started_or_ambiguous_scale_set_jobs_get_no_comment() {
        let (q, source) = org_job();
        for (status, duplicate) in [("in_progress", false), ("queued", true)] {
            let (gh, requests) = server(1, "201 Created", status, duplicate);
            let error = publish(&gh, &q, &source, "could not clean").unwrap_err();
            assert!(error.contains("no unique queued job"), "{error}");
            assert!(matches!(requests.recv_timeout(Duration::from_secs(5)), Err(RecvTimeoutError::Disconnected)));
        }
    }
}
