# Upgrading to 0.2.0

## Breaking changes to background tasks

Upgrade all workspace crates together. The CLI and embedded sessions now apply the same lifecycle rules. Remove `SessionWiring::with_service_handoff` from the host startup chain. Remove calls to `authorize_retained_service`, `revoke_retained_service`, `authorize_supervised_stop` and `revoke_supervised_stop` on `SessionHandle` and `AgentTreeManager`. The corresponding `TaskDirectory` service and supervision methods have also been removed. There is no compatibility switch. A 0.1.x embedding must keep using its matching 0.1.x libraries until migrated.

A child should finish its assigned work first. At a normal turn boundary each eligible running task may pass to its direct parent. The first attempt to leave an unresolved stall gives the child one more chance to investigate. A parent can manage a transferred command by its original bare ID from a new request. An interrupt from a model cannot force another owner's active process to stop. Use the trusted host cancellation path to cancel a specific child, verifying its session and turn. A child failure can still transfer eligible tasks. Closing the root stops the whole tree.

For an interactive root with running tasks, the final model reply must be one object such as `{"answer":"The server is still running.","retain_task_ids":["b-42"]}`. Use exactly the IDs in the current host list. Only the answer is displayed. The IDs in `BackgroundTaskReport.retained_task_ids` remain unresolved. Headless sessions must finish their tasks before exiting. Bash and task tools require no new parameters.

Use the owner-visible terminal result and `TaskRecordSnapshot.delivery` in place of the former sampling observation book, `DeliveryProof` and `SubmissionAnchor`. Check the termination reason, output drain and cleanup separately. Historical receipts describe past transfers only. Missing retention lists default to empty. Restoring a session does not restore a grant, attach to a PID or replay a command.

Use `shutdown_tree_with_report()` and inspect `is_clean()` before deleting session state. A known exit code can coexist with unconfirmed descendant cleanup. ACP close and delete report incomplete cleanup to the client and keep the session available for retry. The V1 and V2 initialization responses use the ACP package version.

Background Bash receipts now omit the constant `detached: false` line. Read `task_id` and `auto_wake` independently of that line. Keep historical text intact for delivery checks. The retired `detach` argument remains invalid.

See the [background task lifecycle specification](superpowers/specs/2026-12-30-background-task-lifecycle-design.md) for the ownership, cancellation and delivery rules.

# Upgrading from the pre-rename build

The application is now Tandrio; the command and Cargo package are `tandrio`.
Reinstall with `cargo install --path crates/tandrio`. Rename your environment
variables to use the `TANDRIO_` prefix, including `TANDRIO_API_KEY` and
`TANDRIO_HOME`. Copy your previous user directory to `~/.tandrio` to retain
`config.toml`, `sessions/`, `skills/`, and `AGENTS.md`; move project-local
skills into `.tandrio/skills`. Existing files are not migrated automatically.
Session lookup still uses the working directory's canonical path, so keep
your checkout at the same path to find existing sessions after copying them.

Historical subagent records retain their original configuration file paths and
credential environment variable names. Copying session history does not update
those references: restoring an old subagent can fail with `source_missing` or
`credential_missing` if the original configuration or variables are unavailable.
Keep those original references available to resume old subagents, or create new
subagents in Tandrio after upgrading.
