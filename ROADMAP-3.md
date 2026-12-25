# PledgePack Roadmap 3: goals 201–321

What was wrong or missing when the bundler was used by hand before 0.6.0,
after [ROADMAP.md](ROADMAP.md) (1–100) and [ROADMAP-2.md](ROADMAP-2.md)
(101–200). Those files still track their own open goals.

**Rules** (same as ROADMAP.md):
- `[x]` only when a named test proves it.
- `[~]` when partly done: say what is left.
- Each goal is one thing a person using pledgepack would notice.

**Where this list comes from** (2026-12-23): reading the code of the dev
server, the dependency pre-bundler and the build, and running all three on
small projects with ordinary and odd input. Most entries were found that way,
not planned.

Now (2026-12-23): 100 done, 21 open (283, 284, 303–321). Goals 201–311 are the problems found by use; 312–321
are about speed and size (section J).

---

## A. Imports and resolution (201–213)

201. [x] **The build finds imports with the parser.** It searched the text for `import` and `from`: code samples in strings and comments became imports, and unusual spacing hid real ones. *Done when:* imports in strings, templates and comments are ignored, and every real form is found. **Status:** `every_import_form_is_found_in_order_with_its_range`, `code_samples_and_comments_are_not_imports`, `computed_specifiers_name_nothing`.
202. [x] **The dev server rewrites only real imports.** The same text search ran on every served module and changed strings that looked like imports. *Done when:* a string `"import x from 'y'"` reaches the browser unchanged. **Status:** `imports_become_addresses_only_where_they_are_imports`, `rewriting_touches_only_real_specifiers`.
203. [x] **Packages are found from any folder.** Pre-bundling scanned only `src`, `app`, `components` and `lib`; a package used in `features/` was not prepared. *Done when:* a package imported only from another folder is pre-bundled, and one named in a comment is not. **Status:** `packages_are_found_in_any_imported_folder_and_only_in_code`.
204. [x] **Two versions of one package stay apart in dev.** A dependency's own older copy was replaced by the project's. *Done when:* each importer gets the version Node would give it. **Status:** `two_versions_of_a_package_stay_apart`.
205. [x] **CommonJS packages can require JSON and packages named like Node modules.** `require('./data.json')` broke pre-bundling, and an installed `events` or `buffer` was taken for the Node one. *Done when:* both load. **Status:** `a_commonjs_package_can_require_json_and_an_installed_builtin`.
206. [x] **An optional `require` in a `try` block may be missing.** The build stopped on packages that probe for an optional one. *Done when:* the build succeeds and the `catch` runs. **Status:** `a_require_in_a_try_block_is_optional`.
207. [x] **Packages are prepared when first asked for, from the project.** One that was not found at startup was loaded from a public CDN (esm.sh). *Done when:* every package a page asks for is served from `node_modules`, with no address outside the project. **Status:** `package_ids_are_pre_bundled_on_request`.
208. [x] **Type-only imports are dropped before resolution.** `import type` of a package that has only types was an unresolved import. *Done when:* the specifier is not looked up. **Status:** `type_only_imports_are_left_out`.
209. [x] **Every missing import is reported at once, with its place.** The build stopped at the first, without a line. *Done when:* one run lists all of them as `file:line:column` with a next step. **Status:** `a_missing_import_says_what_to_do`, `a_missing_import_says_where_and_what`.
210. [x] **A mistyped package gets a suggestion.** `recat-dom` was only "not found". *Done when:* the message names `react-dom` and otherwise the install command. **Status:** `a_mistyped_package_gets_the_name_it_resembles`.
211. [x] **`tsconfig.json` paths work without repeating them as aliases.** `paths` and `baseUrl` were ignored, or only used in dev. *Done when:* dev, build and policy checks resolve them as TypeScript does, also through `extends`. **Status:** `tsconfig_paths_and_base_url_resolve_like_the_type_checker`.
212. [x] **An alias cannot go around a policy.** The policy graph did not follow config aliases, so a server file imported through one was not seen. *Done when:* the boundary check reports it. **Status:** `a_config_alias_is_followed`.
213. [x] **`/src/x` in an import names the project's file.** It worked in dev and failed in a build. *Done when:* both resolve it from the project folder. **Status:** `a_root_url_names_the_projects_own_file`.

