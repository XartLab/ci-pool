//! The bounds a file is settled under. The text of a file is written by the author of a pull
//! request, and the queue runs inside the supervisor: a file that is deep, aliased or slow must be
//! left to its author, never take the process down or hold it for long.
//!
//! - `run` settles one file on a plain thread that owns its inputs and sends its answer back; the
//!   caller waits for it at most the time budget, and a thread that has not answered by then is
//!   left to end on its own (the loops of the mergers check the budget through `tick` and end it at
//!   once, so in practice it does). The answer is "left" either way: a panic, an overrun or no
//!   thread to run on is a file left, never a crash and never a wait without an end. At most
//!   `STUCK_MAX` settle threads exist at once for one repository, and `STUCK_CEILING` in the process,
//!   those that ran over their time included: a place is taken in one step before a thread is
//!   started, so callers at the same moment cannot take more; while the places are all taken no
//!   other file is settled (`Stop::Busy`: it waits for a later pass), so an author cannot pile up
//!   threads or memory by pushing again and again, and the files stuck in one repository stop the
//!   settling of that repository's alone (until the ceiling of the process is reached). (A stack
//!   overflow cannot be caught: so nothing here recurses on the depth of the text, and the depth is
//!   bounded before anything parses it.)
//! - `Clock` is the time the settling of files may take in one pass, over all pull requests.
//! - `yaml_check` and `brackets_check` (visible to the conflict module only, and called from the
//!   settling behind `run`) are the checks of a merged file. YAML is scanned cheaply first
//!   (size, nesting depth, anchors and aliases) and then walked as parser events, without building
//!   values: depth, event count and repeated keys per mapping are counted as the events come.
//! Pure: no GitHub, no files.
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use yaml_rust2::parser::{Event, Parser};
use yaml_rust2::scanner::TScalarStyle;

/// The longest text of one version of a file the mergers and checks read (bytes).
pub const MAX_TEXT: usize = queue_settings::CONFLICT_MAX_BYTES_LIMIT as usize;
/// How deep a file may nest (indentation levels, `- ` runs, brackets).
pub const MAX_DEPTH: usize = 64;
/// How many parser events a YAML file may have.
pub const MAX_EVENTS: usize = 400_000;
/// How long the settling of one file may take.
pub const TIME: Duration = Duration::from_secs(5);
/// The stack of the thread a file is settled on.
pub const STACK: usize = 16 << 20;
/// How many settle threads may exist at once for one repository, the ones that ran over their time and are
/// still going included: a thread is taken for it (`Stuck::take`) before it is started, so never more
/// than this many, whoever starts them and however many do at once.
pub const STUCK_MAX: usize = 2;
/// How many settle threads may exist at once in the whole process, whatever the repositories ask.
pub const STUCK_CEILING: usize = 8;
/// How long past its budget the caller waits for a settling to end by itself before it leaves it.
const GRACE: Duration = Duration::from_millis(25);

thread_local! {
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

struct OverBudget;

/// Called in the loops of the mergers: past the time budget of the file being settled, the
/// settling ends (it unwinds to `run`, which answers "left").
pub fn tick() {
    DEADLINE.with(|d| {
        if d.get().is_some_and(|t| Instant::now() > t) {
            std::panic::resume_unwind(Box::new(OverBudget));
        }
    });
}

/// Why a settling gave no answer: each is a file that is not settled, but they are not alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// It ran past its time, or panicked, or had no thread to run on: the file is left to its author.
    Left(String),
    /// Settlings that ran over their time are still running: nothing is started until they end, and
    /// the file is not the author's doing, so it waits for a later pass.
    Busy(String),
}

/// The settle threads that exist (running, or left running over their time), and how many may: the places of
/// one repository (`place`), which count in the process's too (the one `global` gives).
pub struct Stuck {
    alive: AtomicUsize,
    over: AtomicUsize,
    max: usize,
    /// The count this one adds to: the process's, for the place of a repository.
    parent: Option<Arc<Stuck>>,
    /// The places of the repositories, by name (kept on the process's count only).
    places: Mutex<HashMap<String, Arc<Stuck>>>,
}

