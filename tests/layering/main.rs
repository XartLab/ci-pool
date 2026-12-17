//! Guards that keep the parts of ci-pool apart, run by plain `cargo test` on both systems.
//!
//! They read the program's source files as text (`src/` and `merge-queue/src/`), so the Windows
//! half is checked from Linux and the Linux half from Windows, and nothing here is compiled with
//! the program. Each guard is a ratchet: the exceptions that exist today are listed in a file
//! under `tools/`, a new one fails, and a listed one that is gone fails until its line is removed.
//!
//! * `layering`: which module may use which (`tools/layering-baseline.txt`)
//! * `size`: files and functions that are too long (`tools/size-baseline.txt`)
//! * `bindings`: every file is declared by a `mod` and owned in `.ael/system.k`
//!   (`tools/ael-unbound-baseline.txt`)
//! * `forge`: GitHub's words stay in the forge part and the composition roots
//!   (`tools/forge-words-baseline.txt`)
//! * `hubs`: a hub that holds another hub writes every method of `Hub` (no list: no exception)
//! * `spawn`: the programs of the machine are started in `src/prog.rs` only (no baseline)
//!
//! `docs/design.md`, "Keeping the parts apart", says what each one is for.

mod bindings;
mod forge;
mod hubs;
mod layering;
mod rusttext;
mod size;
mod sources;
mod tokens;
mod spawn;
mod symbols;

use sources::{load_sources, read_baseline, read_repo_file};

/// Fails with every problem, one per line, each saying what is wrong and how to fix it.
fn assert_no_problems(guard: &str, problems: Vec<String>) {
    assert!(problems.is_empty(), "\n{guard}: {} problem(s)\n\n  {}\n", problems.len(), problems.join("\n  "));
}

#[test]
fn the_parts_keep_their_direction() {
    let problems = layering::check(&load_sources(), &layering::parts(), &read_baseline(layering::BASELINE));
    assert_no_problems("layering", problems);
}

#[test]
fn no_file_or_function_grows_past_its_baseline() {
    let problems = size::check(&load_sources(), &read_baseline(size::BASELINE));
    assert_no_problems("size", problems);
}

#[test]
fn every_token_is_taken_from_a_gh_the_caller_names() {
    assert_no_problems("tokens", tokens::check(&load_sources()));
}

#[test]
fn every_source_file_is_declared_by_a_mod() {
    assert_no_problems("reachability", bindings::unreachable_files(&load_sources()));
}

#[test]
fn the_machines_programs_are_started_in_prog_rs_only() {
    assert_no_problems("spawn", spawn::check(&load_sources()));
}

#[test]
fn every_source_file_is_owned_in_the_ael_system() {
    let problems = bindings::check_bound(&load_sources(), &read_repo_file(bindings::SYSTEM), &read_baseline(bindings::BASELINE));
    assert_no_problems("ael binding", problems);
}

#[test]
fn github_stays_inside_the_forge_part() {
    let files = load_sources();
    let mut problems = forge::stale_lists(&files);
    problems.extend(forge::check(&files, &read_baseline(forge::BASELINE)));
    assert_no_problems("forge words", problems);
}

fn every_symbol_the_ael_files_name_is_one_function_in_the_files_its_component_owns() {
    let k = [".ael/system.k", ".ael/guarantees.k"].map(read_repo_file).join("\n");
    assert_no_problems("ael symbol", symbols::check(&load_sources(), &k));
}

#[test]
fn a_hub_that_wraps_another_forwards_every_method_of_the_trait() {
    assert_no_problems("hubs", hubs::check(&load_sources()));
}

#[test]
fn the_hub_guard_sees_the_wrapper_and_the_trait_that_exist_today() {
    let files = load_sources();
    let methods = hubs::trait_methods(&files).expect("trait Hub");
    assert!(methods.len() >= 30 && methods.iter().any(|m| m == "in_flight"), "{methods:?}");
    let impls = hubs::hub_impls(&files);
    let seen = |ty: &str| impls.iter().find(|i| i.ty == ty).map(|i| (i.wraps, i.methods.len()));
    assert_eq!(seen("Scoped").map(|s| s.0), Some(true), "Scoped holds the hub it passes calls on to");
    assert_eq!(seen("Writer").map(|s| s.0), Some(false));
    assert_eq!(seen("ReadOnly").map(|s| s.0), Some(false));
}

/// Prints what the four baselines would say today. The ratchets are there so that these only
/// get shorter: use it to see the numbers, and paste only lines that went down or away.
///
/// `cargo test --test layering -- --ignored --nocapture print_baselines`
#[test]
#[ignore = "prints; checks nothing"]
fn print_baselines() {
    let files = load_sources();
    let system = read_repo_file(bindings::SYSTEM);
    println!("\n--- {} ---\n{}", layering::BASELINE, layering::baseline_text(&files, &layering::parts()));
    println!("--- {} ---\n{}", size::BASELINE, size::baseline_text(&files));
    println!("--- {} ---\n{}", bindings::BASELINE, bindings::baseline_text(&files, &system));
    println!("--- {} ---\n{}", forge::BASELINE, forge::baseline_text(&files));
}