## B. Dev server (214–228)

214. [x] **Files are served as what they are.** An image or text file opened by address came back as a JavaScript module. *Done when:* the address gives the bytes and the right type; only an import gives a module. **Status:** `files_are_bytes_unless_a_module_asks_for_them`, `types_and_charsets`.
215. [x] **`?raw`, `?url` and `?inline` work in dev.** They were ignored or only worked in one of dev and build. *Done when:* each gives the text, the address or the content. **Status:** `files_are_bytes_unless_a_module_asks_for_them`, `a_query_asks_for_a_value_about_the_file`.
216. [x] **CommonJS files of the project load in dev.** `import { sum } from './old'` failed in the browser when `old.js` used `exports`. *Done when:* named imports of such a file work. **Status:** `other_pages_commonjs_files_and_workers_load`.
217. [x] **Pages besides `index.html` open in dev.** `/admin/` gave the first page. *Done when:* each `*.html` page opens at its own address. **Status:** `other_pages_commonjs_files_and_workers_load`.
218. [x] **Workers run in dev.** The hot-reload code used `window`, which a worker does not have. *Done when:* a worker module loads without an error. **Status:** `other_pages_commonjs_files_and_workers_load`.
219. [x] **Edits reach the page without a policy file.** `import.meta.hot` handlers did not run and style changes needed a reload. *Done when:* in a real browser CSS changes in place, handlers run, and an unhandled change reloads. **Status:** `edits_reach_the_page_without_a_policy`.
220. [x] **Fast Refresh in a plain React project.** It needed a PledgeStack policy. *Done when:* a component edit keeps its state in a project that only has `react-refresh` installed. **Status:** `fast_refresh_works_in_a_plain_react_project`.
221. [x] **Error positions in dev point at the source.** The hot-reload code added above each module moved every line of its source map. *Done when:* a mapped position is the written line. **Status:** `hot_reload_polyfill_keeps_source_maps_right`.
222. [x] **Workspace packages load in dev.** A file outside the project folder was refused even when the app imported it. *Done when:* an imported file is served, a neighbouring `.env` or key never. **Status:** `a_workspace_file_is_served_once_it_is_imported_and_secrets_never`, `an_imported_file_is_servable_unless_it_is_a_secret`.
223. [x] **Every kind of importable file is watched.** Changes to images, text, YAML or wasm did nothing. *Done when:* each causes an update. **Status:** `every_importable_file_is_watched_and_build_output_is_not`.
224. [x] **A build does not reload the dev page.** Writing the output folder counted as an edit. *Done when:* changes in the output folder send nothing. **Status:** `every_importable_file_is_watched_and_build_output_is_not`.
225. [x] **A changed setting asks for a restart.** Editing `.env`, the config or `tsconfig.json` had no effect and no message. *Done when:* the terminal says which file changed and what to do. **Status:** `a_changed_setting_asks_for_a_restart`.
226. [x] **A taken port is not the end.** The server failed with a system error. *Done when:* it uses the next free port, or names the port when one was chosen. **Status:** `dev_server_and_a_taken_port`.
227. [x] **Dev has no content policy the build lacks.** A project without a CSP was blocked from loading fonts or APIs in dev only. *Done when:* such pages carry only the rules that cannot break them. **Status:** `dev_pages_are_not_held_to_a_policy_the_build_does_not_have`.
228. [x] **`import.meta.env` is an object in dev.** Browsers have none, so `const { MODE } = import.meta.env` threw. *Done when:* destructuring and `BASE_URL` work in dev. **Status:** `pages_and_modules_get_the_same_variables_as_in_a_build`.

## C. Files and addresses in the output (229–239)

