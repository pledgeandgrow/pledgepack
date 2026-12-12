# Diagnostic codes

Every code pledgepack writes to `.pledge/build-diagnostics.json`
(CONTRACT §4, CONTRACT-V3 §3). The test
`cli_help_docs::every_diagnostic_code_has_a_docs_page` checks that each code
in `pledgepack_core::policy::codes::ALL` has a page here.

- [PP-CAP-001](PP-CAP-001.md) — A module or package uses a capability its grant does not include
- [PP-SEC-001](PP-SEC-001.md) — A secret marker module is reachable from a client entry
- [PP-SEC-002](PP-SEC-002.md) — Client code references a non-public environment variable
- [PP-SEC-003](PP-SEC-003.md) — A secret-looking token is in an emitted client file
- [PP-BND-001](PP-BND-001.md) — A server-only module is reachable from a client entry
- [PP-BND-002](PP-BND-002.md) — A client entry reaches a server-only entry module
- [PP-BUD-001](PP-BUD-001.md) — A route's JavaScript is over its budget
- [PP-CSP-001](PP-CSP-001.md) — An inline script was emitted while the policy forbids them
- [PP-POL-001](PP-POL-001.md) — The build policy is invalid
- [PP-INT-001](PP-INT-001.md) — A node_modules package does not match its lockfile
- [PP-ENT-001](PP-ENT-001.md) — An entry in `entries` or `server.entries` is invalid or missing
