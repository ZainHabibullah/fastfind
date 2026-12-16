//! Where saved indexes live (SPEC.md §6, §17).
//!
//! There are two stores:
//!
//! - The **protected store**, `%ProgramData%\fastfind\index`. Only an
//!   elevated process writes it. It is created with an explicit, protected
//!   ACL: SYSTEM and Administrators have full control, and the user who
//!   built it may read. Programs running as that user without elevation can
//!   therefore read the index but not replace it, and other users cannot
//!   read it at all. Indexes built from the MFT go here.
//! - The **user store**, `%LOCALAPPDATA%\fastfind\index`, for indexes an
//!   unelevated process builds by walking folders.
//!
//! An elevated process loads only the protected store. An unelevated one
//! loads the protected store first, then the user store for drives the
//! first does not cover. `%ProgramData%` lets any user create folders, so
//! the protected store is trusted only if it is a real folder (not a link)
//! owned by Administrators or SYSTEM: a folder someone else created there
//! first is refused.

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::core::{HSTRING, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, HLOCAL,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    GetTokenInformation, IsWellKnownSid, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use super::system::{is_elevated, local_app_data, program_data};
use crate::error::NtfsError;

/// `FILE_ATTRIBUTE_REPARSE_POINT`.
const REPARSE_POINT: u32 = 0x400;

fn win32(op: &'static str) -> impl Fn(windows::core::Error) -> NtfsError {
    move |source| NtfsError::Win32 { op, source }
}

/// Frees memory the security APIs allocated with `LocalAlloc`.
struct Local(*mut core::ffi::c_void);
impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from an API documented to allocate
            // with LocalAlloc, and is freed exactly once, here.
            unsafe { LocalFree(Some(HLOCAL(self.0))) };
        }
    }
}

/// The SID of the user this process runs as, as a string (`S-1-5-21-…`).
fn current_user_sid() -> Result<String, NtfsError> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo-handle of the current process needs no close;
    // `token` is a live out-parameter.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }
        .map_err(win32("OpenProcessToken"))?;
    // TOKEN_USER followed by the SID it points to; u64 elements give the
    // alignment the struct needs.
    let mut buf = [0u64; 32];
    let mut len = 0u32;
    // SAFETY: `token` is a valid token handle; `buf` is a live buffer whose
    // byte size is passed.
    let got = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            &mut len,
        )
    };
    // SAFETY: `token` was opened above and is closed exactly once.
    let _ = unsafe { CloseHandle(token) };
    got.map_err(win32("GetTokenInformation"))?;
    // SAFETY: on success the buffer starts with a TOKEN_USER (it is aligned
    // for one and larger than one) whose SID pointer points into `buf`.
    let sid: PSID = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = PWSTR::null();
    // SAFETY: `sid` is the valid SID just read; `text` is a live
    // out-parameter that receives a LocalAlloc'd string.
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.map_err(win32("ConvertSidToStringSidW"))?;
    let _free = Local(text.0.cast());
    // SAFETY: on success `text` is a valid NUL-terminated wide string.
    unsafe { text.to_string() }
        .map_err(|e| NtfsError::Protocol(format!("SID is not valid UTF-16: {e}")))
}

/// Creates `path` with the protected ACL. Returns `false` if it already
/// existed (the caller then checks who owns it).
fn create_protected(path: &Path, user_sid: &str) -> Result<bool, NtfsError> {
    // Owner and group Administrators; protected DACL (no inheritance from
    // ProgramData); SYSTEM and Administrators full control; the user may
    // read and list. Files created inside inherit the same entries.
    let sddl = HSTRING::from(format!(
        "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;{user_sid})"
    ));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is a NUL-terminated wide string; `sd` is a live
    // out-parameter that receives a LocalAlloc'd descriptor.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)
    }
    .map_err(win32(
        "ConvertStringSecurityDescriptorToSecurityDescriptorW",
    ))?;
    let _free = Local(sd.0);
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let wide = HSTRING::from(path.as_os_str());
    // SAFETY: `wide` is a NUL-terminated wide string; `sa` and the
    // descriptor it points to are alive for the call.
    match unsafe { CreateDirectoryW(&wide, Some(&sa)) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => Ok(false),
        Err(source) => Err(NtfsError::Win32 {
            op: "CreateDirectoryW",
            source,
        }),
    }
}