229. [x] **Imported files are in the output.** An imported image or font gave an address nothing was written to. *Done when:* each is in `assets/` under a name that follows its content. **Status:** `files_the_app_names_are_in_the_output`, `hashed_names_are_safe_and_follow_the_content`.
230. [x] **`public/` is copied.** The dev server served it, the build left it out. *Done when:* its files are in the output, hidden ones such as `.env` are not. **Status:** `files_the_app_names_are_in_the_output`, `public_files_are_copied_without_the_hidden_ones`.
231. [x] **Files named by a page are in the output.** Icons, images, `srcset` and stylesheets in `index.html` kept their source address. *Done when:* each address in the built page has a file. **Status:** `files_the_app_names_are_in_the_output`, `addresses_are_found_and_the_rest_is_kept`.
232. [x] **`url()` in CSS keeps naming the same file.** A stylesheet imported from another folder lost its fonts and images. *Done when:* addresses are rewritten for the place the CSS ends up in. **Status:** `rebased_urls_name_the_same_file`, `only_real_urls_are_rewritten`.
233. [x] **`?raw`, `?url` and `?inline` in builds.** The query was part of the file name and the import failed. *Done when:* the build gives the same values as dev. **Status:** `files_the_app_names_are_in_the_output`.
234. [x] **Wasm files keep no path of the build machine.** The module held an absolute path and the file was not written. *Done when:* the address is under `base` and no local path is in the output. **Status:** `files_the_app_names_are_in_the_output`.
235. [x] **`new URL('./file', import.meta.url)` ships the file.** The usual way to name a file from a module was left as written. *Done when:* the file is in the output and the address works. **Status:** `module_relative_files_and_every_kind_of_base`, `only_files_next_to_the_module_are_imported`.
236. [x] **`base` may be a CDN or `./`.** Both gave broken addresses such as `/https://cdn…`. *Done when:* scripts, styles, lazy parts and files load from either. **Status:** `module_relative_files_and_every_kind_of_base`, `test_base_path_on_a_cdn_or_next_to_the_page`.
237. [x] **`import.meta.glob` runs in builds.** The files it named were not part of the bundle. *Done when:* lazy and eager forms load in a built app. **Status:** `import_meta_glob_loads_the_files_in_a_build`.
238. [x] **`import.meta.glob` options.** Lists, `!` exclusions, aliases, `import` and `query` were ignored. *Done when:* each does what its documentation says. **Status:** `options_lists_and_aliases`.
239. [x] **A glob that cannot be worked out is an error.** It became an empty object without a word. *Done when:* the message has the file, line and reason. **Status:** `what_cannot_be_looked_up_is_an_error_with_a_place`.

## D. Styles (240–245)

240. [x] **CSS Modules scope every selector.** Compound selectors, `:not()`, ids and keyframes kept global names, so two modules could collide. *Done when:* each local name is scoped and `:global` is not. **Status:** `every_kind_of_selector_is_scoped`.
241. [x] **`composes` works, also from other files.** The class list missed the composed names or their rules. *Done when:* a composed element gets every class and its styles. **Status:** `composes_adds_the_other_classes_and_their_rules`, `css_modules_compose_across_files_in_a_build`.
242. [x] **Scoped names do not depend on the folder.** The same project gave other names on another machine. *Done when:* two folders give the same names. **Status:** `class_names_do_not_depend_on_the_folder`.
243. [x] **Sass loads partials and packages.** `@use './vars'` and package files were not found. *Done when:* `_vars.scss`, folder indexes and packages load, and the result gets the normal CSS treatment. **Status:** `sass_loads_files_and_gets_the_css_treatment`.
244. [x] **`@import` with conditions, packages and remote addresses.** `layer()`, `supports()` and media lists were dropped, and remote imports ended up where browsers ignore them. *Done when:* each keeps its meaning. **Status:** `conditions_packages_and_remote_imports`.
245. [x] **A missing `@import` is an error.** The rule vanished and the page lost its styles silently. *Done when:* the build stops with the file and line. **Status:** `a_missing_import_is_an_error_with_its_place`.

## E. Correct and smaller output (246–269)

