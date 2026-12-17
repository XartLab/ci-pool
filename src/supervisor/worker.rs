//! What can take minutes does not run on the main loop. The loop writes `status.json` in every pass and
//! handles every event; a look at the distro that hangs for its whole limit, or the compacting of
//! its disk image (`diskpart`, up to half an hour), would age the status, hold the events and make the pool
//! look gone. Such work runs on a thread of its own with the limits of the program that does it, under
//! `caught`, and reports once by a channel; the loop looks at the channel in each pass (`poll`) and says
//! what is running (`status.json`, `running`).

use super::contain::{caught, Panic};
use super::*;

/// Work in flight on a thread of its own.
pub(super) struct Worker<T> {
    rx: Receiver<Result<T, Panic>>,
    what: &'static str,
    started: u64,
}

/// What a look at a worker finds.
#[derive(Debug, PartialEq)]
pub(super) enum Progress<T> {
    Running,
    /// It came back, or panicked (what the panic said).
    Done(Result<T, Panic>),
    /// The thread ended without saying anything (it could not even report).
    Lost,
}

impl<T: Send + 'static> Worker<T> {
    /// Starts `f` on a thread of its own. `what` says what it does, for the status. A thread that could not be had is an error that
    /// is returned: nothing of `f` ran (it is dropped with what it holds), and whoever started the worker undoes what it set up for it.
    pub(super) fn try_start(what: &'static str, f: impl FnOnce() -> T + Send + 'static) -> Result<Worker<T>, String> {
        let (tx, rx) = mpsc::channel();
        #[cfg(test)]
        if NO_THREAD.with(|n| n.get()) {
            return Err(format!("no thread could be had to start {what}: (test)"));
        }
        thread::Builder::new().name(what.replace(' ', "-")).spawn(crate::prog::inherit(move || {
            let _ = tx.send(caught(f));
        })).map_err(|e| format!("no thread could be had to start {what}: {e}"))?;
        Ok(Worker { rx, what, started: mono() })
    }

    /// `try_start` for work nobody sets anything up for: a thread that could not be had is said, and the worker reads as lost (as one
    /// that ended without an answer does: the callers already take that up).
    pub(super) fn start(what: &'static str, f: impl FnOnce() -> T + Send + 'static) -> Worker<T> {
        Worker::try_start(what, f).unwrap_or_else(|e| {
            log!("{e}");
            Worker { rx: mpsc::channel().1, what, started: mono() }
        })
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the next workers started on this thread find no thread to run on.
    pub(super) static NO_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl<T> Worker<T> {
    pub(super) fn poll(&self) -> Progress<T> {
        match self.rx.try_recv() {
            Ok(r) => Progress::Done(r),
            Err(mpsc::TryRecvError::Empty) => Progress::Running,
            Err(mpsc::TryRecvError::Disconnected) => Progress::Lost,
        }
    }

    /// `{"what", "for_secs"}` for the status.
    pub(super) fn running(&self, at: u64) -> serde_json::Value {
        serde_json::json!({"what": self.what, "for_secs": at.saturating_sub(self.started)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait<T>(w: &Worker<T>) -> Progress<T> {
        let t0 = Instant::now();
        loop {
            match w.poll() {
                Progress::Running if t0.elapsed() < Duration::from_secs(20) => thread::sleep(Duration::from_millis(10)),
                other => return other,
            }
        }
    }

    #[test]
    fn work_runs_on_its_own_thread_and_says_once_what_came_of_it() {
        crate::supervisor::contain::install_hook();
        let (go, hold) = mpsc::channel::<()>();
        let w = Worker::start("looking", move || {
            let _ = hold.recv();
            7
        });
        // It runs while the loop goes on: asked now, it has not come back.
        assert_eq!(w.poll(), Progress::Running);
        assert_eq!(w.running(mono() + 5)["what"], "looking");
        go.send(()).unwrap();
        assert_eq!(wait(&w), Progress::Done(Ok(7)));
        assert_eq!(w.poll(), Progress::Lost, "said once; after that the channel is closed");
    }

    #[test]
    fn a_panic_in_the_work_is_what_comes_back_not_a_thread_that_vanished() {
        crate::supervisor::contain::install_hook();
        let w = Worker::start("looking", || -> u8 { panic!("a listing with no units") });
        let Progress::Done(Err(p)) = wait(&w) else { panic!("not a panic") };
        assert_eq!(p.message, "a listing with no units");
        assert!(p.at.contains("worker.rs:"), "{p:?}");
    }
}
