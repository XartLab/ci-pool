//! The queue's settings: one definition, with its defaults and the words the pool's config
//! schema shows. The `[queue]` section of `ci-pool.toml` is this type, and so is the `[queue]`
//! table of a `merge-queue` config file, and `surface` reads the labels and comments from it.
//!
//! This is its own crate so the Linux half of the pool, which has no queue, can read the same
//! `[queue]` section. Adding a setting: one field here, one line in `deploy/defaults.toml` (a test names it
//! when it is missing), and the code that uses it.
#![forbid(unsafe_code)]
use serde::Deserialize;
use std::collections::BTreeMap;
pub mod span;
pub mod template;

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Workflow {
    pub workflow: String,
    #[serde(default, rename = "ref")]
    pub git_ref: String,
    #[serde(default)]
    pub inputs: BTreeMap<String, String>,
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Dispatch {
    File(String),
    List(Vec<Workflow>),
}

impl From<&str> for Dispatch {
    fn from(file: &str) -> Self { Self::File(file.into()) }
}

impl Dispatch {
    pub fn is_empty(&self) -> bool {
        match self { Self::File(file) => file.is_empty(), Self::List(list) => list.is_empty() }
    }
}

mod notify;
pub use notify::NotifyEvent;
mod landing;
pub use landing::{template_names, MergeMethod, ResetOnExternalMerge, TEMPLATE_VARS};

// How many comments the queue writes on a pull request. Not `Serialize`: the schema would then list
// a default for every key of this type, which it never did.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum StatusComments {
    // A comment from the moment the pull request is queued, edited as it moves.
    #[default]
    All,
    // A comment only when the pull request has left: merged or taken out.
    Outcomes,
    None,
}

/// A required check: its name, or its name and the id of the GitHub App that must report it
/// (`{ name = "ci", app_id = 15368 }`). A name alone is satisfied by any reporter, except that
/// on a pull request from a fork a check the fork's own workflow reported does not count.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum CheckSpec {
    Name(String),
    Pinned(PinnedCheck),
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PinnedCheck {
    pub name: String,
    pub app_id: u64,
}

impl CheckSpec {
    pub fn name(&self) -> &str {
        match self {
            CheckSpec::Name(n) => n,
            CheckSpec::Pinned(p) => &p.name,
        }
    }

    pub fn app_id(&self) -> Option<u64> {
        match self {
            CheckSpec::Name(_) => None,
            CheckSpec::Pinned(p) => Some(p.app_id),
        }
    }
}

/// How the files two pull requests both changed are merged (`conflict_resolvers`).
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    // Merge nothing: a file both sides changed differently is left to a person, even where git's line merge would complete it.
    Manual,
    // The base branch's whole file (in a batch, the base with the pull requests ahead of it).
    Ours,
    // The pull request's whole file.
    Theirs,
    // Lines only ever added: where both sides touch the same lines, both versions stay.
    Union,
    // Merge by line as git does; a conflict is left.
    Text,
    // Merge Markdown by paragraph, heading, list item and code block.
    Markdown,
    // A lockfile entry by entry (Cargo.lock, poetry.lock, yarn.lock, go.sum, package-lock.json, pnpm-lock.yaml, Gemfile.lock).
    Lockfile,
    // A package manifest by its entries (package.json, composer.json, Cargo.toml, pyproject.toml, requirements*.txt, go.mod, Gemfile).
    Manifest,
    // A Python file by its imports and top-level functions and classes.
    Python,
    // A GitHub Actions workflow by its keys, jobs and steps.
    GithubActions,
}

/// What a pull request outside the queue is merged with: `rebase` carries no merge commit, so
/// nothing can be pushed into it.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum UpdateMethod {
    #[default]
    Merge,
    Rebase,
}

/// One rule of `conflict_resolvers`. A rule names its files in exactly one way: `auto`, `paths`
/// (with `strategy`), `language`, or `package_manager`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct Resolver {
    /// Resolve every file there is a strategy for, picking it file by file (never one that keeps one side only).
    pub auto: Option<bool>,
    /// With `auto` or `package_manager`: only these directories, literal paths starting with `/`.
    pub directories: Option<Vec<String>>,
    /// Glob patterns matched from the repository root (`*` does not cross `/`, `**` does).
    pub paths: Option<Vec<String>>,
    /// With `paths`: how these files are merged instead of what `auto` picks.
    pub strategy: Option<Strategy>,
    /// `python`, `github-actions` or `markdown`: every file of that language, with the strategy picked for it.
    pub language: Option<String>,
    /// `npm`, `pip`, `cargo`, `bundler`, `gomod` or `github-actions`: its manifest and lockfile, resolved together.
    pub package_manager: Option<String>,
}

/// The languages a `language` rule may name, and the package managers a `package_manager` rule may.
pub const LANGUAGES: [&str; 3] = ["python", "github-actions", "markdown"];
pub const PACKAGE_MANAGERS: [&str; 6] = ["npm", "pip", "cargo", "bundler", "gomod", "github-actions"];

impl Resolver {
    /// What is wrong with this rule, in words that say how to write it.
    pub fn problems(&self) -> Vec<String> {
        let named = [self.auto == Some(true), self.paths.is_some(), self.language.is_some(), self.package_manager.is_some()].iter().filter(|x| **x).count();
        let mut out = Vec::new();
        if named != 1 {
            out.push("a rule names its files in exactly one way: `auto = true`, `paths = [..]` with `strategy`, `language`, or `package_manager`".to_string());
        }
        if self.auto == Some(false) {
            out.push("`auto = false` does nothing: remove the rule".to_string());
        }
        if self.paths.is_some() != self.strategy.is_some() {
            out.push("`paths` and `strategy` go together: `paths` says which files, `strategy` how they are merged".to_string());
        }
        if self.directories.is_some() && self.paths.is_some() || self.directories.is_some() && self.language.is_some() {
            out.push("`directories` goes with `auto` or `package_manager`; a `paths` rule writes the directory in its patterns".to_string());
        }
        for d in self.directories.iter().flatten() {
            if !d.starts_with('/') {
                out.push(format!("directory `{d}` must be a literal path starting with `/`"));
            }
        }
        if self.paths.as_ref().is_some_and(|p| p.is_empty() || p.iter().any(|x| x.is_empty() || x.starts_with('/'))) {
            out.push("`paths` are patterns from the repository root, written without a leading `/`".to_string());
        }
        if let Some(l) = &self.language {
            if !LANGUAGES.contains(&l.as_str()) {
                out.push(format!("language `{l}` has no strategy: use one of {}", LANGUAGES.join(", ")));
            }
        }
        if let Some(m) = &self.package_manager {
            if !PACKAGE_MANAGERS.contains(&m.as_str()) {
                out.push(format!("package manager `{m}` is not known: use one of {}", PACKAGE_MANAGERS.join(", ")));
            }
        }
        out
    }
}

/// Which pull requests a freeze holds back, or a merge schedule governs. Every field that is given
/// must hold; a list holds when any one of its entries fits. Left out, a field asks nothing.
///
/// - `base`: the base branch matches one of these globs (`main`, `release/*`; `*` is any run of
///   characters, `?` one character; case matters, as it does on GitHub).
/// - `labels`: the pull request carries one of these labels (case does not matter).
/// - `without_labels`: it carries none of them.
/// - `authors`: its author is one of these accounts (case does not matter).
/// - `without_authors`: its author is none of them.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Select {
    pub base: Option<Vec<String>>,
    pub labels: Option<Vec<String>>,
    pub without_labels: Option<Vec<String>>,
    pub authors: Option<Vec<String>>,
    pub without_authors: Option<Vec<String>>,
}

/// Days of the week, written once or as a list: `"Mon-Fri"`, `["Mon-Wed", "Sat"]`. A range that
/// ends before it starts wraps the weekend (`"Fri-Mon"`).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Days {
    One(String),
    Many(Vec<String>),
}

impl Days {
    pub fn entries(&self) -> Vec<&str> {
        match self {
            Days::One(d) => vec![d.as_str()],
            Days::Many(l) => l.iter().map(String::as_str).collect(),
        }
    }
}

/// Glob patterns that select files: a file matches when an `include` pattern matches it and no
/// `exclude` pattern does (`merge-queue/src/scopes.rs` says which glob syntax).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct Patterns {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
}

/// Scopes: names for the areas of a repository a pull request touches. With none declared the
/// queue behaves as it did before scopes existed. Scopes decide which pull requests are batched
/// together and what CI is told; with `mode = "parallel"` or `"isolated"` they also say which
/// batches are independent (tested at the same time and landed apart), and `capacities` and
/// `group_batches` work with the same names.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct Scopes {
    /// false turns scopes off altogether, whatever else is set here.
    pub enabled: bool,
    /// Scope name to the files it covers. Absent: no file source. Present and empty: pull requests
    /// are batched by the directories they change.
    pub files: Option<BTreeMap<String, Patterns>>,
    /// Expect scopes uploaded by CI (a file in the head commit or a check run, below). The queue
    /// waits for the upload of each head commit.
    pub manual: bool,
    /// The id of the GitHub App whose check run (`manual_check`) is trusted as an upload. Needed
    /// when `manual` has no `files` beside it: then the upload is the only source of scopes and
    /// must not be something the pull request's author can write. 0: none.
    pub manual_app_id: u64,
    /// How long a pull request may wait for the upload of its head commit before it counts as
    /// touching everything (CI is then told to run it all). The queue asks again meanwhile, less
    /// often each time.
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub manual_wait_secs: u64,
    /// Path in the pull request's head commit of an upload (JSON: `scopes`, `all_scopes`).
    pub manual_file: String,
    /// Name of a check run on the head commit whose summary holds an upload.
    pub manual_check: String,
    /// Files that affect every scope: a pull request that changes one is a barrier. Needs a file
    /// source and at least one `include`.
    pub barrier_files: Patterns,
    /// The scope CI sees on a build of a queue batch; a pull request cannot carry it.
    pub merge_queue_scope: String,
    /// The scope given to a pull request that changes a file no pattern matches. Empty: none.
    pub outside_scope: String,
    /// Publish each batch's metadata (pull requests, scopes, base) as a git note on the batch's
    /// test commit, on `refs/notes/<this>/<base branch>` (e.g. `ci-pool`: one ref for each queue).
    /// Empty: do not publish.
    pub notes_ref: String,
}