246. [x] **A module imported both ways runs.** One imported normally and with `import()` threw in the browser. *Done when:* both imports give the same module. **Status:** `a_module_imported_statically_and_dynamically_runs`.
247. [x] **Lazy parts can share a module.** The shared module was in only one of them, so the other failed when loaded first. *Done when:* they load in any order. **Status:** `lazy_parts_that_share_a_module_load_in_any_order`.
248. [x] **The page decides what is built.** A project whose `index.html` named `/src/app.js` still needed `entry`. *Done when:* module scripts of the page are the entries, as in dev. **Status:** `html_pages_decide_what_is_built`.
249. [x] **Several pages in one build.** Only `index.html` was written. *Done when:* each page has its own scripts and styles, with integrity values. **Status:** `html_pages_decide_what_is_built`.
250. [x] **`build --watch` writes.** It noticed a change but did not produce new output, and stopped at a syntax error. *Done when:* each save gives new files, also after an error. **Status:** `watch_mode_writes_new_output_and_survives_errors`, `only_files_a_build_reads_start_one`.
251. [x] **`define` changes values, not text.** It replaced the name inside strings, object keys and local variables after minifying: `{ V: 1 }` became `{ 2: 1 }`. *Done when:* only expressions that read the name change. **Status:** `define_changes_expressions_and_nothing_else`, `define_skips_member_access_and_keeps_json`.
252. [x] **Code behind a false `define` is not shipped.** `if (__DEV__) import('./debug')` kept the branch and its file. *Done when:* neither is in the output. **Status:** `constants_and_env_reach_code_pages_and_types`.
253. [x] **`import.meta.env` as a whole has the public variables.** `const { PLEDGE_API } = import.meta.env` was `undefined` in a build. *Done when:* public variables are on it and private names are not. **Status:** `import_meta_env_has_the_public_values`, `constants_and_env_reach_code_pages_and_types`.
254. [x] **`%NAME%` in a page is filled in.** `<title>%PLEDGE_TITLE%</title>` was shown as written. *Done when:* public variables, `MODE` and `BASE_URL` are inserted, escaped; other text stays. **Status:** `pages_and_modules_get_the_same_variables_as_in_a_build`, `constants_and_env_reach_code_pages_and_types`.
255. [x] **String enums have the right values.** The compiled object also had reversed keys. *Done when:* a string enum has one key per member. **Status:** `typescript_constructs_run_as_written`.
256. [x] **`export default class {}` may be followed by code.** The output was a syntax error. *Done when:* the module runs. **Status:** `an_insertion_stays_before_the_range_that_starts_there`, `typescript_constructs_run_as_written`.
257. [x] **Decorators without their setting are an error.** They were copied to the output, which no browser runs. *Done when:* the message names the file, line and the `tsconfig.json` option. **Status:** `typescript_constructs_run_as_written`.
258. [x] **`#!` first lines are accepted.** Bundling such a file gave a syntax error. *Done when:* the module runs. **Status:** `typescript_constructs_run_as_written`.
259. [x] **Invalid JSON is an error with its place.** It was reported as a script error in generated code. *Done when:* the message is `file.json:line:column` with the reason. **Status:** `odd_input_is_built_or_named`.
260. [x] **Very long expressions build.** A generated string of thousands of parts overflowed the stack and ended the process. *Done when:* 20,000 joined strings build. **Status:** `odd_input_is_built_or_named`.
261. [x] **Circular imports are named once.** Messages gave internal numbers, once per import. *Done when:* one line shows the circle as project files. **Status:** `circles_are_found_once_and_by_name`, `odd_input_is_built_or_named`.
262. [x] **Pages without lazy parts load one script.** They also fetched an empty table of lazy parts. *Done when:* `__pp_manifest.js` is neither written nor requested then. **Status:** `a_page_without_lazy_parts_loads_one_script`.
263. [x] **`optimize` switches are obeyed.** `treeShake`, `splitChunks` and `minify` did nothing or only covered JavaScript. *Done when:* each changes the output it names, `minify: false` for CSS too. **Status:** `optimize_switches_do_what_they_say`.
264. [x] **Code written in the page is built.** `<script type="module">import …</script>` in `index.html` worked in dev and stopped the build with "No pages found". *Done when:* it is bundled like a file and leaves the page. **Status:** `code_written_in_the_page_is_built`, `module_scripts_written_in_the_page_are_found`.
265. [x] **Comments are not shipped.** Notes and JSDoc from the source were in minified output. *Done when:* only licence comments are left. **Status:** `optimize_switches_do_what_they_say`.
266. [x] **Source maps are published only when asked for.** `sourcemap: false` was an unknown setting that switched production maps *on*, and any YAML, TOML or CSV import wrote a map as well. *Done when:* `sourcemap` and `sourceMaps` take `true`, `false`, `"hidden"` and `"nosources"`, and nothing else writes a `.map` file. **Status:** `source_maps_are_written_only_when_asked_for`, `odd_input_is_built_or_named`.
267. [x] **Invalid YAML and TOML stop the build.** A broken YAML file was imported as `{}` without a word; TOML errors had no file name. *Done when:* the message is `file.yaml:line:column` with the reason. **Status:** `odd_input_is_built_or_named`.
268. [x] **Data files keep their values.** A TOML date became an internal object, YAML `no` (Norway) became `false`, and a YAML key such as `default` was a syntax error. *Done when:* dates and words are text, and every key is on the default export. **Status:** `yaml_words_and_reserved_keys`, `odd_input_is_built_or_named`.
269. [x] **CSV and TSV values may hold separators and line breaks.** A quoted line break split a row in two, and a comma in a TSV value shifted every column after it. *Done when:* the rows have the values that were written. **Status:** `tables_keep_separators_and_line_breaks_in_values`.

