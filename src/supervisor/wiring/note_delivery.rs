use super::*;
use crate::note::{self, State};

fn comment_reply(method: &'static str, code: u16) -> Result<String, String> {
    let fake = listen(move |verb, path, _| match (verb, path) {
        ("GET", "/repos/o/r/actions/runs/77/jobs?filter=latest&per_page=100") => (200, r#"{"jobs":[]}"#.into()),
        ("GET", "/repos/o/r/issues/5/comments?per_page=100") => {
            let old = if method == "PATCH" { serde_json::json!([{"id": 17, "body": note::MARK}]) } else { serde_json::json!([]) };
            (200, old.to_string())
        }
        ("POST", "/repos/o/r/issues/5/comments") | ("PATCH", "/repos/o/r/issues/comments/17") => (code, "{}".into()),
        _ => (404, "{}".into()),
    });
    let run = serde_json::json!({"id": 77, "pull_requests": [{"number": 5}]});
    let gh = Gh::with_base("t".into(), &fake.url);
    let said = note::net::post(&gh, "o/r", &run, &State::Again, Some("attempt 1 ran again".into()), None, &[]);
    assert_eq!(fake.count(method, "/repos/o/r/issues/"), 1, "{:?}", fake.calls());
    said
}

#[test]
fn a_refused_retry_comment_post_stays_owed() {
    let said = comment_reply("POST", 422);
    assert_eq!(note::still_owed(0, &said), Some(1), "{said:?}");
    assert!(said.unwrap_err().contains("POST /repos/o/r/issues/5/comments: 422"));
    assert_eq!(comment_reply("POST", 201).unwrap(), "#5:201");
}

#[test]
fn a_refused_retry_comment_patch_stays_owed() {
    let said = comment_reply("PATCH", 403);
    assert_eq!(note::still_owed(0, &said), Some(1), "{said:?}");
    assert!(said.unwrap_err().contains("PATCH /repos/o/r/issues/comments/17: 403"));
    assert_eq!(comment_reply("PATCH", 200).unwrap(), "#5:200");
}
