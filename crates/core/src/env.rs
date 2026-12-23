// Environment variable loading and injection
//
// Loads .env files in order of precedence:
//   1. .env.[mode].local (e.g., .env.development.local)
//   2. .env.[mode]       (e.g., .env.development)
//   3. .env.local
//   4. .env
//
// Variables are injected into import.meta.env.* based on configured prefixes.

use crate::config::BuildMode;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Internal operator/build-only variables that must NEVER reach a browser
/// bundle — regardless of `env_prefix`. All of these start with `PLEDGE_`
/// so they *do* match the default prefix: without this denylist the
/// signing seeds and the dev-server token would be inlined into shipped
/// client code. Kept in `vars` so the secret scanner can still detect
/// leaks of these exact values in emitted code; only browser emit paths
/// filter them (PJ-74 / SECURITY-100 contract with PledgeStack).
pub const INTERNAL_ENV_DENYLIST: &[&str] = &[
    // Ed25519 signing seeds + local cache MAC key — these are THE secrets.
    "PLEDGE_DIST_SIGN_KEY",
    "PLEDGE_CACHE_SIGN_KEY",
    "PLEDGE_LOCAL_CACHE_KEY",
    // The PledgeStack dev-proxy token (consumed-and-removed by the CLI,
    // but denylist protects every other path that could inline it).
    "PLEDGEPACK_DEV_TOKEN",
    // Trust pins + binary resolution — operator-side only.
    "PLEDGE_DIST_TRUSTED_KEYS",
    "PLEDGE_DIST_REVOKED_KEYS",
    "PLEDGE_MANIFEST_TRUSTED_KEYS",
    "PLEDGEPACK_BINARY",
];

/// Whether `name` is an internal build-only variable that browser emit
/// paths must never inline, even when it matches `env_prefix`.
pub fn is_internal_env(name: &str) -> bool {
    INTERNAL_ENV_DENYLIST.contains(&name)
}

/// Loaded environment variables from .env files + process environment
pub struct EnvVars {
    vars: HashMap<String, String>,
    /// Tracks `.env` keys whose value was produced by `${SOURCE}` expansion,
    /// mapping the `.env` key to each source variable name it expanded from.
    /// A prefixed var that expands from a non-prefixed OS variable
    /// (`PLEDGE_X=${AWS_SECRET_ACCESS_KEY}`) is a secret-exfiltration path —
    /// the emitted bundle will contain the OS variable's value while the
    /// scanner's "non-prefixed vars only" rule would never flag it.
    pub expanded_from: HashMap<String, Vec<String>>,
}

