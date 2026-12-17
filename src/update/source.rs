//! Where a real update gets its release: the lookup and the download.
use super::*;

/// The release lookup and the download of a real update (`flow::Source`).
pub(super) struct RealSource<'a> {
    pub(super) o: &'a Opts,
    pub(super) cfg: &'a Config,
    pub(super) cur: &'a layout::Current,
    pub(super) installed: String,
    pub(super) repo: &'a str,
    pub(super) gh: &'a Gh,
    pub(super) rel: Option<(Release, bool)>,
}

impl flow::Source for RealSource<'_> {
    fn look(&mut self) -> Result<Option<String>, String> {
        let (o, cfg) = (self.o, self.cfg);
        let (rel, private) = match newest(self.repo, self.gh) {
            Ok(x) => x,
            Err(e) => {
                if !o.check {
                    upd(cfg, |s| s.look_failed(&e)).map_err(|write| format!("{e}; {write}"))?;
                }
                return Err(e);
            }
        };
        if !o.check {
            upd(cfg, |s| s.checked(now(), &rel.version))?;
        }
        say(&format!("installed: {}\nnewest release: {} ({})", self.installed, rel.version, self.repo));
        let action = plan(&self.installed, &rel.version, o.allow_downgrade)?;
        if o.check {
            say(&match action {
                Plan::UpToDate => "up to date".to_string(),
                Plan::Install { .. } => format!("a different release exists: `ci-pool update` installs {}", rel.version),
            });
            return Ok(None);
        }
        if action == Plan::UpToDate {
            say("up to date: nothing to do");
            return Ok(None);
        }
        // Rejected before: a person's update may try it again, the automatic one does not.
        if o.auto && !should_auto_install(&State::read(&cfg.state_dir)?, self.cur, &self.installed, &rel.version, now()) {
            say(&format!("{} was declined or rejected: the automatic update does not try it again", rel.version));
            return Ok(None);
        }
        let version = rel.version.clone();
        self.rel = Some((rel, private));
        Ok(Some(version))
    }

    fn accepted(&mut self) -> Result<(), String> {
        // A person's update is the answer to a rollback: the version rolled back from is wanted again,
        // but only once every refusal has passed (a refused update changes nothing).
        if !self.o.auto {
            upd(self.cfg, |s| State { declined: String::new(), ..s })?;
        }
        Ok(())
    }

    fn fetch(&mut self) -> Result<(Vec<u8>, String), String> {
        let (rel, private) = self.rel.as_ref().ok_or("no release was looked at")?;
        let (bytes, want) = match download(rel, *private, self.gh) {
            Ok(b) => b,
            Err(e) => {
                upd(self.cfg, |s| s.failure(now(), &rel.version, &e)).map_err(|write| format!("{e}; {write}"))?;
                return Err(e);
            }
        };
        say(&format!("downloaded {EXE_ASSET} ({} bytes)", bytes.len()));
        // What an earlier failure says is not part of judging this attempt.
        upd(self.cfg, |s| s.attempt())?;
        Ok((bytes, want))
    }
}
