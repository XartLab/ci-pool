//! The difference between two lists of lines (Myers' shortest edit script), as the hunks of the
//! first list that the second replaced. No GitHub, no files.
use std::ops::Range;

/// Edits beyond this many make the whole middle of the two lists one hunk: the memory of the
/// search grows with the square of it. Time: `O((n + m) * edits)` at most, with `edits <= MAX_EDITS`,
/// and the budget is checked in every round.
const MAX_EDITS: usize = 1500;

/// Lines `a` of the old list became lines `b` of the new one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub a: Range<usize>,
    pub b: Range<usize>,
}

/// The hunks that turn `old` into `new`, in order, none touching the next.
pub fn hunks<T: PartialEq>(old: &[T], new: &[T]) -> Vec<Hunk> {
    let pre = old.iter().zip(new).take_while(|(x, y)| x == y).count();
    let post = old[pre..].iter().rev().zip(new[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (a, b) = (&old[pre..old.len() - post], &new[pre..new.len() - post]);
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    let whole = || vec![Hunk { a: pre..pre + a.len(), b: pre..pre + b.len() }];
    if a.is_empty() || b.is_empty() {
        return whole();
    }
    match script(a, b) {
        Some(ops) => collect(&ops, pre),
        None => whole(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Keep,
    Drop,
    Add,
}

/// Myers' algorithm: the edit script from `a` to `b`, or None when it needs more than MAX_EDITS edits.
fn script<T: PartialEq>(a: &[T], b: &[T]) -> Option<Vec<Op>> {
    let (n, m) = (a.len() as isize, b.len() as isize);
    let max = ((n + m) as usize).min(MAX_EDITS) as isize;
    let off = max + 1;
    let mut v = vec![0isize; (2 * max + 3) as usize];
    // trace[d] holds v as it was before round d, for the diagonals round d reads.
    let mut trace: Vec<Vec<isize>> = Vec::new();
    for d in 0..=max {
        crate::conflict::guard::tick();
        trace.push(v[(off - d - 1).max(0) as usize..=(off + d + 1) as usize].to_vec());
        let mut k = -d;
        while k <= d {
            // A diagonal can run along all of both lists: the budget is looked at in each.
            crate::conflict::guard::tick();
            let at = |k: isize| (off + k) as usize;
            let mut x = if k == -d || (k != d && v[at(k - 1)] < v[at(k + 1)]) { v[at(k + 1)] } else { v[at(k - 1)] + 1 };
            let mut y = x - k;
            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }
            v[at(k)] = x;
            if x >= n && y >= m {
                return Some(walk_back(&trace, d, n, m, off));
            }
            k += 2;
        }
    }
    None
}

fn walk_back(trace: &[Vec<isize>], last: isize, n: isize, m: isize, off: isize) -> Vec<Op> {
    let (mut x, mut y) = (n, m);
    let mut ops: Vec<Op> = Vec::new();
    for d in (1..=last).rev() {
        let base = off - d - 1;
        let seen = |k: isize| trace[d as usize][(off + k - base) as usize];
        let k = x - y;
        let prev_k = if k == -d || (k != d && seen(k - 1) < seen(k + 1)) { k + 1 } else { k - 1 };
        let (px, py) = (seen(prev_k), seen(prev_k) - prev_k);
        let added = prev_k == k + 1;
        // The diagonal run after the edit, then the edit itself.
        let (ex, ey) = if added { (px, py + 1) } else { (px + 1, py) };
        while x > ex && y > ey {
            ops.push(Op::Keep);
            x -= 1;
            y -= 1;
        }
        ops.push(if added { Op::Add } else { Op::Drop });
        (x, y) = (px, py);
    }
    while x > 0 && y > 0 {
        ops.push(Op::Keep);
        x -= 1;
        y -= 1;
    }
    ops.reverse();
    ops
}

fn collect(ops: &[Op], at: usize) -> Vec<Hunk> {
    let (mut i, mut j) = (at, at);
    let mut out: Vec<Hunk> = Vec::new();
    let mut open: Option<(usize, usize)> = None;
    for op in ops {
        match op {
            Op::Keep => {
                if let Some((si, sj)) = open.take() {
                    out.push(Hunk { a: si..i, b: sj..j });
                }
                i += 1;
                j += 1;
            }
            Op::Drop => {
                open.get_or_insert((i, j));
                i += 1;
            }
            Op::Add => {
                open.get_or_insert((i, j));
                j += 1;
            }
        }
    }
    if let Some((si, sj)) = open {
        out.push(Hunk { a: si..i, b: sj..j });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(old: &[char], new: &[char], hs: &[Hunk]) -> Vec<char> {
        let (mut out, mut at) = (Vec::new(), 0);
        for h in hs {
            out.extend_from_slice(&old[at..h.a.start]);
            out.extend_from_slice(&new[h.b.clone()]);
            at = h.a.end;
        }
        out.extend_from_slice(&old[at..]);
        out
    }

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn the_hunks_turn_the_old_list_into_the_new_one() {
        for (o, n) in [("", ""), ("abc", "abc"), ("", "xy"), ("xy", ""), ("abcdef", "abXdeYf"), ("abcabba", "cbabac"), ("aaaa", "aa"), ("abc", "cba"), ("kitten", "sitting")] {
            let (old, new) = (chars(o), chars(n));
            let hs = hunks(&old, &new);
            assert_eq!(apply(&old, &new, &hs), new, "{o} -> {n}: {hs:?}");
        }
    }

    #[test]
    fn a_few_thousand_random_pairs_of_short_lists_are_all_turned_into_each_other() {
        let mut seed: u64 = 0x2545F4914F6CDD1D;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..3000 {
            let make = |next: &mut dyn FnMut(u64) -> u64| (0..next(14)).map(|_| (b'a' + next(4) as u8) as char).collect::<Vec<char>>();
            let (old, new) = (make(&mut next), make(&mut next));
            let hs = hunks(&old, &new);
            assert_eq!(apply(&old, &new, &hs), new, "{old:?} -> {new:?}: {hs:?}");
            assert!(hs.windows(2).all(|w| w[0].a.end < w[1].a.start), "hunks touch: {hs:?}");
        }
    }

    #[test]
    fn a_change_in_the_middle_is_one_small_hunk_and_unchanged_ends_are_left_out() {
        let hs = hunks(&chars("abcdef"), &chars("abXYef"));
        assert_eq!(hs, vec![Hunk { a: 2..4, b: 2..4 }]);
        let hs = hunks(&chars("abcdefgh"), &chars("aXcdeYgh"));
        assert_eq!(hs, vec![Hunk { a: 1..2, b: 1..2 }, Hunk { a: 5..6, b: 5..6 }]);
    }

    #[test]
    fn an_insertion_and_a_deletion_are_hunks_of_one_side() {
        assert_eq!(hunks(&chars("abc"), &chars("abXc")), vec![Hunk { a: 2..2, b: 2..3 }]);
        assert_eq!(hunks(&chars("abXc"), &chars("abc")), vec![Hunk { a: 2..3, b: 2..2 }]);
    }

    #[test]
    fn two_lists_with_too_many_edits_become_one_hunk_instead_of_a_search() {
        let old: Vec<u32> = (0..4000).map(|i| i * 2).collect();
        let new: Vec<u32> = (0..4000).map(|i| i * 2 + 1).collect();
        assert_eq!(hunks(&old, &new), vec![Hunk { a: 0..4000, b: 0..4000 }]);
    }
}