impl Default for Scopes {
    fn default() -> Scopes {
        Scopes {
            enabled: true,
            files: None,
            manual: false,
            manual_app_id: 0,
            manual_wait_secs: 1800,
            manual_file: ".ci-pool/scopes.json".into(),
            manual_check: "ci-pool scopes".into(),
            barrier_files: Patterns::default(),
            merge_queue_scope: "merge-queue".into(),
            outside_scope: "other".into(),
            notes_ref: String::new(),
        }
    }
}

/// What a pull request has to meet, besides carrying the label, at one point of its way:
/// to enter the queue (`[enter]`) or to land (`[land]`). Every key left at its default asks
/// nothing; what GitHub's own branch protection demands is read separately and stays asked.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct Requirements {
    /// Labels the pull request must all carry.
    pub labels: Vec<String>,
    /// Labels it must not carry (any one keeps it out).
    pub blocking_labels: Vec<String>,
    /// Approvals needed, counted from people who may write to the repository (0: not asked).
    pub approvals: u32,
    /// An approval given before the latest push still counts (default: it does not).
    pub approvals_survive_pushes: bool,
    /// No reviewer whose latest word is "changes requested".
    pub no_changes_requested: bool,
    /// Checks (a name, or `{ name, app_id }`) that must have succeeded; skipped and neutral do
    /// not count. At `[land]` they are read on the tested result.
    pub checks: Vec<CheckSpec>,
    /// Base branches the queue takes pull requests for (empty: all it serves).
    pub bases: Vec<String>,
    /// Authors allowed: a login or `@org/team` (empty: anyone).
    pub authors: Vec<String>,
    /// Authors kept out: a login or `@org/team`.
    pub exclude_authors: Vec<String>,
    /// Globs (`src/**`, `*.md`, `{a,b}/x`): at least one changed file must match one.
    pub paths: Vec<String>,
    /// Globs: no changed file may match any.
    pub exclude_paths: Vec<String>,
    /// Seconds a pull request must have been open (0: not asked).
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub min_age_secs: u64,
    /// Seconds a pull request must have gone without any update, a push, a comment or a label (0: not asked). The queue's own status comment is an update too: ask it in `[queue.enter]`.
    pub min_idle_secs: u64,
    /// Head branch names allowed (empty: any).
    pub heads: Vec<String>,
    /// Pull request numbers the queue takes (empty: any number).
    pub numbers: Vec<u64>,
    /// Milestones (by title) it must be in, one of them (empty: not asked).
    pub milestones: Vec<String>,
    /// Logins it must be assigned to, at least one of them (empty: not asked).
    pub assignees: Vec<String>,
    /// Its head must be in this repository, not a fork.
    pub no_forks: bool,
    /// Its conversation must not be locked.
    pub not_locked: bool,
    /// Nobody (person or team) may still be asked for a review.
    pub no_review_requested: bool,
    /// The most files it may change (0: not asked). The count of the pull request, not of the files listed.
    pub max_files: u32,
    /// The most lines it may add (0: not asked).
    pub max_added_lines: u32,
    /// The most lines it may delete (0: not asked).
    pub max_deleted_lines: u32,
    /// The most lines it may add and delete together (0: not asked).
    pub max_changed_lines: u32,
    /// The fewest files it must change (0: not asked).
    pub min_files: u32,
    /// The fewest lines it must add (0: not asked).
    pub min_added_lines: u32,
    /// The fewest lines it must delete (0: not asked).
    pub min_deleted_lines: u32,
    /// The fewest lines it must add and delete together (0: not asked).
    pub min_changed_lines: u32,
    /// The first line of every commit must match this regular expression (Rust `regex` syntax),
    /// for example `^(feat|fix|docs)(\\(.+\\))?: ` for conventional commits.
    pub commit_message_regex: Option<String>,
    /// No commit's first line may start with `fixup!`, `squash!` or `amend!`.
    pub no_fixup_commits: bool,
    /// The git author's name of every commit must match this regular expression (the name in the
    /// commit, not the GitHub login).
    pub commit_author_regex: Option<String>,
    /// The git author's email of every commit must match this regular expression.
    pub commit_author_email_regex: Option<String>,
    /// The git committer's name of every commit must match this regular expression.
    pub commit_committer_regex: Option<String>,
    /// The git committer's email of every commit must match this regular expression.
    pub commit_committer_email_regex: Option<String>,
    /// Environments whose latest deployment of the pull request's head commit must have succeeded
    /// (a deployment still running waits; one that failed or errored does not meet it).
    pub deployments: Vec<String>,
}

impl Requirements {
    /// Whether any limit on the size of the change is set.
    pub fn sized(&self) -> bool {
        self.max_files > 0 || self.max_added_lines > 0 || self.max_deleted_lines > 0 || self.max_changed_lines > 0 || self.min_files > 0 || self.min_added_lines > 0 || self.min_deleted_lines > 0 || self.min_changed_lines > 0
    }

    /// Whether the commits of the pull request have to be read.
    pub fn judges_commits(&self) -> bool {
        self.commit_message_regex.is_some() || self.no_fixup_commits || self.commit_author_regex.is_some() || self.commit_author_email_regex.is_some() || self.commit_committer_regex.is_some() || self.commit_committer_email_regex.is_some()
    }
}

/// "A change under `when_touched` must come with a change under `also_touched`" (a changelog
/// entry with source changes, a test with a fix).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct PathsTogether {
    pub when_touched: Vec<String>,
    pub also_touched: Vec<String>,
}

/// How the verdict of the merge protections is reported.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum ReportingMethod {
    /// A check run on the head commit.
    #[default]
    CheckRuns,
    /// A deployment status (one that GitHub's branch protection can require too).
    Deployments,
}

/// The merge protections: named switches with a fixed meaning, reported on every open pull
/// request as one check run (or deployment) and one comment. Switches left off ask nothing.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct Protections {
    /// Hold a pull request whose description has a `Merge-After: <ISO time>` line until that time.
    pub merge_after: bool,
    /// The title must be at least this long (0: not asked).
    pub title_min_length: u32,
    /// The title must match this regular expression (Rust `regex` syntax).
    pub title_regex: Option<String>,
    /// The description must be at least this long (0: not asked).
    pub body_min_length: u32,
    /// Changes that must come together.
    pub together: Vec<PathsTogether>,
    /// Queue a pull request by itself (add the label) once it meets `[enter]` and the protections.
    pub auto_queue: bool,
    pub reporting_method: ReportingMethod,
    /// Write the report as the one comment of the pull request (off: the check run alone).
    pub post_comment: bool,
}

impl Default for Protections {
    fn default() -> Protections {
        Protections { merge_after: false, title_min_length: 0, title_regex: None, body_min_length: 0, together: Vec::new(), auto_queue: false, reporting_method: ReportingMethod::CheckRuns, post_comment: false }
    }
}

/// Which branch protection conditions the queue asks of a pull request, and when.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum InjectionMode {
    /// What the base branch's protection and rulesets demand is asked to queue and to merge.
    #[default]
    Queue,
    /// Asked only to merge: a pull request may enter the queue before it has its review.
    Merge,
    /// Not asked at all (for a queue that lands with an account the protection lets through).
    None,
}

/// `[[queue.freeze]]`: from `starts` to `ends` the pull requests it is about are tested as usual
/// but not merged, except those that meet `except`. The pull requests it is about are those that
/// meet every given field of `base`, `labels`, `without_labels`, `authors` and `without_authors`
/// (none given: all of them). Freezes can also be made with `ci-pool queue freeze create`; this
/// is the same thing written in the config. `ends` is not part of the freeze: at that minute it is
/// over.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Freeze {
    /// Names the freeze wherever the queue says it is holding something back. Required.
    pub reason: Option<String>,
    /// When it begins, read in `timezone` (`2026-12-24T18:00:00`). Left out: it has begun.
    pub starts: Option<String>,
    /// When it ends (that minute is no longer frozen). Left out: it lasts until the entry is removed.
    pub ends: Option<String>,
    /// The time zone `starts` and `ends` are read in: `UTC` (the default), a fixed offset such as
    /// `+05:30`, or any name of the IANA time zone database (`Europe/Paris`, `Africa/Cairo`, ...;
    /// `ci-pool queue zones` lists them).
    pub timezone: Option<String>,
    /// The repositories (`owner/name`) it holds back. Left out: every repository of the queue.
    pub repos: Option<Vec<String>>,
    /// The base branches it holds back, as globs (`main`, `release/*`).
    pub base: Option<Vec<String>>,
    /// Hold back only pull requests that carry one of these labels.
    pub labels: Option<Vec<String>>,
    /// Do not hold back pull requests that carry any of these labels.
    pub without_labels: Option<Vec<String>>,
    /// Hold back only pull requests by these authors.
    pub authors: Option<Vec<String>>,
    /// Do not hold back pull requests by these authors.
    pub without_authors: Option<Vec<String>>,
    /// A pull request that meets every given field of this goes through the freeze (`labels = ["hotfix"]`).
    pub except: Option<Select>,
}

impl Freeze {
    /// The pull requests it holds back.
    pub fn scope(&self) -> Select {
        Select { base: self.base.clone(), labels: self.labels.clone(), without_labels: self.without_labels.clone(), authors: self.authors.clone(), without_authors: self.without_authors.clone() }
    }
}

