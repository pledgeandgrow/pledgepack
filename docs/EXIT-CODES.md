# Exit codes

`pledgepack` (the native binary is named `pledge`) exits with one of these codes. They are stable: a code keeps its
meaning across releases, and new codes are only added. The
`exit_codes_match_the_documented_table` test (crates/cli/tests/cli_help_docs.rs)
reads the table below and runs one command per code.

| Code | Meaning | Example |
|------|---------|---------|
| 0 | Success. | `pledgepack --version` |
| 1 | The command failed: build or transform error, missing file, I/O error, `verify-dist --against` found differences. | `pledgepack build` with a missing entry file |
| 2 | Usage error: unknown subcommand or flag, missing or invalid argument. Printed by the argument parser before anything runs. Also a removed command or flag (`dashboard`, `build --codegen`), with what replaced it. | `pledgepack --no-such-flag` |
| 3 | Refused by the build policy: one or more error diagnostics (`PP-…`). `.pledge/build-diagnostics.json` has been written before exit. | `pledgepack --policy p.json build` with an invalid policy (PP-POL-001) |

A crash (Rust panic) exits with 101. That is a bug, not a stable code.
Please report it. The panic writes a redacted crash report (no paths, env
values or source text) to `$PLEDGE_CRASH_DIR`, or `<temp>/pledge-crash/`;
attach it to the report. Nothing is sent anywhere.
