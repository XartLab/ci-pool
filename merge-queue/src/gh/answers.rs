//! Reading what GitHub answered: where a dependency stands, the short reason of a
//! failed read and the review questions and answers.
use crate::core::Pr;
use crate::depends::Found;
use serde_json::Value;

/// Where a dependency stands, from its issue record (a pull request has one too).
pub fn found_from(v: &Value) -> Found {
    match v["state"].as_str() {
        Some("open") => Found::Open,
        Some("closed") if v["pull_request"].is_null() => Found::Done,
        Some("closed") if v["pull_request"]["merged_at"].as_str().is_some() => Found::Done,
        Some("closed") => Found::ClosedUnmerged,
        _ => Found::Unreadable("no state in the answer".into()),
    }
}

/// The short reason in a failed read: the status when there is one.
pub fn failure_of(e: &str) -> String {
    e.split(": ").skip(1).flat_map(|s| s.split_whitespace().next()).find(|w| w.len() == 3 && w.bytes().all(|b| b.is_ascii_digit())).map(str::to_string).unwrap_or_else(|| "GitHub did not answer".into())
}

pub fn review_query(prs: &[Pr]) -> String {
    // The decision, and what the base branch's own rules count on their own: each reviewer's latest
    // opinion and the review conversations (see `protect::pr_facts`).
    let each: String = prs.iter().map(|p| format!("p{0}:pullRequest(number:{0}){{reviewDecision author{{login}} latestOpinionatedReviews(first:100){{nodes{{state author{{login}}}}}} reviewThreads(first:100){{totalCount nodes{{isResolved}}}}}} ", p.number)).collect();
    format!("query($o:String!,$r:String!){{repository(owner:$o,name:$r){{{each}}}}}")
}

/// (number, reviewDecision) for every pull request GitHub gave a decision for.
pub fn decisions_from(v: &Value, prs: &[Pr]) -> Vec<(u64, String)> {
    prs.iter().filter_map(|p| Some((p.number, v["data"]["repository"][format!("p{}", p.number)]["reviewDecision"].as_str()?.to_string()))).collect()
}
