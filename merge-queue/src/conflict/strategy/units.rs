//! Merging by entry: a file is cut into units (a lockfile entry, a Python function, a workflow
//! job) that each have a key. A unit only one side touched is taken from that side, a unit both
//! touched is handed to `inner`, which merges it further or gives it up. Where the units go in
//! the result is decided here, the same way for every kind of file.
//!
//! The text is the author's, so each step says what it costs in the size of the file: with `n` units
//! and `m` bytes, a split is `O(n log n + m)`, the merge `O((n + copies) log n + m)`, and nothing
//! looks at all the units from inside a loop over the units (a repeated key's copies are found by
//! name in the index of their side, not by a pass over the file). The loops check the time budget.
//! A unit is told from another by its `Key` (name, which time the name came), never by a string built
//! from the two, and a side with more than `MAX_UNITS` units is not merged.
use crate::conflict::guard::tick;
use std::collections::{BTreeMap, BTreeSet};

/// The most units one side of a file may have. A file with more is left to its author as too large:
/// what a merge holds for each unit (its text, an index, a place in a set and in the result) is bounded
/// by this and by `conflict_max_bytes`, whatever the setting says.
pub const MAX_UNITS: usize = 100_000;

/// A part of a file as its splitter cut it: `key` is the name it gave (a package, a function, a job),
/// as it is, and never changed here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub key: String,
    pub text: String,
}

/// Which unit of a file: its name, and which time that name came in the file (0 the first). A pair
/// of its own and not a string made of the two: a name, whatever it ends in, cannot be taken for the
/// second copy of another name (a string `name#2` could, and one of the two was lost).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key<'a> {
    name: &'a str,
    nth: usize,
}

impl Key<'_> {
    /// For a message: the name, and which copy it is from the second on.
    fn said(&self) -> String {
        if self.nth == 0 {
            short(self.name)
        } else {
            format!("{} (copy {})", short(self.name), self.nth + 1)
        }
    }
}

/// A file as the text before its first unit, then its units in order. A name may come more than
/// once; each time is its own unit (`Key`).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Split {
    pub head: String,
    units: Vec<Unit>,
    /// `nth[i]`: which time `units[i].key` has come (0 the first).
    nth: Vec<usize>,
    /// How many times a name came, for the names that came more than once.
    repeats: BTreeMap<String, usize>,
    /// More than `MAX_UNITS` units: none are kept, and merging it is refused.
    too_many: bool,
}

impl Split {
    pub fn new(head: String, units: Vec<Unit>) -> Split {
        if units.len() > MAX_UNITS {
            return Split::too_many();
        }
        // A name that comes again is told apart by how many times it came before. Places shift when a
        // side adds or removes one of the copies, so the copies are never paired by place (see
        // `merge_units`).
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        let mut nth = Vec::with_capacity(units.len());
        for u in &units {
            tick();
            let times = seen.entry(u.key.as_str()).or_insert(0);
            nth.push(*times);
            *times += 1;
        }
        let repeats = seen.into_iter().filter(|(_, n)| *n > 1).map(|(k, n)| (k.to_string(), n)).collect();
        Split { head, units, nth, repeats, too_many: false }
    }

    /// A file known, before it was cut, to have more units than `MAX_UNITS`.
    pub fn too_many() -> Split {
        Split { too_many: true, ..Split::default() }
    }

    fn key(&self, i: usize) -> Key<'_> {
        Key { name: &self.units[i].key, nth: self.nth[i] }
    }

    /// Its units by key: one lookup finds one of them, whatever else the file holds.
    fn index(&self) -> BTreeMap<Key<'_>, &Unit> {
        (0..self.units.len()).map(|i| (self.key(i), &self.units[i])).collect()
    }

    fn sorted(&self) -> bool {
        (1..self.units.len()).all(|i| self.key(i - 1) < self.key(i))
    }
}

