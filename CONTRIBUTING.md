# Contributing

Pull requests are welcome. Keep each one to a single change you understand and can explain.

## Before you write code

A fix or a narrow improvement can go straight to a pull request. A new subsystem, a new
dependency, or a change to what the pool promises (`.ael/guarantees.k`) starts as an issue,
so the design is agreed before the work.

## What a pull request needs

- One sentence of your own saying what changed and why. A generated summary alone is not it.
- What you ran and what it printed. For a bug: the reproduction failing before and passing
  after. For a speed claim: the `ci-pool bench` numbers before and after, on which machine.
  "Tests pass" by itself is not a check.
- What you did not run. Nobody is blamed for an unrun check that was named.

## Rules of the code

- Nothing is fixed that the machine can tell us. A number comes from a measurement or a
  derivation, and the place that sets it says which.
- Nothing is specific to one repository, account or machine. Problems are fixed in the tool.
- A decision is a table. What happens to a job is `src/outcome.rs`; what may run is
  `src/sched.rs`. They take numbers and return an answer, and they never touch GitHub or the
  operating system, so every row has a test.
- A refusal says how to fix it. A step that can fail silently gets a `doctor` check.
- `.ael/` states which part may depend on which. `ael check --strict --depth` must pass.
- No account, repository or machine name of yours goes into the repository, commit messages
  included. `tools/check-private.sh` works the names out on your machine and refuses a commit
  that adds one; turn it on once with `git config core.hooksPath .githooks`, and point it at
  your pool's config with `git config ci-pool.config <path to ci-pool.toml>`.

## Using an agent

Agents are welcome as tools. You answer for the change: read every changed file, run it, and
write the sentence above yourself.

## License

Contributions are accepted under the repository's license.
