#![no_main]

//! ROADMAP goal 70 / SECURITY-100 #62: the HTML tag scanner and injector
//! (`pledgepack_core::html_doc`). Contract: never panics (no slicing on a
//! non-char boundary) and injection always adds the tag.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let html = String::from_utf8_lossy(data);
    let tag = "<meta name=\"fz\">";
    let _ = pledgepack_core::html_doc::find_open_tag(&html, "head", 0);
    let _ = pledgepack_core::html_doc::rfind_close_tag(&html, "body");
    let _ = pledgepack_core::html_doc::normalize_document(&html);
    for out in [
        pledgepack_core::html_doc::inject_head_end(&html, tag),
        pledgepack_core::html_doc::inject_head_start(&html, tag),
        pledgepack_core::html_doc::inject_body_end(&html, tag),
        pledgepack_core::html_doc::inject_body_start(&html, tag),
    ] {
        assert!(out.matches(tag).count() > html.matches(tag).count(), "tag not injected");
    }
});