/// `[[queue.schedule]]`: a rule that says when some pull requests may land. The pull requests it
/// governs are those that meet every given field of `base`, `labels`, `without_labels`, `authors`
/// and `without_authors` (none given: all of them); the first rule that governs a pull request is
/// the one that counts. Outside the window the rule names, the pull request stays in the queue and
/// is tested, but does not land. The window is `days`, `hours` and the span from `starts` to
/// `ends`, all in `timezone`; every one that is given must hold, and at least one is needed.
/// Every end is the minute at which the window has just closed: `hours = "09:00-17:00"` holds
/// until 16:59:59, and `ends = "2026-12-26T00:00"` is the first moment after the span.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    /// A name for the rule, shown where the queue says a pull request waits for its window.
    pub name: Option<String>,
    /// The repositories (`owner/name`) it governs. Left out: every repository of the queue.
    pub repos: Option<Vec<String>>,
    /// The base branches it governs, as globs (`main`, `release/*`).
    pub base: Option<Vec<String>>,
    /// Govern only pull requests that carry one of these labels.
    pub labels: Option<Vec<String>>,
    /// Do not govern pull requests that carry any of these labels (`["hotfix"]`: they land at any hour).
    pub without_labels: Option<Vec<String>>,
    /// Govern only pull requests by these authors.
    pub authors: Option<Vec<String>>,
    /// Do not govern pull requests by these authors.
    pub without_authors: Option<Vec<String>>,
    /// The days on which the window is open: `"Mon-Fri"`, `["Mon-Wed", "Sat"]`. A window that
    /// crosses midnight belongs to the day it starts on. Left out: every day.
    pub days: Option<Days>,
    /// The hours of the day: `"09:00-17:00"`, which may cross midnight (`"22:00-02:00"`); `24:00`
    /// is allowed as an end. Left out: the whole day.
    pub hours: Option<String>,
    /// The time zone of `days`, `hours`, `starts` and `ends`: `UTC` (the default), a fixed offset,
    /// or a name of the IANA time zone database.
    pub timezone: Option<String>,
    /// The window is closed before this moment (`2026-12-24T18:00`).
    pub starts: Option<String>,
    /// The window is closed from this moment on.
    pub ends: Option<String>,
}

impl Schedule {
    /// The pull requests it governs.
    pub fn scope(&self) -> Select {
        Select { base: self.base.clone(), labels: self.labels.clone(), without_labels: self.without_labels.clone(), authors: self.authors.clone(), without_authors: self.without_authors.clone() }
    }
}

/// The app id GitHub Actions' check runs carry (the `github-actions` app).
pub const ACTIONS_APP_ID: u64 = 15368;

impl Scopes {
    /// Whether any scope can be known: files declare some, or CI uploads them. What `mode = "parallel"`
    /// and `"isolated"` need.
    pub fn declared(&self) -> bool {
        self.enabled && (self.files.as_ref().is_some_and(|f| !f.is_empty()) || self.manual)
    }
    /// What is wrong with these settings that needs no glob engine (the pool's Linux half reads
    /// them too): each problem names the key and how to fix it.
    pub fn check(&self) -> Result<(), String> {
        let all = self.files.iter().flatten().flat_map(|(k, p)| p.include.iter().chain(&p.exclude).map(move |g| (format!("queue.scopes.files.{k}"), g))).chain(self.barrier_files.include.iter().chain(&self.barrier_files.exclude).map(|g| ("queue.scopes.barrier_files".to_string(), g)));
        for (key, g) in all {
            if g.starts_with('/') || g.starts_with("./") || g.starts_with('!') {
                return Err(format!("{key}: pattern `{g}` can never match | write it relative to the repository root without a leading `/`, `./` or `!` (`!` is not negation: use `exclude`)"));
            }
            if g.is_empty() {
                return Err(format!("{key}: an empty pattern | remove it"));
            }
        }
        if let Some((k, _)) = self.files.iter().flatten().find(|(_, p)| p.include.is_empty()) {
            return Err(format!("queue.scopes.files.{k}: a scope with no `include` matches no file | add an include pattern, or remove the scope"));
        }
        if self.manual_app_id == ACTIONS_APP_ID {
            return Err(format!("queue.scopes.manual_app_id: {ACTIONS_APP_ID} is GitHub Actions itself, so any workflow of the repository, a pull request's own included, could write the check run the queue believes | create a GitHub App of your own for the check run and give its id"));
        }
        let b = &self.barrier_files;
        if (!b.include.is_empty() || !b.exclude.is_empty()) && (b.include.is_empty() || self.files.is_none()) {
            return Err("queue.scopes.barrier_files needs at least one include and a files source | add an include, or declare `files`".into());
        }
        if self.enabled && self.manual && self.files.is_none() && self.manual_app_id == 0 {
            return Err("queue.scopes.manual without `files` needs manual_app_id | set manual_app_id to the id of the GitHub App whose check run uploads the scopes: an upload the pull request's author could write would let them skip jobs".into());
        }
        if let Some((k, _)) = self.files.iter().flatten().find(|(k, _)| **k == self.merge_queue_scope) {
            return Err(format!("queue.scopes.files.{k}: a pull request cannot carry the merge queue scope | rename one of them (merge_queue_scope)"));
        }
        Ok(())
    }
}

// How big the next batch is.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum BatchSizing {
    // As many as `batch_max`: every ready pull request up to it.
    #[default]
    Fixed,
    // The queue spread over the checks that are free: batches stay near `batch_min` while the queue is light and grow toward `batch_max` as it backs up.
    Backlog,
    // Like `backlog`, and the largest size allowed is lowered after a batch failed and raised again after batches passed, between `batch_min` and `batch_max`.
    Results,
}

// What is done with a batch that failed.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum Split {
    // Cut it in two halves, tested one after the other.
    #[default]
    Bisect,
    // Set the last pull request aside, cut the others into as many equal parts as there are checks, and test each part on top of the parts before it, all at once; the first that fails holds the culprit.
    Multiway,
    // Every pull request is its own part: tested one on top of the other, the first that fails is the culprit.
    OneByOne,
}

// How batches depend on each other.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    // One ordered line: every batch is tested on top of the one before it.
    #[default]
    Serial,
    // Batches that share no scope are tested and landed at the same time; those that share one stand behind each other. Needs scopes (`scopes.files` or `scopes.manual`). Batches with no scope in common land without having been tested together.
    Parallel,
    // Every batch is tested on the base alone and landed on its own. Needs scopes (`scopes.files` or `scopes.manual`) and `max_parallel_checks` above 1. Batches with no scope in common land without having been tested together; one that shares a scope with a batch that landed is built again.
    Isolated,
}

/// The value of a priority named by a word.
pub const LOW: u32 = 1000;
pub const MEDIUM: u32 = 2000;
pub const HIGH: u32 = 3000;
/// The highest number a priority may be; the lowest is 1.
pub const PRIORITY_MAX: u32 = 10000;
/// How many priority rules a queue may have.
pub const RULES_MAX: usize = 50;

/// A priority: `low` (1000), `medium` (2000), `high` (3000), or a number from 1 to 10000. The
/// higher the number, the sooner the pull request is taken.
#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Priority {
    Number(u32),
    Name(String),
}