/// The texts of one name's copies in a split, in their order, found by key in its index: one lookup
/// for each copy, whatever else the file holds.
fn copies<'a>(split: &'a Split, index: &BTreeMap<Key<'a>, &'a Unit>, name: &'a str) -> Vec<&'a str> {
    (0..split.repeats.get(name).copied().unwrap_or(1)).filter_map(|nth| index.get(&Key { name, nth })).map(|u| u.text.as_str()).collect()
}

/// What three versions of one thing say: ours when theirs is the same or unchanged, theirs when
/// ours is unchanged. None: both changed it, differently.
pub fn three<'a, T: PartialEq + ?Sized>(base: &'a T, ours: &'a T, theirs: &'a T) -> Option<&'a T> {
    if ours == theirs || theirs == base {
        Some(ours)
    } else if ours == base {
        Some(theirs)
    } else {
        None
    }
}

/// Merges a unit both sides changed (base, ours, theirs) or says why it cannot.
pub type Inner<'a> = &'a dyn Fn(&Unit, &Unit, &Unit) -> Result<String, String>;

type Index<'a> = BTreeMap<Key<'a>, &'a Unit>;

/// Which side a repeated name's copies are taken from, as a whole list: the side that changed the
/// list, ours where both did the same. Both sides changing it differently is not pairable.
fn side_of_copies<'a>(sides: [(&'a Split, &Index<'a>); 3], name: &'a str) -> Result<bool, String> {
    tick();
    let [(base, bi), (ours, oi), (theirs, ti)] = sides;
    let (b, o, t) = (copies(base, bi, name), copies(ours, oi, name), copies(theirs, ti, name));
    if o == t || t == b {
        Ok(true)
    } else if o == b {
        Ok(false)
    } else {
        Err(format!("both sides changed the copies of {}", short(name)))
    }
}

/// The head and the texts of the merged units, in order.
pub fn merge_units(base: &Split, ours: &Split, theirs: &Split, inner: Inner) -> Result<(String, Vec<String>), String> {
    if [base, ours, theirs].iter().any(|s| s.too_many) {
        return Err(format!("a side has more than {MAX_UNITS} entries, too many to merge one by one"));
    }
    let head = three(&base.head, &ours.head, &theirs.head).ok_or("both sides changed the start of the file")?.clone();
    let (b, o, t) = (base.index(), ours.index(), theirs.index());
    let keys: BTreeSet<Key> = b.keys().chain(o.keys()).chain(t.keys()).copied().collect();
    // Copies of one name are taken whole from one side: a side that took one out and another side
    // that changed the next would otherwise be paired by place, and the result is neither's.
    let mut side: BTreeMap<Key, bool> = BTreeMap::new();
    let repeated: BTreeSet<&str> = [base, ours, theirs].iter().flat_map(|s| s.repeats.keys().map(String::as_str)).collect();
    for name in repeated {
        let chosen = side_of_copies([(base, &b), (ours, &o), (theirs, &t)], name)?;
        for s in [base, ours, theirs] {
            for nth in 0..s.repeats.get(name).copied().unwrap_or(0) {
                side.insert(Key { name, nth }, chosen);
            }
        }
    }
    let mut result: BTreeMap<Key, String> = BTreeMap::new();
    for k in keys {
        tick();
        let pick = match (side.get(&k), b.get(&k), o.get(&k), t.get(&k)) {
            (Some(true), _, o, _) => o,
            (Some(false), _, _, t) => t,
            (None, _, o, t) if o.map(|u| &u.text) == t.map(|u| &u.text) => o,
            (None, b, o, t) if b.map(|u| &u.text) == o.map(|u| &u.text) => t,
            (None, b, o, t) if b.map(|u| &u.text) == t.map(|u| &u.text) => o,
            (None, Some(b), Some(o), Some(t)) => {
                result.insert(k, inner(b, o, t).map_err(|e| format!("{}: {e}", k.said()))?);
                continue;
            }
            (None, None, ..) => return Err(format!("both sides added {} differently", k.said())),
            _ => return Err(format!("one side deleted {} and the other changed it", k.said())),
        };
        if let Some(u) = pick {
            result.insert(k, u.text.clone());
        }
    }
    let order: Vec<Key> = if ours.sorted() && theirs.sorted() { result.keys().copied().collect() } else { placed(&result.keys().copied().collect(), ours, theirs) };
    Ok((head, order.into_iter().map(|k| result[&k].clone()).collect()))
}

