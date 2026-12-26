# `--json` output (ROADMAP-2 goal 193)

Every command takes the global `--json` flag. With it, stdout holds exactly
one JSON document and nothing else; everything the command prints for
people (progress, warnings, logs) goes to stderr. The exit code does not
change.

```json
{
  "schema_version": 1,
  "command": "cache stats",
  "ok": true,
  "exit_code": 0,
  "data": { "cache_dir": "node_modules/.pledge-cache", "exists": true, "entries": 4 },
  "error": null
}
```

- [`envelope.schema.json`](envelope.schema.json): the document itself.
  `ok` is `exit_code == 0`. On failure `data` is `null` (or what the
  command knew, as for `verify-dist`) and `error` is
  `{ "kind": "error" | "policy", "message", "diagnostics"? }`; `policy`
  means exit code 3 with the diagnostics also written to
  `.pledge/build-diagnostics.json`.
- `<command>.schema.json` (spaces become `-`, as in
  `cache-stats.schema.json`): the `data` of a successful run.
- Commands that serve until stopped (`dev`, `preview`, `serve`,
  `analyze` when it serves its page, `playground`) and watch
  modes write the envelope when they exit.
- `analyze` serves a page only without `--manifest` and `--out`, and then only
  with `--port` or when its output is a terminal.
- Commands whose schema is only `"type": "object"` return `{}` today.
  New fields are additive; a removed or renamed field raises
  `schema_version`.
- Argument errors found by the parser (unknown flag, missing value) are
  printed by the parser with exit code 2 and no envelope.

`analyze --json` and `explain --json` used to print their report as the
whole document; it is now the envelope's `data`.

Test: `cli_json_output_validates_against_the_documented_schemas`
(`crates/cli/tests/cli_json.rs`) runs the commands and validates their
output; `every_command_has_a_documented_json_schema` checks that every
command has a schema file.
