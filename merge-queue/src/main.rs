//! merge-queue as its own program. ci-pool embeds the same library as `ci-pool queue`.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let val = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    if !matches!(cmd, "run" | "once") {
        eprintln!("usage: merge-queue <run|once> --config FILE [--gh PATH] [--write]\n  without --write nothing on GitHub is changed");
        std::process::exit(2);
    }
    let setup = || -> Result<(merge_queue::Config, String), String> {
        let path = val("--config").ok_or("--config FILE is required")?;
        let mut cfg = merge_queue::parse(&std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?).map_err(|e| format!("{path}: {e}"))?;
        cfg.file = merge_queue::keep::absolute(&path);
        // A dry run writes nothing, not even the directory.
        if args.iter().any(|a| a == "--write") {
            std::fs::create_dir_all(&cfg.state_dir).map_err(|e| format!("{}: {e}", cfg.state_dir))?;
        }
        Ok((cfg, merge_queue::gh::token(&val("--gh").unwrap_or_default())?))
    };
    match setup() {
        Ok((cfg, token)) => merge_queue::run(&cfg, &token, args.iter().any(|a| a == "--write"), cmd == "once"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}
