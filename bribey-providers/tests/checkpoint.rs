//! The in-process runtime's prompt checkpoint. An integration test: only these get the llama.cpp folder on their rpath.
#![cfg(bribey_direct_llama)]
use bribey_providers as _; // links the native runtime

unsafe extern "C" {
    fn bribey_reusable(kept: *const i32, n_kept: i32, next: *const i32, n_next: i32) -> i32;
}

#[test]
fn a_checkpoint_is_reused_only_when_the_new_prompt_starts_with_all_of_it() {
    // SAFETY: the pointers and lengths come from the same slices.
    let reuse = |kept: &[i32], next: &[i32]| unsafe { bribey_reusable(kept.as_ptr(), kept.len() as i32, next.as_ptr(), next.len() as i32) };
    assert_eq!(reuse(&[1, 2], &[1, 2, 3]), 2);
    assert_eq!(reuse(&[1, 2], &[1, 9, 3]), 0);
    // One token must be left to decode, or there is nothing to sample from.
    assert_eq!(reuse(&[1, 2], &[1, 2]), 0);
    assert_eq!(reuse(&[1, 2, 3], &[1, 2]), 0);
    assert_eq!(reuse(&[], &[1]), 0);
}
