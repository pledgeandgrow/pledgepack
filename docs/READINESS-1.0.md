# PledgePack 1.0 readiness review

ROADMAP-2 goal 200, together with pledgejs goal 200. Recorded 2026-12-13 on
branch `roadmap-3-ci` (from `main` at ae3050e). **Status: draft, waiting
for maintainer sign-off** (section 4).

The registers are [../ROADMAP.md](../ROADMAP.md) (goals 1–100),
[../ROADMAP-2.md](../ROADMAP-2.md) (101–200),
[../ROADMAP-3.md](../ROADMAP-3.md) (from 201) and
[SECURITY-100.md](SECURITY-100.md). A goal is done (`[x]`) only when a named
test or a committed CI job proves it; those are not repeated here. This page
lists **every goal that is not done**, what it waits for, and the decision
it needs. The test `readiness_review_lists_every_open_goal`
(`crates/cli/tests/repo_gates.rs`) fails when a goal that is open or partial
in a register has no row here. When a goal is closed, delete its row.

IDs: `R1-n` is ROADMAP.md, `R2-n` ROADMAP-2.md, `R3-n` ROADMAP-3.md, `S-n` SECURITY-100.md.

## 1. Counts (recounted 2026-12-17)

| Register | Done | Partial | Open |
|---|---|---|---|
| ROADMAP.md | 93 | 7 | 0 |
| ROADMAP-2.md | 80 | 18 | 2 |
| ROADMAP-3.md (2026-12-23) | 100 | 0 | 8 |
| SECURITY-100.md | 96 | 4 | 0 |
| pledgejs ROADMAP.md (read-only snapshot) | 93 | 7 | 0 |
| pledgejs ROADMAP-2.md (read-only snapshot) | 89 | 11 | 0 |
| pledgejs SECURITY-100.md (read-only snapshot) | 98 | 1 | 1 |

A parallel branch (`roadmap-3-out`) worked on the output and performance
goals (R1-61, R2-112, 119, 120, 122, 124, 128, 137, 148, 152, 163, 166,
193). Their rows below were brought up to date with the registers on
2026-12-15; R2-122, R2-124 and R2-193 are done and their rows are gone.

## 2. What blocks 1.0

Four kinds of work are left. None of them is a known defect in shipped
behaviour; each needs something this repository cannot do on its own.

1. **A release.** Provenance, SBOM, signatures, trusted publishing, channels
   and the `pledge update` check can only be proven by publishing 0.5.0
   (R2-189). Everything for it is in `release.yml`; it has never run for
   real.
2. **A first CI run.** Nothing in this repository has run on GitHub
   Actions. Many goals are closed on a committed job plus a test that pins
   it; their first run may still fail and reopen them.
3. **pledgejs.** Some goals are done when a job runs in both repos.
4. **People.** An external audit, review of the dependency baseline,
   branch-protection settings and the sign-off below.

## 3. Every goal that is not done

### Needs a release (maintainer)

| ID | Goal | State | Waits for | Decision needed |
|---|---|---|---|---|
| R1-81 | crates.io trusted publishing | [~] | trusted publisher on crates.io | whether any crate is published at all (CONTRIBUTING says none are) |
| R1-90 | Release channels | [~] | releases | channel policy (canary/stable/lts cadence) |
| R2-189 | Publish 0.5.0 | [~] | crates.io (R1-81) and a recorded `pledge update` check | 0.5.0 is on GitHub and npm (2026-12-17) |
| R2-190 | pledgejs on the published version | [ ] | pledgejs CI on the published binary | none |
| R2-197 | Deprecation process | [~] | a warning release before removals | accept that 0.5.0's removals (federation, graphql, `build --codegen`) ship without one; migrate rules exist for all three |
| S-83 | crates.io trusted publishing | [~] | same as R1-81 | |

### Needs a first CI run

| ID | Goal | State | Waits for | Decision needed |
|---|---|---|---|---|
| R1-66 | Publish benchmarks | [~] | weekly `bench` job (rolldown, rspack); local esbuild/Vite results are committed | none; the numbers show pledgepack slower and larger than esbuild on the synthetic fixture |
| R1-84 | Minimum release age for dependencies | [~] | a pull request run (needs crates.io API) | none |
| R2-150 | rustc crash on Windows | [~] | 20 consecutive Windows CI builds | none: cause found (commit limit), documented |
| R2-155 | Differential testing vs esbuild | [~] | weekly `differential` job on the full corpus | none: the 8 pledgepack-only failures found locally were fixed 2026-12-14 and `triage.json` is empty |
| R2-188 | MSRV policy | [~] | the `msrv` job (Rust 1.95 not installed locally) | none |
| R1-88 | OpenSSF Scorecard | [~] | a green run of the new `ossf/scorecard-action` workflow, then the badge | none: the repository is public |
| S-90 | OpenSSF Scorecard | [~] | same as R1-88 | |
| S-86 | Minimum release-age policy | [~] | same as R1-84 | |