impl Stuck {
    pub fn new(max: usize) -> Arc<Stuck> {
        Arc::new(Stuck { alive: AtomicUsize::new(0), over: AtomicUsize::new(0), max, parent: None, places: Mutex::new(HashMap::new()) })
    }

    /// The count of one repository: `max` places of its own, and none past what this one allows in all.
    pub fn place(self: &Arc<Stuck>, repo: &str, max: usize) -> Arc<Stuck> {
        let mut places = self.places.lock().unwrap_or_else(|e| e.into_inner());
        places.entry(repo.to_string()).or_insert_with(|| Arc::new(Stuck { alive: AtomicUsize::new(0), over: AtomicUsize::new(0), max, parent: Some(Arc::clone(self)), places: Mutex::new(HashMap::new()) })).clone()
    }

    /// The one every file of the process is settled under (in a test, one for each test thread, so
    /// that a test that leaves a thread running over does not stop the files of the others).
    #[cfg(not(test))]
    pub fn global() -> Arc<Stuck> {
        static G: std::sync::OnceLock<Arc<Stuck>> = std::sync::OnceLock::new();
        G.get_or_init(|| Stuck::new(STUCK_CEILING)).clone()
    }

    #[cfg(test)]
    pub fn global() -> Arc<Stuck> {
        thread_local! {
            static T: Arc<Stuck> = Stuck::new(STUCK_CEILING);
        }
        T.with(Arc::clone)
    }

    /// How many settle threads exist now (of this repository, for the place of one).
    pub fn alive(&self) -> usize {
        self.alive.load(Ordering::SeqCst)
    }

    /// How many of them the caller gave up on, because they ran over their time, and have not ended.
    pub fn over(&self) -> usize {
        self.over.load(Ordering::SeqCst)
    }

    /// This count and the ones it adds to.
    fn chain(&self) -> impl Iterator<Item = &Stuck> {
        std::iter::successors(Some(self), |s| s.parent.as_deref())
    }

    fn take_one(&self) -> bool {
        let mut n = self.alive.load(Ordering::SeqCst);
        loop {
            if n >= self.max {
                return false;
            }
            match self.alive.compare_exchange_weak(n, n + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return true,
                Err(now) => n = now,
            }
        }
    }

    /// Takes a place for a thread, here and in what this adds to, or says there is none: a step for each, and
    /// none kept when one is refused, so that callers at the same moment cannot take more places than there are.
    fn take(&self) -> bool {
        let mut taken: Vec<&Stuck> = Vec::new();
        for s in self.chain() {
            if !s.take_one() {
                taken.iter().for_each(|t| {
                    t.alive.fetch_sub(1, Ordering::SeqCst);
                });
                return false;
            }
            taken.push(s);
        }
        true
    }

