# Changelog

What changes for people and programs that use ci-pool: commands, flags, config keys, JSON they
read. The levels (preview, stable, deprecated, sunset, removed) and the promise behind them are in
`docs/stability.md`. Newest first; each entry has its date.

## Unreleased

### Added

- `ci-pool config validate --annotations`: each problem also as a workflow command (`::error file=..,line=N::..`), for a job that checks the file on a pull request that changes it. Preview.
- `[tests] skip`: tests that should not run, written like `quarantine`. A red one is excused and the run's check names it so the workflow's test step can leave it out; the pool never removes it. Preview.
- `ci-pool config validate` and `doctor` warn of a deprecated config key with its replacement and earliest removal day, and refuse a removed one with the change to make. Preview.
- The check of a failed run that is not run again for its tests says which list holds it and how to take it out. `ci-pool tests trend` counts pull requests apart from runs (`pull_requests_distinct`).
- `ci-pool queue status [--repo R] [--branch B] [--json]`: each queue as it stands, the batch
  under test, who waits and for what, and an estimated time to merge. Preview.
- `ci-pool queue show <PR> [--repo R] [--json]`: where one pull request stands and its history
  from the queue's event log. Preview.
- MCP tools `queue_status` and `queue_show`, the same as JSON. Preview.
- `ci-pool queue --stats --dogstatsd [--to HOST:PORT]`: the queue's numbers as DogStatsD gauges,
  printed or sent over UDP to a Datadog agent. `[queue] dogstatsd = "HOST:PORT"` has the queue
  send them itself every minute. Preview.
- `[queue]` keys `notify_url`, `notify_slack_url`, `notify_command`, `notify_events`: queue
  events sent out as they happen (`docs/notifications.md`). Off by default. Preview.

### Deprecated

Nothing. An entry here names what is deprecated, what replaces it, and the earliest date it is
removed (at least 90 days after the entry).

### Removed

Nothing.
