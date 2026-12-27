// Service Worker generation — built-in SW + manifest for PWA.
//
// Features:
//   - Service worker generation with caching strategies
//   - Web App Manifest generation
//   - Offline support
//   - Cache strategies: cache-first, network-first, stale-while-revalidate
//   - Background sync support

/// Cache strategy
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStrategy {
    CacheFirst,
    NetworkFirst,
    StaleWhileRevalidate,
    NetworkOnly,
    CacheOnly,
}

impl CacheStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::CacheFirst => "cache-first",
            Self::NetworkFirst => "network-first",
            Self::StaleWhileRevalidate => "stale-while-revalidate",
            Self::NetworkOnly => "network-only",
            Self::CacheOnly => "cache-only",
        }
    }
}

/// Service worker configuration
#[derive(Debug, Clone)]
pub struct ServiceWorkerConfig {
    /// Cache name prefix
    pub cache_name: String,
    /// Resources to precache
    pub precache: Vec<String>,
    /// Runtime caching rules
    pub runtime_caching: Vec<RuntimeCacheRule>,
    /// Offline fallback page
    pub offline_fallback: Option<String>,
    /// Skip waiting on update
    pub skip_waiting: bool,
    /// Claim clients immediately
    pub clients_claim: bool,
}

impl Default for ServiceWorkerConfig {
    fn default() -> Self {
        Self {
            cache_name: "pledgepack-sw".to_string(),
            precache: vec![],
            runtime_caching: vec![
                RuntimeCacheRule {
                    pattern: r"\.(?:js|ts|jsx|tsx|css|woff2?)$".to_string(),
                    strategy: CacheStrategy::StaleWhileRevalidate,
                },
                RuntimeCacheRule {
                    pattern: r"\.(?:png|jpg|jpeg|gif|webp|avif|svg)$".to_string(),
                    strategy: CacheStrategy::CacheFirst,
                },
            ],
            offline_fallback: Some("/offline.html".to_string()),
            skip_waiting: true,
            clients_claim: true,
        }
    }
}

/// Runtime cache rule
#[derive(Debug, Clone)]
pub struct RuntimeCacheRule {
    pub pattern: String,
    pub strategy: CacheStrategy,
}

/// Web App Manifest
#[derive(Debug, Clone)]
pub struct WebAppManifest {
    pub name: String,
    pub short_name: String,
    pub description: String,
    pub start_url: String,
    pub display: ManifestDisplay,
    pub background_color: String,
    pub theme_color: String,
    pub icons: Vec<ManifestIcon>,
}

impl Default for WebAppManifest {
    fn default() -> Self {
        Self {
            name: "Pledgepack App".to_string(),
            short_name: "App".to_string(),
            description: "Built with Pledgepack".to_string(),
            start_url: "/".to_string(),
            display: ManifestDisplay::Standalone,
            background_color: "#ffffff".to_string(),
            theme_color: "#000000".to_string(),
            icons: vec![
                ManifestIcon {
                    src: "/icons/icon-192.png".to_string(),
                    sizes: "192x192".to_string(),
                    type_: "image/png".to_string(),
                    purpose: "any maskable".to_string(),
                },
                ManifestIcon {
                    src: "/icons/icon-512.png".to_string(),
                    sizes: "512x512".to_string(),
                    type_: "image/png".to_string(),
                    purpose: "any maskable".to_string(),
                },
            ],
        }
    }
}

/// Display mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestDisplay {
    Fullscreen,
    Standalone,
    MinimalUI,
    Browser,
}

impl ManifestDisplay {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Standalone => "standalone",
            Self::MinimalUI => "minimal-ui",
            Self::Browser => "browser",
        }
    }
}

/// Manifest icon
#[derive(Debug, Clone)]
pub struct ManifestIcon {
    pub src: String,
    pub sizes: String,
    pub type_: String,
    pub purpose: String,
}

