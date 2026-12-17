//! The supervisor and its compaction worker share the last terminate attempt across the worker handoff and restarts.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub const STOPPED_FILE: &str = "distro-stopped.json";

#[derive(serde::Serialize, serde::Deserialize)]
pub struct StoppedRecord {
    pub at: u64,
}

#[derive(Clone, Debug, Default)]
pub struct LastStop(Arc<AtomicU64>);

impl LastStop {
    pub fn set(&self, at: u64) {
        self.0.store(at, Ordering::Relaxed);
    }

    pub fn get(&self) -> Option<u64> {
        let at = self.0.load(Ordering::Relaxed);
        (at != 0).then_some(at)
    }

    pub(super) fn record(&self, dir: &str) -> Result<(), String> {
        let at = crate::util::now();
        let bytes = serde_json::to_vec(&StoppedRecord { at }).map_err(|e| e.to_string())?;
        crate::util::write_atomic(format!("{dir}/{STOPPED_FILE}"), &bytes).map_err(|e| format!("{STOPPED_FILE} could not be written: {e}"))?;
        self.set(at);
        Ok(())
    }
}
