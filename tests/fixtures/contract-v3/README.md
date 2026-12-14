# Contract v3 golden files

Examples matching `CONTRACT-V3.md` (§2 build policy v2, §3 diagnostics v2,
§4 route manifest v3). pledgejs copies them byte for byte to
`packages/bundler-pledgepack/test/fixtures/contract-v3/` (CONTRACT-V3 §8).

pledgepack's own tests parse each file with the production types:

- `build-policy-v2.json` — `policy::tests::contract_v3_golden_policy_parses`
- `diagnostics-v2.json` — `policy::tests::contract_v3_golden_diagnostics_round_trip`
- `manifest-v3.json` — `tests::contract_v3_golden_manifest_matches_types`
  (adapter-pledgestack) and `contract_v3_e2e::built_manifest_has_golden_shape`
  (cli), which checks a real build writes every key the golden file has.

Do not edit these files without a matching CONTRACT-V3.md change.

Byte for byte (ROADMAP-2 goal 196): `.gitattributes` turns off end-of-line
conversion for the JSON files, `SHA256SUMS` pins their bytes, and
`scripts/check-contract-golden.sh [PLEDGEJS_DIR]` checks the pins and, given
a pledgejs checkout, that pledgejs's copies are identical (CI job
`contract-v3-golden`; test `contract_v3_golden_files_match_their_pins`).
A contract change updates the JSON, `SHA256SUMS` and pledgejs's copy together.