/// True if `path` is a real folder (not a junction or other link) owned by
/// Administrators or SYSTEM. Only such a folder can have been set up by an
/// elevated process; one created by an ordinary user is owned by that user.
pub fn is_admin_owned_dir(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() && m.file_attributes() & REPARSE_POINT == 0 => {}
        _ => return false,
    }
    let wide = HSTRING::from(path.as_os_str());
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `wide` is a NUL-terminated wide string; `owner` and `sd` are
    // live out-parameters. On success `owner` points into the descriptor
    // returned in `sd`, which stays alive until `_free` drops.
    let rc = unsafe {
        GetNamedSecurityInfoW(
            &wide,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            &mut sd,
        )
    };
    let _free = Local(sd.0);
    if rc != ERROR_SUCCESS || owner.0.is_null() {
        return false;
    }
    // SAFETY: `owner` is a valid SID inside the live descriptor.
    unsafe {
        IsWellKnownSid(owner, WinBuiltinAdministratorsSid).as_bool()
            || IsWellKnownSid(owner, WinLocalSystemSid).as_bool()
    }
}

fn protected_dirs() -> Result<(PathBuf, PathBuf), NtfsError> {
    let base = program_data()?.join("fastfind");
    let index = base.join("index");
    Ok((base, index))
}

/// The protected store, created if needed. Elevated processes only.
fn ensure_protected_store() -> Result<PathBuf, NtfsError> {
    let (base, index) = protected_dirs()?;
    let sid = current_user_sid()?;
    for dir in [&base, &index] {
        // Whether just created or found: it must be ours to trust.
        create_protected(dir, &sid)?;
        if !is_admin_owned_dir(dir) {
            return Err(NtfsError::Protocol(format!(
                "{} exists but is not a folder owned by Administrators; refusing to use it. \
                 Remove it and run again.",
                dir.display()
            )));
        }
    }
    Ok(index)
}

fn user_store() -> Result<PathBuf, NtfsError> {
    Ok(local_app_data()?.join("fastfind").join("index"))
}

/// Folder this process saves indexes to: the protected store when elevated,
/// the user store otherwise (or `FASTFIND_INDEX_DIR`, which an elevated
/// process ignores).
pub fn index_dir() -> Result<PathBuf, NtfsError> {
    if is_elevated() {
        return ensure_protected_store();
    }
    if let Some(d) = std::env::var_os("FASTFIND_INDEX_DIR") {
        return Ok(PathBuf::from(d));
    }
    user_store()
}

/// Folders this process loads indexes from, most trusted first. A drive
/// found in an earlier folder is not taken from a later one.
pub fn index_load_dirs() -> Result<Vec<PathBuf>, NtfsError> {
    if is_elevated() {
        return Ok(vec![ensure_protected_store()?]);
    }
    if let Some(d) = std::env::var_os("FASTFIND_INDEX_DIR") {
        return Ok(vec![PathBuf::from(d)]);
    }
    let mut dirs = Vec::new();
    let (base, index) = protected_dirs()?;
    if is_admin_owned_dir(&base) && is_admin_owned_dir(&index) {
        dirs.push(index);
    }
    dirs.push(user_store()?);
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_sid_looks_like_a_sid() -> Result<(), NtfsError> {
        let sid = current_user_sid()?;
        assert!(sid.starts_with("S-1-5-"), "{sid}");
        assert!(
            sid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "{sid}"
        );
        Ok(())
    }

    #[test]
    fn only_admin_owned_real_folders_are_trusted() -> Result<(), Box<dyn std::error::Error>> {
        // ProgramData itself belongs to SYSTEM.
        assert!(is_admin_owned_dir(&program_data()?));
        // A folder this (unelevated) test creates belongs to the user.
        let dir = tempfile::tempdir()?;
        if !is_elevated() {
            assert!(!is_admin_owned_dir(dir.path()));
        }
        // A file, a missing path and a junction are never trusted, whoever
        // owns what they point to.
        let file = dir.path().join("f");
        std::fs::write(&file, b"x")?;
        assert!(!is_admin_owned_dir(&file));
        assert!(!is_admin_owned_dir(&dir.path().join("missing")));
        let link = dir.path().join("link");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(program_data()?)
            .stdout(std::process::Stdio::null())
            .status()?;
        assert!(made.success(), "mklink /J failed");
        assert!(
            !is_admin_owned_dir(&link),
            "a junction to an admin folder was trusted"
        );
        Ok(())
    }

    #[test]
    fn unelevated_loads_protected_store_before_the_user_store() -> Result<(), NtfsError> {
        if is_elevated() || std::env::var_os("FASTFIND_INDEX_DIR").is_some() {
            return Ok(());
        }
        let dirs = index_load_dirs()?;
        let user = user_store()?;
        assert_eq!(dirs.last(), Some(&user));
        assert_eq!(
            index_dir()?,
            user,
            "an unelevated process saves to the user store"
        );
        assert!(dirs.len() <= 2);
        Ok(())
    }
}