### Needs pledgejs or a repository setting

| ID | Goal | State | Waits for | Decision needed |
|---|---|---|---|---|
| R2-183 | `pledge verify` on a real app in CI | [~] | the same job in pledgejs's CI | none (requested in CONTRACT-NOTES) |
| R2-185 | Dependency audits | [~] | review of 686 baseline exemptions; the `vet` job marked required | accept the baseline as reviewed, or review crate by crate; who reviews |
| R2-196 | Contract v3 golden files in both CIs | [~] | pledgejs's matching job; both marked required | none (requested in CONTRACT-NOTES) |
| R2-200 | This review | [~] | sign-off below; pledgejs goal 200 | sign-off |

### Engineering left (output and performance)

| ID | Goal | State | Waits for | Decision needed |
|---|---|---|---|---|
| R1-61 | Scope-hoisted ESM output | [~] | design | `build.scopeHoist` is on by default and folds ES modules within a chunk (2,000-module fixture: 15.4 KB brotli, esbuild 13.7 KB); chunks and CommonJS still go through the `__pp` runtime: whether 1.0 needs runtime-free ESM between chunks |
| R2-112 | Remove the dead path | [~] | a contract change dropping policy v1; a coverage job | agree in the contract to drop policy v1 / manifest v2 |
| R2-119 | Fast server rebuilds in dev | [ ] | a dev-time server build and a contract consumer for it | whether pledgejs wants dev server bundles at all |
| R2-120 | Node target versions | [~] | the `output-gates` job on Node 20 | none |
| R2-125 | Measure against other bundlers | [~] | rolldown and two large npm apps; a regression threshold | which two apps |
| R2-128 | Downlevel per browserslist | [~] | a run in the oldest target engine (none available locally) | oldest supported engine |
| R2-137 | Dev cold start under 1 s | [~] | default rate limit | raise the default dev rate limit or not |
| R2-148 | Binary under 20 MB | [~] | 15 MB more (default release binary is 35.0 MB; sass, images, JS plugins and remote cache are already optional) | what else leaves the default binary |
| R2-152 | Parallel graph walk measured | [~] | scaling result (×1.64 at 8 threads) | accept the measured scaling |
| R2-163 | Unicode and long file paths | [~] | cross-OS fixture run | none |
| R2-166 | No panics on any input | [~] | CLI fuzz job run | none |
| R3-283 | Styles of lazy parts load with them | [ ] | time after 0.6.0 | none |
| R3-284 | Worker addresses found by the parser | [ ] | time after 0.6.0 | none |
| R3-303 | Addresses in a `?inline` stylesheet | [ ] | time after 0.6.0 | none |
| R3-304 | Globs in code written in the page | [ ] | time after 0.6.0 | none |
| R3-305 | Reading a property counts as an effect | [ ] | time after 0.6.0 | none |
| R3-306 | Top-level `this` in a module | [ ] | time after 0.6.0 | none |
| R3-307 | Every JSON key on `import * as` | [ ] | time after 0.6.0 | none |
| R3-308 | Pages in folders are built | [ ] | time after 0.6.0 | none |
| R3-309 | Package styles between the app's own | [ ] | time after 0.6.0 | none |
| R3-310 | `export … from` before a later `import` | [ ] | time after 0.6.0 | none |
| R3-311 | Only the used part of a package with two entry points | [ ] | time after 0.6.0 | none |

### Needs people

| ID | Goal | State | Waits for | Decision needed |
|---|---|---|---|---|
| R1-100 | External review | [~] | an independent audit | who audits, budget |
| S-100 | External review | [~] | same as R1-100 | |

## 4. Sign-off

| Role | Name | Date | Decision |
|---|---|---|---|
| pledgepack maintainer | | | |
| pledgejs maintainer | | | |

Sign-off means: every row above is either accepted as not needed for 1.0
or has an owner, and [STATUS.md](STATUS.md) matches the shipped binary.
