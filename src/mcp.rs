//! `ci-pool mcp`: the read-only commands as tools for an agent, over the Model Context Protocol
//! on standard input and output (one JSON-RPC 2.0 message per line).
//!
//! The protocol is a pure function, `handle`: one line in, at most one line out, with the tools
//! handed in (each carries the function that runs it). Nothing here can change a machine, a
//! distro, GitHub or the config; the tools call only functions that read. Each part lists its
//! own tools in `cmd/<part>.rs`; `tools::list` joins them.
//!
//! Revisions with the `initialize` handshake are spoken (the newest is 2025-11-25). The 2026-07-28
//! revision replaces the handshake with per-request metadata and is not spoken.
use serde_json::{json, Value};
use std::io::{BufRead, Write};

/// Protocol revisions this server speaks, newest first.
pub const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// What a tool is told about the install it reads.
pub struct Ctx {
    /// The config file of the install (`--config`).
    pub config: String,
}

/// One tool: what `tools/list` says of it and the function `tools/call` runs. `call` gets the
/// arguments (an object); `Ok` is its result as an object, `Err` is the words of why it failed.
/// A part's file lists its own tools; `order` is the place in `tools/list`.
pub struct Tool {
    pub order: u8,
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub call: fn(&Ctx, &Value) -> Result<Value, String>,
}

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

fn error(id: &Value, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}).to_string()
}

fn reply(id: &Value, result: Value) -> String {
    json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string()
}

/// One incoming line to the line to send back, if any. A notification, a reply from the client
/// and an empty line get nothing.
pub fn handle(line: &str, tools: &[Tool], ctx: &Ctx) -> Option<String> {
    if line.trim().is_empty() {
        return None;
    }
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(error(&Value::Null, PARSE_ERROR, &format!("Parse error: {e}"))),
    };
    let Some(obj) = msg.as_object() else {
        return Some(error(&Value::Null, INVALID_REQUEST, "Invalid Request: a message is a JSON object (batches are not supported)"));
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        // A result or an error from the client answers a request of ours; there are none.
        if obj.contains_key("result") || obj.contains_key("error") {
            return None;
        }
        return Some(error(obj.get("id").filter(|i| i.is_string() || i.is_number()).unwrap_or(&Value::Null), INVALID_REQUEST, "Invalid Request: no method"));
    };
    let Some(id) = obj.get("id") else { return None };
    if !(id.is_string() || id.is_number()) {
        return Some(error(&Value::Null, INVALID_REQUEST, "Invalid Request: id is a string or a number"));
    }
    let params = obj.get("params");
    Some(match method {
        "initialize" => match initialize(params) {
            Ok(r) => reply(id, r),
            Err(m) => error(id, INVALID_PARAMS, &m),
        },
        "ping" => reply(id, json!({})),
        "tools/list" => reply(id, json!({"tools": tools.iter().map(describe).collect::<Vec<_>>()})),
        "tools/call" => match call_tool(params, tools, ctx) {
            Ok(r) => reply(id, r),
            Err(m) => error(id, INVALID_PARAMS, &m),
        },
        _ => error(id, METHOD_NOT_FOUND, &format!("Method not found: {method}")),
    })
}

fn describe(t: &Tool) -> Value {
    json!({
        "name": t.name,
        "description": t.description,
        "inputSchema": t.input_schema,
        "annotations": {"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": true},
    })
}

/// The version asked for when it is spoken, else the newest one: the client then decides.
fn initialize(params: Option<&Value>) -> Result<Value, String> {
    let asked = params.and_then(|p| p.get("protocolVersion")).and_then(Value::as_str).ok_or("params.protocolVersion is required")?;
    let version = VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]);
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "ci-pool", "version": env!("CARGO_PKG_VERSION")},
        "instructions": "Read-only view of a ci-pool install: status, discover, doctor, report, queue_plan, queue_stats, queue_holds, clean_list, tests. No tool changes anything.",
    }))
}

fn call_tool(params: Option<&Value>, tools: &[Tool], ctx: &Ctx) -> Result<Value, String> {
    let params = params.and_then(Value::as_object).ok_or("params must be an object with a name")?;
    let name = params.get("name").and_then(Value::as_str).ok_or("params.name is required")?;
    let Some(tool) = tools.iter().find(|t| t.name == name) else {
        return Err(format!("Unknown tool: {name}"));
    };
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(a) if a.is_object() => a.clone(),
        Some(_) => return Err("params.arguments must be an object".into()),
    };
    Ok(match (tool.call)(ctx, &args) {
        Ok(v) => {
            let v = if v.is_object() { v } else { json!({"result": v}) };
            json!({"content": [{"type": "text", "text": v.to_string()}], "structuredContent": v, "isError": false})
        }
        Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
    })
}

