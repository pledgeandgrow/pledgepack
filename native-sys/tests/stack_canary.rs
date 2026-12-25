//! The stack canary is set before `main`. When the first `BuildEngine` set it,
//! a thread that was inside a stack-protected Zig function failed its check and
//! the process died with 0xc0000409: about one in eighteen runs of the dev
//! server tests.
#![cfg(target_env = "msvc")]

use pledgepack_native_sys as native;

unsafe extern "C" {
    static __stack_chk_guard: u64;
}

fn canary() -> u64 {
    // SAFETY: a plain `u64` that is written once, before `main`.
    unsafe { std::ptr::addr_of!(__stack_chk_guard).read_volatile() }
}

#[test]
fn the_canary_is_set_before_main_and_never_changes() {
    let at_start = canary();
    assert_ne!(at_start, 0xdeadbeef_cafebabe, "still the fallback constant");
    native::init_stack_canary();
    assert_eq!(canary(), at_start);
}