impl EnvVars {
    /// [`load`](Self::load), shared: transforms ask for the env once or twice
    /// per module, and re-reading and re-parsing four `.env` files each time
    /// was thousands of reads on a large app. The result is reused while the
    /// `.env` files (size and mtime) and the prefixed process variables are
    /// unchanged, so an edited `.env` is still picked up by the dev server.
    pub fn load_shared(root: &Path, mode: BuildMode, prefixes: &[String]) -> std::sync::Arc<Self> {
        use std::sync::{Arc, Mutex, OnceLock};
        type Fingerprint = (
            Vec<Option<(u64, Option<std::time::SystemTime>)>>,
            Vec<(String, String)>,
        );
        type Key = (std::path::PathBuf, bool, Vec<String>);
        type Cache = Mutex<HashMap<Key, (Fingerprint, Arc<EnvVars>)>>;
        static CACHE: OnceLock<Cache> = OnceLock::new();
        let files = Self::candidate_files(root, mode)
            .iter()
            .map(|p| {
                std::fs::metadata(p)
                    .ok()
                    .map(|m| (m.len(), m.modified().ok()))
            })
            .collect();
        let mut process: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| prefixes.iter().any(|p| k.starts_with(p.as_str())))
            .collect();
        process.sort();
        let fingerprint = (files, process);
        let key = (
            root.to_path_buf(),
            mode == BuildMode::Production,
            prefixes.to_vec(),
        );
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(c) = cache.lock()
            && let Some((fp, env)) = c.get(&key)
            && *fp == fingerprint
        {
            return Arc::clone(env);
        }
        let env = Arc::new(Self::load(root, mode, prefixes));
        if let Ok(mut c) = cache.lock() {
            if c.len() >= 32 {
                c.clear();
            }
            c.insert(key, (fingerprint, Arc::clone(&env)));
        }
        env
    }

    /// The `.env` files [`load`](Self::load) reads, lowest precedence first.
    fn candidate_files(root: &Path, mode: BuildMode) -> [std::path::PathBuf; 4] {
        let mode_str = match mode {
            BuildMode::Development => "development",
            BuildMode::Production => "production",
        };
        [
            root.join(".env"),
            root.join(".env.local"),
            root.join(format!(".env.{}", mode_str)),
            root.join(format!(".env.{}.local", mode_str)),
        ]
    }

    /// Load environment variables from .env files in the project root.
    /// Mode determines which mode-specific files to load.
    pub fn load(root: &Path, mode: BuildMode, prefixes: &[String]) -> Self {
        let mode_str = match mode {
            BuildMode::Development => "development",
            BuildMode::Production => "production",
        };

        // Load in order of precedence (later files override earlier)
        let candidates = Self::candidate_files(root, mode);

        let mut vars = HashMap::new();
        let mut expanded_from = HashMap::new();

        // Load .env files first (later files override earlier)
        for path in &candidates {
            if path.exists()
                && let Ok(content) = std::fs::read_to_string(path)
            {
                Self::parse_env_file(&content, &mut vars, &mut expanded_from);
            }
        }

        // Process environment variables take precedence over .env files:
        // only insert process env values that are not already set, OR override
        // existing .env values so the real environment always wins.
        for (key, value) in std::env::vars() {
            if prefixes.iter().any(|p| key.starts_with(p)) {
                vars.insert(key, value);
            }
        }

        // Always inject built-in variables
        vars.insert(
            "PLEDGE_DEV".to_string(),
            match mode {
                BuildMode::Development => "true".to_string(),
                BuildMode::Production => "false".to_string(),
            },
        );
        vars.insert(
            "PLEDGE_PROD".to_string(),
            match mode {
                BuildMode::Development => "false".to_string(),
                BuildMode::Production => "true".to_string(),
            },
        );
        vars.insert("PLEDGE_MODE".to_string(), mode_str.to_string());

        EnvVars {
            vars,
            expanded_from,
        }
    }

    /// Parse a .env file content into the vars map
    fn parse_env_file(
        content: &str,
        vars: &mut HashMap<String, String>,
        expanded_from: &mut HashMap<String, Vec<String>>,
    ) {
        for line in content.lines() {
            let line = line.trim();

            // Skip empty lines and comments
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            // `export KEY=VALUE` (shell-style .env files) is `KEY=VALUE`.
            let line = line
                .strip_prefix("export ")
                .map(str::trim_start)
                .unwrap_or(line);

            // Parse KEY=VALUE
            if let Some(eq_pos) = line.find('=') {
                let key = line[..eq_pos].trim().to_string();
                let raw = line[eq_pos + 1..].trim();

                // A quoted value runs to its closing quote (anything after it,
                // such as `# comment`, is dropped). An unquoted value ends at
                // ` #`. Single quotes are literal: no `${VAR}` expansion.
                // (A lone `"` has no closing quote and is kept as written; it
                // used to be sliced as `[1..0]` and panicked the build.)
                let quote = raw.chars().next().filter(|c| *c == '"' || *c == '\'');
                let (value, expand) = match quote.and_then(|q| raw[1..].find(q).map(|end| (q, end)))
                {
                    Some((q, end)) => (raw[1..1 + end].to_string(), q == '"'),
                    None => {
                        let unquoted = match raw.find(" #").or_else(|| raw.find("\t#")) {
                            Some(i) => raw[..i].trim_end(),
                            None => raw,
                        };
                        (unquoted.to_string(), true)
                    }
                };

                // Expand ${VAR} references
                let value = if expand {
                    Self::expand_vars(&value, vars, &key, expanded_from)
                } else {
                    value
                };

                vars.insert(key, value);
            }
        }
    }

    /// Expand `${VAR}` references in a value, in one left-to-right pass:
    /// substituted text is never scanned again, so a value that itself
    /// contains `${` cannot make expansion loop. (It did: `A=${` followed by
    /// `C=${A}A}` re-created `${A}` on every substitution and hung the build.)
    fn expand_vars(
        value: &str,
        vars: &HashMap<String, String>,
        key: &str,
        expanded_from: &mut HashMap<String, Vec<String>>,
    ) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(start) = rest.find("${") {
            let Some(end) = rest[start + 2..].find('}') else {
                break;
            };
            out.push_str(&rest[..start]);
            let var_name = &rest[start + 2..start + 2 + end];
            let env_val = std::env::var(var_name).ok();
            let replacement = vars
                .get(var_name)
                .map(|s| s.as_str())
                .or(env_val.as_deref())
                .unwrap_or("");
            expanded_from
                .entry(key.to_string())
                .or_default()
                .push(var_name.to_string());
            out.push_str(replacement);
            rest = &rest[start + 2 + end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// Parse `.env` file content on its own (no process environment, no
    /// built-ins). Used by fuzzing and tests.
    pub fn parse_env_content(content: &str) -> HashMap<String, String> {
        let mut vars = HashMap::new();
        let mut expanded_from = HashMap::new();
        Self::parse_env_file(content, &mut vars, &mut expanded_from);
        vars
    }

    /// Get a variable value
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars.get(key).map(|s| s.as_str())
    }

    /// Get all variables matching the given prefixes, minus internal
    /// build-only names ([`is_internal_env`]) which never reach the client.
    pub fn get_with_prefixes(&self, prefixes: &[String]) -> HashMap<String, String> {
        self.vars
            .iter()
            .filter(|(k, _)| !is_internal_env(k) && prefixes.iter().any(|p| k.starts_with(p)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Get all variables
    pub fn all(&self) -> &HashMap<String, String> {
        &self.vars
    }

    /// Replace import.meta.env.* references in code with actual values
    pub fn inject_into_code(&self, code: &str, prefixes: &[String]) -> String {
        let mut result = code.to_string();

        if !result.contains("import.meta.env") {
            return result;
        }

        // The built-ins first: `PLEDGE_DEV` is also in the prefixed set, as
        // the text "false", which every `if` takes for yes.
        let dev = self.get("PLEDGE_DEV").unwrap_or("false") == "true";
        let mode = self.get("PLEDGE_MODE").unwrap_or("development");
        for (name, replacement) in [
            ("PLEDGE_DEV", if dev { "true" } else { "false" }),
            ("PLEDGE_PROD", if dev { "false" } else { "true" }),
            ("PLEDGE_MODE", ""),
            ("MODE", ""),
            ("DEV", if dev { "true" } else { "false" }),
            ("PROD", if dev { "false" } else { "true" }),
            ("SSR", "false"),
        ] {
            let lit = if replacement.is_empty() {
                serde_json::to_string(mode).unwrap_or_else(|_| "\"development\"".to_string())
            } else {
                replacement.to_string()
            };
            result = replace_member_access(&result, &format!("import.meta.env.{name}"), &lit);
        }

        // Replace import.meta.env.VAR_NAME with a string literal.
        //
        // Boundary-aware: `import.meta.env.PLEDGE_API` must not rewrite the
        // head of `import.meta.env.PLEDGE_API_KEY` — the char after the var
        // name must not be an identifier char. serde_json produces a fully
        // escaped JS string literal, so `\`/`"`/newlines/`${` in a .env value
        // can't break out of the string and inject code.
        let env_vars = self.get_with_prefixes(prefixes);
        for (key, value) in &env_vars {
            let pattern = format!("import.meta.env.{}", key);
            let replacement = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string());
            result = replace_member_access(&result, &pattern, &replacement);
        }

        result
    }

    /// Generate TypeScript declarations for import.meta.env
    pub fn generate_dts(&self, prefixes: &[String]) -> String {
        let env_vars = self.get_with_prefixes(prefixes);

        // Every value from a file is text when the code runs, `3000` and
        // `true` too.
        const BUILT_IN: [(&str, &str); 8] = [
            ("PLEDGE_DEV", "boolean"),
            ("PLEDGE_PROD", "boolean"),
            ("PLEDGE_MODE", "string"),
            ("MODE", "string"),
            ("DEV", "boolean"),
            ("PROD", "boolean"),
            ("SSR", "boolean"),
            ("BASE_URL", "string"),
        ];
        let mut names: Vec<&String> = env_vars
            .keys()
            .filter(|k| !BUILT_IN.iter().any(|(name, _)| name == k))
            .collect();
        names.sort();
        let props: String = names
            .iter()
            .map(|name| (name.as_str(), "string"))
            .chain(BUILT_IN)
            .map(|(name, ty)| format!("    readonly {name}: {ty};\n"))
            .collect();
        format!(
            "interface ImportMetaEnv {{\n{props}}}\n\ninterface ImportMeta {{\n    \
             readonly env: ImportMetaEnv;\n}}\n"
        )
    }

    /// Write [`Self::generate_dts`] to the project's `pledge-env.d.ts`, with
    /// the types of importable files when the package that has them is
    /// installed. A file that is already right is left alone.
    pub fn write_dts(&self, root: &Path, prefixes: &[String]) -> std::io::Result<PathBuf> {
        let client = root.join("node_modules/pledgepack/client.d.ts").is_file();
        let reference = if client {
            "/// <reference types=\"pledgepack/client\" />\n\n"
        } else {
            ""
        };
        let text = format!("{reference}{}", self.generate_dts(prefixes));
        let file = root.join("pledge-env.d.ts");
        if std::fs::read_to_string(&file).is_ok_and(|old| old == text) {
            return Ok(file);
        }
        std::fs::write(&file, text)?;
        Ok(file)
    }

    /// `%NAME%` in a page: the value of a public variable or built-in, the
    /// same ones `import.meta.env` has. Any other text stays.
    pub fn fill_html(&self, html: &str, prefixes: &[String], base: &str) -> String {
        if !html.contains('%') {
            return html.to_string();
        }
        let public = self.get_with_prefixes(prefixes);
        let dev = self.get("PLEDGE_DEV").unwrap_or("false") == "true";
        let value = |name: &str| -> Option<String> {
            Some(match name {
                "MODE" => self.get("PLEDGE_MODE").unwrap_or("development").to_string(),
                "DEV" => dev.to_string(),
                "PROD" => (!dev).to_string(),
                "BASE_URL" => base.to_string(),
                _ => public.get(name)?.clone(),
            })
        };
        let mut out = String::with_capacity(html.len());
        let mut rest = html;
        while let Some(at) = rest.find('%') {
            out.push_str(&rest[..at]);
            rest = &rest[at..];
            let name_len = rest[1..]
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len() - 1);
            let filled = (rest[1 + name_len..].starts_with('%'))
                .then(|| value(&rest[1..1 + name_len]))
                .flatten();
            match filled {
                Some(text) => {
                    for c in text.chars() {
                        match c {
                            '&' => out.push_str("&amp;"),
                            '<' => out.push_str("&lt;"),
                            '>' => out.push_str("&gt;"),
                            '"' => out.push_str("&quot;"),
                            '\'' => out.push_str("&#39;"),
                            c => out.push(c),
                        }
                    }
                    rest = &rest[name_len + 2..];
                }
                None => {
                    out.push('%');
                    rest = &rest[1..];
                }
            }
        }
        out.push_str(rest);
        out
    }
}

/// Replace `pattern` with `replacement` only where it is not followed by an
/// identifier continuation char (`[A-Za-z0-9_$]`). A plain `str::replace` on
/// `import.meta.env.FOO` would corrupt `import.meta.env.FOO_BAR` into
/// `"value"_BAR` — emitting broken JS and potentially injecting a *different*
/// variable's value into a place the developer never asked for it.
pub(crate) fn replace_member_access(code: &str, pattern: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    while let Some(pos) = rest.find(pattern) {
        let end = pos + pattern.len();
        let follows_ident = rest[end..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
        out.push_str(&rest[..pos]);
        if follows_ident {
            out.push_str(&rest[pos..end]);
        } else {
            out.push_str(replacement);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(pairs: &[(&str, &str)]) -> EnvVars {
        EnvVars {
            vars: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            expanded_from: HashMap::new(),
        }
    }

    #[test]
    fn env_file_handles_export_comments_and_literal_single_quotes() {
        let vars = EnvVars::parse_env_content(
            "export PLEDGE_API=x\nQ=\"abc\" # note\nU=plain # note\nH=a#b\nB=base\nS='${B}'\nD=\"${B}\"\nLONE=\"\n",
        );
        assert_eq!(vars.get("PLEDGE_API").map(String::as_str), Some("x"));
        assert_eq!(vars.get("Q").map(String::as_str), Some("abc"));
        assert_eq!(vars.get("U").map(String::as_str), Some("plain"));
        assert_eq!(vars.get("H").map(String::as_str), Some("a#b"));
        assert_eq!(vars.get("S").map(String::as_str), Some("${B}"));
        assert_eq!(vars.get("D").map(String::as_str), Some("base"));
        assert_eq!(vars.get("LONE").map(String::as_str), Some("\""));
    }

    #[test]
    fn env_value_with_trailing_backslash_cannot_inject() {
        // `KEY=abc\` used to emit `"abc\"` — the backslash escaped the closing
        // quote and whatever followed was interpreted as live JS.
        let env = env_with(&[("PLEDGE_X", "abc\\")]);
        let out = env.inject_into_code("const v = import.meta.env.PLEDGE_X;", &["PLEDGE_".into()]);
        assert_eq!(out, "const v = \"abc\\\\\";");
    }

    #[test]
    fn env_value_with_quote_escape_sequence_cannot_inject() {
        let env = env_with(&[("PLEDGE_X", "\\\"; alert(1); //")]);
        let out = env.inject_into_code("const v = import.meta.env.PLEDGE_X;", &["PLEDGE_".into()]);
        // Both the backslash and the quote are escaped — the value can never
        // terminate the string literal it lands in.
        assert_eq!(out, "const v = \"\\\\\\\"; alert(1); //\";");
    }

    #[test]
    fn env_value_with_newline_stays_inside_string() {
        let env = env_with(&[("PLEDGE_X", "line1\nline2")]);
        let out = env.inject_into_code("import.meta.env.PLEDGE_X", &["PLEDGE_".into()]);
        assert_eq!(out, "\"line1\\nline2\"");
    }

    #[test]
    fn longer_var_name_is_not_rewritten_by_shorter_prefix() {
        let env = env_with(&[("PLEDGE_API", "short")]);
        let out = env.inject_into_code(
            "import.meta.env.PLEDGE_API_KEY; import.meta.env.PLEDGE_API;",
            &["PLEDGE_".into()],
        );
        assert_eq!(
            out, "import.meta.env.PLEDGE_API_KEY; \"short\";",
            "got: {out}"
        );
    }

    #[test]
    fn builtin_dev_does_not_rewrite_device() {
        let env = env_with(&[]);
        let out = env.inject_into_code("import.meta.env.DEVICE; import.meta.env.DEV;", &[]);
        assert!(out.contains("import.meta.env.DEVICE"));
        assert!(out.contains("; false;") || out.contains("; true;"));
    }

    /// PJ-74 contract: every internal env var (signing seeds, dev token,
    /// trust pins) matches the default `PLEDGE_` prefix — the denylist is
    /// the ONLY thing keeping them out of browser bundles. This test is the
    /// tripwire if anyone weakens the deny or renames a var without
    /// updating the list.
    ///
    /// The `PLEDGEPACK_*` names are the documented exceptions: they are
    /// cross-repo contract names set by pledgejs (dev proxy token, binary
    /// path — see `env-contract.test.ts` / `binary-resolver.ts` /
    /// `check-contract.mjs` there) and cannot be renamed — they stay
    /// denylisted so a permissive `envPrefix` still can't inline them, but
    /// they are not required to match `PLEDGE_`.
    #[test]
    fn internal_env_vars_match_default_prefix_but_are_never_emitted() {
        const NON_PLEDGE_PREFIX_CONTRACT_NAMES: &[&str] =
            &["PLEDGEPACK_DEV_TOKEN", "PLEDGEPACK_BINARY"];
        let prefixes = vec!["PLEDGE_".to_string()];
        for &name in INTERNAL_ENV_DENYLIST {
            assert!(
                name.starts_with("PLEDGE_") || NON_PLEDGE_PREFIX_CONTRACT_NAMES.contains(&name),
                "{name} escaped the default prefix without a denylist"
            );
        }
        let env = env_with(&[
            ("PLEDGE_DIST_SIGN_KEY", "seed"),
            ("PLEDGE_CACHE_SIGN_KEY", "seed"),
            ("PLEDGEPACK_DEV_TOKEN", "tok"),
            ("PLEDGE_API_URL", "https://api"),
        ]);
        let emitted = env.get_with_prefixes(&prefixes);
        assert!(emitted.contains_key("PLEDGE_API_URL"));
        for &name in INTERNAL_ENV_DENYLIST {
            assert!(
                !emitted.contains_key(name),
                "{name} would be inlined into the browser bundle"
            );
        }
        // And through the actual emit path:
        let code = "import.meta.env.PLEDGE_DIST_SIGN_KEY;import.meta.env.PLEDGE_API_URL";
        let out = env.inject_into_code(code, &prefixes);
        assert!(out.contains("import.meta.env.PLEDGE_DIST_SIGN_KEY"));
        assert!(out.contains("\"https://api\""));
    }

    /// ROADMAP goal 70 / SECURITY-100 #62: the `.env` parser. A value whose
    /// expansion re-creates `${…}` used to loop forever.
    #[test]
    fn env_expansion_is_single_pass_and_terminates() {
        let vars = EnvVars::parse_env_content("A=${\nC=${A}A}\nB=x\nD=${B}-${B}\n");
        assert_eq!(vars["A"], "${");
        assert_eq!(vars["C"], "${A}");
        assert_eq!(vars["D"], "x-x");
        // A lone quote is a value, not an empty quoted string (used to panic).
        assert_eq!(EnvVars::parse_env_content("Q=\"\nR='\n")["Q"], "\"");
    }

    proptest::proptest! {
        /// Mirrors fuzz/fuzz_targets/env_file.rs: any input parses without
        /// panicking or hanging.
        #[test]
        fn env_parser_never_panics(content in "(\\$|\\{|\\}|=|#|\n|'|\"|[A-C]| |é){0,80}") {
            let _ = EnvVars::parse_env_content(&content);
        }
    }
}
