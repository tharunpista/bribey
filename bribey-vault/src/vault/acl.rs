//! Windows counterpart of Unix modes 0600/0700: replace the DACL of a private file or directory
//! with a protected one (inheritance off) whose only ACE grants full control to the current user.
//! SYSTEM and Administrators are deliberately not added: they can still take ownership, and an
//! extra ACE would widen access to a secret for no benefit anyone asked for.

use std::io;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE};
use windows_sys::Win32::Security::Authorization::{
    SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, NO_MULTIPLE_TRUSTEE, SET_ACCESS,
    SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenUser, ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSID, SUB_CONTAINERS_AND_OBJECTS_INHERIT, TOKEN_QUERY,
    TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

fn win32(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn wide(path: &Path) -> Vec<u16> {
    std::os::windows::ffi::OsStrExt::encode_wide(path.as_os_str())
        .chain(Some(0))
        .collect()
}

/// `TOKEN_USER` of the current process, in a u64 buffer so it is aligned for the struct.
/// The SID it points to lives inside the same buffer.
fn current_user() -> io::Result<Vec<u64>> {
    let mut token: HANDLE = null_mut();
    // SAFETY: GetCurrentProcess is a pseudo-handle; `token` is a valid out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut needed = 0u32;
    let mut buf: Vec<u64> = Vec::new();
    let result = loop {
        let len = buf.len() as u32 * 8;
        // SAFETY: `token` is open with TOKEN_QUERY; the buffer is `len` writable bytes
        // (null with len 0 on the first, size-probing call).
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                if buf.is_empty() {
                    null_mut()
                } else {
                    buf.as_mut_ptr().cast()
                },
                len,
                &mut needed,
            )
        };
        if ok != 0 {
            break Ok(buf);
        }
        if needed <= len {
            break Err(io::Error::last_os_error());
        }
        buf = vec![0u64; (needed as usize).div_ceil(8)];
    };
    // SAFETY: `token` was opened above and is closed exactly once.
    unsafe { CloseHandle(token) };
    result
}

/// SID inside a buffer returned by `current_user`.
fn sid_of(user: &[u64]) -> PSID {
    // SAFETY: a successful GetTokenInformation(TokenUser) filled the aligned buffer with a TOKEN_USER.
    unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
}

/// Owner-only, non-inheriting DACL on `path`. `dir` also lets children inherit the grant.
pub fn restrict_to_owner(path: &Path, dir: bool) -> io::Result<()> {
    let user = current_user()?;
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: FILE_ALL_ACCESS,
        grfAccessMode: SET_ACCESS,
        grfInheritance: if dir {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        },
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: sid_of(&user).cast(),
        },
    };
    let mut acl: *mut ACL = null_mut();
    // SAFETY: one valid entry whose SID outlives the call (`user`); `acl` is a valid out pointer.
    win32(unsafe { SetEntriesInAclW(1, &entry, null(), &mut acl) })?;
    let name = wide(path);
    // SAFETY: `name` is NUL-terminated; `acl` was just allocated by SetEntriesInAclW.
    let set = win32(unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            acl,
            null(),
        )
    });
    // SAFETY: `acl` came from SetEntriesInAclW, which requires LocalFree, and is freed once.
    unsafe { LocalFree(acl.cast()) };
    set
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
    use windows_sys::Win32::Security::{
        AclSizeInformation, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
    };

    // Written on Linux against the windows-gnu target: compiled, never run.
    #[test]
    fn private_file_has_one_allow_ace_for_the_current_user_and_is_protected() {
        let path = std::env::temp_dir().join(format!("athena-acl-{}.tmp", std::process::id()));
        let _ = std::fs::remove_file(&path);
        std::fs::File::create(&path).unwrap();
        restrict_to_owner(&path, false).unwrap();

        let name = wide(&path);
        let mut dacl: *mut ACL = null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: valid NUL-terminated path and out pointers; `sd` is freed below.
        win32(unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut sd,
            )
        })
        .unwrap();
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: plain-integer struct, all-zero is valid.
        let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        let mut ace: *mut core::ffi::c_void = null_mut();
        let user = current_user().unwrap();
        // SAFETY: `sd`/`dacl` stay valid until LocalFree; out structs are correctly sized.
        let (same_sid, ace_type) = unsafe {
            assert_ne!(
                GetSecurityDescriptorControl(sd, &mut control, &mut revision),
                0
            );
            assert_ne!(
                GetAclInformation(
                    dacl,
                    (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                ),
                0
            );
            assert_ne!(GetAce(dacl, 0, &mut ace), 0);
            let ace = &*ace.cast::<ACCESS_ALLOWED_ACE>();
            (
                EqualSid(std::ptr::addr_of!(ace.SidStart) as PSID, sid_of(&user)),
                ace.Header.AceType,
            )
        };
        // SAFETY: `sd` was allocated by GetNamedSecurityInfoW and is freed once.
        unsafe { LocalFree(sd) };
        let _ = std::fs::remove_file(&path);
        assert_ne!(control & SE_DACL_PROTECTED, 0, "DACL must be protected");
        assert_eq!(info.AceCount, 1);
        assert_eq!(ace_type, 0, "ACCESS_ALLOWED_ACE_TYPE");
        assert_ne!(same_sid, 0);
    }
}