/// Ours order; what only theirs added goes after the unit that came before it in theirs. A list of
/// links (`next`, by key) so that an insertion costs nothing in the length of what is already
/// placed: `O(n log n)` in all.
fn placed<'a>(have: &BTreeSet<Key<'a>>, ours: &'a Split, theirs: &'a Split) -> Vec<Key<'a>> {
    let order: Vec<Key> = (0..ours.units.len()).map(|i| ours.key(i)).filter(|k| have.contains(k)).collect();
    // `next[k]`: the key after `k` (None: the last); `first`: the key at the head.
    let mut next: BTreeMap<Key, Option<Key>> = order.iter().enumerate().map(|(i, k)| (*k, order.get(i + 1).copied())).collect();
    let mut first = order.first().copied();
    // The nearest unit before this one in theirs that is placed: every earlier unit of theirs that
    // the result has is, by the time this one is reached.
    let mut before: Option<Key> = None;
    for i in 0..theirs.units.len() {
        tick();
        let k = theirs.key(i);
        if !have.contains(&k) {
            continue;
        }
        if !next.contains_key(&k) {
            match before {
                Some(p) => {
                    let after = next.get(&p).copied().flatten();
                    next.insert(k, after);
                    next.insert(p, Some(k));
                }
                None => {
                    next.insert(k, first);
                    first = Some(k);
                }
            }
        }
        before = Some(k);
    }
    let mut out = Vec::with_capacity(next.len());
    let mut at = first;
    while let Some(k) = at {
        out.push(k);
        at = next.get(&k).copied().flatten();
    }
    out
}

fn short(key: &str) -> String {
    let k: String = key.chars().take(60).collect();
    crate::conflict::code(k.trim())
}