impl Priority {
    pub fn value(&self) -> Result<u32, String> {
        match self {
            Priority::Number(n) if (1..=PRIORITY_MAX).contains(n) => Ok(*n),
            Priority::Number(n) => Err(format!("{n} is not a priority: use low, medium, high or a number from 1 to {PRIORITY_MAX}")),
            Priority::Name(s) => match s.to_ascii_lowercase().as_str() {
                "low" => Ok(LOW),
                "medium" => Ok(MEDIUM),
                "high" => Ok(HIGH),
                _ => Err(format!("\"{s}\" is not a priority: use low, medium, high or a number from 1 to {PRIORITY_MAX}")),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Perm {
    None,
    Read,
    Triage,
    Write,
    Maintain,
    Admin,
}

impl Perm {
    /// GitHub's role name (`read`, `triage`, `write`, `maintain`, `admin`; the older `pull` and `push` too).
    pub fn parse(s: &str) -> Option<Perm> {
        Some(match s.to_lowercase().as_str() {
            "none" => Perm::None,
            "read" | "pull" => Perm::Read,
            "triage" => Perm::Triage,
            "write" | "push" => Perm::Write,
            "maintain" => Perm::Maintain,
            "admin" => Perm::Admin,
            _ => return None,
        })
    }
    pub fn word(self) -> &'static str {
        ["none", "read", "triage", "write", "maintain", "admin"][self as usize]
    }
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum Reviewers {
    All(bool),
    Named(Vec<String>),
}

impl Default for Reviewers {
    fn default() -> Self { Self::All(true) }
}

impl Reviewers {
    pub fn includes(&self, login: &str) -> bool {
        match self {
            Self::All(all) => *all,
            Self::Named(users) => users.iter().any(|user| user.eq_ignore_ascii_case(login)),
        }
    }
}

/// One priority rule. A pull request gets the priority of the first rule, in the order written,
/// whose conditions all hold; a pull request no rule matches gets `medium`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PriorityRule {
    /// A name for people (it shows in the pull request's status); it changes nothing.
    pub name: Option<String>,
    /// The priority this rule gives. Default `medium`.
    pub priority: Option<Priority>,
    /// Condition: the pull request has a label that matches (`*` stands for any run of characters, `?` for one; case is ignored).
    pub label: Option<String>,
    /// Condition: the pull request's author matches (same wildcards, case ignored).
    pub author: Option<String>,
    /// Condition: the pull request's title matches (same wildcards, case ignored; `*fix*` is a title that contains `fix`).
    pub title: Option<String>,
    /// Condition: at least one file the pull request changes matches (same wildcards, `src/*` is everything under `src/`; case counts).
    pub files: Option<String>,
    /// When a pull request that matches this rule enters the queue with a higher priority than every pull request of the batch under test: stop that test and test this one first (the CI time already spent on the batch is lost), or wait behind it. Default false. Only a rule that has a `label` condition may set it: a label needs rights on the repository, while the title, the files and the author are in the author's hands.
    pub allow_checks_interruption: Option<bool>,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum DismissWhen {
    #[default]
    ContentChanged,
    Always,
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "Queue"))]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// Off: `ci-pool queue` only says what it would do. On: the supervisor lands pull requests.
    pub enabled: bool,
    pub label: String,
    /// The most pull requests one batch holds (1-128).
    pub batch_max: usize,
    /// The fewest a batch is sized to when `batch_sizing` is not `fixed` (1 to `batch_max`).
    pub batch_min: usize,
    /// How the size of the next batch is chosen: `fixed`, `backlog` or `results`.
    pub batch_sizing: BatchSizing,
    /// How long a batch that has not reached its size waits for more pull requests before it is tested with what it has, counted from the first pull request that could be in it. 0: no wait.
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub batch_max_wait_secs: u64,
    /// What is done with a failed batch: `bisect`, `multiway` or `one-by-one`.
    pub split: Split,
    /// The most rounds of splitting a failed batch gets: the pull requests of a part that still fails after that leave the queue. 0: a failed batch is not split, all its pull requests leave. Unset: split until the culprit is alone.
    pub batch_max_failure_resolution_attempts: Option<u32>,
    /// How many batches are tested at the same time (1-128): a batch is built on top of the one ahead and tested while it still runs. 1: one batch at a time.
    pub max_parallel_checks: usize,
    /// Let the number of batches tested at once follow the runners the pool has free (never above `max_parallel_checks`). Only inside the supervisor, which knows them.
    pub parallel_checks_follow_pool: bool,
    /// How batches depend on each other: `serial`, `parallel` or `isolated`. In `parallel` and `isolated` batches with no scope in common land without having been tested together (each batch passed on the base it was built on; one that shares a scope with a batch that landed is built again): both need scopes (`scopes.files` or `scopes.manual`).
    pub mode: Mode,
    /// A batch that passes also lands the batches under it in its own line, without waiting for their own test. Only those: a batch above it that does not land with it counts for nothing. One under it that has not finished is covered when it names no scope or when the passes between it and the landing batch name every scope it touches; one that failed is covered only by passes naming every scope it touches, and with no scope information a failed batch stays failed.
    pub skip_intermediate_results: bool,
    /// Fill a batch with pull requests that touch the same scope, else the same top directory, and never take one ahead of a higher priority.
    pub group_batches: bool,
    /// Scopes: batching by the areas of the repository a pull request touches. `files` names them by path patterns (`*`, `**`, `?`, `{a,b}`); a pull request is in every scope one of its changed files (a rename counts at both paths) matches. `barrier_files` are the files that touch every scope. `mode`, `capacities` and `group_batches` work with them. The same scopes tell CI about each batch (`notes_ref`).
    pub scopes: Scopes,
    /// How many batches may be tested at the same time in a scope: a name or a pattern (`*`, `?`, `[`, `{`); the exact name wins, and when several patterns match the smallest number counts.
    pub capacities: BTreeMap<String, u32>,
    /// The same for every scope `capacities` does not name. 0: no limit.
    pub default_capacity: u32,
    /// A part of a split starts knowing which checks failed in the batch it comes from, and when one of them fails again its other runs are stopped and the part counts as failed at once. Only once the failure has had its `retries`: a failure that may still be run again is not a verdict. A part stopped early is not remembered as red.
    pub fail_first: bool,
    /// Checks that Fail First never uses to judge a part (their order or result depends on the other jobs).
    pub fail_first_skip: Vec<String>,
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub timeout_secs: u64,
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub no_ci_secs: u64,
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub poll_secs: u64,
    /// How often a repository with no queue open is looked at for queue branches an earlier run left
    /// (one repository a pass at most); 0: only when a queue closes.
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub sweep_secs: u64,
    /// The requests a minute the queue may spend on its first look at pull requests it has not seen
    /// (all queues of the process share it), kept under GitHub's secondary limit. A pull request
    /// not looked at yet waits and says so.
    pub requests_per_minute: u32,
    pub skip_identical: bool,
    /// Treat content CI already failed on as failed, without a rerun (saves one run per bisection). Only a red that is still red after the `retries` allowed is remembered, so with `retries = 0` a single flaky red is remembered and ejects the pull request: set `retries`, or leave this off, where CI is flaky.
    pub reuse_red: bool,
    /// A red batch has its failed jobs run again this many times before it is split or ejected.
    /// 0: no rerun, so one flaky red ejects.
    pub retries: u32,
    /// Show where each pull request stands: a check run, labels, one comment kept up to date.
    pub show_state: bool,
    /// Label on a pull request while it is in the queue. Empty: none.
    pub queued_label: String,
    /// Label on a pull request while its batch is tested (kept while the batch is split). Empty: none.
    pub checking_label: String,
    /// Label on a pull request the queue took out. Empty: none.
    pub dequeued_label: String,
    /// How many comments the queue writes on a pull request (always the same one, edited in
    /// place): `all` from the moment it is queued, `outcomes` only when it merged or was taken
    /// out, `none`.
    pub status_comments: StatusComments,
    /// Write a check run too. GitHub lets only an App token do it; with a personal token the
    /// queue says so once and keeps to its commit status.
    pub check_run: bool,
    /// Read comments on open pull requests for commands (`@<bot_name> queue`). Off by default:
    /// anyone with write access could then drive the queue from a comment.
    pub commands: bool,
    /// The name a command comment starts with, after the `@`. Empty: the account the token
    /// belongs to.
    pub bot_name: String,
    /// The lowest repository permission that may run a command: `none`, `read`, `triage`, `write`,
    /// `maintain` or `admin`.
    pub commands_permission: String,
    /// The lowest permission per command, replacing `commands_permission`; `anyone` removes the
    /// restriction for that command.
    pub command_permissions: BTreeMap<String, String>,
    /// Commands the author of a pull request from a fork may run on it without write access.
    pub fork_author_commands: Vec<String>,
    /// The most writes (labels, branch updates, reviewers, dispatches, comments, reactions, refs)
    /// the commands and switches make in a minute on one repository. What is over is kept and
    /// written on the next passes. The queue's own writes (merging, its test branches, its check
    /// run) are outside this budget.
    pub writes_per_minute: u32,
    /// The same in an hour: kept under GitHub's 500 content-creating requests an hour.
    pub writes_per_hour: u32,
    /// Commands one person may have run in ten minutes, across the repository. What is over is
    /// refused (one 👎 a window), not postponed.
    pub commands_per_ten_minutes: u32,
    /// The same for the author of a fork's pull request who has no write access.
    pub fork_author_commands_per_ten_minutes: u32,
    /// Let `copy` take a fork's pull request: its content is then written to a branch of this
    /// repository with the bot's token. Off by default: such a `copy` is refused.
    pub copy_fork_pull_requests: bool,
    /// Post, on each open pull request that carries the queue's label, a comment with the check
    /// boxes "Queue this pull request once it meets the queue conditions" and "Requeue this pull
    /// request". Off by default. Whoever ticks a box is taken to have write access (GitHub does
    /// not say who), so a command whose permission is set higher than `write` is never run by a box.
    pub queue_controls_comment: bool,
    /// With `queue_controls_comment`: the same comment (one box, "Queue this pull request once it
    /// meets the queue conditions") also on open pull requests that do not carry the queue's label
    /// yet, at most `CONTROLS_UNLABELLED_MAX` new ones in a pass. Off by default: the queue writes
    /// to a pull request nobody asked it to touch only when this is on. Ticking asks for the queue
    /// and the entry rules still decide.
    pub queue_controls_unlabelled: bool,
    /// Fixed switches, each one action on one event, all off by default (merge-queue/src/switches.rs).
    /// Delete a pull request's head branch after the queue landed it.
    pub delete_head_after_landing: bool,
    /// Labels added or removed when a pull request enters the queue, leaves it without
    /// merging, or lands.
    pub enter_add: Vec<String>,
    pub enter_remove: Vec<String>,
    pub leave_add: Vec<String>,
    pub leave_remove: Vec<String>,
    pub land_add: Vec<String>,
    pub land_remove: Vec<String>,
    pub enter_toggle: Vec<String>,
    pub leave_toggle: Vec<String>,
    pub land_toggle: Vec<String>,
    pub enter_remove_all: bool,
    pub leave_remove_all: bool,
    pub land_remove_all: bool,
    /// Comment on a pull request when it starts to conflict with its base. Empty: none.
    pub comment_on_conflict: String,
    /// Optional pull request templates. Empty keeps the source title with its suffix and the source body with attribution.
    pub copy_title: String,
    pub copy_body: String,
    pub backport_title: String,
    pub backport_body: String,
    /// Ask these users (and teams) for review when a pull request is opened against a served
    /// branch. Empty: nobody.
    pub review_users: Vec<String>,
    pub review_teams: Vec<String>,
    /// Draw individual reviewers from these teams, alongside review_users.
    /// A conflict between the change and the target branch does not stop a backport: the files that conflict are left as the target has them and named in the reply. Off by default: a conflicted backport is refused.
    pub backport_ignore_conflicts: bool,
    /// Labels put on a backport pull request whose change did not apply fully. Empty: none.
    pub backport_label_conflicts: Vec<String>,
    /// How a file that both sides changed is settled: `theirs` takes the pull request's version, `ours` leaves the target's. Empty (the default) refuses the backport while anything conflicts.
    pub backport_merge_conflict_style: String,
    /// The result of a backport that a switch started (the pull requests opened, the conflicts) is also posted as one comment on the source pull request. The reply of a `backport` command already says it.
    pub backport_report_mode: bool,
    pub review_member_teams: Vec<String>,
    /// Number of people to sample by weight. Zero requests all eligible people.
    pub review_random_count: u32,
    /// Enable review dismissal on new commits. Each selection accepts true, false or a list of logins.
    pub dismiss_stale_reviews: bool,
    pub dismiss_approvals: Reviewers,
    pub dismiss_change_requests: Reviewers,
    pub dismiss_message: String,
    pub dismiss_when: DismissWhen,
    /// Assign the author of a pull request to it when it is opened.
    pub assign_author_on_open: bool,
    /// Users by event (opened, entered, left, landed, conflicts or new_commits).
    pub assign_users: BTreeMap<String, Vec<String>>,
    pub unassign_users: BTreeMap<String, Vec<String>>,
    /// Turn a pull request into a draft when it starts to conflict with its base.
    pub draft_on_conflict: bool,
    /// Workflows to dispatch after landing. A single file name also works. The ref defaults to the base branch.
    pub dispatch_on_landing: Dispatch,
    /// What a pull request has to meet, besides carrying the label, to enter the queue.
    pub enter: Requirements,
    /// What it has to meet to land (checks are read on the tested result).
    pub land: Requirements,
    pub branch_protection_injection_mode: InjectionMode,
    pub protections: Protections,
    /// Where each queue event is posted as JSON (docs/notifications.md). Empty: nowhere.
    pub notify_url: String,
    /// A Slack incoming webhook: each queue event posted as `{"text": "..."}`. Empty: none.
    pub notify_slack_url: String,
    /// A command run for each queue event, with the event's JSON on its standard input and its
    /// name in `CI_POOL_EVENT`. Empty: none.
    pub notify_command: String,
    /// The events notified: entered, started, ended, retried, split, landed, left, frozen,
    /// thawed, conflict, freeze_ended, holds_reset. Empty: every one.
    pub notify_events: Vec<NotifyEvent>,
    /// HOST:PORT of a DogStatsD server (a Datadog agent): every minute the queue sends its numbers
    /// of the last day there as gauges, as `ci-pool queue --stats --dogstatsd` prints them. Empty: none.
    pub dogstatsd: String,
    /// GitHub refused to move the base branch (for a reason other than "it moved"): this many
    /// refusals in a row are asked again at the next pass before any wait. 0: wait from the first.
    pub refusal_grace: u32,
    /// The first wait after the grace, in seconds; it doubles with each refusal, up to `refusal_cap_secs`.
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub refusal_wait_secs: u64,
    #[serde(deserialize_with = "span::secs")]
    #[cfg_attr(feature = "schema", schemars(schema_with = "span::secs_schema"))]
    pub refusal_cap_secs: u64,
    /// Set the limit of `timeout_secs` from this queue's own CI times: the 95th percentile of its
    /// last finished batches plus half of it. With too few of them in its event log: no limit.
    pub timeout_auto: bool,
    /// What the names of the queue's branches start with: `<prefix>build/<base>`, `<prefix>test/<base>`.
    /// Not empty and not starting with `refs/`.
    pub branch_prefix: String,
    /// The comment of a pull request taken out ends with a checkbox; ticking it puts the queue's
    /// label back. Needs `status_comments` other than `none`.
    pub requeue_checkbox: bool,
    /// What lands: `merge` (a merge commit per pull request), `squash` (one new commit per pull
    /// request), `merge-batch` (a merge commit per pull request and one for the batch), `rebase` and
    /// `fast-forward` (the pull request's branch rebased onto the base by GitHub when it is behind,
    /// its head lands; these two need `batch_max = 1`). The tested commit is always what lands.
    pub merge_method: MergeMethod,
    /// Take the merge method from the repository instead of `merge_method`: the first of `merge`,
    /// `squash`, `rebase` that the repository allows. Needs `batch_max = 1` when only `rebase` is allowed.
    pub merge_method_from_repository: bool,
    /// Rebase each pull request onto the base before it is merged (with `merge`: linear branches
    /// joined by merge commits). Needs `batch_max = 1`; `rebase` and `fast-forward` do it anyway.
    pub update_method_rebase: bool,
    /// Title of the commits the queue writes (merge commits, squashed commits). Variables: {title}
    /// {body} {number} {author} {co_authors} {approved_by} {merged_by} {base} {batch}. Empty: the
    /// merge method's own, `Merge #{number} into {base}` for a merge commit and `{title} (#{number})`
    /// for a squash, whose body is then `{body}` and `{co_authors}` unless `commit_body` is set.
    pub commit_title: String,
    /// With an empty `commit_title`, write the title the repository's own setting for the method
    /// asks for (the pull request's title with its number, or the merge message) instead of the
    /// method's own.
    pub commit_title_from_repository: bool,
    /// Body of those commits, the same variables; empty: none. {co_authors}, {approved_by} and
    /// {merged_by} are trailer lines (`Co-authored-by: ...`), each ending in a newline.
    pub commit_body: String,
    /// With an empty `commit_body`, write the body the repository's own setting for the method
    /// asks for: the pull request's description (`{body}`) when it says so, none otherwise.
    pub commit_body_from_repository: bool,
    /// `always`: a batch under test is stopped and built again when the base branch moves by
    /// someone else's hand. `never`: its runs go on and a red answer counts; a green one is built
    /// again, as only a fast-forward lands.
    pub reset_on_external_merge: ResetOnExternalMerge,
    /// Files two pull requests both changed that the queue merges by itself, so the pull request
    /// is not taken out. Empty: any conflict takes it out. Rules are read in order; the last
    /// rule that names a file wins, except `auto`, which any other rule beats.
    pub conflict_resolvers: Vec<Resolver>,
    /// Rules of one repository (`owner/name`, any case), read after `conflict_resolvers`. An
    /// empty list for a repository ignores `conflict_resolvers` there.
    pub repo_conflict_resolvers: BTreeMap<String, Vec<Resolver>>,
    /// Push the merge commit that settles a conflict into the branch of a pull request that
    /// carries the queue's label (never into a fork, a protected branch, the base or the default
    /// branch): a conflicting pull request has no checks to lose, and gets them from the push.
    /// Only labelled pull requests are looked at, so the cost follows them, not the open ones.
    pub conflict_push: bool,
    /// At most this many pull requests are worked on in one pass (about a minute), oldest label first.
    pub conflict_push_per_pass: usize,
    /// At most this many merge commits are pushed in an hour: each one starts a CI run.
    pub conflict_push_per_hour: usize,
    /// At most this many merge commits are pushed into one pull request's branch in an hour, and
    /// `conflict_push_per_pr_per_day` in a day: a base branch that moves every minute would otherwise
    /// make the same few pull requests take the pushes again and again, each one starting a CI run.
    /// A pull request at its bound waits, and is told why once; the pull requests are taken in turn,
    /// the one tried longest ago first, so none is left out.
    pub conflict_push_per_pr_per_hour: usize,
    /// At most this many merge commits are pushed into one pull request's branch in a day (see `conflict_push_per_pr_per_hour`).
    pub conflict_push_per_pr_per_day: usize,
    /// The requests to GitHub the conflict passes may send in one pass (about a minute), reading the
    /// labelled pull requests included. A pull request is started only while fewer were sent; the
    /// rest waits for the next pass, in order, and at least one is started in every pass.
    pub conflict_requests_per_pass: u64,
    /// The seconds the settling of files may take in one pass (about a minute), batches and pushes
    /// together: a pull request is started only while less was used, the rest waits for the next pass,
    /// and the files of one pull request are left once they have taken this long in all. Waiting for
    /// GitHub is not counted. One file is never allowed more than five seconds.
    pub conflict_seconds_per_pass: u64,
    /// How pull requests outside the queue are merged: with `rebase` the merge commit would not
    /// survive, so nothing is pushed and the author rebases.
    pub conflict_update_method: UpdateMethod,
    /// A pull request with this label is left alone: nothing is resolved or pushed for it. Empty: none.
    pub conflict_skip_label: String,
    /// More conflicting files than this in one pull request: it is left to its author.
    pub conflict_max_files: usize,
    /// A file larger than this many bytes is left to its author: it is read in full, and written back in full.
    /// At most 4 MiB (`CONFLICT_MAX_BYTES_LIMIT`, the most the queue reads of one version of a file): a larger value is refused.
    pub conflict_max_bytes: u64,
    /// How many pull requests the queue writes on in one pass when what every queued one shows
    /// changes at once (a pause, a freeze, a restored file): the rest follow on the passes after, so
    /// thousands of queued pull requests do not meet GitHub's limit on writes (about 80 a minute
    /// for those that create content; a pull request's status is up to four of them). At least 1.
    pub status_writes_per_pass: usize,
    /// Freezes written in the config; more can be made with `ci-pool queue freeze create`.
    pub freeze: Vec<Freeze>,
    /// When pull requests may land (merge schedules).
    pub schedule: Vec<Schedule>,
    /// Which pull request goes first: up to 50 rules, the first whose conditions hold decides the
    /// priority. The queue takes pull requests by priority, then by the time they entered it.
    pub priority_rules: Vec<PriorityRule>,
    /// How many times the test of one batch may be stopped for pull requests of a higher priority
    /// (a rule with `allow_checks_interruption`): after that it runs to its verdict and those go next,
    /// so a steady supply of them cannot starve it. 0: a test is never stopped.
    pub max_interruptions: u32,
    /// Recognise stacked pull requests (a chain where each one's base is the branch of the one
    /// below, written down with `Depends-On: #n` or kept by GitHub's own stacks): labelling the top
    /// one queues the whole stack, which is tested and landed bottom first.
    pub stacks: bool,
    /// A label `<prefix><branch>` on a pull request backports it to `<branch>` once it landed
    /// (`backport-release/1.2`). Empty: off.
    pub backport_label_prefix: String,
}

/// One action of a command or a switch. Which keys are read depends on `action`: `label`
/// (add, remove, remove_all, toggle), `assign` (add_users, remove_users, users),
/// `request_reviews` (users, teams, random_count), `comment` (message), `edit` (draft), `queue`,
/// `dequeue`, `update`, `rebase`, `squash` (commit_message), `backport` and `copy` (branches,
/// title, body, labels, assignees), `delete_head_branch`, `dismiss_reviews` (approved,
/// changes_requested, message, dismiss_when), `github_actions` (workflow, git_ref, inputs).
#[derive(Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields, default)]
pub struct ActionSpec {
    pub action: String,
    pub add: Vec<String>,
    pub remove: Vec<String>,
    pub remove_all: bool,
    pub toggle: Vec<String>,
    pub add_users: Vec<String>,
    pub remove_users: Vec<String>,
    pub users: Vec<String>,
    pub teams: Vec<String>,
    pub member_teams: Vec<String>,
    pub random_count: u32,
    pub message: String,
    pub draft: Option<bool>,
    pub commit_message: String,
    pub branches: Vec<String>,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub approved: Reviewers,
    pub changes_requested: Reviewers,
    pub dismiss_when: DismissWhen,
    pub workflow: String,
    pub git_ref: String,
    pub inputs: BTreeMap<String, String>,
    pub ignore_conflicts: bool,
    pub label_conflicts: Vec<String>,
    pub merge_conflict_style: String,
    pub report_mode: bool,
}

impl Settings {
    /// What is wrong with the settings that schedule batches, in words that say what to write
    /// instead (the syntax of the path patterns is the queue's glob engine's to check). The
    /// pool's config check runs this too, on both halves, so a combination that cannot work is
    /// refused before anything starts.
    pub fn schedule_problem(&self) -> Result<(), String> {
        if self.batch_max > 128 || self.batch_min == 0 || self.batch_min > self.batch_max {
            return Err(format!("queue.batch_min must be from 1 to batch_max ({}), and batch_max at most 128", self.batch_max));
        }
        if self.max_parallel_checks == 0 || self.max_parallel_checks > 128 {
            return Err("queue.max_parallel_checks must be from 1 to 128".into());
        }
        self.scopes.check()?;
        if matches!(self.mode, Mode::Parallel | Mode::Isolated) && !self.scopes.declared() {
            let name = if self.mode == Mode::Parallel { "parallel" } else { "isolated" };
            return Err(format!("queue.mode = \"{name}\" needs scopes, the files of each part of the repository (queue.scopes.files; barrier_files alone name no part) or the scopes CI uploads (queue.scopes.manual): batches with no scope in common land without having been tested together, so which ones they are must be written down | declare [queue.scopes.files.<name>] include = [...], or turn on queue.scopes.manual, or use mode = \"serial\""));
        }
        if self.mode == Mode::Isolated && self.max_parallel_checks < 2 {
            return Err("queue.mode = \"isolated\" tests each batch on the base alone, which only helps with max_parallel_checks above 1".into());
        }
        if self.mode == Mode::Isolated && self.skip_intermediate_results {
            return Err("queue.skip_intermediate_results does not apply to mode = \"isolated\": no batch is tested on top of another there".into());
        }
        if self.capacities.values().any(|n| *n == 0) {
            return Err("queue.capacities: a scope that may hold no batch would never be tested; use 1 or more".into());
        }
        Ok(())
    }
}

/// A base branch as it is written in the name of a branch of the queue. `@` and `%` are written `%40` and `%25`: the
/// test branch of a slot after the first is the test branch of its base and `@` and the slot's number (`slot_branch`),
/// so that of a base that ends in `@1` must not be spelt the same (two queues would write the same branch). Names
/// without either are what they are.
pub fn branch_part(base: &str) -> String {
    base.replace('%', "%25").replace('@', "%40")
}

/// The base a branch name's last part stands for (the inverse of `branch_part`).
pub fn base_of_part(part: &str) -> String {
    part.replace("%40", "@").replace("%25", "%")
}

/// A test branch's last part without the slot it names (`main@2`: `main`; a base's own `@` is written `%40`).
pub fn without_slot(part: &str) -> &str {
    match part.rsplit_once('@') {
        Some((base, n)) if !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => base,
        _ => part,
    }
}

impl Settings {
    /// The branch a batch is built on, for one base branch.
    pub fn build_branch(&self, base: &str) -> String {
        format!("{}build/{}", self.branch_prefix, branch_part(base))
    }
    /// The branch that keeps the merge commit of a landing by merge, from the moment it is made until the base has
    /// moved to it (under a prefix of its own: no branch of one base is the name of another's).
    pub fn land_branch(&self, base: &str) -> String {
        format!("{}land/{}", self.branch_prefix, branch_part(base))
    }
    /// The branch CI tests a batch on: the one push a workflow has to react to.
    pub fn test_branch(&self, base: &str) -> String {
        format!("{}test/{}", self.branch_prefix, branch_part(base))
    }
    /// The `on.push.branches` pattern that covers every test branch of the queue.
    pub fn test_branches(&self) -> String {
        format!("{}test/**", self.branch_prefix)
    }
    /// Why `branch_prefix` cannot name the queue's branches, if it cannot.
    pub fn branch_prefix_problem(&self) -> Option<String> {
        let p = &self.branch_prefix;
        if p.is_empty() || p.starts_with("refs/") || p.starts_with('/') || p.contains("..") || p.chars().any(|c| c.is_whitespace() || "~^:?*[\\".contains(c)) {
            return Some(format!("queue.branch_prefix `{p}` cannot start a branch name: it must not be empty, start with `refs/` or `/`, or hold `..`, spaces or any of ~^:?*[\\ (the default is `merge-queue/`)"));
        }
        None
    }
}

/// The largest `conflict_max_bytes` there can be: the most the settling of a file reads of one version
/// (the queue's guard holds the same number, and a test says so).
pub const CONFLICT_MAX_BYTES_LIMIT: u64 = 4 << 20;

impl Settings {
    /// Every problem in the settings that serde cannot see, the rules of `conflict_resolvers` first.
    pub fn check(&self) -> Result<(), String> {
        self.check_priority()?;
        let mut out = Vec::new();
        for (i, r) in self.conflict_resolvers.iter().enumerate() {
            out.extend(r.problems().into_iter().map(|p| format!("queue.conflict_resolvers[{i}]: {p}")));
        }
        for (repo, rules) in &self.repo_conflict_resolvers {
            if repo.matches('/').count() != 1 {
                out.push(format!("queue.repo_conflict_resolvers: `{repo}` is not owner/name"));
            }
            for (i, r) in rules.iter().enumerate() {
                out.extend(r.problems().into_iter().map(|p| format!("queue.repo_conflict_resolvers.\"{repo}\"[{i}]: {p}")));
            }
        }
        if self.conflict_push_per_pass == 0 || self.conflict_push_per_hour == 0 {
            out.push("queue.conflict_push_per_pass and queue.conflict_push_per_hour must be above 0 (turn the push off with `conflict_push = false`)".to_string());
        }
        if self.conflict_push_per_pr_per_hour == 0 || self.conflict_push_per_pr_per_day == 0 {
            out.push("queue.conflict_push_per_pr_per_hour and queue.conflict_push_per_pr_per_day must be above 0 (turn the push off with `conflict_push = false`)".to_string());
        }
        if self.conflict_requests_per_pass == 0 {
            out.push("queue.conflict_requests_per_pass must be above 0 (turn the push off with `conflict_push = false`)".to_string());
        }
        if self.conflict_seconds_per_pass == 0 {
            out.push("queue.conflict_seconds_per_pass must be above 0 (turn the push off with `conflict_push = false`)".to_string());
        }
        if self.conflict_max_files == 0 || self.conflict_max_bytes == 0 {
            out.push("queue.conflict_max_files and queue.conflict_max_bytes must be above 0".to_string());
        }
        if self.conflict_max_bytes > CONFLICT_MAX_BYTES_LIMIT {
            out.push(format!("queue.conflict_max_bytes is {}, above the {CONFLICT_MAX_BYTES_LIMIT} bytes (4 MiB) the queue reads of one version of a file: a file that large is not settled safely, so lower it", self.conflict_max_bytes));
        }
        if out.is_empty() { Ok(()) } else { Err(out.join("; ")) }
    }

