//! The DACL of a window object or a file, through the Win32 ACL API. A
//! process per grant (`icacls`) cost about 35 ms, three times per replay.

use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{GetLastError, HANDLE, HLOCAL, LocalFree, WIN32_ERROR};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, GetSecurityInfo,
    SE_FILE_OBJECT as FILE, SE_WINDOW_OBJECT as WINDOW, SetEntriesInAclW, SetNamedSecurityInfoW,
    SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_FLAGS, ACL, CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION as DACL,
    EqualSid, GetAce, INHERIT_ONLY_ACE, INHERITED_ACE, OBJECT_INHERIT_ACE, PSID,
};

/// `ACCESS_ALLOWED_ACE_TYPE`, which windows-sys has only in `SystemServices`.
const ACCESS_ALLOWED: u8 = 0;
/// The entry flags of a grant that the files and folders below inherit.
pub const TREE: ACE_FLAGS = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;

/// An object whose DACL a grant changes: a handle, or a NUL-terminated path.
pub enum Object {
    Window(HANDLE),
    File(Vec<u16>),
}

impl Object {
    pub fn file(path: &Path) -> Object {
        Object::File(super::wide(path))
    }
}

/// Memory that a security function allocated, freed with `LocalFree`.
struct Local(HLOCAL);

impl Drop for Local {
    fn drop(&mut self) {
        // SAFETY: the pointer came from a function that documents LocalFree
        // as its release, or is null, which LocalFree accepts.
        unsafe { LocalFree(self.0) };
    }
}

fn checked(code: WIN32_ERROR) -> Result<(), WIN32_ERROR> {
    if code == 0 { Ok(()) } else { Err(code) }
}

/// The DACL of `object`, which points into the returned descriptor.
fn dacl(object: &Object) -> Result<(*mut ACL, Local), WIN32_ERROR> {
    let (mut dacl, mut descriptor) = (null_mut(), null_mut());
    // No owner, group, or SACL: only the DACL.
    let (out, owned, s, a) = (&raw mut dacl, &raw mut descriptor, null_mut(), null_mut());
    // SAFETY: the handle or the NUL-terminated name is valid for the call.
    // The function allocates the descriptor, and `dacl` points into it.
    let code = unsafe {
        match object {
            Object::Window(h) => GetSecurityInfo(*h, WINDOW, DACL, s, s, out, a, owned),
            Object::File(w) => GetNamedSecurityInfoW(w.as_ptr(), FILE, DACL, s, s, out, a, owned),
        }
    };
    let descriptor = Local(descriptor);
    checked(code).map(|()| (dacl, descriptor))
}

/// Adds an entry that allows `sid` the rights in `mask` with the entry flags
/// `inheritance`. On a folder the system also applies an inherited entry to
/// what is below, as `icacls /grant` does.
pub fn grant(object: &Object, sid: PSID, mask: u32, inheritance: ACE_FLAGS) -> Result<(), u32> {
    let (old, _descriptor) = dacl(object)?;
    let mut new = null_mut();
    // SAFETY: an all-zero EXPLICIT_ACCESS_W is a valid start. The trustee
    // name is the SID pointer, as TRUSTEE_IS_SID requires. `old` is the DACL
    // that `dacl` read (null for none), and SetEntriesInAclW allocates `new`.
    let code = unsafe {
        let mut entry: EXPLICIT_ACCESS_W = std::mem::zeroed();
        entry.grfAccessPermissions = mask;
        entry.grfAccessMode = GRANT_ACCESS;
        entry.grfInheritance = inheritance;
        entry.Trustee.TrusteeForm = TRUSTEE_IS_SID;
        entry.Trustee.TrusteeType = TRUSTEE_IS_UNKNOWN;
        entry.Trustee.ptstrName = sid.cast();
        SetEntriesInAclW(1, &raw const entry, old, &raw mut new)
    };
    let _new = Local(new.cast());
    checked(code)?;
    let (s, a) = (null_mut(), null());
    // SAFETY: the handle or the NUL-terminated name is valid for the call,
    // and `new` is the DACL that SetEntriesInAclW made.
    checked(unsafe {
        match object {
            Object::Window(h) => SetSecurityInfo(*h, WINDOW, DACL, s, s, new, a),
            Object::File(w) => SetNamedSecurityInfoW(w.as_ptr(), FILE, DACL, s, s, new, a),
        }
    })
}

/// True when `path` has an own entry (not an inherited one) that allows
/// `sid` at least `mask` and that the files and folders below inherit.
pub fn granted(path: &Path, sid: PSID, mask: u32) -> Result<bool, u32> {
    let own = |flags| flags & (INHERITED_ACE | INHERIT_ONLY_ACE) == 0 && flags & TREE == TREE;
    entry(path, sid, mask, own)
}

/// True when an entry of `path`, own or inherited, allows `sid` at least `mask`.
pub fn allows(path: &Path, sid: PSID, mask: u32) -> Result<bool, u32> {
    entry(path, sid, mask, |flags| flags & INHERIT_ONLY_ACE == 0)
}

/// True when an entry of `path` whose flags `fit` allows `sid` at least `mask`.
fn entry(path: &Path, sid: PSID, mask: u32, fit: impl Fn(u32) -> bool) -> Result<bool, u32> {
    let (dacl, _descriptor) = dacl(&Object::file(path))?;
    if dacl.is_null() {
        return Ok(false);
    }
    // SAFETY: `dacl` points into the descriptor, which lives to the end of
    // this function. GetAce gives a pointer into the DACL for each index
    // below AceCount, and an allowed entry is an ACCESS_ALLOWED_ACE whose SID
    // starts at SidStart.
    unsafe {
        for index in 0..u32::from((*dacl).AceCount) {
            let mut ace = null_mut();
            if GetAce(dacl, index, &raw mut ace) == 0 {
                return Err(GetLastError());
            }
            let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
            let flags = u32::from((*ace).Header.AceFlags);
            let allowed = (*ace).Header.AceType == ACCESS_ALLOWED && (*ace).Mask & mask == mask;
            if fit(flags) && allowed && EqualSid((&raw mut (*ace).SidStart).cast(), sid) != 0 {
                return Ok(true);
            }
        }
    }
    Ok(false)
}
