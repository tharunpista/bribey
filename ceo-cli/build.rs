//! Puts the llama.cpp runtime folder on the binary's library search path, so the in-process route runs without
//! LD_LIBRARY_PATH. $BRIBEY_LLAMA_RUNTIME_LIBS adds an extra folder (for the CUDA runtime libraries) when needed.
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=BRIBEY_LLAMA_RUNTIME_LIBS");
    if let Ok(dir) = std::env::var("DEP_BRIBEY_LLAMA_LIB_DIR") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
    }
    if let Some(extra) = std::env::var_os("BRIBEY_LLAMA_RUNTIME_LIBS") {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{}", PathBuf::from(extra).display());
    }
}