/// The head and units as text, each unit ending its line.
pub fn join(head: &str, texts: &[String]) -> String {
    let mut out = head.to_string();
    for (i, t) in texts.iter().enumerate() {
        if i > 0 && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(t);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(units: &[(&str, &str)]) -> Split {
        Split::new(String::new(), units.iter().map(|(k, t)| Unit { key: k.to_string(), text: t.to_string() }).collect())
    }

    fn no_inner(_: &Unit, _: &Unit, _: &Unit) -> Result<String, String> {
        Err("both changed it".into())
    }

    fn run(b: &Split, o: &Split, t: &Split) -> Result<String, String> {
        merge_units(b, o, t, &no_inner).map(|(h, v)| join(&h, &v))
    }

    #[test]
    fn what_each_side_added_is_kept_in_sorted_files_by_sorted_place() {
        let base = split(&[("a", "a\n"), ("c", "c\n")]);
        let ours = split(&[("a", "a\n"), ("b", "b\n"), ("c", "c\n")]);
        let theirs = split(&[("a", "a\n"), ("c", "c\n"), ("d", "d\n")]);
        assert_eq!(run(&base, &ours, &theirs).unwrap(), "a\nb\nc\nd\n");
        // Two additions after the same entry stay sorted.
        let (o2, t2) = (split(&[("a", "a\n"), ("a1", "a1\n"), ("c", "c\n")]), split(&[("a", "a\n"), ("a2", "a2\n"), ("c", "c\n")]));
        assert_eq!(run(&base, &o2, &t2).unwrap(), "a\na1\na2\nc\n");
    }

    #[test]
    fn in_a_file_not_in_order_ours_keeps_its_order_and_theirs_goes_after_its_neighbour() {
        let base = split(&[("z", "z\n"), ("m", "m\n")]);
        let ours = split(&[("z", "z\n"), ("x", "x\n"), ("m", "m\n")]);
        let theirs = split(&[("z", "z\n"), ("m", "m\n"), ("n", "n\n")]);
        assert_eq!(run(&base, &ours, &theirs).unwrap(), "z\nx\nm\nn\n");
    }

    #[test]
    fn a_unit_one_side_changed_or_deleted_follows_that_side() {
        let base = split(&[("a", "a1\n"), ("b", "b1\n"), ("c", "c1\n")]);
        let ours = split(&[("a", "a2\n"), ("b", "b1\n"), ("c", "c1\n")]);
        let theirs = split(&[("a", "a1\n"), ("c", "c1\n")]);
        assert_eq!(run(&base, &ours, &theirs).unwrap(), "a2\nc1\n");
    }

    #[test]
    fn both_changing_a_unit_differently_goes_to_inner_and_both_adding_one_differently_fails() {
        let base = split(&[("a", "a1\n")]);
        let (o, t) = (split(&[("a", "a2\n")]), split(&[("a", "a3\n")]));
        assert_eq!(run(&base, &o, &t).unwrap_err(), "`a`: both changed it");
        let pick_ours = |_: &Unit, o: &Unit, _: &Unit| Ok(o.text.clone());
        assert_eq!(merge_units(&base, &o, &t, &pick_ours).unwrap().1, vec!["a2\n"]);
        let (o, t) = (split(&[("a", "a1\n"), ("n", "n1\n")]), split(&[("a", "a1\n"), ("n", "n2\n")]));
        assert_eq!(run(&base, &o, &t).unwrap_err(), "both sides added `n` differently");
        let (o, t) = (split(&[]), split(&[("a", "a3\n")]));
        assert_eq!(run(&base, &o, &t).unwrap_err(), "one side deleted `a` and the other changed it");
    }

    #[test]
    fn the_same_key_twice_in_a_file_is_told_apart_by_how_often_it_came_and_a_name_that_looks_like_its_copy_is_a_third_unit() {
        let s = split(&[("pkg", "1\n"), ("pkg", "2\n"), ("pkg#2", "3\n")]);
        assert_eq!(s.units.iter().map(|u| u.key.as_str()).collect::<Vec<_>>(), ["pkg", "pkg", "pkg#2"], "the name a splitter gave is not changed");
        assert_eq!((0..3).map(|i| (s.key(i).name, s.key(i).nth)).collect::<Vec<_>>(), [("pkg", 0), ("pkg", 1), ("pkg#2", 0)]);
        assert_eq!(s.index().len(), 3, "three units, three keys");
    }

    /// A list of (name, text) as a side.
    fn side(units: &[(&str, &str)]) -> Split {
        split(units)
    }

    #[test]
    fn a_name_that_ends_like_the_copy_of_another_is_not_taken_for_it_and_loses_nothing() {
        // requirements.txt, the reviewer's case: `# a` twice and a real `# a#2`.
        let base = side(&[("# a", "# a\n"), ("# a", "# a\n"), ("# a#2", "# a#2\n"), ("flask", "flask==1\n")]);
        let ours = side(&[("# a", "# a\n"), ("# a", "# a\n"), ("# a#2", "# a#2\n"), ("flask", "flask==2\n")]);
        let theirs = side(&[("# a", "# a\n"), ("# a", "# a\n"), ("# a#2", "# a#2\n"), ("flask", "flask==1\n"), ("numpy", "numpy==1\n")]);
        assert_eq!(run(&base, &ours, &theirs).unwrap(), "# a\n# a\n# a#2\nflask==2\nnumpy==1\n");
        // go.sum, the other: `x v1#2` is a line of its own beside the two copies of `x v1`.
        let base = side(&[("x v1#2", "x v1#2 h1:a\n"), ("x v1", "x v1 h1:b\n"), ("x v1", "x v1 h1:c\n")]);
        let ours = side(&[("x v1#2", "x v1#2 h1:a\n"), ("x v1", "x v1 h1:b\n"), ("x v1", "x v1 h1:c\n"), ("y", "y h1:d\n")]);
        let theirs = side(&[("x v1#2", "x v1#2 h1:a\n"), ("x v1", "x v1 h1:b\n"), ("x v1", "x v1 h1:c\n"), ("z", "z h1:e\n")]);
        let mut got: Vec<String> = run(&base, &ours, &theirs).unwrap().lines().map(str::to_string).collect();
        got.sort();
        assert_eq!(got, ["x v1 h1:b", "x v1 h1:c", "x v1#2 h1:a", "y h1:d", "z h1:e"]);
    }

    /// The three-way rule written out plainly, with no index and no clever order: for each name, what
    /// the texts of its copies become (the lists of a name that came more than once are taken whole from
    /// the side that changed them; one that came once or not at all goes by the rule of one thing).
    fn reference(base: &[(&str, &str)], ours: &[(&str, &str)], theirs: &[(&str, &str)]) -> Result<Vec<String>, ()> {
        let names: BTreeSet<&str> = base.iter().chain(ours).chain(theirs).map(|(n, _)| *n).collect();
        let mut out = Vec::new();
        for name in names {
            let list = |s: &[(&str, &str)]| -> Vec<String> { s.iter().filter(|(n, _)| *n == name).map(|(_, t)| t.to_string()).collect() };
            let (b, o, t) = (list(base), list(ours), list(theirs));
            if b.len() > 1 || o.len() > 1 || t.len() > 1 {
                let chosen = if o == t || t == b {
                    o
                } else if o == b {
                    t
                } else {
                    return Err(());
                };
                out.extend(chosen);
                continue;
            }
            let (b, o, t) = (b.first(), o.first(), t.first());
            if o == t || t == b {
                out.extend(o.cloned());
            } else if o == b {
                out.extend(t.cloned());
            } else if let (Some(_), Some(o), Some(t)) = (b, o, t) {
                out.push(format!("<{o}|{t}>"));
            } else {
                return Err(());
            }
        }
        Ok(out)
    }

    fn joined_inner(_: &Unit, o: &Unit, t: &Unit) -> Result<String, String> {
        Ok(format!("<{}|{}>", o.text, t.text))
    }

    /// xorshift: the same cases on every run.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    // Names that end like the copy of another (`#2`, `#3`, a space before it, a control character),
    // names that are the first copy's name plus a suffix, and names that repeat.
    const NAMES: [&str; 12] = ["a", "a#2", "a#3", "a#2#2", "k", "k#2", "k #2", "k\u{1}#2", "k#2 ", "b", "z", "z#10"];
    const VALUES: [&str; 3] = ["1", "2", "3"];

    fn unit_of(name: &str, value: &str) -> (String, String) {
        (name.to_string(), format!("{name}={value}\n"))
    }

    /// A side made from `from` by keeping, changing or dropping each unit and adding a few.
    fn edited(rng: &mut Rng, from: &[(String, String)]) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (n, t) in from {
            match rng.below(6) {
                0 => {}
                1 => out.push(unit_of(n, VALUES[rng.below(3)])),
                _ => out.push((n.clone(), t.clone())),
            }
        }
        for _ in 0..rng.below(3) {
            let at = rng.below(out.len() + 1);
            out.insert(at, unit_of(NAMES[rng.below(NAMES.len())], VALUES[rng.below(3)]));
        }
        out
    }

    fn as_pairs(v: &[(String, String)]) -> Vec<(&str, &str)> {
        v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect()
    }

    #[test]
    fn whatever_the_names_end_in_the_merged_units_are_what_the_three_way_rule_demands() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut oks, mut errs, mut repeated) = (0, 0, 0);
        for case in 0..30_000 {
            let base: Vec<(String, String)> = (0..rng.below(7)).map(|_| unit_of(NAMES[rng.below(NAMES.len())], VALUES[rng.below(3)])).collect();
            let (ours, theirs) = if case % 10 == 0 {
                // Unrelated sides, to meet the refusals too.
                let any = |rng: &mut Rng| -> Vec<(String, String)> { (0..rng.below(7)).map(|_| unit_of(NAMES[rng.below(NAMES.len())], VALUES[rng.below(3)])).collect() };
                (any(&mut rng), any(&mut rng))
            } else {
                (edited(&mut rng, &base), edited(&mut rng, &base))
            };
            let (bp, op, tp) = (as_pairs(&base), as_pairs(&ours), as_pairs(&theirs));
            let (b, o, t) = (side(&bp), side(&op), side(&tp));
            let got = merge_units(&b, &o, &t, &joined_inner);
            let want = reference(&bp, &op, &tp);
            let label = format!("case {case}: base {bp:?} ours {op:?} theirs {tp:?}");
            match (got, want) {
                (Ok((_, texts)), Ok(mut want)) => {
                    oks += 1;
                    repeated += usize::from(!b.repeats.is_empty() || !o.repeats.is_empty() || !t.repeats.is_empty());
                    let mut texts = texts;
                    texts.sort();
                    want.sort();
                    assert_eq!(texts, want, "{label}");
                    // What the rule demands, said as bounds that need no reference: nothing is added
                    // twice (each text is as often in the result as in the side that has it most) and
                    // nothing both sides kept is lost (as often as in the side that has it least).
                    let count = |side: &[(&str, &str)], text: &str| side.iter().filter(|(_, t)| *t == text).count();
                    for text in texts.iter().filter(|x| !x.starts_with('<')) {
                        let n = texts.iter().filter(|x| *x == text).count();
                        assert!(n <= count(&op, text).max(count(&tp, text)), "{text:?} twice: {label}");
                    }
                    for (_, text) in &bp {
                        let (cb, co, ct) = (count(&bp, text), count(&op, text), count(&tp, text));
                        let n = texts.iter().filter(|x| *x == text).count();
                        assert!(n >= cb.min(co).min(ct), "{text:?} lost: {label}");
                    }
                }
                (Err(_), Err(())) => errs += 1,
                (got, want) => panic!("{label}: got {got:?}, the rule says {want:?}"),
            }
        }
        assert!(oks > 5_000 && errs > 500 && repeated > 3_000, "the cases cover ok {oks}, refused {errs}, with repeated names {repeated}");
    }

    #[test]
    fn a_side_with_more_units_than_the_cap_is_not_merged_and_one_at_the_cap_is() {
        let many = |n: usize| split(&(0..n).map(|i| (format!("k{i:06}"), format!("k{i:06}\n"))).collect::<Vec<_>>().iter().map(|(a, b)| (a.as_str(), b.as_str())).collect::<Vec<_>>());
        let at_cap = many(MAX_UNITS);
        assert!(!at_cap.too_many);
        assert_eq!(merge_units(&at_cap, &at_cap, &at_cap, &no_inner).unwrap().1.len(), MAX_UNITS);
        let over = many(MAX_UNITS + 1);
        assert!(over.too_many && over.units.is_empty(), "nothing is kept of a side that is too large");
        let e = merge_units(&at_cap, &over, &at_cap, &no_inner).unwrap_err();
        assert!(e.contains("more than 100000 entries"), "{e}");
        assert!(Split::too_many().too_many);
    }

    #[test]
    fn the_same_edit_of_the_start_and_an_edit_only_ours_made_both_land() {
        let mut base = split(&[("a", "a\n")]);
        base.head = "old\n".to_string();
        let mut edited = split(&[("a", "a\n")]);
        edited.head = "new\n".to_string();
        assert_eq!(run(&base, &edited, &edited).unwrap(), "new\na\n");
        assert_eq!(run(&base, &edited, &base).unwrap(), "new\na\n");
    }

    #[test]
    fn when_only_one_side_is_sorted_the_order_is_not_reordered_by_key() {
        let base = split(&[("b", "b\n")]);
        let ours = split(&[("b", "b\n"), ("a", "a\n")]);
        let theirs = split(&[("a", "a\n"), ("b", "b\n")]);
        assert_eq!(run(&base, &ours, &theirs).unwrap(), "b\na\n");
    }

    #[test]
    fn a_unit_without_a_last_line_ending_gets_one_before_the_next() {
        assert_eq!(join("", &["a".to_string(), "b".to_string()]), "a\nb");
    }
}
