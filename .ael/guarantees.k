import ael
import ael.impl
import ael.ref

# What the pool guarantees, each bound to the smallest test that fails when it breaks.
# A guarantee with no test yet is an Assumption, so the gap is visible instead of implied.

ael.Invariant("admission_within_budget") {
    category = "budget"
    title = "Jobs admitted never exceed what the machine gave"
    statement = "The sum of memory estimates of running jobs stays inside the budget derived from the machine, the job count stays inside its cap, and a large job at the head of the queue is not starved by small ones."
    scope = [ref.component("decide")]
}

ael.Invariant("unchanged_is_not_redone") {
    category = "consistency"
    title = "Unchanged inputs are not rebuilt"
    statement = "After a fresh checkout, a file whose content did not change gets its earlier time back and in-tree dependency directories return, so build tools see their previous outputs as current; a changed file never gets an old time. What was parked comes back owned by the job's user, whoever made it, so the job can change it."
    scope = [ref.component("guest")]
}

ael.Invariant("public_and_private_never_share") {
    category = "security"
    title = "Public and private work never share state"
    statement = "A slot's working directory, kept state and caches used by a private repository are never visible to a job of a public one, and jobs from forks are refused unless allowed."
    scope = [ref.component("guest"), ref.component("decide")]
}

ael.Invariant("reclaim_stays_inside") {
    category = "safety"
    title = "Reclaiming disk deletes only what the pool owns and nobody is using"
    statement = "Garbage collection, the removal of what slots keep of one repository, and the reclaim of what idle slots keep when the distro's drive is short (oldest slot first, runner directories and caches untouched), refuse paths outside the pool's directories and leave locked items alone."
    scope = [ref.component("guest")]
}

ael.Invariant("red_has_a_reason") {
    category = "consistency"
    title = "A red job has a reason and someone to act"
    statement = "Every failed job is assigned one of machine, dependency, code, the repository's own check, or unknown, with the deciding log line; a job killed for memory is the machine's even when a compiler error is printed beside it, and a failure caused by what a slot kept is named even when a registry error the job recovered from is printed before it."
    scope = [ref.component("diagnose")]
}

ael.Invariant("only_tested_content_lands") {
    category = "safety"
    title = "Only content that passed its test lands"
    statement = "The queue lands a batch only when that exact merged content passed; a red batch ejects only the pull request that made it red; a refused write leaves the queue's state as it was."
    scope = [ref.component("merge_queue_core")]
}

ael.Invariant("conflicts_settle_all_or_nothing") {
    category = "safety"
    title = "A conflict is settled whole or not at all"
    statement = "Files both sides changed are merged by the strategy a rule names, and only when every one of them is merged does a merge commit exist: one file left means no tree, no commit and no push, and the pull request is told which file and why. A manifest and its lockfile are settled together. A push goes only into the branch of a pull request that is not a draft, not a fork's, not a bot's and not opted out, whose branch is neither the base nor the default branch under any spelling nor one of the queue's own build or test branches and is covered by no protection rule or ruleset (one that cannot be read counts as covered); the branch is read again right before the push, every request path is a type that only its constructors can make and that encodes every name as it goes in, the push never rewrites history, and what was pushed is written down before the next pass so that a restart pushes into nobody twice. A file whose text could take the process down (nesting past a bound, anchors and aliases, a size past a bound, a settling that panics or runs past its time) is left to its author, never parsed into a tree; every read of the author's text goes through one guarded entry (`strategy::merge_file`), which waits for it only as long as its time budget and never for a thread that ignores it, with a fixed number of such threads at most; and what the passes remember is read whole or set aside, never taken as empty without saying so."
    scope = [ref.component("merge_queue_conflict"), ref.component("merge_queue_io")]
}

ael.Invariant("every_ending_has_one_next_state") {
    category = "liveness"
    title = "Every ended job has exactly one next state"
    statement = "From what the slot measured and the result GitHub reported, a job is passed, left, run again by the pool, or handed back; a machine failure is run again only after the run finished and at most a fixed number of times, counted by GitHub. A job that broke on what a slot kept of an earlier job is run again once, after the pool removed what the slots keep of that repository."
    scope = [ref.component("decide")]
}

ael.Invariant("outside_code_is_kept_apart") {
    category = "security"
    title = "A fork's job never shares a runner, user or files with the repository's own"
    statement = "A scale set holds jobs of one kind at a time, so a pull request from a fork lands on a runner started for it: a user of its own that cannot gain rights, with everything of other jobs hidden. A job that still reaches the wrong kind of runner gets no caches and is stopped before its first step, and the pool runs it again. Events that carry the repository's secrets on behalf of a fork are refused."
    scope = [ref.component("decide"), ref.component("guest"), ref.component("host")]
}

ael.Assumption("a_forks_job_reaches_nothing_of_others") {
    title = "What a fork's job can reach was observed on the real distro"
    statement = "Run as an outside job, a probe cannot use sudo or Docker, cannot see, read or signal another job's processes, cannot write the caches, the runner program or another slot, and nothing it leaves is found by a job of another repository or of the repository itself."
    if_broken = "allow_forks = true would let a stranger's pull request change what later jobs run or read their secrets."
    description = "Observed by round 6 of `ci-pool bench --stress` (judged by `outside_ok`). No automated test: it needs root, users and mount namespaces in the real distro. It shares the machine's network with other jobs; `ci-pool doctor` says so."
}

