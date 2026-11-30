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
