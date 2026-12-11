#![no_main]

//! ROADMAP goal 70: the CONTRACT §3 build-policy parser. Arbitrary bytes
//! never panic, accepted or not.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = pledgepack_core::policy::BuildPolicy::parse(&text);
});
