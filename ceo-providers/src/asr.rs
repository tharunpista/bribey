//! In-process speech-to-text: Qwen3-ASR through llama.cpp's libmtmd, on the CPU, with no server process.
//! The model is read from the Hugging Face cache, loads on first use and stays loaded.

#[cfg(bribey_asr)]
mod ffi {
    use std::os::raw::{c_char, c_int, c_void};
    unsafe extern "C" {
        pub fn bribey_asr_load(text_gguf: *const c_char, mmproj_gguf: *const c_char, err: *mut c_char, errlen: c_int) -> *mut c_void;
        pub fn bribey_asr_transcribe(
            h: *mut c_void, pcm: *const f32, n: usize, out: *mut c_char, outlen: c_int, err: *mut c_char, errlen: c_int,
        ) -> c_int;
    }
}

const MODEL: &str = "Qwen3-ASR-0.6B-Q8_0.gguf";
const MMPROJ: &str = "mmproj-Qwen3-ASR-0.6B-Q8_0.gguf";

/// The (model, mmproj) pair from the first cache snapshot that holds both.
pub fn model_files() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let snapshots = std::path::PathBuf::from(std::env::var_os("HOME")?)
        .join(".cache/huggingface/hub/models--unslothai--Qwen3-ASR-0.6B-GGUF/snapshots");
    std::fs::read_dir(snapshots).ok()?.flatten().map(|e| (e.path().join(MODEL), e.path().join(MMPROJ))).find(|(m, p)| m.is_file() && p.is_file())
}

/// Whether this build contains the speech runtime.
pub fn available() -> bool {
    cfg!(bribey_asr)
}

/// Transcribes mono 16 kHz PCM in [-1, 1]. Silence gives an empty string. Blocking; calls are serialised.
#[cfg(bribey_asr)]
pub fn transcribe(pcm: &[f32]) -> Result<String, String> {
    use std::ffi::{CStr, CString};
    use std::os::raw::{c_char, c_int};

    static HANDLE: std::sync::Mutex<usize> = std::sync::Mutex::new(0);

    if pcm.is_empty() {
        return Ok(String::new());
    }
    let mut handle = HANDLE.lock().map_err(|_| "speech runtime lock poisoned")?;
    let mut err = [0 as c_char; 256];
    // SAFETY (both reads): the C side always NUL-terminates inside the buffer.
    let text = |buf: &[c_char]| unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned();
    if *handle == 0 {
        let (model, mmproj) = model_files().ok_or_else(|| format!("speech model not found: download {MODEL} and {MMPROJ} from unslothai/Qwen3-ASR-0.6B-GGUF"))?;
        let c = |p: std::path::PathBuf| CString::new(p.into_os_string().into_encoded_bytes()).map_err(|_| "model path has a NUL byte");
        let (model, mmproj) = (c(model)?, c(mmproj)?);
        // SAFETY: both paths are valid C strings and the error buffer is owned here.
        let h = unsafe { ffi::bribey_asr_load(model.as_ptr(), mmproj.as_ptr(), err.as_mut_ptr(), err.len() as c_int) };
        if h.is_null() {
            return Err(text(&err));
        }
        *handle = h as usize;
    }
    // libmtmd aborts the process on a clip of a few samples (GGML_ASSERT in mtmd.cpp), so pad short ones to 100 ms.
    let mut pcm = std::borrow::Cow::Borrowed(pcm);
    if pcm.len() < 1600 {
        pcm.to_mut().resize(1600, 0.0);
    }
    let mut out = vec![0 as c_char; 32 * 1024];
    // SAFETY: the handle came from bribey_asr_load and is held under the lock; the buffers outlive the call.
    let rc = unsafe {
        ffi::bribey_asr_transcribe(
            *handle as *mut _, pcm.as_ptr(), pcm.len(), out.as_mut_ptr(), out.len() as c_int, err.as_mut_ptr(), err.len() as c_int,
        )
    };
    if rc != 0 {
        return Err(text(&err));
    }
    Ok(strip_language(&text(&out)))
}

#[cfg(not(bribey_asr))]
pub fn transcribe(_pcm: &[f32]) -> Result<String, String> {
    Err("this build has no local speech-to-text (libmtmd was not found when Bribey was built)".into())
}

/// The model answers "language X<asr_text>transcript"; keep the transcript.
#[cfg_attr(not(bribey_asr), allow(dead_code))]
fn strip_language(reply: &str) -> String {
    reply.split_once("<asr_text>").map_or(reply, |(_, t)| t).trim().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn strips_the_language_prefix() {
        assert_eq!(super::strip_language("language English<asr_text> hi."), "hi.");
        assert_eq!(super::strip_language("language None<asr_text>"), "");
        assert_eq!(super::strip_language("plain"), "plain");
    }
}
