//! In-process local models: a GGUF file loaded by llama.cpp inside Bribey, with no server process.
//! Available only when the build found a llama.cpp build (see build.rs). Loaded models are kept for the session.

#[cfg(bribey_direct_llama)]
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
#[cfg(bribey_direct_llama)]
use std::sync::atomic::Ordering;
#[cfg(bribey_direct_llama)]
use std::sync::{Mutex, OnceLock};

#[cfg(bribey_direct_llama)]
use bribey_core::model::ErrorKind;
use bribey_core::model::ModelError;

#[cfg(bribey_direct_llama)]
mod ffi {
    use std::os::raw::{c_char, c_int, c_void};
    unsafe extern "C" {
        pub fn bribey_load(path: *const c_char, n_gpu_layers: c_int, n_ctx: c_int, cancel: *const u8, err: *mut c_char, errlen: c_int) -> *mut c_void;
        pub fn bribey_chat(
            h: *mut c_void, n_msg: c_int, roles: *const *const c_char, contents: *const *const c_char, max_tokens: c_int,
            out: *mut c_char, outlen: c_int, prompt_tokens: *mut c_int, completion_tokens: *mut c_int,
            reused_tokens: *mut c_int, cancel: *const u8, err: *mut c_char, errlen: c_int,
        ) -> c_int;
        #[allow(dead_code)]
        pub fn bribey_free(h: *mut c_void);
    }
}

/// Whether this build contains the in-process runtime.
pub fn available() -> bool {
    cfg!(bribey_direct_llama)
}

#[cfg(bribey_direct_llama)]
struct Handle(usize);
// The pointer is only used while the cache lock is held, one call at a time.
#[cfg(bribey_direct_llama)]
unsafe impl Send for Handle {}

#[cfg(bribey_direct_llama)]
fn cache() -> &'static Mutex<HashMap<String, Handle>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Handle>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub struct Answer {
    pub text: String,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Prompt tokens taken from the previous call instead of being read again.
    pub reused_tokens: u64,
}

/// Answers one chat with the GGUF file at `path`. The model loads on first use and stays loaded.
/// Setting `cancel` stops loading, prompt reading (CPU backend) or generation with a "cancelled" error.
#[cfg(bribey_direct_llama)]
pub fn chat(path: &str, n_gpu_layers: i32, n_ctx: i32, messages: &[(&str, &str)], max_tokens: i32, cancel: Option<&AtomicBool>) -> Result<Answer, ModelError> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int};

    let mut map = cache().lock().map_err(|_| ModelError::new(ErrorKind::Other, "local runtime lock poisoned"))?;
    // The C side reads the flag as one byte.
    let flag: *const u8 = cancel.map_or(std::ptr::null(), |c| c.as_ptr().cast::<u8>().cast_const());
    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
    if cancelled() {
        return Err(ModelError::other("cancelled"));
    }
    if !map.contains_key(path) {
        let c_path = CString::new(path).map_err(|_| ModelError::other("model path has a NUL byte"))?;
        let mut err = [0 as c_char; 512];
        // SAFETY: the path is a valid C string, the error buffer is owned here and the flag outlives the call.
        let h = unsafe { ffi::bribey_load(c_path.as_ptr(), n_gpu_layers, n_ctx, flag, err.as_mut_ptr(), err.len() as c_int) };
        if h.is_null() {
            if cancelled() {
                return Err(ModelError::other("cancelled"));
            }
            return Err(ModelError::other(format!("{}: {}", path, c_buf(&err))));
        }
        map.insert(path.to_string(), Handle(h as usize));
    }
    let handle = map[path].0 as *mut std::os::raw::c_void;

    let roles: Vec<CString> = messages.iter().map(|(r, _)| CString::new(*r).unwrap_or_default()).collect();
    let contents: Vec<CString> = messages.iter().map(|(_, c)| CString::new(c.replace('\0', "")).unwrap_or_default()).collect();
    let role_ptrs: Vec<*const c_char> = roles.iter().map(|c| c.as_ptr()).collect();
    let content_ptrs: Vec<*const c_char> = contents.iter().map(|c| c.as_ptr()).collect();
    let mut out = vec![0 as c_char; 64 * 1024];
    let mut err = [0 as c_char; 512];
    let (mut p, mut c, mut reused): (c_int, c_int, c_int) = (0, 0, 0);
    // SAFETY: all pointers refer to live buffers owned by this frame; the handle came from bribey_load.
    let rc = unsafe {
        ffi::bribey_chat(
            handle, messages.len() as c_int, role_ptrs.as_ptr(), content_ptrs.as_ptr(), max_tokens,
            out.as_mut_ptr(), out.len() as c_int, &mut p, &mut c, &mut reused, flag, err.as_mut_ptr(), err.len() as c_int,
        )
    };
    if rc == 2 {
        return Err(ModelError::other("cancelled"));
    }
    if rc != 0 {
        return Err(ModelError::other(c_buf(&err)));
    }
    Ok(Answer { text: c_buf(&out).trim().to_string(), prompt_tokens: p as u64, completion_tokens: c as u64, reused_tokens: reused as u64 })
}

#[cfg(not(bribey_direct_llama))]
pub fn chat(_path: &str, _n_gpu_layers: i32, _n_ctx: i32, _messages: &[(&str, &str)], _max_tokens: i32, _cancel: Option<&AtomicBool>) -> Result<Answer, ModelError> {
    Err(ModelError::other("this build has no in-process local runtime (llama.cpp was not found when Bribey was built)"))
}

#[cfg(bribey_direct_llama)]
fn c_buf(buf: &[std::os::raw::c_char]) -> String {
    // SAFETY: the C side always writes a terminating NUL inside the buffer.
    unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().to_string()
}