    /// The rules in force for one repository: the shared ones, then that repository's own; its own
    /// empty list ignores the shared ones. None at all under `conflict_update_method = "rebase"`:
    /// a merge commit that settles a conflict has no place where pull requests are rebased.
    pub fn rules_for(&self, repo: &str) -> Vec<Resolver> {
        if self.conflict_update_method == UpdateMethod::Rebase {
            return Vec::new();
        }
        match self.repo_conflict_resolvers.iter().find(|(k, _)| k.eq_ignore_ascii_case(repo)) {
            None => self.conflict_resolvers.clone(),
            Some((_, own)) if own.is_empty() => Vec::new(),
            Some((_, own)) => self.conflict_resolvers.iter().chain(own).cloned().collect(),
        }
    }

    /// The ordering rules: what is wrong with them, if anything (the words say which key and how to fix it).
    fn check_priority(&self) -> Result<(), String> {
        if self.priority_rules.len() > RULES_MAX {
            return Err(format!("queue.priority_rules has {} rules and at most {RULES_MAX} are read: remove some", self.priority_rules.len()));
        }
        for (i, r) in self.priority_rules.iter().enumerate() {
            if let Some(p) = &r.priority {
                p.value().map_err(|e| format!("queue.priority_rules[{i}].priority: {e}"))?;
            }
            for (k, v) in [("label", &r.label), ("author", &r.author), ("title", &r.title), ("files", &r.files)] {
                if v.as_deref() == Some("") {
                    return Err(format!("queue.priority_rules[{i}].{k} is empty: write what it must match, or remove the line"));
                }
            }
            if r.allow_checks_interruption == Some(true) && r.label.is_none() {
                return Err(format!("queue.priority_rules[{i}] has allow_checks_interruption = true and no `label` condition: only a label needs rights on the repository to set, while the title, the files and the author of a pull request are in the author's hands, and the pull request could stop other people's tests. Add `label = \"...\"` to the rule, or remove allow_checks_interruption"));
            }
        }
        Ok(())
    }
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            enabled: false,
            label: "ready-to-merge".into(),
            batch_max: 4,
            batch_min: 1,
            batch_sizing: BatchSizing::Fixed,
            batch_max_wait_secs: 0,
            split: Split::Bisect,
            batch_max_failure_resolution_attempts: None,
            max_parallel_checks: 1,
            parallel_checks_follow_pool: false,
            mode: Mode::Serial,
            skip_intermediate_results: false,
            group_batches: false,
            scopes: Scopes::default(),
            capacities: BTreeMap::new(),
            default_capacity: 0,
            fail_first: false,
            fail_first_skip: Vec::new(),
            timeout_secs: 3600,
            no_ci_secs: 600,
            poll_secs: 20,
            sweep_secs: 3600,
            requests_per_minute: 300,
            skip_identical: true,
            reuse_red: false,
            retries: 0,
            show_state: true,
            queued_label: "queued".into(),
            checking_label: String::new(),
            dequeued_label: "dequeued".into(),
            status_comments: StatusComments::All,
            check_run: true,
            commands: false,
            bot_name: String::new(),
            commands_permission: "write".into(),
            command_permissions: BTreeMap::new(),
            fork_author_commands: ["update", "rebase", "squash", "refresh"].map(String::from).to_vec(),
            writes_per_minute: 20,
            writes_per_hour: 400,
            commands_per_ten_minutes: 10,
            fork_author_commands_per_ten_minutes: 3,
            copy_fork_pull_requests: false,
            queue_controls_comment: false,
            queue_controls_unlabelled: false,
            delete_head_after_landing: false,
            enter_add: Vec::new(),
            enter_remove: Vec::new(),
            leave_add: Vec::new(),
            leave_remove: Vec::new(),
            land_add: Vec::new(),
            land_remove: Vec::new(),
            enter_toggle: Vec::new(),
            leave_toggle: Vec::new(),
            land_toggle: Vec::new(),
            enter_remove_all: false,
            leave_remove_all: false,
            land_remove_all: false,
            comment_on_conflict: String::new(),
            copy_title: String::new(),
            copy_body: String::new(),
            backport_title: String::new(),
            backport_body: String::new(),
            backport_ignore_conflicts: false,
            backport_label_conflicts: Vec::new(),
            backport_merge_conflict_style: String::new(),
            backport_report_mode: false,
            review_users: Vec::new(),
            review_teams: Vec::new(),
            review_member_teams: Vec::new(),
            review_random_count: 0,
            dismiss_stale_reviews: false,
            dismiss_approvals: Reviewers::default(),
            dismiss_change_requests: Reviewers::default(),
            dismiss_message: String::new(),
            dismiss_when: DismissWhen::default(),
            backport_label_prefix: String::new(),
            assign_author_on_open: false,
            assign_users: BTreeMap::new(),
            unassign_users: BTreeMap::new(),
            draft_on_conflict: false,
                        dispatch_on_landing: Dispatch::List(Vec::new()),
            enter: Requirements::default(),
            land: Requirements::default(),
            branch_protection_injection_mode: InjectionMode::Queue,
            protections: Protections::default(),
            notify_url: String::new(),
            notify_slack_url: String::new(),
            notify_command: String::new(),
            notify_events: Vec::new(),
            dogstatsd: String::new(),
            refusal_grace: 0,
            refusal_wait_secs: 60,
            refusal_cap_secs: 1800,
            timeout_auto: false,
            branch_prefix: "merge-queue/".into(),
            requeue_checkbox: false,
            merge_method: MergeMethod::Merge,
            merge_method_from_repository: false,
            update_method_rebase: false,
            commit_title: String::new(),
            commit_title_from_repository: false,
            commit_body: String::new(),
            commit_body_from_repository: false,
            reset_on_external_merge: ResetOnExternalMerge::Always,
            conflict_resolvers: Vec::new(),
            repo_conflict_resolvers: BTreeMap::new(),
            conflict_push: false,
            conflict_push_per_pass: 3,
            conflict_push_per_hour: 12,
            conflict_push_per_pr_per_hour: 2,
            conflict_push_per_pr_per_day: 6,
            conflict_requests_per_pass: 400,
            conflict_seconds_per_pass: 20,
            conflict_update_method: UpdateMethod::Merge,
            conflict_skip_label: "no-conflict-resolution".into(),
            conflict_max_files: 50,
            conflict_max_bytes: 1024 * 1024,
            status_writes_per_pass: 5,
            freeze: Vec::new(),
            schedule: Vec::new(),
            priority_rules: Vec::new(),
            max_interruptions: 2,
            stacks: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_setting_is_seconds_or_a_span_of_units_and_a_span_without_a_unit_is_refused() {
        let s: Settings = toml::from_str("timeout_secs = \"1 hour 30 minutes\"\npoll_secs = 7\nno_ci_secs = \"5 minutes 2 hours\"\n").unwrap();
        assert_eq!((s.timeout_secs, s.poll_secs, s.no_ci_secs), (5_400, 7, 300));
        let e = toml::from_str::<Settings>("poll_secs = \"soon\"").unwrap_err().to_string();
        assert!(e.contains("no unit"), "{e}");
    }

