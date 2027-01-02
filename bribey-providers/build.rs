//! Builds the in-process local runtime when a llama.cpp build is present.
//! Looks for it in $BRIBEY_LLAMA_DIR, else ~/.unsloth/llama.cpp. Without it, the direct local route is compiled out
//! and every other route still builds.
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(bribey_direct_llama)");
    println!("cargo::rustc-check-cfg=cfg(bribey_asr)");
    println!("cargo:rerun-if-changed=native/bribey_llama.c");
    println!("cargo:rerun-if-changed=native/bribey_asr.c");
    println!("cargo:rerun-if-changed=native/bribey_chat.cpp");
    println!("cargo:rerun-if-env-changed=BRIBEY_LLAMA_DIR");

    // The runtime is built with the host `cc` and links `.so` files: Linux, not cross-compiling.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") || std::env::var("TARGET").ok() != std::env::var("HOST").ok() {
        return;
    }

    let root = std::env::var_os("BRIBEY_LLAMA_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".unsloth/llama.cpp")));
    let Some(root) = root else { return };
    let include = root.join("include");
    let ggml_include = root.join("ggml/include");
    let lib_dir = root.join("build/bin");
    // A rebuilt llama.cpp must relink the runtime: a stale object crashes on load (segfault, exit 139).
    for dir in [&include, &ggml_include, &lib_dir] {
        println!("cargo:rerun-if-changed={}", dir.display());
    }
    if !include.join("llama.h").is_file() || !lib_dir.join("libllama.so").exists() && !has_versioned_llama(&lib_dir) {
        println!("cargo:warning=llama.cpp not found at {}; the direct local route is disabled", root.display());
        return;
    }

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out.join("bribey_llama.o");
    let lib = out.join("libbribey_llama.a");
    let src = Path::new("native/bribey_llama.c");
    let ok = Command::new("cc")
        .args(["-c", "-O2", "-fPIC", "-Wno-deprecated-declarations"])
        .arg(format!("-DBRIBEY_BACKEND_DIR=\"{}\"", lib_dir.display()))
        .arg("-I").arg(&include).arg("-I").arg(&ggml_include)
        .arg(src).arg("-o").arg(&obj)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let chat_obj = out.join("bribey_chat.o");
    let ok = ok && Command::new("c++")
        .args(["-c", "-O2", "-fPIC", "-std=c++17"])
        .arg("-I").arg(&include).arg("-I").arg(&ggml_include).arg("-I").arg(root.join("common")).arg("-I").arg(root.join("vendor"))
        .arg("native/bribey_chat.cpp").arg("-o").arg(&chat_obj)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        println!("cargo:warning=could not compile the native runtime; the direct local route is disabled");
        return;
    }
    // Speech-to-text needs libmtmd as well; without it only `asr` is compiled out.
    let mtmd_include = root.join("tools/mtmd");
    let asr_obj = out.join("bribey_asr.o");
    let asr = mtmd_include.join("mtmd.h").is_file()
        && lib_dir.read_dir().is_ok_and(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("libmtmd.so.1.")))
        && Command::new("cc")
            .args(["-c", "-O2", "-fPIC"])
            .arg("-I").arg(&include).arg("-I").arg(&ggml_include).arg("-I").arg(&mtmd_include)
            .arg("native/bribey_asr.c").arg("-o").arg(&asr_obj)
            .status()
            .is_ok_and(|s| s.success());
    if !asr {
        println!("cargo:warning=libmtmd not usable; local speech-to-text is disabled");
    }

    let _ = std::fs::remove_file(&lib); // `ar r` would keep a stale member
    let ok = Command::new("ar").arg("rcs").arg(&lib).arg(&obj).arg(&chat_obj).args(asr.then_some(&asr_obj)).status().map(|s| s.success()).unwrap_or(false);
    if !ok {
        println!("cargo:warning=could not archive the local runtime; the direct local route is disabled");
        return;
    }

    println!("cargo:rustc-cfg=bribey_direct_llama");
    println!("cargo:rustc-env=BRIBEY_LLAMA_LIB_PRESENT=1");
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=bribey_llama");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    // The build ships versioned libraries (libllama.so.1.x, libggml.so.1.x) with no unversioned names: link through symlinks.
    for name in ["llama", "llama-common", "ggml", "ggml-base"].into_iter().chain(asr.then_some("mtmd")) {
        let prefix = format!("lib{name}.so.1.");
        let Some(versioned) = std::fs::read_dir(&lib_dir).ok().and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&prefix)))
        }) else {
            continue;
        };
        let link = out.join(format!("lib{name}.so"));
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&versioned, &link);
        #[cfg(not(unix))]
        let linked = std::fs::copy(&versioned, &link); // unreachable: returned above for non-Linux targets
        if linked.is_err() {
            println!("cargo:warning=could not link lib{name}.so; the direct local route is disabled");
            return;
        }
    }
    if asr {
        println!("cargo:rustc-cfg=bribey_asr");
        println!("cargo:rustc-link-lib=dylib=mtmd");
    }
    for name in ["llama-common", "llama", "ggml", "ggml-base", "stdc++", "dl"] {
        println!("cargo:rustc-link-lib=dylib={name}");
    }
    println!("cargo:lib_dir={}", lib_dir.display());
    // The providers crate's own binaries (unit and integration tests) need the runtime folder on their library path.
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    // The runtime finds libllama and its backends next to it, and the CUDA libraries from the optional extra folder.
    // The rpath is set by the binary crate (bribey-cli/build.rs) via DEP_BRIBEY_LLAMA_LIB_DIR; the optional CUDA folder too.
}

fn has_versioned_llama(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().starts_with("libllama.so")))
        .unwrap_or(false)
}
