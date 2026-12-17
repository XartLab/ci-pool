//! A three-way merge of lists (lines of a file, blocks of a Markdown file), the way git does it:
//! the changes each side made to the common ancestor are laid side by side; changes that touch
//! each other conflict unless they are the same change.
use super::diff::{hunks, Hunk};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block<T> {
    Clean(Vec<T>),
    /// Both sides changed this part of the ancestor, differently.
    Conflict { base: Vec<T>, ours: Vec<T>, theirs: Vec<T> },
}

fn side_text<T: Clone>(base: &[T], side: &[T], hunks: &[&Hunk], from: usize, to: usize) -> Vec<T> {
    let (mut out, mut at) = (Vec::new(), from);
    for h in hunks {
        out.extend_from_slice(&base[at..h.a.start]);
        out.extend_from_slice(&side[h.b.clone()]);
        at = h.a.end;
    }
    out.extend_from_slice(&base[at..to]);
    out
}

/// The merge as clean stretches and conflicts. Changes that touch (even at one point) are one
/// region; a region only one side changed, or both changed the same way, is clean. A conflict
/// gives back the lines both sides share at its ends to the clean stretches around it.
pub fn merge3<T: Clone + PartialEq>(base: &[T], ours: &[T], theirs: &[T]) -> Vec<Block<T>> {
    merge3_with(base, ours, theirs, true)
}

