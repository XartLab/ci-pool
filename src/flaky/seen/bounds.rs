use super::*;

#[test]
fn doctor_names_an_oversized_table_before_the_supervisor_moves_it() {
    let dir = std::env::temp_dir().join(format!("cipool-seenoversize-{}-{}", std::process::id(), crate::util::now_ms()));
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.to_str().unwrap();
    let file = file_name("o/r");
    crate::util::write_atomic(dir.join(&file), &vec![0; FILE_MAX + 1]).unwrap();
    let said = crate::flaky::doctor(d, &crate::config::Tests::default(), 100);
    let bad = Ledger::load_checked(d).unwrap().seen_bad();
    assert!(dir.join(&file).exists());
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(said.iter().any(|(level, line, _)| level == "WARN" && line.contains(&file)), "{said:?}");
    assert!(bad.iter().any(|(name, e)| name == &file && !e.why.is_empty()));
}

#[test]
fn a_full_file_reads_and_the_first_extra_branch_cannot_make_lost_tests_new() {
    let cap = crate::config::SEEN_PER_REPO_MAX;
    let repo = "r".repeat(u16::MAX as usize);
    let mut t = Table::default();
    for i in 0..14 {
        t.note("w", &format!("{i:065535}"), "j", "a", &[(0, false)], 100, cap);
    }
    let remaining = FILE_MAX - t.encode(&repo).len() - (cap - t.entries()) * ENTRY_BYTES;
    // Three length fields, a count, workflow and job. This job's state is already in the file.
    let branch = "z".repeat(remaining - 12);
    let items: Vec<_> = (0..(cap - t.entries()) as u32).map(|h| (h, false)).collect();
    t.note("w", &branch, "j", "a", &items, 101, cap);
    let bytes = t.encode(&repo);
    assert_eq!(bytes.len(), FILE_MAX);
    let (_, mut back) = Table::decode(&bytes).unwrap();
    assert!(back.complete("w", "j"));
    assert_eq!(back.entries(), cap);
    back.note("w", "extra", "j", "b", &[(u32::MAX, false)], 102, cap);
    let (_, reloaded) = Table::decode(&back.encode(&repo)).unwrap();
    assert_eq!(reloaded.known("w", "j", None, u32::MAX), Known::Unknown);
    assert_eq!(reloaded.entries(), cap);
    assert_eq!(reloaded.refused(), (1, 102));
}

#[test]
fn ten_thousand_jobs_under_the_entry_cap_still_write_a_readable_table() {
    let mut l = Ledger::default();
    let t = l.seen.entry("o/r".into()).or_default();
    for i in 0..10_000 {
        let items: Vec<_> = (i * 99..(i + 1) * 99).map(|h| (h, false)).collect();
        t.note("ci.yml", "main", &format!("{i:064}"), "a", &items, 100, crate::config::SEEN_PER_REPO_MAX);
    }
    let bytes = t.encode("o/r");
    assert!(bytes.len() <= FILE_MAX, "wrote {} bytes, reader allows {FILE_MAX}", bytes.len());
    let (_, back) = Table::decode(&bytes).unwrap();
    assert_eq!(back.known("ci.yml", &format!("{:064}", 0), None, 0), Known::Yes);
    assert_eq!(back.known("ci.yml", &format!("{:064}", 9999), None, 989_999), Known::Unknown);
    assert_eq!(back.entries() + back.refused().0 as usize, 990_000);
    assert_eq!(l.seen_full().len(), 1);
}

#[test]
fn empty_jobs_and_a_name_longer_than_the_wire_format_do_not_break_the_next_read() {
    let mut t = Table::default();
    let name = "a".repeat(u16::MAX as usize);
    t.note("ci.yml", "main", &name, "a", &[], 100, SEEN_PER_REPO);
    assert!(Table::decode(&t.encode("o/r")).unwrap().1.complete("ci.yml", &name));
    let invalid = format!("{}é", &name[1..]);
    t.note("ci.yml", "main", &invalid, "b", &[(42, false)], 101, SEEN_PER_REPO);
    let (_, back) = Table::decode(&t.encode("o/r")).unwrap();
    assert_eq!(back.known("ci.yml", &invalid, None, 42), Known::Unknown);
    assert_eq!(back.refused(), (1, 101));
    for i in 0..300 {
        t.note("ci.yml", "main", &format!("{i:065535}"), "c", &[], 102, SEEN_PER_REPO);
    }
    let bytes = t.encode("o/r");
    assert!(bytes.len() <= FILE_MAX);
    assert!(!Table::decode(&bytes).unwrap().1.complete("ci.yml", &format!("{:065535}", 299)));
}

#[test]
fn migration_keeps_representable_names_and_reports_the_ones_that_do_not_fit() {
    let mut l = Ledger::default();
    let branch = "b".repeat(u16::MAX as usize + 1);
    for (branch, hash) in [("main", 1), (branch.as_str(), 2)] {
        l.legacy_seen.insert(format!("o/r\tci.yml\t{hash:08x}\t{branch}\ttest"), Legacy { last: 100, runs: 1, ..Legacy::default() });
    }
    l.adopt_seen(BTreeMap::new());
    let (_, back) = Table::decode(&l.seen["o/r"].encode("o/r")).unwrap();
    assert_eq!(back.known("ci.yml", "test", None, 1), Known::Yes);
    assert_eq!(back.known("ci.yml", "test", None, 2), Known::Unknown);
    assert_eq!(back.refused(), (1, 100));
}