/// Check a user-supplied service-worker URL pattern and return the regular
/// expression source the worker will run (SECURITY-100 #64, ROADMAP goal 72).
///
/// The worker runs patterns in the browser's backtracking regex engine, so a
/// pattern such as `(a+)+$` would hang every fetch on a crafted URL. Two
/// forms are accepted:
///
/// - `glob:<glob>`: `**` matches anything, `*` anything but `/`, `?` one
///   character other than `/`; every other character is literal. Globs
///   compile to linear-time expressions.
/// - a regular expression in a linear-time subset: no backreferences, no
///   lookaround, and no quantifier applied to a group that itself contains
///   a quantifier or an alternation (the shapes that backtrack
///   exponentially). It must also compile as a Rust `regex`, which has no
///   backtracking constructs at all, and be at most 256 bytes.
pub fn safe_pattern_source(pattern: &str) -> Result<String, String> {
    if let Some(glob) = pattern.strip_prefix("glob:") {
        let mut re = String::from("^");
        let mut chars = glob.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '*' if chars.peek() == Some(&'*') => {
                    chars.next();
                    re.push_str(".*");
                }
                '*' => re.push_str("[^/]*"),
                '?' => re.push_str("[^/]"),
                c => re.push_str(&regex::escape(&c.to_string())),
            }
        }
        re.push('$');
        return Ok(re);
    }
    if pattern.is_empty() {
        return Err("empty pattern".into());
    }
    if pattern.len() > 256 {
        return Err("pattern is longer than 256 bytes".into());
    }
    for bad in ["(?=", "(?!", "(?<=", "(?<!"] {
        if pattern.contains(bad) {
            return Err(format!("lookaround `{bad}` is not allowed"));
        }
    }
    // Walk the pattern: track, per open group, whether it contains a
    // quantifier or `|`; a quantifier right after a `)` of such a group is a
    // nested quantifier.
    let bytes = pattern.as_bytes();
    let mut stack: Vec<bool> = Vec::new();
    let mut last_group_risky = false;
    let mut in_class = false;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let after_group = std::mem::take(&mut last_group_risky);
        match c {
            b'\\' => {
                if let Some(&n) = bytes.get(i + 1)
                    && !in_class
                    && ((b'1'..=b'9').contains(&n) || n == b'k')
                {
                    return Err("backreferences are not allowed".into());
                }
                i += 2;
                continue;
            }
            _ if in_class => {
                if c == b']' {
                    in_class = false;
                }
            }
            b'[' => in_class = true,
            b'(' => stack.push(false),
            b')' => {
                last_group_risky = stack.pop().ok_or("unbalanced `)`")?;
                // A risky inner group makes every enclosing group risky:
                // `((a+))+` nests quantifiers just like `(a+)+`.
                if last_group_risky && let Some(top) = stack.last_mut() {
                    *top = true;
                }
            }
            b'|' => {
                if let Some(top) = stack.last_mut() {
                    *top = true;
                }
            }
            b'*' | b'+' | b'?' | b'{' => {
                let is_quantifier = c != b'?' || i == 0 || !matches!(bytes[i - 1], b'(');
                if is_quantifier {
                    if after_group {
                        return Err("a quantified group may not contain a quantifier or `|` \
                             (nested quantifiers backtrack exponentially)"
                            .into());
                    }
                    if let Some(top) = stack.last_mut() {
                        *top = true;
                    }
                }
                if c == b'{' {
                    while i < bytes.len() && bytes[i] != b'}' {
                        i += 1;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    if !stack.is_empty() || in_class {
        return Err("unbalanced `(` or `[`".into());
    }
    regex::Regex::new(pattern).map_err(|e| format!("not a valid regular expression: {e}"))?;
    Ok(pattern.to_string())
}

/// Generate a service worker JavaScript file
pub fn generate_service_worker(config: &ServiceWorkerConfig) -> String {
    let precache_array = config
        .precache
        .iter()
        .map(|p| crate::bundle::js_str_pub(p))
        .collect::<Vec<_>>()
        .join(", ");

    let runtime_rules: Vec<String> = config
        .runtime_caching
        .iter()
        .map(|rule| {
            // `new RegExp(<string>)` rather than a `/{pattern}/` literal: a
            // pattern containing `/` or other regex metacharacters would
            // terminate the literal and inject JS into the generated worker.
            // `glob:` rules describe a path (`^/assets/…`), so they are
            // tested against the URL's pathname; regular expressions keep
            // matching the full URL (BUGS-2026-12-17 pledgepack #41).
            format!(
                r#"  {{ pattern: new RegExp({pattern}), path: {path}, strategy: {strategy} }}"#,
                pattern = crate::bundle::js_str_pub(
                    &safe_pattern_source(&rule.pattern).unwrap_or_else(|_| "(?!)".into())
                ),
                path = rule.pattern.starts_with("glob:"),
                strategy = crate::bundle::js_str_pub(rule.strategy.as_str())
            )
        })
        .collect();

    // BUGS-2026-12-17 pledgepack #27: this used `await` directly in the
    // (non-async) fetch listener — a syntax error, so the worker never
    // installed — and the fallback page was never precached.
    let offline_block = if config.offline_fallback.is_some() {
        r#"
  if (OFFLINE_URL && request.mode === 'navigate') {
    event.respondWith(
      fetch(request).catch(async () => {
        const cache = await caches.open(CACHE_NAME);
        const fallback = await cache.match(OFFLINE_URL);
        return fallback || Response.error();
      })
    );
    return;
  }"#
        .to_string()
    } else {
        String::new()
    };
    let offline_url = config
        .offline_fallback
        .as_deref()
        .map_or_else(|| "null".to_string(), crate::bundle::js_str_pub);

    format!(
        r#"// Generated by Pledgepack — do not edit manually
const CACHE_NAME = {cache_name};
const PRECACHE_URLS = [{precache}];
const OFFLINE_URL = {offline_url};
const RUNTIME_RULES = [
{runtime}
];

self.addEventListener('install', (event) => {{
  event.waitUntil(
    caches.open(CACHE_NAME).then((cache) =>
      cache.addAll(PRECACHE_URLS).then(() =>
        // The fallback page is optional: a missing one must not fail install.
        OFFLINE_URL ? cache.add(OFFLINE_URL).catch(() => {{}}) : undefined
      )
    )
  );{skip_waiting}
}});

self.addEventListener('activate', (event) => {{
  event.waitUntil(
    caches.keys().then((keys) => {{
      return Promise.all(
        keys.filter((key) => key !== CACHE_NAME).map((key) => caches.delete(key))
      );
    }})
  );{clients_claim}
}});

self.addEventListener('fetch', (event) => {{
  const {{ request }} = event;
{offline}

  // Find matching runtime rule
  const path = new URL(request.url).pathname;
  const rule = RUNTIME_RULES.find((r) => r.pattern.test(r.path ? path : request.url));
  if (!rule) return;

  event.respondWith((async () => {{
    const cache = await caches.open(CACHE_NAME);

    switch (rule.strategy) {{
      case 'cache-first': {{
        const cached = await cache.match(request);
        if (cached) return cached;
        const response = await fetch(request);
        cache.put(request, response.clone());
        return response;
      }}
      case 'network-first': {{
        try {{
          const response = await fetch(request);
          cache.put(request, response.clone());
          return response;
        }} catch (err) {{
          const cached = await cache.match(request);
          if (cached) return cached;
          throw err;
        }}
      }}
      case 'stale-while-revalidate': {{
        const cached = await cache.match(request);
        const fetchPromise = fetch(request).then((response) => {{
          cache.put(request, response.clone());
          return response;
        }});
        return cached || fetchPromise;
      }}
      case 'network-only':
        return fetch(request);
      case 'cache-only':
        return cache.match(request);
      default:
        return fetch(request);
    }}
  }})());
}});"#,
        cache_name = crate::bundle::js_str_pub(&config.cache_name),
        precache = precache_array,
        runtime = runtime_rules.join(",\n"),
        skip_waiting = if config.skip_waiting {
            "\n  self.skipWaiting();"
        } else {
            ""
        },
        clients_claim = if config.clients_claim {
            "\n  self.clients.claim();"
        } else {
            ""
        },
        offline = offline_block,
        offline_url = offline_url
    )
}

/// Generate a Web App Manifest JSON
pub fn generate_manifest(manifest: &WebAppManifest) -> String {
    let icons: Vec<String> = manifest
        .icons
        .iter()
        .map(|icon| {
            format!(
                r#"    {{
      "src": "{}",
      "sizes": "{}",
      "type": "{}",
      "purpose": "{}"
    }}"#,
                icon.src, icon.sizes, icon.type_, icon.purpose
            )
        })
        .collect();

    format!(
        r#"{{
  "name": "{}",
  "short_name": "{}",
  "description": "{}",
  "start_url": "{}",
  "display": "{}",
  "background_color": "{}",
  "theme_color": "{}",
  "icons": [
{}
  ]
}}"#,
        manifest.name,
        manifest.short_name,
        manifest.description,
        manifest.start_url,
        manifest.display.as_str(),
        manifest.background_color,
        manifest.theme_color,
        icons.join(",\n")
    )
}