## F. Command line and configuration (270–282)

270. [x] **Output in a pipe or file is plain text.** Colour codes ended up in CI logs. *Done when:* there are none unless the reader is a terminal; `NO_COLOR` and `FORCE_COLOR` decide. **Status:** `colour_follows_the_reader_and_the_user`, `build_output_is_plain_text_with_the_files_it_wrote`.
271. [x] **A build lists what it wrote.** It gave no names or sizes. *Done when:* each file has its size and gzip size, largest first. **Status:** `build_output_is_plain_text_with_the_files_it_wrote`.
272. [x] **Budgets measure the files visitors download.** They were compared with sizes from before minifying. *Done when:* a budget passes or fails on the written files. **Status:** `budgets_measure_the_written_files`.
273. [x] **Mistakes are named before work starts.** A missing `--config` file or an unusable output folder came up late or not at all. *Done when:* both stop at once with a sentence. **Status:** `mistakes_are_named_before_the_work_starts`.
274. [x] **`pledge why` and `verify-dist` answer correctly.** `why` printed machine paths and succeeded for unknown modules; `verify-dist` looked in the wrong folder. *Done when:* project paths, exit code 1 when not found, and the configured output folder. **Status:** `mistakes_are_named_before_the_work_starts`.
275. [x] **`pledge clean` removes only what builds wrote.** It deleted any folder called `dist`. *Done when:* a folder without pledgepack's manifest stays. **Status:** `clean_removes_only_what_builds_wrote`.
276. [x] **`preview` prints the address it listens on, under `base`.** `--port 0` printed port 0, and a site built for `/app/` gave 404. *Done when:* the printed address opens the site. **Status:** `preview_prints_the_port_it_listens_on`.
277. [x] **`analyze` works in scripts.** It kept a server running and never ended. *Done when:* without a terminal it prints the largest modules and exits; `--out` writes the report. **Status:** `analyze_ends_when_nobody_can_open_a_page`.
278. [x] **Config files are read as people write them.** Comments in `pledge.json`, and constants, templates or spreads in `pledge.config.ts`, were errors or silently dropped. *Done when:* each is read; a value that needs running code is named. **Status:** `config_files_are_read_as_people_write_them`, `values_written_in_the_file_are_worked_out`.
279. [x] **A wrong setting is named.** The message was about JSON types without the key. *Done when:* it gives the setting and what it expects; `entry` may be one string. **Status:** `config_files_are_read_as_people_write_them`.
280. [x] **Generated types match what the code gets.** `pledge-env.d.ts` called `PLEDGE_PORT=3000` a number, but the code gets text, and it referred to types that do not exist. *Done when:* values from a file are `string`, and the reference is only written when it resolves. **Status:** `constants_and_env_reach_code_pages_and_types`.
281. [x] **TypeScript knows what can be imported.** `import logo from './logo.svg'`, `?raw`, CSS Modules, `import.meta.glob` and `import.meta.hot` were type errors. *Done when:* `pledgepack/client` declares them and is in the npm package. **Status:** `client_types_are_in_the_package`.
282. [x] **Advice about optional features can be followed.** Messages said `cargo install pledgepack-cli`, but the crates are not on crates.io. *Done when:* they name the repository. **Status:** `advice_to_install_a_feature_can_be_followed`.

