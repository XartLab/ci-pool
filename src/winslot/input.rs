//! Commands from the supervisor and output from the runner share the slot's event loop.
use std::io::{BufRead, BufReader};
use std::sync::mpsc;

pub(super) enum Msg {
    Out(String),
    Limit(u64),
    TestPaths(serde_json::Result<Vec<String>>),
    Closed,
}

pub(super) fn messages(out: Option<std::process::ChildStdout>) -> mpsc::Receiver<Msg> {
    let (tx, rx) = mpsc::channel();
    let input = tx.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("win-slot: read stdin: {e}");
                    break;
                }
            };
            let message = if let Some(json) = line.strip_prefix("test-paths ") {
                Msg::TestPaths(serde_json::from_str(json))
            } else if let Some(mb) = crate::sched::limit_line(&line) {
                Msg::Limit(mb)
            } else {
                continue;
            };
            if input.send(message).is_err() {
                return; // The slot has ended.
            }
        }
        if let Err(e) = input.send(Msg::Closed) {
            eprintln!("win-slot: report closed stdin: {e}");
        }
    });
    if let Some(out) = out {
        std::thread::spawn(move || {
            for bytes in BufReader::new(out).split(b'\n') {
                match bytes {
                    Ok(b) => {
                        if tx.send(Msg::Out(String::from_utf8_lossy(&b).trim_end().to_string())).is_err() {
                            break; // The slot has ended.
                        }
                    }
                    Err(e) => {
                        eprintln!("win-slot: read runner output: {e}");
                        break;
                    }
                }
            }
        });
    }
    rx
}