/// Generate HTML tags for PWA registration
pub fn generate_pwa_tags(sw_path: &str, manifest_path: &str) -> String {
    let template = r##"<link rel="manifest" href="__MANIFEST__" />
<meta name="theme-color" content="#000000" />
<script>
  if ('serviceWorker' in navigator) {
    window.addEventListener('load', () => {
      navigator.serviceWorker.register('__SW__').then((reg) => {
        console.log('SW registered:', reg.scope);
      }).catch((err) => {
        console.log('SW registration failed:', err);
      });
    });
  }
</script>"##;
    template
        .replace("__MANIFEST__", manifest_path)
        .replace("__SW__", sw_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_parses(js: &str) {
        let alloc = oxc::allocator::Allocator::default();
        let ret = oxc::parser::Parser::new(&alloc, js, oxc::span::SourceType::cjs()).parse();
        assert!(
            !ret.panicked && ret.diagnostics.is_empty(),
            "{:?}\n{js}",
            ret.diagnostics
        );
    }

    /// BUGS-2026-12-17 pledgepack #27: `await` in the sync fetch listener
    /// was a syntax error and the fallback page was never precached.
    #[test]
    fn offline_fallback_worker_parses_and_precaches_fallback() {
        let config = ServiceWorkerConfig {
            offline_fallback: Some("/offline.html".to_string()),
            ..Default::default()
        };
        let sw = generate_service_worker(&config);
        assert_parses(&sw);
        assert!(
            sw.contains(r#"const OFFLINE_URL = "/offline.html";"#),
            "{sw}"
        );
        assert!(sw.contains("cache.add(OFFLINE_URL)"), "{sw}");
        assert!(
            sw.contains("event.respondWith(\n      fetch(request).catch("),
            "{sw}"
        );

        let none = generate_service_worker(&ServiceWorkerConfig {
            offline_fallback: None,
            ..Default::default()
        });
        assert_parses(&none);
        assert!(none.contains("const OFFLINE_URL = null;"), "{none}");
    }

    #[test]
    fn test_generate_service_worker() {
        let config = ServiceWorkerConfig::default();
        let sw = generate_service_worker(&config);
        assert!(sw.contains("CACHE_NAME"));
        assert!(sw.contains("install"));
        assert!(sw.contains("activate"));
        assert!(sw.contains("fetch"));
        assert!(sw.contains("stale-while-revalidate"));
        assert!(sw.contains("cache-first"));
    }

    #[test]
    fn test_generate_manifest() {
        let manifest = WebAppManifest::default();
        let json = generate_manifest(&manifest);
        assert!(json.contains("\"name\""));
        assert!(json.contains("\"icons\""));
        assert!(json.contains("\"display\""));
        assert!(json.contains("standalone"));
    }

    #[test]
    fn test_generate_pwa_tags() {
        let tags = generate_pwa_tags("/sw.js", "/manifest.json");
        assert!(tags.contains("rel=\"manifest\""));
        assert!(tags.contains("serviceWorker"));
        assert!(tags.contains("/sw.js"));
    }

    /// ROADMAP goal 72 / SECURITY-100 #64.
    #[test]
    fn service_worker_patterns_must_be_linear_time_safe() {
        for ok in [
            r"\.(?:js|ts|jsx|tsx|css|woff2?)$",
            r"\.(?:png|jpg|jpeg|gif|webp|avif|svg)$",
            "/api/*",
            r"^/static/[a-z0-9]+\.js$",
            "(abc)+",
            "a{2,5}b",
        ] {
            assert!(
                safe_pattern_source(ok).is_ok(),
                "{ok}: {:?}",
                safe_pattern_source(ok)
            );
        }
        for bad in [
            "(a+)+$",
            "(a*)*",
            "(a|aa)+",
            "(x+x+)+y",
            r"(a)\1",
            "(?=a)a",
            "(?<!a)b",
            "(a{1,9}){2,}",
            // BUGS-2026-12-17 #8: extra parentheses do not hide nesting.
            "((a+))+$",
            "(?:(?:a*)b)*",
            "((a|aa))+",
            "(((x+)))*y",
            "(unclosed",
            "",
        ] {
            assert!(safe_pattern_source(bad).is_err(), "{bad} was accepted");
        }
        assert!(safe_pattern_source(&"a".repeat(300)).is_err());
        assert_eq!(
            safe_pattern_source("glob:/assets/**/*.png").unwrap(),
            r"^/assets/.*/[^/]*\.png$"
        );
        // An unsafe rule never reaches the generated worker.
        let sw = generate_service_worker(&ServiceWorkerConfig {
            runtime_caching: vec![RuntimeCacheRule {
                pattern: "(a+)+$".into(),
                strategy: CacheStrategy::CacheFirst,
            }],
            ..Default::default()
        });
        assert!(!sw.contains("(a+)+"), "{sw}");
    }

    /// BUGS-2026-12-17 pledgepack #41: `glob:` rules match the pathname of
    /// the (absolute) request URL.
    #[test]
    fn glob_rules_match_the_request_pathname() {
        let sw = generate_service_worker(&ServiceWorkerConfig {
            runtime_caching: vec![
                RuntimeCacheRule {
                    pattern: "glob:/assets/**/*.png".into(),
                    strategy: CacheStrategy::CacheFirst,
                },
                RuntimeCacheRule {
                    pattern: r"\.css$".into(),
                    strategy: CacheStrategy::CacheFirst,
                },
            ],
            ..Default::default()
        });
        assert!(sw.contains("path: true"), "{sw}");
        assert!(sw.contains("path: false"), "{sw}");
        assert!(
            sw.contains("r.pattern.test(r.path ? path : request.url)"),
            "{sw}"
        );
        let re = regex::Regex::new(&safe_pattern_source("glob:/assets/**/*.png").unwrap()).unwrap();
        let url = "https://example.com/assets/img/a.png?v=1";
        let pathname = &url["https://example.com".len()..url.find('?').unwrap()];
        assert!(re.is_match(pathname));
        assert!(!re.is_match(url));
    }
}
