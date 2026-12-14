//! Shared by the integration tests that need Node, a browser or React.
//!
//! On a contributor machine a missing prerequisite skips the check with a
//! note. In CI `PLEDGE_REQUIRE_E2E=1` turns that skip into a failure, so a
//! job that lost Node, Chrome or the React packages cannot pass by skipping.

/// Skip (print the message and continue) or, with `PLEDGE_REQUIRE_E2E` set,
/// fail the test.
macro_rules! skip_e2e {
    ($($t:tt)*) => {{
        let msg = format!($($t)*);
        if std::env::var_os("PLEDGE_REQUIRE_E2E").is_some_and(|v| !v.is_empty() && v != "0") {
            panic!("PLEDGE_REQUIRE_E2E is set but a prerequisite is missing: {msg}");
        }
        eprintln!("{msg}");
    }};
}