    /// The place of a thread that ended is given back.
    fn release(&self) {
        self.chain().for_each(|s| {
            s.alive.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn gave_up_on(&self) {
        self.chain().for_each(|s| {
            s.over.fetch_add(1, Ordering::SeqCst);
        });
    }

    fn over_ended(&self) {
        self.chain().for_each(|s| {
            s.over.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// Why nothing is started now, in words: the repository's own places are taken, or the process's are.
    fn busy(&self) -> String {
        match self.chain().find(|s| s.alive() >= s.max) {
            Some(s) if s.parent.is_none() && self.parent.is_some() => format!("{} settlings are running in the whole process ({} of them past their time), the most it allows, and none is started until one ends", s.alive(), s.over()),
            _ => format!("{} settlings of this repository are running ({} of them past their time), and none is started until one ends", self.alive(), self.over()),
        }
    }
}

/// How many settlings are running over their time in this process now (what `status.json` shows).
pub fn settlings_over() -> usize {
    Stuck::global().over()
}

const RUNNING: u8 = 0;
const DONE: u8 = 1;
const GAVE_UP_ON: u8 = 2;

/// Run `f` on a thread of its own with `stack` bytes of stack and wait for its answer for `budget`.
/// `f` owns what it works on: past the budget the caller goes on without it and the thread is left
/// to end by itself (counted in `over` until it does). The thread's place is taken before it is
/// started and given back by the thread when `f` has ended, before its answer is sent.
pub fn run_in<T: Send + 'static>(stuck: &Arc<Stuck>, budget: Duration, stack: usize, f: impl FnOnce() -> T + Send + 'static) -> Result<T, Stop> {
    if !stuck.take() {
        return Err(Stop::Busy(stuck.busy()));
    }
    let (tx, rx) = mpsc::channel();
    let state = Arc::new(AtomicU8::new(RUNNING));
    let (mine, count) = (Arc::clone(&state), Arc::clone(stuck));
    let spawned = std::thread::Builder::new().name("settle".into()).stack_size(stack).spawn(move || {
        DEADLINE.with(|d| d.set(Some(Instant::now() + budget)));
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        // Whoever moves the state first decides: if the caller gave up already, this thread is the
        // one over its time that ends now.
        if mine.compare_exchange(RUNNING, DONE, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            count.over_ended();
        }
        count.release();
        let _ = tx.send(out);
    });
    if let Err(e) = spawned {
        stuck.release();
        return Err(Stop::Left(format!("no thread to settle it on ({e}); it is left to its author")));
    }
    let answer = |out: std::thread::Result<T>| match out {
        Ok(v) => Ok(v),
        Err(p) if p.is::<OverBudget>() => Err(Stop::Left(format!("settling it took longer than {budget:?}; it is left to its author"))),
        Err(_) => Err(Stop::Left("settling it failed inside the queue; it is left to its author".to_string())),
    };
    match rx.recv_timeout(budget + GRACE) {
        Ok(out) => answer(out),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Counted before the state moves, so the thread never subtracts what was not added.
            stuck.gave_up_on();
            if state.compare_exchange(RUNNING, GAVE_UP_ON, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                return Err(Stop::Left(format!("settling it took longer than {budget:?}; it is left to its author")));
            }
            stuck.over_ended();
            // It ended in the instant between: its answer is on the way.
            rx.recv().map_err(|_| Stop::Left("settling it failed inside the queue; it is left to its author".to_string())).and_then(answer)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(Stop::Left("settling it failed inside the queue; it is left to its author".to_string())),
    }
}

/// `run_in` under the process's own count of settlings that ran over their time.
pub fn run<T: Send + 'static>(budget: Duration, stack: usize, f: impl FnOnce() -> T + Send + 'static) -> Result<T, Stop> {
    run_in(&Stuck::global(), budget, stack, f)
}

/// How long one file may take: `TIME` (a test may shorten it for its own thread).
pub fn file_time() -> Duration {
    #[cfg(test)]
    if let Some(d) = TEST_TIME.with(Cell::get) {
        return d;
    }
    TIME
}

#[cfg(test)]
thread_local! {
    static TEST_TIME: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Run `f` with the time of one file set to `d` on this thread: what a test does to make a file
/// run over its time without a file that takes long.
#[cfg(test)]
pub fn with_file_time<T>(d: Duration, f: impl FnOnce() -> T) -> T {
    let before = TEST_TIME.with(|t| t.replace(Some(d)));
    let out = f();
    TEST_TIME.with(|t| t.set(before));
    out
}

/// The time the settling of files may take in one pass, over every pull request: a pass starts no
/// further pull request once it is spent, and a pull request's files are left once they have taken
/// as long in all. Counted in the settling itself, not in what waits for GitHub.
pub struct Clock {
    limit: Duration,
    spent: Mutex<Duration>,
}

impl Clock {
    pub fn new(limit: Duration) -> Arc<Clock> {
        Arc::new(Clock { limit, spent: Mutex::new(Duration::ZERO) })
    }

    pub fn limit(&self) -> Duration {
        self.limit
    }

    pub fn spent(&self) -> Duration {
        self.spent.lock().map(|s| *s).unwrap_or(self.limit)
    }

    pub fn add(&self, d: Duration) {
        if let Ok(mut s) = self.spent.lock() {
            *s += d;
        }
    }

    /// The pass has used its time.
    pub fn over(&self) -> bool {
        self.spent() >= self.limit
    }

    /// A new pass.
    pub fn reset(&self) {
        if let Ok(mut s) = self.spent.lock() {
            *s = Duration::ZERO;
        }
    }
}

fn too_big(n: usize) -> Result<(), String> {
    if n > MAX_TEXT {
        return Err(format!("the file is {n} bytes, over the {MAX_TEXT} the queue reads of one version"));
    }
    Ok(())
}

/// Whether a character begins a node, given the one before it, in flow or block context.
fn at_node_start(prev: char) -> bool {
    matches!(prev, ' ' | '\t' | '[' | '{' | ',')
}

/// The cheap pass over a YAML file: size, nesting depth (indentation levels with the `- ` run of
/// a line, and flow brackets) and anchors and aliases. Linear, and it builds nothing.
pub fn yaml_scan(text: &str) -> Result<(), String> {
    too_big(text.len())?;
    let (mut indents, mut flow, mut block): (Vec<usize>, usize, Option<usize>) = (Vec::new(), 0, None);
    let mut quote: Option<char> = None;
    for (n, line) in text.lines().enumerate() {
        tick();
        let content = line.trim_start_matches(' ');
        let indent = line.len() - content.len();
        if quote.is_none() {
            if let Some(h) = block {
                if content.trim().is_empty() || indent > h {
                    continue;
                }
                block = None;
            }
            if content.trim().is_empty() || content.starts_with('#') {
                continue;
            }
            if flow == 0 {
                while indents.last().is_some_and(|l| *l >= indent) {
                    indents.pop();
                }
                indents.push(indent);
            }
        }
        let (mut run, mut start, mut prev, mut key_col) = (0usize, true, ' ', None::<usize>);
        let chars: Vec<char> = content.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let next = chars.get(i + 1).copied();
            if let Some(q) = quote {
                // Inside a quoted scalar: only its end matters.
                if q == '"' && c == '\\' {
                    i += 1;
                } else if c == q {
                    if q == '\'' && next == Some('\'') {
                        i += 1;
                    } else {
                        quote = None;
                        start = false;
                    }
                }
                i += 1;
                continue;
            }
            if c == '#' && at_node_start(prev) {
                break;
            }
            let separated = next.is_none_or(|x| x == ' ' || x == '\t');
            match c {
                '&' | '*' if start => return Err(format!("line {} has an anchor or an alias, which the queue does not check", n + 1)),
                '"' | '\'' if start => {
                    quote = Some(c);
                    start = false;
                }
                '|' | '>' if start && chars[i + 1..].iter().take_while(|x| !matches!(x, ' ' | '\t')).all(|x| matches!(x, '-' | '+' | '0'..='9')) => {
                    // The lines below it that are indented more than what it is the value of are its text.
                    block = Some(key_col.unwrap_or(indent));
                    break;
                }
                '-' | '?' if start && separated => {
                    run += 1;
                    if indents.len() + run > MAX_DEPTH {
                        return Err(format!("line {} nests deeper than {MAX_DEPTH} levels", n + 1));
                    }
                }
                ':' if separated => start = true,
                '[' | '{' if start => {
                    flow += 1;
                    if indents.len() + flow > MAX_DEPTH {
                        return Err(format!("line {} nests deeper than {MAX_DEPTH} levels", n + 1));
                    }
                }
                ']' | '}' => flow = flow.saturating_sub(1),
                ',' if flow > 0 => start = true,
                ' ' | '\t' => {}
                _ => start = false,
            }
            if key_col.is_none() && !matches!(c, '-' | '?' | ' ' | '\t') {
                key_col = Some(indent + i);
            }
            prev = c;
            i += 1;
        }
        if indents.len() + run > MAX_DEPTH {
            return Err(format!("line {} nests deeper than {MAX_DEPTH} levels", n + 1));
        }
    }
    Ok(())
}

enum Frame {
    Seq,
    /// `key`: the next node of the mapping is a key.
    Map { key: bool, seen: HashSet<(bool, String)> },
}

fn complete(stack: &mut [Frame]) {
    if let Some(Frame::Map { key, .. }) = stack.last_mut() {
        *key = !*key;
    }
}

/// Walk the parser's events without building values: the depth, the number of events, anchors and
/// aliases (refused) and a key twice in one mapping are decided as they come. The parser is a state
/// machine, so nothing here recurses on the depth of the text.
pub fn yaml_walk(text: &str) -> Result<(), String> {
    let mut parser = Parser::new_from_str(text);
    let (mut stack, mut events): (Vec<Frame>, usize) = (Vec::new(), 0);
    loop {
        let (ev, mark) = parser.next_token().map_err(|e| format!("no longer valid YAML (line {})", e.marker().line()))?;
        events += 1;
        if events > MAX_EVENTS {
            return Err(format!("more than {MAX_EVENTS} YAML events"));
        }
        if events % 512 == 0 {
            tick();
        }
        let line = mark.line();
        match ev {
            Event::StreamEnd => return Ok(()),
            Event::Alias(_) | Event::Scalar(_, _, 1.., _) | Event::SequenceStart(1.., _) | Event::MappingStart(1.., _) => return Err(format!("line {line} has an anchor or an alias, which the queue does not check")),
            Event::Scalar(s, style, _, _) => {
                if let Some(Frame::Map { key: true, seen }) = stack.last_mut() {
                    if !seen.insert((matches!(style, TScalarStyle::Plain), s)) {
                        return Err(format!("line {line} repeats a key of its mapping"));
                    }
                }
                complete(&mut stack);
            }
            Event::SequenceStart(..) | Event::MappingStart(..) => {
                stack.push(if matches!(ev, Event::MappingStart(..)) { Frame::Map { key: true, seen: HashSet::new() } } else { Frame::Seq });
                if stack.len() > MAX_DEPTH {
                    return Err(format!("line {line} nests deeper than {MAX_DEPTH} levels"));
                }
            }
            Event::SequenceEnd | Event::MappingEnd => {
                stack.pop();
                complete(&mut stack);
            }
            _ => {}
        }
    }
}

/// A merged YAML file has to be YAML still, and one the queue can vouch for.
pub(super) fn yaml_check(text: &str) -> Result<(), String> {
    yaml_scan(text)?;
    yaml_walk(text)
}

/// The bracket depth of a JSON or TOML file, outside strings (and, for TOML, comments), against
/// `MAX_DEPTH`: the parsers of both stop at a depth of their own, and this stops it first, with a
/// reason.
pub(super) fn brackets_check(text: &str, toml: bool) -> Result<(), String> {
    too_big(text.len())?;
    let (mut depth, mut quote, mut escaped, mut comment) = (0usize, None::<char>, false, false);
    for (n, c) in text.chars().enumerate() {
        if n % 4096 == 0 {
            tick();
        }
        if comment {
            comment = c != '\n';
            continue;
        }
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' && q == '"' {
                escaped = true;
            } else if c == q || c == '\n' {
                quote = None;
            }
            continue;
        }
        match c {
            '"' => quote = Some('"'),
            '\'' if toml => quote = Some('\''),
            '#' if toml => comment = true,
            '[' | '{' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(format!("the file nests deeper than {MAX_DEPTH} levels"));
                }
            }
            ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quick<T>(f: impl FnOnce() -> T) -> (T, Duration) {
        let t = Instant::now();
        let v = f();
        (v, t.elapsed())
    }

    fn left(r: Result<(), Stop>) -> String {
        match r {
            Err(Stop::Left(why)) => why,
            other => panic!("expected a file left, got {other:?}"),
        }
    }

    #[test]
    fn a_settling_that_runs_over_its_time_or_panics_is_an_answer_and_not_a_crash() {
        let stuck = Stuck::new(2);
        let slow = run_in(&stuck, Duration::from_millis(50), STACK, || loop {
            tick();
        });
        assert!(left(slow).contains("took longer than 50ms"));
        let broke: Result<(), Stop> = run_in(&stuck, TIME, STACK, || panic!("a bug in a merger"));
        assert!(left(broke).contains("failed inside the queue"));
        assert_eq!(run_in(&stuck, TIME, STACK, || 7).unwrap(), 7);
        // The time budget is that of one file: the next settling starts again.
        assert!(run_in(&stuck, Duration::from_secs(5), STACK, tick).is_ok());
        // A loop that checks the budget ends by itself: nothing is left running.
        assert_eq!(stuck.alive(), 0);
    }

    #[test]
    fn a_settling_that_never_checks_its_time_is_left_at_the_budget_and_its_thread_is_not_waited_for() {
        let stuck = Stuck::new(2);
        let (release, wait) = mpsc::channel::<()>();
        let t = Instant::now();
        // It owns what it waits on, and ignores the clock: only the caller's timeout can end the wait.
        let r = run_in(&stuck, Duration::from_millis(200), STACK, move || {
            let _ = wait.recv();
        });
        let took = t.elapsed();
        assert!(left(r).contains("took longer than 200ms"));
        assert!(took >= Duration::from_millis(200) && took < Duration::from_millis(900), "returned after {took:?}");
        assert_eq!(stuck.alive(), 1, "the thread that ran over is counted while it lives");
        drop(release);
        let end = Instant::now();
        while stuck.alive() > 0 && end.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(stuck.alive(), 0, "and no longer once it has ended by itself");
    }

    #[test]
    fn settlings_started_at_the_same_moment_never_take_more_places_than_there_are() {
        let stuck = Stuck::new(2);
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let answers: Vec<_> = (0..8)
            .map(|_| {
                let (stuck, release, barrier) = (Arc::clone(&stuck), Arc::clone(&release), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    let r = run_in(&stuck, Duration::from_millis(100), STACK, move || {
                        while !release.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    });
                    (r, stuck.alive())
                })
            })
            .collect();
        let answers: Vec<_> = answers.into_iter().map(|h| h.join().unwrap()).collect();
        let busy = answers.iter().filter(|(r, _)| matches!(r, Err(Stop::Busy(_)))).count();
        let left = answers.iter().filter(|(r, _)| matches!(r, Err(Stop::Left(_)))).count();
        assert_eq!((left, busy), (2, 6), "two threads started and ran over, the six others were refused: {answers:?}");
        assert!(answers.iter().all(|(_, alive)| *alive <= 2), "never more than the places there are: {answers:?}");
        assert_eq!((stuck.alive(), stuck.over()), (2, 2));
        release.store(true, Ordering::SeqCst);
        let end = Instant::now();
        while (stuck.alive() > 0 || stuck.over() > 0) && end.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!((stuck.alive(), stuck.over()), (0, 0), "and they are given back when the threads end");
    }

    #[test]
    fn a_settling_that_ends_in_time_gives_its_place_back_before_the_caller_has_its_answer() {
        let stuck = Stuck::new(1);
        for i in 0..50 {
            assert_eq!(run_in(&stuck, Duration::from_secs(5), STACK, move || i).unwrap(), i);
            assert_eq!(stuck.alive(), 0, "one place, used again at once");
        }
        assert_eq!(settlings_over(), 0);
    }

    #[test]
    fn no_file_is_settled_while_as_many_settlings_as_the_cap_allows_are_still_running_over() {
        let stuck = Stuck::new(2);
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        for _ in 0..2 {
            let w = Arc::clone(&wait);
            let r = run_in(&stuck, Duration::from_millis(30), STACK, move || {
                let _ = w.lock().map(|r| r.recv());
            });
            assert!(matches!(r, Err(Stop::Left(_))));
        }
        assert_eq!(stuck.alive(), 2);
        // The cap is reached: nothing is started, and this is not a verdict on the file.
        let ran = Arc::new(AtomicUsize::new(0));
        let r = ran.clone();
        let t = Instant::now();
        let third = run_in(&stuck, TIME, STACK, move || r.fetch_add(1, Ordering::SeqCst));
        assert!(matches!(third, Err(Stop::Busy(_))), "{third:?}");
        assert!(t.elapsed() < Duration::from_millis(100), "refused at once, not after a wait");
        assert_eq!(ran.load(Ordering::SeqCst), 0, "no thread was started for it");
        assert_eq!(stuck.alive(), 2, "and no more than the cap are alive");
        drop(release);
        let end = Instant::now();
        while stuck.alive() > 0 && end.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        // When they have ended, files are settled again.
        assert_eq!(run_in(&stuck, TIME, STACK, || 1).unwrap(), 1);
    }

    #[test]
    fn the_clock_of_a_pass_counts_what_settling_took_and_a_new_pass_starts_again() {
        let c = Clock::new(Duration::from_secs(20));
        assert!(!c.over());
        c.add(Duration::from_secs(19));
        assert!(!c.over());
        c.add(Duration::from_secs(1));
        assert!(c.over() && c.spent() == Duration::from_secs(20));
        c.reset();
        assert!(!c.over() && c.spent() == Duration::ZERO);
    }

    #[test]
    fn a_yaml_file_nested_deeper_than_the_bound_is_refused_before_anything_parses_it() {
        let dashes = "- ".repeat(20_000) + "x\n";
        let (r, took) = quick(|| yaml_check(&dashes));
        assert!(r.unwrap_err().contains("nests deeper than 64"), "dashes");
        assert!(took < Duration::from_secs(1), "{took:?}");
        let block: String = (0..700).map(|i| format!("{}a:\n", " ".repeat(i))).collect();
        let (r, took) = quick(|| yaml_check(&block));
        assert!(r.unwrap_err().contains("nests deeper than 64"), "block mapping");
        assert!(took < Duration::from_secs(1), "{took:?}");
        let flow = "a: ".to_string() + &"[".repeat(5_000) + &"]".repeat(5_000) + "\n";
        assert!(yaml_check(&flow).unwrap_err().contains("nests deeper than 64"), "flow");
        let braces = "{a: ".repeat(5_000);
        assert!(yaml_check(&braces).unwrap_err().contains("nests deeper than 64"), "mappings in flow");
    }

    #[test]
    fn a_chain_of_anchors_and_aliases_is_refused_whole_and_at_once() {
        let mut bomb = String::from("l0: &a0 [1, 1, 1, 1, 1, 1, 1, 1, 1]\n");
        for i in 1..10 {
            let refs = vec![format!("*a{}", i - 1); 9].join(", ");
            bomb.push_str(&format!("l{i}: &a{i} [{refs}]\n"));
        }
        let (r, took) = quick(|| yaml_check(&bomb));
        assert!(r.unwrap_err().contains("anchor or an alias"));
        assert!(took < Duration::from_secs(1), "{took:?}");
        // What the cheap pass cannot see, the walk refuses: no value is ever built from an alias.
        let hidden = "a: |\n  x\nb: !!str &z 1\nc: *z\n";
        assert!(yaml_walk(hidden).unwrap_err().contains("anchor or an alias"));
        assert!(yaml_walk(&bomb).unwrap_err().contains("anchor or an alias"));
    }

    #[test]
    fn what_looks_like_an_anchor_inside_a_scalar_is_not_one() {
        let workflow = "name: ci\non: push\njobs:\n  t:\n    steps:\n      - run: make && make test &\n      - run: |\n          cat a && b\n          * not an alias\n          && still not\n      - name: \"a & b *c\"\n        run: echo 'it''s & *x' # & *y\n      - uses: a/b@v1 # &z\n";
        yaml_check(workflow).unwrap();
    }

    #[test]
    fn a_key_twice_in_one_mapping_is_refused_and_the_same_key_in_two_mappings_is_not() {
        assert!(yaml_walk("a: 1\na: 2\n").unwrap_err().contains("repeats a key"));
        assert!(yaml_walk("jobs:\n  t:\n    x: 1\n    x: 2\n").is_err());
        yaml_walk("x:\n  - a: 1\n  - a: 2\nb:\n  a: 1\n").unwrap();
        yaml_walk("1: a\n\"1\": b\n").unwrap();
        assert!(yaml_walk("a: [1\n").unwrap_err().contains("no longer valid YAML (line "));
        // Values are not keys, and a collection as a key does not shift the keys after it.
        yaml_walk("a: x\nb: x\nc: [1, 2]\nd: x\n").unwrap();
    }

    #[test]
    fn a_yaml_file_with_more_events_than_the_bound_is_refused() {
        let many = "a: [".to_string() + &"1,".repeat(MAX_EVENTS) + "1]\n";
        assert!(yaml_walk(&many).unwrap_err().contains("YAML events"));
    }

    #[test]
    fn json_and_toml_deeper_than_the_bound_are_refused_by_the_scan() {
        let deep = "[".repeat(100_000);
        let (r, took) = quick(|| brackets_check(&deep, false));
        assert!(r.unwrap_err().contains("nests deeper than 64"));
        assert!(took < Duration::from_secs(1), "{took:?}");
        assert!(brackets_check(&format!("a = {}", "[".repeat(100_000)), true).is_err());
        // Brackets in strings and comments do not count; a table header is balanced.
        brackets_check("{\"a\": \"[[[[\", \"b\": [1, {\"c\": []}]}", false).unwrap();
        brackets_check("[t.u]\nk = \"[[[\" # [[[[\nj = '[[['\n", true).unwrap();
        assert!(brackets_check(&"x".repeat(MAX_TEXT + 1), false).unwrap_err().contains("bytes"));
    }

    #[test]
    fn files_stuck_in_one_repository_stop_the_settling_of_that_repository_alone_and_the_process_has_a_ceiling() {
        let root = Stuck::new(3);
        let (a, b) = (root.place("o/a", 2), root.place("o/b", 2));
        assert!(Arc::ptr_eq(&a, &root.place("o/a", 2)), "one count for a repository");
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(wait));
        let stick = |s: &Arc<Stuck>| {
            let w = wait.clone();
            run_in(s, Duration::from_millis(10), STACK, move || {
                let _ = w.lock().map(|r| r.recv());
            })
        };
        for _ in 0..2 {
            assert!(matches!(stick(&a), Err(Stop::Left(_))));
        }
        assert_eq!((a.alive(), a.over(), root.alive(), root.over()), (2, 2, 2, 2));
        match run_in(&a, TIME, STACK, || 1) {
            Err(Stop::Busy(why)) => assert!(why.contains("of this repository"), "{why}"),
            other => panic!("the two places of the repository are taken: {other:?}"),
        }
        assert_eq!(run_in(&b, TIME, STACK, || 2).unwrap(), 2, "another repository is not stopped by it");
        // The process allows three in all: one more stuck in b, and b has a place left that it may not take.
        assert!(matches!(stick(&b), Err(Stop::Left(_))));
        match run_in(&b, TIME, STACK, || 3) {
            Err(Stop::Busy(why)) => assert!(why.contains("whole process") && why.contains("3 settlings"), "{why}"),
            other => panic!("the ceiling of the process is reached: {other:?}"),
        }
        assert_eq!((b.alive(), root.alive()), (1, 3), "the place b tried to take was given back");
        drop(release);
        let end = Instant::now();
        while root.alive() > 0 && end.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!((root.alive(), root.over(), a.over(), b.over()), (0, 0, 0, 0), "what ended is given back to the repository and the process");
        assert_eq!(run_in(&a, TIME, STACK, || 4).unwrap(), 4);
    }
}