/// Read lines until the end of input, answering each. Bytes that are not UTF-8 are a parse error.
pub fn serve(mut input: impl BufRead, mut out: impl Write, tools: &[Tool], ctx: &Ctx) -> std::io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if input.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        if let Some(r) = handle(&String::from_utf8_lossy(&buf), tools, ctx) {
            out.write_all(r.as_bytes())?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
}

/// The tools: each one a read of what a command of the same name reads.
#[cfg(windows)]
pub mod tools {
    use super::{Ctx, Tool};
    use serde_json::Value;

    /// The tools of every part, in the order `tools/list` shows them.
    pub fn list() -> Vec<Tool> {
        let mut all = Vec::new();
        all.extend(crate::cmd::supervisor::tools());
        all.extend(crate::cmd::discover::tools());
        all.extend(crate::cmd::health::tools());
        all.extend(crate::cmd::upkeep::tools());
        all.extend(crate::cmd::testscmd::tools());
        all.extend(crate::cmd::queueview::tools());
        all.extend(crate::cmd::setup::tools());
        all.sort_by_key(|t| t.order);
        all
    }

    /// The schema of a tool without arguments.
    pub fn none() -> Value {
        serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false})
    }

    /// The token of the `gh` the config names (`[host] gh`), else the one on `PATH`.
    pub fn token(c: &Ctx) -> Result<String, String> {
        crate::gh::token(&crate::config::gh_of(&c.config))
    }

    /// The `gh` the config names (`[host] gh`; empty: the one on `PATH`), for what is built from the token.
    pub fn program(c: &Ctx) -> String {
        crate::config::gh_of(&c.config)
    }

    pub fn json_of<T: serde::Serialize>(v: &T) -> Result<Value, String> {
        serde_json::to_value(v).map_err(|e| e.to_string())
    }

    /// `ci-pool mcp [--config FILE]`: serve on standard input and output until the client closes it.
    pub fn run(config: &str) -> i32 {
        let ctx = Ctx { config: config.to_string() };
        let tools = list();
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        match super::serve(stdin.lock(), stdout.lock(), &tools, &ctx) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("mcp: {e}");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools() -> Vec<Tool> {
        vec![
            Tool { order: 0, name: "echo", description: "Says what it was given.", input_schema: json!({"type": "object", "properties": {"say": {"type": "string"}}}), call: |_, args| Ok(json!({"said": args["say"]})) },
            Tool { order: 1, name: "broken", description: "Always fails.", input_schema: json!({"type": "object"}), call: |_, _| Err("it broke: no such file".to_string()) },
        ]
    }

    fn ctx() -> Ctx {
        Ctx { config: "ci-pool.toml".to_string() }
    }

    fn ask(line: &str) -> Option<Value> {
        handle(line, &tools(), &ctx()).map(|r| {
            assert!(!r.contains('\n'), "one message is one line");
            serde_json::from_str(&r).unwrap()
        })
    }

    #[test]
    fn the_handshake_answers_the_version_asked_for() {
        let r = ask(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#).unwrap();
        assert_eq!((r["id"].clone(), r["result"]["protocolVersion"].clone()), (json!(1), json!("2025-06-18")));
        assert_eq!(r["result"]["serverInfo"]["name"], "ci-pool");
        assert!(r["result"]["capabilities"]["tools"].is_object());
        // A revision it does not know gets the newest it does, and the client decides.
        let r = ask(r#"{"jsonrpc":"2.0","id":"a","method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#).unwrap();
        assert_eq!((r["id"].clone(), r["result"]["protocolVersion"].clone()), (json!("a"), json!(VERSIONS[0])));
        assert_eq!(ask(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}"#).unwrap()["error"]["code"], INVALID_PARAMS);
        assert_eq!(ask(r#"{"jsonrpc":"2.0","id":2,"method":"initialize"}"#).unwrap()["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn notifications_and_client_replies_get_no_line() {
        assert_eq!(ask(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#), None);
        assert_eq!(ask(r#"{"jsonrpc":"2.0","method":"no/such/method"}"#), None);
        assert_eq!(ask(r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"echo"}}"#), None);
        assert_eq!(ask(r#"{"jsonrpc":"2.0","id":7,"result":{}}"#), None);
        assert_eq!(ask("   "), None);
    }

    #[test]
    fn ping_answers_with_an_empty_result() {
        assert_eq!(ask(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#).unwrap(), json!({"jsonrpc": "2.0", "id": 3, "result": {}}));
    }

    #[test]
    fn the_list_has_every_tool_with_a_description_and_a_schema() {
        let r = ask(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list"}"#).unwrap();
        let list = r["result"]["tools"].as_array().unwrap();
        assert_eq!(list.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), ["echo", "broken"]);
        for t in list {
            assert!(!t["description"].as_str().unwrap().is_empty());
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(t["annotations"]["readOnlyHint"], true);
        }
    }

    #[test]
    fn a_call_returns_its_result_as_text_and_as_structure() {
        let r = ask(r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"echo","arguments":{"say":"hi"}}}"#).unwrap();
        assert_eq!(r["result"]["isError"], false);
        assert_eq!(r["result"]["structuredContent"], json!({"said": "hi"}));
        assert_eq!(r["result"]["content"][0]["type"], "text");
        assert_eq!(serde_json::from_str::<Value>(r["result"]["content"][0]["text"].as_str().unwrap()).unwrap(), json!({"said": "hi"}));
        // No arguments at all is an empty object.
        let r = ask(r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"echo"}}"#).unwrap();
        assert_eq!(r["result"]["structuredContent"], json!({"said": null}));
    }

    #[test]
    fn a_failing_tool_is_a_result_with_is_error() {
        let r = ask(r#"{"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"broken","arguments":{}}}"#).unwrap();
        assert!(r["error"].is_null());
        assert_eq!((r["result"]["isError"].clone(), r["result"]["content"][0]["text"].clone()), (json!(true), json!("it broke: no such file")));
    }

    #[test]
    fn bad_params_are_protocol_errors() {
        for p in [r#"{"name":"nope"}"#, r#"{}"#, r#"{"name":5}"#, r#"{"name":"echo","arguments":[1]}"#, r#""echo""#] {
            let r = ask(&format!(r#"{{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{p}}}"#)).unwrap();
            assert_eq!((r["error"]["code"].clone(), r["id"].clone()), (json!(INVALID_PARAMS), json!(9)), "{p}");
        }
    }

    #[test]
    fn an_unknown_method_is_not_found() {
        let r = ask(r#"{"jsonrpc":"2.0","id":10,"method":"resources/list"}"#).unwrap();
        assert_eq!((r["error"]["code"].clone(), r["id"].clone()), (json!(METHOD_NOT_FOUND), json!(10)));
    }

    #[test]
    fn broken_input_is_answered_with_a_null_id() {
        for (line, code) in [("{not json", PARSE_ERROR), ("[1,2]", INVALID_REQUEST), ("5", INVALID_REQUEST), (r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#, INVALID_REQUEST)] {
            let r = ask(line).unwrap();
            assert_eq!((r["error"]["code"].clone(), r["id"].clone()), (json!(code), Value::Null), "{line}");
        }
    }

    #[test]
    fn a_message_without_a_method_is_invalid_and_keeps_its_id() {
        let r = ask(r#"{"jsonrpc":"2.0","id":1}"#).unwrap();
        assert_eq!((r["error"]["code"].clone(), r["id"].clone()), (json!(INVALID_REQUEST), json!(1)));
    }

    #[test]
    fn serving_ends_at_the_end_of_input_and_writes_only_replies() {
        let input: &[u8] = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n\xff\xfe\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}";
        let mut out = Vec::new();
        serve(input, &mut out, &tools(), &ctx()).unwrap();
        let lines: Vec<Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.iter().map(|l| (l["id"].clone(), l["error"]["code"].clone())).collect::<Vec<_>>(), [(json!(1), Value::Null), (Value::Null, json!(PARSE_ERROR)), (json!(2), Value::Null)]);
    }

    /// What `tools/list` says is what clients were told before the tools moved to their parts.
    #[cfg(windows)]
    #[test]
    fn the_tools_list_is_the_recorded_one() {
        let line = handle(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#, &tools::list(), &ctx()).unwrap();
        let got: Value = serde_json::from_str(&line).unwrap();
        let want: Value = serde_json::from_str(include_str!("../deploy/mcp-tools-list.json")).unwrap();
        assert_eq!(got, want);
    }
}