    #[test]
    fn comment_commands_are_off_by_default_and_the_controls_comment_on() {
        let d = Settings::default();
        assert!(!d.commands && !d.queue_controls_comment && d.bot_name.is_empty() && !d.delete_head_after_landing && d.backport_label_prefix.is_empty());
        assert_eq!((d.commands_permission.as_str(), d.fork_author_commands.len()), ("write", 4));
    }

    #[test]
    fn a_section_may_name_any_subset_of_the_keys_and_no_others() {
        let s: Settings = toml::from_str("batch_max = 9\nstatus_comments = \"none\"\n").unwrap();
        assert_eq!((s.batch_max, s.status_comments, s.label.as_str(), s.show_state), (9, StatusComments::None, "ready-to-merge", true));
        assert!(toml::from_str::<Settings>("bogus = 1").is_err());
        assert!(toml::from_str::<Settings>("status_comments = \"sometimes\"").is_err());
    }

    #[test]
    fn the_scheduling_keys_are_read_and_default_to_one_batch_at_a_time() {
        let d = Settings::default();
        assert_eq!((d.batch_min, d.batch_sizing, d.batch_max_wait_secs, d.split, d.batch_max_failure_resolution_attempts, d.max_parallel_checks, d.mode), (1, BatchSizing::Fixed, 0, Split::Bisect, None, 1, Mode::Serial));
        let s: Settings = toml::from_str("split = \"one-by-one\"\nmode = \"parallel\"\nbatch_sizing = \"results\"\nbatch_max_failure_resolution_attempts = 0\n[scopes.files.web]\ninclude = [\"web/**\"]\n[capacities]\n\"w*\" = 2\n").unwrap();
        assert_eq!((s.split, s.mode, s.batch_sizing, s.batch_max_failure_resolution_attempts), (Split::OneByOne, Mode::Parallel, BatchSizing::Results, Some(0)));
        assert_eq!((s.scopes.files.as_ref().unwrap()["web"].include.as_slice(), s.capacities["w*"]), (&["web/**".to_string()][..], 2));
        assert!(s.scopes.declared() && !Settings::default().scopes.declared(), "a scope is declared by a file pattern, not by barrier files alone");
        let barrier_only: Settings = toml::from_str("[scopes.barrier_files]\ninclude = [\"Cargo.lock\"]").unwrap();
        assert!(!barrier_only.scopes.declared());
        assert!(barrier_only.scopes.check().unwrap_err().contains("needs at least one include and a files source"));
        assert!(toml::from_str::<Settings>("split = \"halves\"").is_err());
    }
    #[test]
    fn requirements_and_protections_are_typed_keys_with_nothing_asked_by_default() {
        let s: Settings = toml::from_str(
            "[enter]\nlabels = [\"reviewed\"]\napprovals = 2\nauthors = [\"@org/core\"]\n[land]\nchecks = [\"ci\", { name = \"lint\", app_id = 15368 }]\n\
             [protections]\nmerge_after = true\ntitle_min_length = 15\n[[protections.together]]\nwhen_touched = [\"src/**\"]\nalso_touched = [\"CHANGELOG.md\"]\n",
        )
        .unwrap();
        assert_eq!((s.enter.approvals, s.enter.labels.len(), s.land.checks.len(), s.protections.together.len()), (2, 1, 2, 1));
        let d = Settings::default();
        assert_eq!((d.enter, d.land), (Requirements::default(), Requirements::default()));
        assert!(!d.protections.auto_queue && !d.protections.merge_after && !d.protections.post_comment);
        assert!(toml::from_str::<Settings>("[enter]\nbogus = 1").is_err());
        assert!(toml::from_str::<Settings>("queue_conditions = [\"a = b\"]").is_err(), "no condition language");
    }
    #[test]
    fn the_pushes_the_queue_makes_are_capped_per_pass_and_per_hour_and_a_cap_of_none_is_refused() {
        let s = Settings::default();
        assert_eq!((s.conflict_push_per_pass, s.conflict_push_per_hour), (3, 12));
        assert!(s.check().is_ok());
        for bad in ["conflict_push_per_pass = 0", "conflict_push_per_hour = 0"] {
            let e = toml::from_str::<Settings>(bad).unwrap().check().unwrap_err();
            assert!(e.contains("conflict_push_per_pass and queue.conflict_push_per_hour must be above 0"), "{bad}: {e}");
        }
        // One pull request's branch takes few: 2 in an hour and 6 in a day, and a bound of none is refused too.
        assert_eq!((s.conflict_push_per_pr_per_hour, s.conflict_push_per_pr_per_day), (2, 6));
        for bad in ["conflict_push_per_pr_per_hour = 0", "conflict_push_per_pr_per_day = 0"] {
            let e = toml::from_str::<Settings>(bad).unwrap().check().unwrap_err();
            assert!(e.contains("conflict_push_per_pr_per_hour and queue.conflict_push_per_pr_per_day must be above 0"), "{bad}: {e}");
        }
    }

