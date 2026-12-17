# Scopes: batch by what a change touches, and skip jobs a batch does not need

A scope is a name for an area of a repository (`frontend`, `api`, `docs`). The merge queue gives each
pull request the scopes its changed files fall in, prefers batching pull requests that overlap in
scope, and tells CI which scopes and pull requests a batch holds, so a job can skip what the batch
leaves untouched. Nothing is declared by default: with no `[queue.scopes]` the queue is one queue per
base branch, oldest first, and publishes nothing. **A scope never decides whether something lands**:
CI's verdict on the merged result does; scopes decide who is batched with whom and what CI is told.

## Declare scopes

```toml
[queue]
enabled = true

[queue.scopes]
notes_ref = "ci-pool"          # publish each batch's metadata (below)
outside_scope = "other"        # a file no pattern matches

[queue.scopes.files.frontend]
include = ["web/**/*.{js,jsx,ts,tsx}"]
exclude = ["web/generated/**"]

[queue.scopes.files.api]
include = ["api/**/*.py", "libs/shared/**/*.py"]

[queue.scopes.files.docs]
include = ["docs/**/*.{md,mdx}"]

[queue.scopes.barrier_files]   # a change here affects every scope
include = ["Cargo.lock", ".github/workflows/**"]
```

- Patterns are relative to the repository root and **case-sensitive**: `*` any run of characters but
  `/`; `**` any run including `/` (`**/` may also match no directory); `?` one character;
  `[a-z]`, `[!a-z]`; `{js,ts}` alternation (nests); `\` escapes. A `{` or `[` that is not closed, and
  a pattern starting with `/`, `./` or `!` (it could never match; `!` is not negation, use `exclude`),
  are configuration errors at load, with the fix in the message. `ci-pool doctor` names each pattern
  that matches no file of the default branch.
- A file matches a scope when an `include` matches it and no `exclude` does. A pull request carries
  every scope one of its files matches; a rename counts at both paths (moving a file out of `api/`
  is a change to `api`); each pull request is judged by its own files only.
- A pull request whose files cannot be listed in full (500 files or more, or a listing GitHub keeps
  refusing) counts as touching everything: it is a barrier, batched alone, and says why on its
  status. One failed listing only holds that pull request for the pass.
- `[queue.scopes.files]` present and empty (no scope): pull requests are batched by the directories
  they change.
- `manual = true`: CI adds scopes. Put `{"scopes": ["extra"], "all_scopes": false}` in `manual_file`
  of the head commit, or in the summary of a check run named `manual_check` on it. The queue waits
  for an upload for each head commit: it looks again after a minute, then after two, four, ... at
  most an hour apart, and after `manual_wait_secs` (1800) without one the pull request counts as
  touching everything (a barrier: CI is told to run it all), and its status says so. Where both sources
  are read, the file and the check run both count (their scopes are added together). An upload only adds scopes,
  never removes one the patterns give, and its own idea of the commit is ignored. A name over 1024
  characters, with a NUL, or more than 10000 names refuses the whole upload.
  - Beside `files`, either source is read. With `manual` **alone**, the author of a pull request
    could write the file, so only the check run of the App `manual_app_id` is believed (set it:
    `config validate` refuses the setting without it). It must **not** be GitHub Actions' own App
    (id 15368, `github-actions`): any workflow of the repository, one a pull request changes
    included, could write that check run, so `config validate` refuses it. Make an App of your own
    for the job that uploads.
  - A fork's pull request gets no upload at all: with `manual` alone it is a barrier; beside `files`
    it has its pattern scopes only.
- `enabled = false` turns scopes off. `merge_queue_scope` (`merge-queue`) names the scope a queue
  build has; a pull request cannot carry it.
- `ci-pool queue --once` prints the scopes of each waiting pull request.

Testing batches of different scopes at the same time (a lane for each scope) is not built: it waits
for the batch scheduler, which tests several batches at once. `scopes::may_join` is the function it
asks whether a pull request may join a batch.

## How the queue batches by them

A batch starts from the oldest pull request and takes next the one whose scopes are closest (the
largest share in common out of all scopes either side names, the oldest among equals); unrelated ones
come last, only to fill `batch_max`. A barrier batches only with other barriers, and nothing behind a
barrier jumps ahead of it. A pull request that waits for its upload is skipped.

A pass looks at a bounded number of the queued pull requests (the first 10 and 20 more from where
the last pass stopped, wrapping round: `PICK_LOOK`), asks the scopes of those only and the checks of
those only, and the rule above chooses the batch from them, so a queue of thousands costs a pass
what a queue of thirty does. A pull request the scopes leave out (it waits for its upload, or a
barrier is ahead of it) is not "passed over": it costs no question about its checks, loses no place and
is looked at again by the next batch, and the moment its scopes are known it goes. While a freeze
holds a batch back, a pull request that waits for its upload is not one that "could land now", so the
held batch does not give way to it.

## What CI is told

With `notes_ref` set, before a batch's test commit is pushed the queue writes a git note on it. Each
queue (base branch) has its own ref, `refs/notes/<notes_ref>/<base branch>`, updated only from the
commit it read (a writer that got there first is read again, never overwritten), and removed when
that queue has nothing left. A batch's own note is removed when the batch ends, however it ends (landed, failed and
split, ejected, timed out, cancelled, called off, built again on a moved base): the queue's step
hears of every end in one place. A removal GitHub does not answer is kept on a list (64 at most) and
tried again at the next batch start or end, so a queue that is never idle does not grow the ref. The note:

```json
{"scopes": ["api", "frontend"], "all_scopes": false,
 "pull_requests": [{"number": 123, "scopes": ["api"]}, {"number": 124, "scopes": ["frontend"]}],
 "previous_failed_batches": [{"batch_pr_number": null, "batch_pr_head_sha": "a1b2…", "checked_pull_requests": [123, 124, 125, 126]}],
 "previous_check_retries": [{"attempt": 1}],
 "checking_base_sha": "f4a9…"}
```

`all_scopes` is true when the batch holds a barrier **or a pull request with no scope at all**: test
every scope. `previous_failed_batches` are the failed batches this one was cut from, oldest first
(`batch_pr_number` is null: no draft pull request is opened). `previous_check_retries` lists the
earlier runs of this same batch. A diff from `checking_base_sha` holds only this batch's changes.
A build that is not a queue batch has no note: treat its scopes as **unknown** and run everything.
So does a queue build whose note cannot be read, and a missing key.

On a machine with a checkout, `ci-pool queue-info [--fetch] [--base BRANCH] [--sha REV] [--dir DIR]`
prints the note and, under GitHub Actions, appends `queue_metadata` and `merge-queue=true` to
`$GITHUB_OUTPUT`.

## A workflow that skips what a batch does not touch

Use scopes instead of `on.pull_request.paths`: a job skipped by a path filter never reports, and a
required check that never reports blocks the merge. Here every job is in the workflow, a skipped job
counts as passed, and one gate job is the only required check.

```yaml
on:
  push:
    branches: ["merge-queue/test/**", main]
  pull_request:

jobs:
  detect-scopes:
    runs-on: cp
    outputs:
      queue: ${{ steps.meta.outputs.queue }}
      all: ${{ steps.meta.outputs.all }}
      scopes: ${{ steps.meta.outputs.scopes }}
    steps:
      - uses: actions/checkout@v5
      - id: meta
        env:
          REF: ${{ github.ref_name }}
        run: |
          base="${REF#merge-queue/test/}"
          queue=true scopes='[]' all=true     # unknown: run everything
          if [ "$base" = "$REF" ]; then
            queue=false                        # not a queue build
          elif git fetch --quiet origin "+refs/notes/ci-pool/$base:refs/notes/ci-pool/$base" \
               && m=$(git notes --ref "ci-pool/$base" show HEAD) \
               && s=$(jq -ce '(.scopes // []) | select(type == "array")' <<<"$m") \
               && a=$(jq -re 'if .all_scopes != false or ((.scopes // []) | length) == 0 then "true" else "false" end' <<<"$m"); then
            scopes=$s all=$a
          fi                                   # no note, or one that does not read: run everything
          printf 'queue=%s\nscopes=%s\nall=%s\n' "$queue" "$scopes" "$all" >> "$GITHUB_OUTPUT"

  frontend:
    needs: detect-scopes
    if: ${{ needs.detect-scopes.outputs.all == 'true' || contains(fromJSON(needs.detect-scopes.outputs.scopes), 'frontend') }}
    runs-on: cp
    steps:
      - uses: actions/checkout@v5
      - run: npm test

  e2e:   # only before merging
    needs: detect-scopes
    if: ${{ needs.detect-scopes.outputs.queue == 'true' }}
    runs-on: cp-docker
    steps:
      - uses: actions/checkout@v5
      - run: npm run test:e2e

  ci-gate:
    if: ${{ always() }}
    needs: [detect-scopes, frontend, e2e]
    runs-on: cp
    steps:
      - run: test "${{ contains(needs.*.result, 'failure') || contains(needs.*.result, 'cancelled') }}" = false
```

Make `ci-gate` the required check. List `detect-scopes` in its `needs`, or a failed detection would
look like skipped jobs. `scopes` and `all` for a plain pull request build are `[]` and `true`:
those builds run every job. (Detecting scopes on a pull request build, without the queue, is not
done: the queue only knows them for the batches it builds.)