ael.Assumption("overload_leaves_the_machine_usable") {
    title = "Overload kills jobs, not the machine"
    statement = "When jobs take more memory than they may, alone or together, only jobs are killed and Windows stays responsive."
    if_broken = "The machine freezes while its owner is away, which is the failure this pool exists to end."
    description = "Observed by `ci-pool bench --stress`. No automated test: it needs the real distro and cgroup limits."
}

ael.Assumption("a_real_job_runs_end_to_end") {
    title = "A real GitHub job runs from queue to merge"
    statement = "A job from a repository naming the pool is picked up, runs in a slot, and its pull request lands through the queue."
    if_broken = "Everything measured with the bench would hold while real CI does not run."
    description = "Not yet observed: the supervisor has never been started against GitHub."
}

impl.Bind(ref.invariant("admission_within_budget")) {
    verified_by = [impl.symbol("estimate_never_exceeds_budget"), impl.symbol("max_jobs_is_hard"), impl.symbol("starving_head_reserves_memory")]
}
impl.Bind(ref.invariant("unchanged_is_not_redone")) {
    verified_by = [impl.symbol("unchanged_files_get_their_time_back_and_changed_ones_do_not"), impl.symbol("state_directories_are_parked_and_come_back"), impl.symbol("parked_state_belongs_to_the_job_that_gets_it_back_whoever_made_it")]
}
impl.Bind(ref.invariant("public_and_private_never_share")) {
    verified_by = [impl.symbol("workdir_moves_aside_when_trust_domain_changes"), impl.symbol("forks_and_missing_head_repo_denied"), impl.symbol("cache_wipe_keeps_target_and_listed_dirs_including_public")]
}
impl.Bind(ref.invariant("reclaim_stays_inside")) {
    verified_by = [impl.symbol("safety_check_rejects_escapes"), impl.symbol("locked_items_survive"), impl.symbol("forgetting_a_repository_empties_only_its_idle_slots_and_leaves_the_caches"), impl.symbol("reclaiming_empties_the_slot_used_longest_ago_first_and_stops_at_the_goal")]
}
impl.Bind(ref.invariant("red_has_a_reason")) {
    verified_by = [impl.symbol("each_kind_is_told_apart_and_the_line_is_kept"), impl.symbol("a_job_killed_for_memory_is_the_machine_even_when_the_compiler_complains"), impl.symbol("what_a_slot_kept_is_named_even_when_an_earlier_error_was_recovered_from")]
}
impl.Bind(ref.invariant("only_tested_content_lands")) {
    verified_by = [impl.symbol("a_green_batch_lands_in_one_test"), impl.symbol("bisect_ejects_only_the_bad_one"), impl.symbol("a_refused_write_leaves_the_state_untouched")]
}
impl.Bind(ref.invariant("conflicts_settle_all_or_nothing")) {
    verified_by = [impl.symbol("no_rule_means_the_conflicting_file_is_left_and_the_whole_merge_is_not_made"), impl.symbol("nothing_is_pushed_when_one_file_is_left_and_the_author_is_told_which"), impl.symbol("a_manifest_and_its_lockfile_are_kept_together_when_one_is_left"), impl.symbol("each_case_the_push_is_refused_for_names_itself"), impl.symbol("a_push_goes_to_the_branch_it_names_whatever_characters_the_name_has"), impl.symbol("a_fork_is_never_written_to_even_from_its_default_branch_with_edits_allowed"), impl.symbol("a_head_branch_a_rule_guards_or_whose_rules_cannot_be_read_is_not_pushed_into"), impl.symbol("a_pull_request_that_moved_since_the_merge_was_built_is_read_again_and_left_alone"), impl.symbol("a_yaml_file_the_author_made_deep_or_aliased_is_left_and_never_takes_the_queue_down"), impl.symbol("a_restarted_queue_does_not_push_over_a_merge_that_is_still_being_tested"), impl.symbol("nothing_is_evicted_while_a_pull_request_carries_the_label_and_what_leaves_it_is_dropped"), impl.symbol("nothing_outside_the_guard_and_this_module_reaches_a_merger_or_a_parser_of_the_authors_text"), impl.symbol("a_settling_that_never_checks_its_time_is_left_at_the_budget_and_its_thread_is_not_waited_for"), impl.symbol("a_requirements_file_of_repeated_pairs_costs_in_proportion_to_its_size"), impl.symbol("what_the_passes_remembered_and_cannot_be_read_is_set_aside_and_the_queue_goes_on_holding_its_pushes_for_an_hour")]
}
impl.Bind(ref.invariant("every_ending_has_one_next_state")) {
    verified_by = [impl.symbol("every_ending_has_exactly_one_next_state"), impl.symbol("memory_is_the_machines_fault_only_while_the_limit_can_grow"), impl.symbol("a_run_is_run_again_only_when_finished_and_only_so_often"), impl.symbol("what_a_slot_kept_is_mended_once_per_run_and_survives_a_restart")]
}
impl.Bind(ref.invariant("outside_code_is_kept_apart")) {
    verified_by = [
        impl.symbol("a_scale_set_never_holds_jobs_of_both_kinds"), impl.symbol("only_a_forks_pull_request_is_outside_and_only_when_forks_are_served")
        impl.symbol("a_job_of_the_wrong_kind_for_its_slot_gets_no_caches"), impl.symbol("with_forks_allowed_only_their_pull_requests_run_and_nothing_that_carries_secrets")
        impl.symbol("an_outside_job_gets_the_outside_slots_its_own_view_and_everything_else_hidden"), impl.symbol("an_outside_job_passes_only_if_it_reached_nothing_and_left_nothing")
    ]
}
