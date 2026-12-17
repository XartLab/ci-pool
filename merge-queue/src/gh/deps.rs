//! What a pull request names with `Depends-On:` and what GitHub says about each.
use super::*;

/// The most descriptions kept of pull requests outside the labelled listing.
pub(crate) const BODIES_MAX: usize = 5_000;

impl Reader {
    /// What each of these pull requests names with `Depends-On:` in its description, and what
    /// GitHub says about each: one read per distinct dependency (a changed-nothing answer is
    /// free of rate limit). A dependency that cannot be read is reported as that, never as done.
    pub fn depends(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Vec<(Dep, Found)>>, String> {
        let here = self.names.repo.clone();
        let mut asked: HashMap<Dep, Found> = HashMap::new();
        let mut out = BTreeMap::new();
        for p in prs {
            // A description that is not held is read (inside the pass's request budget); if it cannot
            // be, the pull request is held as not judged yet, never judged on an empty description.
            if !self.body_held(p.number) && !self.read_body(p.number) {
                out.insert(p.number, vec![(Dep { repo: None, number: p.number }, Found::NotRead)]);
                continue;
            }
            let deps = depends::parse(self.body_of(p.number), &here);
            if deps.is_empty() {
                continue;
            }
            let mut list = Vec::new();
            for d in deps {
                // Named itself or past the limit: held without asking, whatever GitHub would say.
                let found = if (d.repo.is_none() && d.number == p.number) || list.len() >= depends::MAX_DEPS {
                    Found::Open
                } else if let Some(f) = asked.get(&d) {
                    f.clone()
                } else {
                    let f = self.dependency(&d)?;
                    asked.insert(d.clone(), f.clone());
                    f
                };
                list.push((d, found));
            }
            out.insert(p.number, list);
        }
        Ok(out)
    }

    /// Read one pull request's description under the look budget and keep it; whether it is held now.
    fn read_body(&mut self, number: u64) -> bool {
        let mut opens = std::mem::take(&mut self.opens);
        let r = self.read_gated(&mut opens, number);
        if let Some(Ok(Some((o, body)))) = r {
            opens.insert(o.clone());
            self.opens = opens;
            self.keep_body(number, &o.updated_at, body);
            return true;
        }
        self.opens = opens;
        false
    }

    /// GitHub refusing the read (a 4xx: not there, no access) is an answer and holds the pull
    /// request. No answer or a 5xx is not: the step fails and is tried again, so a blip does not
    /// take a pull request out of a batch under test.
    fn dependency(&mut self, d: &Dep) -> Result<Found, String> {
        let repo = d.repo.clone().unwrap_or_else(|| self.names.repo.clone());
        match self.get(&Path::repo(&repo).then("/issues").num(d.number)) {
            Ok(v) => Ok(found_from(&v)),
            Err(e) => match failure_of(&e) {
                status if status.starts_with('4') => Ok(Found::Unreadable(status)),
                _ => Err(format!("Depends-On {}: {e}", d.label())),
            },
        }
    }

    /// Remember the description of a pull request read at `updated`, replacing an older one. Past
    /// `BODIES_MAX` the ones kept in the oldest passes go first; what this pass kept never goes (a
    /// pass that reads more than the bound holds them all until the next pass starts).
    pub(super) fn keep_body(&mut self, number: u64, updated: &str, body: String) {
        self.bodies.insert(number, (updated.to_string(), body, self.body_pass));
        if self.bodies.len() > BODIES_MAX {
            let mut older: Vec<(u64, u64)> = self.bodies.iter().filter(|(_, v)| v.2 < self.body_pass).map(|(n, v)| (v.2, *n)).collect();
            older.sort_unstable();
            for (_, n) in older.into_iter().take(self.bodies.len() - BODIES_MAX) {
                self.bodies.remove(&n);
            }
        }
    }

    /// At the start of a pass: count it, and drop the descriptions of pull requests nothing looks at
    /// any more.
    pub(super) fn prune_bodies(&mut self) {
        self.body_pass += 1;
        let opens = &self.opens;
        self.bodies.retain(|n, _| opens.updated_of(*n).is_some());
    }

    /// Whether the description of this pull request is held as of its last read (a listed one, or one
    /// kept at the `updated_at` the reader knows).
    pub(super) fn body_held(&self, number: u64) -> bool {
        self.listed(number).is_some() || !self.stack.body_of(number).is_empty() || self.bodies.get(&number).is_some_and(|(at, _, _)| self.opens.updated_of(number) == Some(at.as_str()))
    }

    /// The description of a pull request the last read listed (what `Depends-On:` is read from): a
    /// labelled one's from the listing (the pass's, or a `fresh` ask since), one read by number from
    /// what was kept of it, one queued for the pull requests above it from what was read of its chain.
    pub(super) fn body_of(&self, number: u64) -> &str {
        if let Some(p) = self.listed(number) {
            return p.body.as_str();
        }
        match self.bodies.get(&number).filter(|(at, _, _)| self.opens.updated_of(number) == Some(at.as_str())) {
            Some((_, b, _)) => b.as_str(),
            None => self.stack.body_of(number),
        }
    }
}
