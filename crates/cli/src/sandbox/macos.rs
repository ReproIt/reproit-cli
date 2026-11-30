//! macOS: a sandbox profile that denies all network access except Unix
//! sockets inside the replay directory.
//!
//! The helper applies the profile with `sandbox_init` and then replaces
//! itself with the app, which keeps the sandbox. `sandbox-exec` does the
//! same, but it is a system binary that a debugger may not attach to.

// `sandbox_init` has no Rust wrapper. The one `unsafe` block states its
// invariants.
#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_int};
use std::path::Path;

unsafe extern "C" {
    fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
    fn sandbox_free_error(errorbuf: *mut c_char);
}

pub fn apply(replay_dir: &Path) -> Result<(), String> {
    // The sandbox matches real paths: /var is a link to /private/var.
    let dir = replay_dir
        .canonicalize()
        .map_err(|e| format!("replay directory: {e}"))?;
    let dir = dir
        .to_str()
        .filter(|text| !text.contains('"') && !text.contains('\\'))
        .ok_or("replay directory path cannot be quoted")?;
    let profile = format!(
        "(version 1)\n(allow default)\n(deny network*)\n\
         (allow network* (remote unix-socket (subpath \"{dir}\")))\n\
         (allow network* (local unix-socket (subpath \"{dir}\")))\n"
    );
    let profile = CString::new(profile).map_err(|e| e.to_string())?;
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: `profile` is a NUL-terminated string that lives for the call.
    // Flags 0 mean the string is the profile source. On failure `error`
    // points to a NUL-terminated message that sandbox_free_error releases.
    unsafe {
        if sandbox_init(profile.as_ptr(), 0, &raw mut error) == 0 {
            return Ok(());
        }
        if error.is_null() {
            return Err("sandbox_init failed".to_owned());
        }
        let text = CStr::from_ptr(error).to_string_lossy().into_owned();
        sandbox_free_error(error);
        Err(text)
    }
}
