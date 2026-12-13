# Build benchmark results

Run notes (ROADMAP goal 66): 32 GB RAM, other builds running on the machine
(treat differences under ~20% as noise). pledgepack: a release `pledge.exe`
built from the main checkout on 2026-12-13 20:16, shortly before commit
ae3050e (this branch could not build its own release binary locally:
ROADMAP-2 goal 150). esbuild 0.28.1 and Vite 7.3.6 from the packages already
installed for pledgejs (nothing downloaded). rolldown and rspack were not
available locally; the weekly `bench` job runs all five.

2026-12-13T22:26:08.773Z · Node v24.10.0 · Windows_NT 10.0.26300 x64 · AMD Ryzen 7 250 w/ Radeon 780M Graphics (16 cores) · median of 5 runs

## 300 modules

| tool | version | cold build | warm build | JS output | gzip | brotli | JS files | runs in Node and correct |
|---|---|---|---|---|---|---|---|---|
| pledgepack | 0.6.0 (release) | 1.09 s | 721 ms | 158.3 KB | 11.1 KB | 7.5 KB | 4 | yes |
| esbuild | 0.28.1 | 119 ms | 137 ms | 17.4 KB | 3.4 KB | 2.6 KB | 3 | yes |
| vite | 7.3.6 | 1.65 s | 2.12 s | 19.3 KB | 4.1 KB | 3.2 KB | 3 | yes |

**Output quality probes (300 modules)**

| tool | dead barrel exports left (of 30) | dead lib exports left (of 40) | unreachable file emitted | dev-only branch kept | dynamic import split | source maps |
|---|---|---|---|---|---|---|
| pledgepack | 0 | 0 | no | no | yes | yes |
| esbuild | 0 | 0 | no | no | yes | yes |
| vite | 0 | 0 | no | no | yes | yes |

## 2000 modules

| tool | version | cold build | warm build | JS output | gzip | brotli | JS files | runs in Node and correct |
|---|---|---|---|---|---|---|---|---|
| pledgepack | 0.6.0 (release) | 5.49 s | 2.66 s | 975.6 KB | 51.6 KB | 30.6 KB | 4 | yes |
| esbuild | 0.28.1 | 389 ms | 335 ms | 113.4 KB | 18.7 KB | 13.7 KB | 3 | yes |
| vite | 7.3.6 | 4.20 s | 4.18 s | 118.6 KB | 19.5 KB | 14.5 KB | 3 | yes |

**Output quality probes (2000 modules)**

| tool | dead barrel exports left (of 30) | dead lib exports left (of 40) | unreachable file emitted | dev-only branch kept | dynamic import split | source maps |
|---|---|---|---|---|---|---|
| pledgepack | 0 | 0 | no | no | yes | yes |
| esbuild | 0 | 0 | no | no | yes | yes |
| vite | 0 | 0 | no | no | yes | yes |

Lower is better except "runs in Node and correct", "dynamic import split" and "source maps". Warm = persistent caches kept; tools without a persistent build cache show warm ~ cold.