    #[test]
    fn a_file_size_above_what_the_queue_reads_is_refused_with_the_reason_and_the_limit_itself_is_not() {
        let at = format!("conflict_max_bytes = {CONFLICT_MAX_BYTES_LIMIT}");
        assert!(toml::from_str::<Settings>(&at).unwrap().check().is_ok());
        let over = format!("conflict_max_bytes = {}", CONFLICT_MAX_BYTES_LIMIT + 1);
        let e = toml::from_str::<Settings>(&over).unwrap().check().unwrap_err();
        assert!(e.contains("queue.conflict_max_bytes is 4194305") && e.contains("above the 4194304 bytes (4 MiB)") && e.contains("lower it"), "{e}");
        assert!(Settings::default().conflict_max_bytes <= CONFLICT_MAX_BYTES_LIMIT);
    }

    #[test]
    fn the_time_a_pass_may_settle_files_for_has_a_default_and_a_budget_of_none_is_refused() {
        assert_eq!(Settings::default().conflict_seconds_per_pass, 20);
        assert_eq!(toml::from_str::<Settings>("conflict_seconds_per_pass = 5").unwrap().conflict_seconds_per_pass, 5);
        let e = toml::from_str::<Settings>("conflict_seconds_per_pass = 0").unwrap().check().unwrap_err();
        assert!(e.contains("conflict_seconds_per_pass must be above 0"), "{e}");
    }

