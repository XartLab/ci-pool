//! One request per step. An incomplete traversal is never a finished list.
use serde_json::Value;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) enum Step<T> {
    Done(T),
    Page { key: Option<u64>, done: Option<T> },
}

impl<T> Step<T> {
    pub(super) fn more(items: &[Value]) -> Self {
        Self::page(items, None)
    }

    /// Keep only a fingerprint of the ordered identities, independent of the cursor,
    /// page number and mutable fields such as the status of a run.
    pub(super) fn page(items: &[Value], done: Option<T>) -> Self {
        Self::window(items, done, None)
    }

    /// Search windows overlap at the second where the previous window ended.
    pub(super) fn window(items: &[Value], done: Option<T>, start: Option<&str>) -> Self {
        let mut hash = DefaultHasher::new();
        start.hash(&mut hash);
        for item in items {
            let identity = ["id", "number", "ref", "filename", "sha"].iter().find_map(|key| item.get(*key));
            identity.unwrap_or(item).hash(&mut hash);
        }
        Self::Page { key: (!items.is_empty()).then(|| hash.finish()), done }
    }
}

pub(super) enum Cut {
    Empty,
    Repeat(u32, u32),
    Ceiling,
}

impl Cut {
    pub(super) fn why(self, what: &str, ceiling: impl FnOnce() -> String) -> String {
        match self {
            Self::Empty => format!("{what}: GitHub returned an empty page but promised more"),
            Self::Repeat(n, first) => format!("{what}: page {n} repeats page {first}: GitHub sent the same page twice"),
            Self::Ceiling => ceiling(),
        }
    }
}

pub(super) fn walk<T, E>(limit: u32, mut fetch: impl FnMut(u32) -> Result<Step<T>, E>, cut: impl FnOnce(Cut) -> E) -> Result<T, E> {
    let mut seen = HashMap::new();
    for n in 1..=limit {
        match fetch(n)? {
            Step::Done(value) => return Ok(value),
            Step::Page { key: None, done } => return done.ok_or_else(|| cut(Cut::Empty)),
            Step::Page { key: Some(key), done } => {
                if let Some(first) = seen.insert(key, n) {
                    return Err(cut(Cut::Repeat(n, first)));
                }
                if let Some(value) = done {
                    return Ok(value);
                }
            }
        }
    }
    Err(cut(Cut::Ceiling))
}