## G. Not finished (283–284)

283. [ ] **Styles of lazy parts load with them.** Every page links the stylesheets of all lazy parts from the start. Nothing breaks, but a visitor downloads styles that may never be used. *Done when:* the stylesheet of a lazy part is requested when the part is, with its integrity value. **Status:** Not started (2026-12-23): it changes how lazy parts load, which is too much right before a release.
284. [ ] **The older text-based helpers for workers use the parser.** Imports are found by the parser, but the address in `new Worker(new URL(…))` is still replaced by searching the compiled text. *Done when:* a string containing that text is not changed. **Status:** Not started (2026-12-23).

## H. After the review (285–302)

Found by an independent review of the first 84 goals, or by looking for the same mistakes afterwards.

285. [x] **`import()` and globs keep every export.** A file that read one name with `import` and another with `import()` or `import.meta.glob` got `undefined` for the second. *Done when:* both names arrive, in plain and policy builds. **Status:** `an_import_call_may_read_every_export`, `import_calls_and_globs_ask_for_whole_modules`, `v3_lazy_exports_and_forwarded_effects_reach_the_browser`.
286. [x] **Files that only import keep what they import.** A `polyfills.ts` or `index.ts` made of imports was dropped with the effects and stylesheets behind it. *Done when:* what it imports runs in order; `"sideEffects": false` still counts. **Status:** `files_that_only_import_keep_what_they_import`, `a_pure_module_with_effectful_imports_becomes_a_list_of_them`.
287. [x] **CSS is in import order.** Plain builds wrote the stylesheets in reverse, so the wrong rule won. *Done when:* the file has the order of the imports, imported files first. **Status:** `css_is_in_import_order`.
288. [x] **`@import` is read as CSS.** One in a comment stopped the build, one over two lines was missed. *Done when:* comments and strings are skipped. **Status:** `conditions_packages_and_remote_imports`.
289. [x] **A remote `@import` keeps the conditions around it.** `@import './print.css' print` lost `print` for the remote stylesheets of `print.css`. *Done when:* the condition is on the import that moves to the top. **Status:** `a_remote_import_keeps_the_conditions_around_it`.
290. [x] **Stylesheets that cannot be used are errors.** A file outside the project, or a missing `x.css` without `./`, stayed in the output as an import of nothing. *Done when:* a file of the workspace is inlined and anything else stops the build. **Status:** `an_import_from_outside_the_project_is_an_error_or_from_the_workspace`, `conditions_packages_and_remote_imports`.
291. [x] **`image-set()` strings and `%20` in `url()`.** `image-set("./a.png" 1x)` and `url("a%20b.png")` kept the address of the source. *Done when:* both name the copy in the output. **Status:** `only_real_urls_are_rewritten`, `css_addresses_are_found_however_they_are_written`.
292. [x] **`composes` through a class of the same file.** `.a` composing `.b` composing `.c` lacked `.c`. *Done when:* all three classes are on the element. **Status:** `composes_adds_the_other_classes_and_their_rules`.
293. [x] **CSS Modules may have any class name.** A class called `window` or `document` broke the module in dev. *Done when:* only the exported name is that of the class. **Status:** `a_class_may_have_the_name_of_anything`.
294. [x] **`import.meta.glob` is a value everywhere.** `() => import.meta.glob(…)` returned nothing. *Done when:* the map is in parentheses. **Status:** `the_map_is_a_value_wherever_the_call_stands`.
295. [x] **`build --watch -o` stops.** The build's own output started the next build, forever. *Done when:* files in the output folder are not changes, however it is written. **Status:** `the_output_folder_of_an_option_is_not_a_change`.
296. [x] **Workers follow `base`.** A site at `/app/` asked for `/src/w.js`. *Done when:* the address starts with `base`. **Status:** `worker_url_is_resolved_relative_to_importer_and_maps_ts_to_js`.
297. [x] **Pages the build leaves out are named.** `admin/index.html` worked in dev and was missing from the output without a word. *Done when:* a warning names the file and how to include it. **Status:** `a_page_the_build_leaves_out_is_named`.
298. [x] **JSON keeps its order.** `Object.keys` of an imported JSON or YAML file was sorted. *Done when:* it is that of the file. **Status:** `json_keeps_its_keys_in_order`.
299. [x] **A parameter called `require`.** `function g(require) { return require('x') }` stopped the build. *Done when:* it is left alone. **Status:** `a_require_of_ones_own_need_not_resolve`.
300. [x] **`import()` gives a namespace.** `(await import('react')).default` was `undefined` for CommonJS packages, a target with a top-level `await` was not waited for, and `import('@/page')` through an alias or package name was loaded with the page. *Done when:* all three do what they do elsewhere. **Status:** `import_calls_give_a_namespace`.
301. [x] **The dev server serves the workspace, not the disk.** Any path in an import or a `url()`, also one in a dependency, could be read through `/@fs/`. *Done when:* outside the project only files of the workspace and of linked packages are served. **Status:** `a_file_outside_the_project_is_not_served_because_something_names_it`.
302. [x] **A file is only worked on as often as needed.** Every file was parsed up to three more times than needed, and the `.env` files were checked again for each of them. *Done when:* only files that need an extra pass or a constant get one. **Status:** `extra_parses_are_for_files_that_need_them`, `constants_are_looked_up_for_the_files_that_name_them`.

