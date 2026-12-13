//! ROADMAP goals 70, 176 / SECURITY-100 #62: the `.env` parser
//! (`EnvVars::parse_env_content`). Contract: never panics and always
//! terminates (`${…}` expansion is single-pass).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let content = String::from_utf8_lossy(data);
    let _ = pledgepack_core::env::EnvVars::parse_env_content(&content);
});
