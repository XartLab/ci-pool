//! The configuration of a running queue loop, handed over while it runs.
use crate::Config;
use std::sync::{Arc, Mutex};

/// The configuration of a running queue loop, which whoever runs the loop can replace while it
/// runs (a reloaded config file). The loop takes what was handed over at the start of its next
/// pass: every key of `[queue]` and the owners, not only freezes and schedules, and every queue it
/// has open is opened again with it (its saved state carries over). What the loop works with is
/// `running()`; a config it was handed and refused is `refused()`.
#[derive(Clone)]
pub struct Live(Arc<Mutex<LiveState>>);

struct LiveState {
    offered: Config,
    generation: u64,
    /// What the loop took at the start of its last pass, and which hand-over that was.
    running: Option<(Config, u64)>,
    refused: Option<String>,
    /// Whether `[queue] enabled = false` switches the loop off (inside the supervisor) or is only
    /// what a dry run is told by (`ci-pool queue`, which runs whatever it says).
    honours_enabled: bool,
}

impl Live {
    /// For a loop that runs whatever `enabled` says.
    pub fn new(cfg: Config) -> Live {
        Live(Arc::new(Mutex::new(LiveState { offered: cfg, generation: 0, running: None, refused: None, honours_enabled: false })))
    }

    /// For the loop inside the supervisor: it idles while `[queue] enabled` is false and goes on
    /// when a reloaded config switches it on.
    pub fn supervised(cfg: Config) -> Live {
        let l = Live::new(cfg);
        l.state().honours_enabled = true;
        l
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LiveState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hand over a new config. It is checked as at the start; one that fails the check, or changes
    /// the state directory (which cannot move under a running queue), is refused: the loop goes on
    /// with the one it has, and the reason is kept for `refused()`. `Ok(true)`: it differs from
    /// the last one handed over and the loop will take it at its next pass.
    pub fn offer(&self, cfg: Config) -> Result<bool, String> {
        let mut st = self.state();
        let checked = crate::check(cfg).and_then(|c| if c.state_dir != st.offered.state_dir { Err(format!("`state_dir` cannot change while the queue runs ({} to {}): restart the pool to move it", st.offered.state_dir, c.state_dir)) } else { Ok(c) });
        match checked {
            Ok(c) => {
                st.refused = None;
                if c == st.offered {
                    return Ok(false);
                }
                st.offered = c;
                st.generation += 1;
                Ok(true)
            }
            Err(e) => {
                st.refused = Some(e.clone());
                Err(e)
            }
        }
    }

    /// The config the loop works with: what it took at its last pass (what it was started with
    /// before the first).
    pub fn running(&self) -> Config {
        let st = self.state();
        st.running.as_ref().map(|r| r.0.clone()).unwrap_or_else(|| st.offered.clone())
    }

    /// A config was handed over that the loop has not taken yet.
    pub fn pending(&self) -> bool {
        let st = self.state();
        st.running.as_ref().is_some_and(|r| r.1 != st.generation)
    }

    /// Why the last config handed over was refused, until a good one follows.
    pub fn refused(&self) -> Option<String> {
        self.state().refused.clone()
    }

    /// What a pass of the loop does first: take what was handed over. For tests of whoever hands over.
    #[doc(hidden)]
    pub fn take_for_tests(&self) -> u64 {
        self.take().1
    }

    pub(crate) fn take(&self) -> (Config, u64, bool) {
        let mut st = self.state();
        let taken = (st.offered.clone(), st.generation);
        st.running = Some(taken.clone());
        (taken.0, taken.1, st.honours_enabled)
    }
}
