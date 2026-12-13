//! ROADMAP goal 70 / SECURITY-100 #62: the CSP analyzer. Contract: any HTML
//! is analyzed without panicking, and the policy it produces is one line of
//! known directives (page content cannot add or end a directive).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let html = String::from_utf8_lossy(data);
    let mut csp = pledgepack_core::security::CspGenerator::new();
    csp.analyze_html(&html);
    let policy = csp.generate();
    assert!(!policy.contains(['\n', '\r']));
    for d in policy.split("; ") {
        assert!(d.starts_with(char::is_alphabetic), "odd directive {d:?}");
    }
});