/// `adjacent`: changes that touch conflict, as git's line merge has it. Without it only changes
/// that share a part of the ancestor do (and insertions at the same place), which is what blocks
/// of a document want: a paragraph edited next to another paragraph is nobody's conflict.
pub fn merge3_with<T: Clone + PartialEq>(base: &[T], ours: &[T], theirs: &[T], adjacent: bool) -> Vec<Block<T>> {
    let (ho, ht) = (hunks(base, ours), hunks(base, theirs));
    let mut all: Vec<(bool, &Hunk)> = ho.iter().map(|h| (true, h)).chain(ht.iter().map(|h| (false, h))).collect();
    all.sort_by_key(|(_, h)| (h.a.start, h.a.end));
    let mut out: Vec<Block<T>> = Vec::new();
    let push_clean = |out: &mut Vec<Block<T>>, lines: &[T]| {
        if lines.is_empty() {
            return;
        }
        match out.last_mut() {
            Some(Block::Clean(c)) => c.extend_from_slice(lines),
            _ => out.push(Block::Clean(lines.to_vec())),
        }
    };
    let (mut i, mut pos) = (0, 0);
    while i < all.len() {
        crate::conflict::guard::tick();
        let (start, mut end, mut j) = (all[i].1.a.start, all[i].1.a.end, i + 1);
        while j < all.len() && (if adjacent { all[j].1.a.start <= end } else { all[j].1.a.start < end || (all[j].1.a.start == end && all[j].1.a.is_empty() && start == end) }) {
            end = end.max(all[j].1.a.end);
            j += 1;
        }
        push_clean(&mut out, &base[pos..start]);
        let mine: Vec<&Hunk> = all[i..j].iter().filter(|(o, _)| *o).map(|(_, h)| *h).collect();
        let yours: Vec<&Hunk> = all[i..j].iter().filter(|(o, _)| !*o).map(|(_, h)| *h).collect();
        let o = side_text(base, ours, &mine, start, end);
        let t = side_text(base, theirs, &yours, start, end);
        if mine.is_empty() || yours.is_empty() || o == t {
            push_clean(&mut out, if yours.is_empty() { &o } else { &t });
        } else {
            let pre = o.iter().zip(&t).take_while(|(x, y)| x == y).count();
            let post = o[pre..].iter().rev().zip(t[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
            push_clean(&mut out, &o[..pre]);
            out.push(Block::Conflict { base: base[start..end].to_vec(), ours: o[pre..o.len() - post].to_vec(), theirs: t[pre..t.len() - post].to_vec() });
            push_clean(&mut out, &o[o.len() - post..]);
        }
        pos = end;
        i = j;
    }
    push_clean(&mut out, &base[pos..]);
    out
}

/// A text as its lines, each with its line ending.
pub fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// How a conflict is settled when the merge goes on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// It is left: the merge gives up.
    Strict,
    /// Both versions stay, ours first.
    Union,
}

/// Merge three texts by line. Err(n): n regions both sides changed, and `Strict` was asked.
pub fn merge_text(base: &str, ours: &str, theirs: &str, mode: Mode) -> Result<String, usize> {
    if ours == theirs || base == theirs {
        return Ok(ours.to_string());
    }
    if base == ours {
        return Ok(theirs.to_string());
    }
    let blocks = merge3(&lines(base), &lines(ours), &lines(theirs));
    let left = blocks.iter().filter(|b| matches!(b, Block::Conflict { .. })).count();
    if left > 0 && mode == Mode::Strict {
        return Err(left);
    }
    let mut out = String::new();
    for b in blocks {
        match b {
            Block::Clean(c) => c.iter().for_each(|l| out.push_str(l)),
            Block::Conflict { ours, theirs, .. } => {
                ours.iter().for_each(|l| out.push_str(l));
                // A side whose last line has no line ending would run into the next one.
                if !out.is_empty() && !out.ends_with('\n') && !theirs.is_empty() {
                    out.push('\n');
                }
                theirs.iter().for_each(|l| out.push_str(l));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(base: &str, ours: &str, theirs: &str, mode: Mode) -> Result<String, usize> {
        merge_text(base, ours, theirs, mode)
    }

    #[test]
    fn changes_in_different_places_both_land() {
        let base = "a\nb\nc\nd\ne\n";
        assert_eq!(m(base, "A\nb\nc\nd\ne\n", "a\nb\nc\nd\nE\n", Mode::Strict).unwrap(), "A\nb\nc\nd\nE\n");
        assert_eq!(m(base, "a\nb\nc\nd\ne\n", "a\nb\nX\nd\ne\n", Mode::Strict).unwrap(), "a\nb\nX\nd\ne\n");
    }

    #[test]
    fn the_same_change_on_both_sides_is_not_a_conflict() {
        let base = "a\nb\nc\n";
        assert_eq!(m(base, "a\nX\nc\n", "a\nX\nc\n", Mode::Strict).unwrap(), "a\nX\nc\n");
        assert_eq!(m(base, "a\nb\nc\nnew\n", "a\nb\nc\nnew\n", Mode::Strict).unwrap(), "a\nb\nc\nnew\n");
    }

    #[test]
    fn two_changes_to_the_same_line_conflict_and_so_do_changes_that_touch() {
        let base = "a\nb\nc\n";
        assert_eq!(m(base, "a\nX\nc\n", "a\nY\nc\n", Mode::Strict), Err(1));
        // Adjacent lines: git's line merge reports these as one conflict too.
        assert_eq!(m(base, "A\nb\nc\n", "a\nB\nc\n", Mode::Strict), Err(1));
        // Both add a line at the same place.
        assert_eq!(m(base, "a\nb\nc\nx\n", "a\nb\nc\ny\n", Mode::Strict), Err(1));
    }

    #[test]
    fn a_line_one_side_deleted_and_the_other_changed_conflicts() {
        assert_eq!(m("a\nb\nc\n", "a\nc\n", "a\nB\nc\n", Mode::Strict), Err(1));
    }

    #[test]
    fn union_keeps_both_versions_ours_first() {
        let base = "# log\n\n- one\n";
        assert_eq!(m(base, "# log\n\n- one\n- ours\n", "# log\n\n- one\n- theirs\n", Mode::Union).unwrap(), "# log\n\n- one\n- ours\n- theirs\n");
        // Both edited the same line: both versions land.
        assert_eq!(m("a\nb\nc\n", "a\nX\nc\n", "a\nY\nc\n", Mode::Union).unwrap(), "a\nX\nY\nc\n");
        // Adjacent edits: the old text of the neighbour comes back beside the new.
        assert_eq!(m("a\nb\nc\n", "A\nb\nc\n", "a\nB\nc\n", Mode::Union).unwrap(), "A\nb\na\nB\nc\n");
    }

    #[test]
    fn a_conflict_gives_back_the_lines_both_sides_still_share() {
        let blocks = merge3(&["a", "b", "c"], &["a", "X", "m", "c"], &["a", "Y", "m", "c"]);
        assert_eq!(blocks, vec![Block::Clean(vec!["a"]), Block::Conflict { base: vec!["b"], ours: vec!["X"], theirs: vec!["Y"] }, Block::Clean(vec!["m", "c"])]);
    }

    #[test]
    fn a_last_line_without_a_line_ending_does_not_run_into_the_next_one() {
        assert_eq!(m("a\n", "a\nx", "a\ny", Mode::Union).unwrap(), "a\nx\ny");
    }

    #[test]
    fn blocks_that_touch_are_apart_when_asked_and_insertions_at_one_place_are_still_one_region() {
        let base = ["p1", "p2", "p3"];
        let blocks = merge3_with(&base, &["P1", "p2", "p3"], &["p1", "P2", "p3"], false);
        assert_eq!(blocks, vec![Block::Clean(vec!["P1", "P2", "p3"])]);
        let blocks = merge3_with(&base, &["p1", "p2", "p3", "x"], &["p1", "p2", "p3", "y"], false);
        assert_eq!(blocks, vec![Block::Clean(vec!["p1", "p2", "p3"]), Block::Conflict { base: vec![], ours: vec!["x"], theirs: vec!["y"] }]);
        let same = merge3_with(&base, &["p1", "x", "p2", "p3"], &["p1", "x", "p2", "p3"], false);
        assert_eq!(same, vec![Block::Clean(vec!["p1", "x", "p2", "p3"])]);
    }

    #[test]
    fn what_one_side_left_alone_is_the_other_sides_text() {
        assert_eq!(m("a\n", "a\n", "b\n", Mode::Strict).unwrap(), "b\n");
        assert_eq!(m("a\n", "b\n", "a\n", Mode::Strict).unwrap(), "b\n");
    }
}
