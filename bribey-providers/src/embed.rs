//! Text vectors from a local embedding model (EmbeddingGemma 2), in-process through llama.cpp. Text never leaves
//! this machine. It has its own model and context: the chat model of `direct` is neither evicted nor moved.

use std::path::PathBuf;

/// The model is trained to be cut to 768, 512, 256 or 128 numbers.
pub const DIM: usize = 256;
/// From this many texts on, the GPU is tried. It is freed after the batch.
#[cfg(bribey_direct_llama)]
const BULK: usize = 32;

/// `BRIBEY_EMBED_MODEL`, else EmbeddingGemma 2 in the Hugging Face cache.
// shortcut: another model is given EmbeddingGemma's prompts; add a prompt setting when a second family is used.
pub fn model_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("BRIBEY_EMBED_MODEL") {
        return Some(PathBuf::from(path)).filter(|p| p.is_file());
    }
    let snapshots = crate::keys::user_home()?.join(".cache/huggingface/hub/models--unsloth--embeddinggemma-2-GGUF/snapshots");
    std::fs::read_dir(snapshots).ok()?.flatten().map(|e| e.path().join("embeddinggemma-2-BF16.gguf")).find(|p| p.is_file())
}

/// The prompt the model card gives for a question.
pub fn query(text: &str) -> String {
    format!("task: search result | query: {text}")
}

/// The prompt the model card gives for a passage.
pub fn document(title: &str, text: &str) -> String {
    format!("title: {} | text: {text}", if title.is_empty() { "none" } else { title })
}

#[cfg(bribey_direct_llama)]
mod ffi {
    use std::os::raw::{c_char, c_int, c_void};
    unsafe extern "C" {
        pub fn bribey_embed_load(path: *const c_char, gpu: c_int, err: *mut c_char, errlen: c_int) -> *mut c_void;
        pub fn bribey_embed(h: *mut c_void, text: *const c_char, out: *mut f32, dim: c_int) -> c_int;
        pub fn bribey_embed_free(h: *mut c_void);
    }
}

/// One vector of length 1 per text, in order. It ends early, with fewer vectors, once `stop` says so.
/// Blocking; calls are serialised. The model stays loaded in main memory for the next question.
#[cfg(bribey_direct_llama)]
pub fn embed(texts: &[String], stop: &dyn Fn() -> bool) -> Result<Vec<Vec<f32>>, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int, c_void};

    static ON_CPU: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

    if texts.is_empty() {
        return Ok(vec![]);
    }
    let path = model_file().ok_or("embedding model not found (set BRIBEY_EMBED_MODEL to its GGUF file)")?;
    let path = CString::new(path.into_os_string().into_encoded_bytes()).map_err(|_| "model path has a NUL byte")?;
    let load = |gpu: bool| {
        let mut err = [0 as c_char; 256];
        // SAFETY: the path is a valid C string, and the C side NUL-terminates inside the error buffer.
        let h = unsafe { ffi::bribey_embed_load(path.as_ptr(), c_int::from(gpu), err.as_mut_ptr(), err.len() as c_int) };
        if h.is_null() { Err(unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned()) } else { Ok(h) }
    };
    let run = |h: *mut c_void| {
        let mut out = Vec::with_capacity(texts.len());
        for text in texts {
            if stop() {
                break;
            }
            let text = CString::new(text.replace('\0', "")).map_err(|_| "text has a NUL byte")?;
            let mut v = vec![0f32; DIM];
            // SAFETY: `h` is a live handle used by this call only, and `v` holds DIM numbers.
            if unsafe { ffi::bribey_embed(h, text.as_ptr(), v.as_mut_ptr(), DIM as c_int) } != 0 {
                return Err("the embedding model failed on a text".to_string());
            }
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if !norm.is_normal() {
                return Err("the embedding model gave an unusable vector".into());
            }
            v.iter_mut().for_each(|x| *x /= norm);
            out.push(v);
        }
        Ok(out)
    };
    let mut on_cpu = ON_CPU.lock().map_err(|_| "embedding lock poisoned")?;
    if texts.len() >= BULK
        && let Ok(h) = load(true) {
            let done = run(h);
            // SAFETY: loaded above and used nowhere else. Kept past exit it would abort the CUDA backend.
            unsafe { ffi::bribey_embed_free(h) };
            if done.is_ok() {
                return done;
            }
        }
    if *on_cpu == 0 {
        *on_cpu = load(false)? as usize;
    }
    run(*on_cpu as *mut c_void)
}

#[cfg(not(bribey_direct_llama))]
pub fn embed(_texts: &[String], _stop: &dyn Fn() -> bool) -> Result<Vec<Vec<f32>>, String> {
    Err("this build has no in-process local runtime (llama.cpp was not found when Bribey was built)".into())
}

#[cfg(all(test, bribey_direct_llama))]
mod tests {
    use super::*;

    /// Needs the real model. The reference is llama-server's `/v1/embeddings` for the same text.
    #[test]
    #[ignore = "loads the embedding model"]
    fn vectors_match_llama_server_on_both_devices() {
        let text = query("cheap plastic for printing");
        let one = embed(std::slice::from_ref(&text), &|| false).unwrap().remove(0);
        let many = embed(&vec![text; BULK], &|| false).unwrap().remove(0);
        let server = [-0.0021451034f32, -0.044_946_93, 0.016_636_686, -0.0010741581, -0.029_359_812, -0.017_260_311];
        let scale = one[1] / server[1];
        assert!(one.iter().zip(server).all(|(a, b)| (a - b * scale).abs() < 0.003), "{:?}", &one[..6]);
        let same: f32 = one.iter().zip(&many).map(|(a, b)| a * b).sum();
        assert!(same > 0.999, "{same}");
        assert_eq!(embed(&["a".into(), "b".into()], &|| true).unwrap().len(), 0);
    }
}