## I. Found by the review, not finished (303–311)

303. [ ] **Addresses in a `?inline` stylesheet.** `import css from './a.css?inline'` keeps `url(./a.png)` as written, which means nothing in a string. *Done when:* the address of the copied file is in the string. **Status:** Not started (2026-12-23).
304. [ ] **Globs in code written in the page.** `import.meta.glob('./src/*.js')` in an inline script of `index.html` finds nothing, with a warning. *Done when:* it starts at the page, as an `import` there does. **Status:** Not started (2026-12-23).
305. [ ] **Reading a property counts as an effect.** A file that only has `export const v = o.x` is dropped when nobody reads `v`, also when `x` is a getter that does something. esbuild and Rollup keep it. *Done when:* the getter runs, and the size cost is known. **Status:** Not started (2026-12-23).
306. [ ] **Top-level `this` in a module.** It is an object, not `undefined`. *Done when:* it is `undefined` in ES modules. **Status:** Not started (2026-12-23).
307. [ ] **Every JSON key on `import * as`.** Keys such as `class` or `my-key` are on the default export only. *Done when:* the namespace has them, as with esbuild. **Status:** Not started (2026-12-23).
308. [ ] **Pages in folders are built.** `admin/index.html` is only named (see goal 297). *Done when:* it is written to `admin/index.html` with its scripts. **Status:** Not started (2026-12-23).
309. [ ] **Package styles between the app's own.** Package styles and shared styles are files of their own, so a package stylesheet imported between two of the app's comes after both. *Done when:* the file is split there, or the styles are joined, and the order is that of the imports. **Status:** Not started (2026-12-23).
310. [ ] **`export … from` before a later `import`.** `export {b} from './b'; import './s'` runs `s` before `b`. Running `b` early is not enough: it broke barrels in an import cycle, for two reasons. The getters of the re-exports are still installed at the old place, and the body of a module folded into the barrel counts as the barrel's own code. *Done when:* the order is that of the file, `a_barrel_in_a_cycle_has_the_base_class_in_time` still passes, and so does a barrel that also imports what it passes on (`export {Base} from './Base.js'; export {A} from './A.js'; import {A} from './A.js'`, which fails in 0.5.1 too). **Status:** Not started (2026-12-23).
311. [ ] **Only the used part of a package with two entry points.** A file that imports `'pkg'` and `'pkg/styles'` keeps the whole package, because the package name fits two files (`match_dep` in `tree_shake.rs`). An alias to an `index` file keeps all of it for the same reason. *Done when:* each file keeps only the names imported from it, while an added `jsx-runtime` and files with another unmatched import still keep everything. **Status:** Not started (2026-12-23).