    #[test]
    fn the_requests_a_pass_may_send_for_conflicts_have_a_default_and_a_budget_of_none_is_refused() {
        assert_eq!(Settings::default().conflict_requests_per_pass, 400);
        assert_eq!(toml::from_str::<Settings>("conflict_requests_per_pass = 50").unwrap().conflict_requests_per_pass, 50);
        let e = toml::from_str::<Settings>("conflict_requests_per_pass = 0").unwrap().check().unwrap_err();
        assert!(e.contains("conflict_requests_per_pass must be above 0"), "{e}");
    }

    fn rule(auto: bool) -> Resolver {
        Resolver { auto: Some(auto), ..Resolver::default() }
    }

    #[test]
    fn a_repository_adds_its_rules_after_the_shared_ones_and_an_empty_list_ignores_them() {
        let paths = Resolver { paths: Some(vec!["a.txt".into()]), strategy: Some(Strategy::Ours), ..Resolver::default() };
        let mut s = Settings { conflict_resolvers: vec![rule(true)], ..Settings::default() };
        s.repo_conflict_resolvers.insert("Acme/Web".into(), vec![paths.clone()]);
        s.repo_conflict_resolvers.insert("acme/none".into(), Vec::new());
        assert_eq!(s.rules_for("acme/web"), vec![rule(true), paths]);
        assert!(s.rules_for("acme/none").is_empty());
        assert_eq!(s.rules_for("acme/other"), vec![rule(true)]);
        // Where pull requests are rebased no merge commit settles a conflict: no rules are in force.
        s.conflict_update_method = UpdateMethod::Rebase;
        assert!(s.rules_for("acme/other").is_empty() && s.rules_for("acme/web").is_empty());
    }

    #[test]
    fn a_rule_that_names_its_files_in_two_ways_or_none_is_refused_with_the_way_to_write_it() {
        let ok = Settings { conflict_resolvers: vec![rule(true)], ..Settings::default() };
        assert!(ok.check().is_ok());
        for bad in [
            Resolver::default(),
            Resolver { auto: Some(true), language: Some("python".into()), ..Resolver::default() },
            Resolver { paths: Some(vec!["a".into()]), ..Resolver::default() },
            Resolver { language: Some("cobol".into()), ..Resolver::default() },
            Resolver { package_manager: Some("npm".into()), directories: Some(vec!["frontend".into()]), ..Resolver::default() },
            Resolver { paths: Some(vec!["/a".into()]), strategy: Some(Strategy::Text), ..Resolver::default() },
        ] {
            let e = Settings { conflict_resolvers: vec![bad.clone()], ..Settings::default() }.check().unwrap_err();
            assert!(e.starts_with("queue.conflict_resolvers[0]: "), "{bad:?}: {e}");
        }
        let toml_rules: Settings = toml::from_str("[[conflict_resolvers]]\nauto = true\ndirectories = [\"/web\"]\n[[conflict_resolvers]]\npaths = [\"dist/*.json\"]\nstrategy = \"github-actions\"\n").unwrap();
        assert_eq!(toml_rules.conflict_resolvers[1].strategy, Some(Strategy::GithubActions));
        assert!(toml::from_str::<Settings>("[[conflict_resolvers]]\nstrategy = \"mine\"\n").is_err());
    }

    #[test]
    fn freezes_and_schedules_are_tables_of_the_queue_section_with_typed_fields() {
        let s: Settings = toml::from_str(
            "[[freeze]]\nreason = \"release\"\nends = \"2026-12-24T18:00:00\"\nlabels = [\"release\"]\n[freeze.except]\nlabels = [\"hotfix\"]\n[[schedule]]\nauthors = [\"bot\"]\ndays = \"Mon-Fri\"\nhours = \"09:00-17:00\"\n[[schedule]]\ndays = [\"Mon-Wed\", \"Sat\"]\n",
        )
        .unwrap();
        assert_eq!((s.freeze.len(), s.freeze[0].reason.as_deref(), s.freeze[0].scope().labels), (1, Some("release"), Some(vec!["release".to_string()])));
        assert_eq!(s.freeze[0].except.as_ref().and_then(|e| e.labels.clone()), Some(vec!["hotfix".to_string()]));
        assert_eq!((s.schedule[0].days.clone(), s.schedule[0].hours.as_deref(), s.schedule[0].scope().authors), (Some(Days::One("Mon-Fri".into())), Some("09:00-17:00"), Some(vec!["bot".to_string()])));
        assert_eq!(s.schedule[1].days.as_ref().map(Days::entries), Some(vec!["Mon-Wed", "Sat"]));
        assert!(Settings::default().freeze.is_empty() && Settings::default().schedule.is_empty());
        for bad in ["[[freeze]]\nreasn = \"x\"\n", "[[freeze]]\nscope = [\"label = x\"]\n", "[[schedule]]\nmerge_conditions = [\"schedule = Mon\"]\n", "[[freeze]]\n[freeze.except]\ncolour = [\"red\"]\n"] {
            assert!(toml::from_str::<Settings>(bad).is_err(), "{bad}");
        }
    }

    fn rules(text: &str) -> Settings {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn a_priority_is_a_word_or_a_number_from_1_to_10000() {
        let s = rules("[[priority_rules]]\npriority = \"high\"\n[[priority_rules]]\npriority = 5000\n[[priority_rules]]\nname = \"none\"\n");
        assert_eq!(s.priority_rules[0].priority.as_ref().unwrap().value(), Ok(HIGH));
        assert_eq!(s.priority_rules[1].priority.as_ref().unwrap().value(), Ok(5000));
        assert_eq!(s.priority_rules[2].priority, None);
        assert_eq!(s.check(), Ok(()));
        for (bad, key) in [("\"urgent\"", "priority_rules[0].priority"), ("0", "priority_rules[0].priority"), ("10001", "priority_rules[0].priority")] {
            let e = rules(&format!("[[priority_rules]]\npriority = {bad}\n")).check().unwrap_err();
            assert!(e.contains(key) && e.contains("low, medium, high or a number from 1 to 10000"), "{e}");
        }
        assert!(Priority::Name("LOW".into()).value() == Ok(LOW));
    }

    #[test]
    fn at_most_fifty_rules_and_no_empty_condition() {
        let many = "[[priority_rules]]\nlabel = \"x\"\n".repeat(RULES_MAX + 1);
        assert!(rules(&many).check().unwrap_err().contains("at most 50"));
        assert_eq!(rules(&"[[priority_rules]]\nlabel = \"x\"\n".repeat(RULES_MAX)).check(), Ok(()));
        let e = rules("[[priority_rules]]\nlabel = \"\"\n").check().unwrap_err();
        assert!(e.contains("priority_rules[0].label is empty"), "{e}");
        assert!(toml::from_str::<Settings>("[[priority_rules]]\nlabels = \"x\"\n").is_err());
    }

    #[test]
    fn the_check_refuses_interruption_on_a_rule_without_a_label() {
        for conds in ["title = \"*urgent*\"", "files = \"docs/*\"", "author = \"bot\"", ""] {
            let e = rules(&format!("[[priority_rules]]\n{conds}\nallow_checks_interruption = true\n")).check().unwrap_err();
            assert!(e.contains("priority_rules[0]") && e.contains("allow_checks_interruption") && e.contains("`label`"), "{conds}: {e}");
        }
        // With a label it is accepted, also next to a title; without the flag (or false) nothing is asked.
        assert_eq!(rules("[[priority_rules]]\nlabel = \"x\"\ntitle = \"*y*\"\nallow_checks_interruption = true\n[[priority_rules]]\ntitle = \"*y*\"\npriority = \"high\"\n[[priority_rules]]\nfiles = \"a\"\nallow_checks_interruption = false\n").check(), Ok(()));
    }
}

/// Whether two label names are the same label. GitHub matches names without regard to case, and
/// this is the one place that says how (lower-cased, by Unicode, not only ASCII): the feed's match,
/// the judgement of what `Hub::fresh` answers, the listing's key, the requirements and the fake all
/// use it (it lives here because the requirements and the core are siblings and both need it).
pub fn same_label(a: &str, b: &str) -> bool {
    fold(a) == fold(b)
}

/// A label name as compared: see `same_label`.
pub fn fold(name: &str) -> String {
    name.to_lowercase()
}
