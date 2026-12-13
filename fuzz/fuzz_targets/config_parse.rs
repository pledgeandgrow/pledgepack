//! ROADMAP goal 70 / SECURITY-100 #62: the config-file fold — the
//! TypeScript/JS config extractor and the raw-input validation that runs on
//! every config. Contract: never panics.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    let _ = pledgepack_core::config::PledgeConfig::parse_ts_config(&text);
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
        let _ = pledgepack_core::config::PledgeConfig::validate_raw_input(&v);
    }
});