## J. Faster builds, smaller output (312–321)

Measured on 2026-12-25 with the released 0.6.0 and `bench/run.mjs` (3 runs, one
Windows machine with 16 logical cores, other programs open; not a committed
run):

| 2,000 modules | Cold | Warm | JS | brotli |
|---|---|---|---|---|
| pledgepack 0.6.0 | 805 ms | 698 ms | 118.7 KB | 15.5 KB |
| esbuild 0.28.1 | 220 ms | 304 ms | 113.4 KB | 13.7 KB |
| Vite 6.4.6 | 2.91 s | 2.78 s | 118.6 KB | 14.5 KB |

The committed run says 5.49 s cold and 30.6 KB; it is older than the work on
speed and scope hoisting. One profiled cold build took 882 ms: module graph 292
(reading 147, resolving 129), writing chunks 249, transforms 171, linking 49.

312. [ ] **The published numbers are the current ones.** *Done when:* a run of 0.6.0 or later against esbuild, Vite, rolldown and rspack is committed with machine details, `docs/BENCHMARK.md` and the page in pledgejs show it, and the older run is marked as older. **Status:** Not started (2026-12-25).
313. [ ] **An unchanged project builds in 200 ms.** With nothing changed the build still took 811 ms against 950 ms cold (medians of 5). *Done when:* 2,000 unchanged modules take at most 200 ms on the bench machine, the output is still checked against its recorded hashes, and a CI threshold keeps it. **Status:** Not started (2026-12-25).
314. [ ] **One changed file costs one file.** A build after a change to one of 2,000 modules took 763–835 ms, as much as one without changes. *Done when:* it takes at most 300 ms, its output is byte for byte that of a cold build, and a test changes files at random to prove it. **Status:** Not started (2026-12-25).
315. [ ] **Files are read and resolved on every core.** `build.parallel` 1, 4 and 8 gave 1651, 927 and 916 ms: nothing is gained after 4. Reading and resolving are the two largest parts of the graph (goal 152 in ROADMAP-2). *Done when:* 8 threads are at least 3 times as fast as one on the 10,000-module app (1.64 times in the committed table). **Status:** Not started (2026-12-25).
316. [ ] **Folders are looked at once.** Resolving 2,000 modules took 129 ms. *Done when:* a lookup reads each folder once per build, a test counts the calls to the file system, and resolving takes at most half as long on the bench fixture. **Status:** Not started (2026-12-25).
317. [ ] **Chunks are written while others are rendered.** Rendering took 165 ms and writing 80 ms of the profiled build. *Done when:* writing, hashing and compressing overlap with rendering, the output is the same, and `emit_chunks` takes at most 150 ms on the same fixture. **Status:** Not started (2026-12-25).
318. [ ] **The runtime is in the output once.** Every chunk starts with a copy of the `__pp` runtime, the 1 KB ones too (seen in the bench output). *Done when:* chunks loaded by another chunk do not carry it, and each still works when loaded first where that is allowed. **Status:** Not started (2026-12-25).
319. [ ] **Within 5% of esbuild's size.** Output is 13% larger after brotli at 2,000 modules and 58% at 300 (4.1 KB against 2.6 KB), where the runtime weighs most. *Done when:* a build of ES modules only needs no registry (goal 61 in ROADMAP), and the 2,000-module fixture is at most 5% and the 300-module one at most 15% larger than esbuild's. **Status:** Not started (2026-12-25).
320. [ ] **Real apps are measured, not only the fixture.** The fixture has no JSX, no CSS and no packages (goal 125 in ROADMAP-2). *Done when:* the default and dashboard starters of PledgeJS and one large open-source app are in the harness, with build time, size and memory. **Status:** Not started (2026-12-25).
321. [ ] **A slower build fails the checks.** *Done when:* CI builds the bench fixture with the last release and with the change on the same runner, and fails when the median of 5 is more than 15% slower or the output more than 2% larger. **Status:** Not started (2026-12-25).
