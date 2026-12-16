//! Shell actions and per-file attributes for the GUI: open a file, show it in
//! Explorer, relaunch elevated, and read size and modification time.
//!
//! Nothing here writes to the file system. `file_attributes` queries by name
//! (`GetFileAttributesExW`) and never opens file data.

use std::os::windows::process::CommandExt;

use windows::core::{Interface, BSTR, HSTRING, PCWSTR};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesExW, GetFileExInfoStandard, FILE_ATTRIBUTE_DIRECTORY,
    WIN32_FILE_ATTRIBUTE_DATA,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IDispatch, IServiceProvider, CLSCTX_LOCAL_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{
    IShellBrowser, IShellDispatch2, IShellFolderViewDual, IShellWindows, SID_STopLevelBrowser,
    ShellExecuteW, ShellWindows, CSIDL_DESKTOP, SVGIO_BACKGROUND, SWC_DESKTOP, SWFO_NEEDDISPATCH,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::error::NtfsError;

/// Values above this returned by `ShellExecuteW` mean success.
const SHELL_EXECUTE_OK: isize = 32;
/// `SE_ERR_ACCESSDENIED`; also what a cancelled UAC prompt returns.
const SE_ERR_ACCESSDENIED: isize = 5;

/// Local wall-clock time, to the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Size and last-write time of one file or folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileAttrs {
    pub size: u64,
    pub is_dir: bool,
    pub modified: Option<LocalTime>,
}

/// `\\?\` form of an absolute drive path, so paths over 260 characters work.
fn long_path(path: &str) -> HSTRING {
    if path.starts_with(r"\\") {
        HSTRING::from(path)
    } else {
        HSTRING::from(format!(r"\\?\{path}"))
    }
}

/// Size and modification time of `path` (an absolute `C:\…` path).
pub fn file_attributes(path: &str) -> Result<FileAttrs, NtfsError> {
    let wide = long_path(path);
    let mut data = WIN32_FILE_ATTRIBUTE_DATA::default();
    // SAFETY: `wide` is a NUL-terminated wide string that outlives the call;
    // for GetFileExInfoStandard the out-buffer must be a
    // WIN32_FILE_ATTRIBUTE_DATA, which `data` is.
    unsafe {
        GetFileAttributesExW(
            &wide,
            GetFileExInfoStandard,
            (&mut data as *mut WIN32_FILE_ATTRIBUTE_DATA).cast(),
        )
    }
    .map_err(|source| NtfsError::Win32 {
        op: "GetFileAttributesExW",
        source,
    })?;
    Ok(FileAttrs {
        size: (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow),
        is_dir: data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0,
        modified: local_time(&data.ftLastWriteTime),
    })
}

/// Converts a UTC FILETIME to local time; `None` for a zero or invalid time.
fn local_time(ft: &FILETIME) -> Option<LocalTime> {
    if ft.dwHighDateTime == 0 && ft.dwLowDateTime == 0 {
        return None;
    }
    let mut utc = SYSTEMTIME::default();
    // SAFETY: both arguments are live references to correctly typed structs.
    unsafe { FileTimeToSystemTime(ft, &mut utc) }.ok()?;
    let mut local = SYSTEMTIME::default();
    // SAFETY: no time-zone pointer (use the current zone); `utc` and `local`
    // are live, correctly typed structs.
    unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.ok()?;
    Some(LocalTime {
        year: local.wYear,
        month: u8::try_from(local.wMonth).ok()?,
        day: u8::try_from(local.wDay).ok()?,
        hour: u8::try_from(local.wHour).ok()?,
        minute: u8::try_from(local.wMinute).ok()?,
        second: u8::try_from(local.wSecond).ok()?,
    })
}

fn shell_execute(verb: &str, file: &str, params: Option<&str>) -> Result<(), NtfsError> {
    let verb = HSTRING::from(verb);
    let file = HSTRING::from(file);
    let params = params.map(HSTRING::from);
    let params_ptr = params
        .as_ref()
        .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr()));
    // SAFETY: every string is NUL-terminated and outlives the call; a null
    // parameters pointer is allowed; no owner window is passed.
    let r = unsafe {
        ShellExecuteW(
            None,
            &verb,
            &file,
            params_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = r.0 as isize;
    if code > SHELL_EXECUTE_OK {
        Ok(())
    } else if code == SE_ERR_ACCESSDENIED {
        Err(NtfsError::Protocol("access denied or cancelled".into()))
    } else {
        Err(NtfsError::Protocol(format!(
            "ShellExecuteW failed with code {code}"
        )))
    }
}

/// True if `path` is safe to hand to the shell: an absolute drive path with
/// no quote or control characters (a quote would end the quoted argument of
/// an Explorer command line; neither can occur in a Win32 file name).
fn shell_safe(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b[2] == b'\\'
        && !path.chars().any(|c| c == '"' || c.is_control())
}

fn refuse(path: &str) -> NtfsError {
    NtfsError::Protocol(format!(
        "refusing a path with quotes or control characters: {}",
        path.escape_debug()
    ))
}

/// Opens `path` with its default handler, as if the user double-clicked it
/// in Explorer.
///
/// When this process is elevated the file is NOT started with the
/// administrator token: the request is handed to the desktop shell
/// (Explorer), which starts it as the logged-on user would. If that hand-off
/// fails the file is not opened at all.
pub fn open_path(path: &str) -> Result<(), NtfsError> {
    if !shell_safe(path) {
        return Err(refuse(path));
    }
    if super::system::is_elevated() {
        return shell_execute_as_desktop_user(path, None);
    }
    shell_execute("open", path, None)
}

/// Opens an Explorer window on the folder containing `path`, with `path`
/// selected.
pub fn reveal_in_explorer(path: &str) -> Result<(), NtfsError> {
    if !shell_safe(path) {
        return Err(refuse(path));
    }
    // The full path of Explorer: a bare name would be looked up next to this
    // executable first.
    let explorer = super::system::windows_dir()?.join("explorer.exe");
    // Explorer parses its own command line; `/select,"path"` must be passed
    // verbatim. `path` holds no quote (checked above).
    let select = format!("/select,\"{path}\"");
    if super::system::is_elevated() {
        return shell_execute_as_desktop_user(&explorer.to_string_lossy(), Some(&select));
    }
    std::process::Command::new(explorer)
        .raw_arg(select)
        .spawn()
        .map(drop)
        .map_err(|e| NtfsError::Protocol(format!("starting explorer.exe: {e}")))
}

/// Asks the desktop shell (the logged-on user's Explorer, which runs at
/// normal integrity) to `ShellExecute` `file`. This is the documented way
/// for an elevated process to start something unelevated: find the desktop's
/// shell view, get its automation object, and call `ShellExecute` on it.
fn shell_execute_as_desktop_user(file: &str, params: Option<&str>) -> Result<(), NtfsError> {
    let com =
        |op: &'static str| move |source: windows::core::Error| NtfsError::Win32 { op, source };
    // SAFETY: plain COM calls on interfaces owned by this function. COM is
    // initialised on this thread first (a repeat is harmless); every pointer
    // passed is a live local, and the interfaces release themselves on drop.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)
            .map_err(com("ShellWindows"))?;
        let desktop = VARIANT::from(CSIDL_DESKTOP as i32);
        let mut hwnd = 0i32;
        let disp = windows
            .FindWindowSW(
                &desktop,
                &VARIANT::default(),
                SWC_DESKTOP,
                &mut hwnd,
                SWFO_NEEDDISPATCH,
            )
            .map_err(com("FindWindowSW (is Explorer running?)"))?;
        let services: IServiceProvider = disp.cast().map_err(com("IServiceProvider"))?;
        let browser: IShellBrowser = services
            .QueryService(&SID_STopLevelBrowser)
            .map_err(com("IShellBrowser"))?;
        let view = browser
            .QueryActiveShellView()
            .map_err(com("QueryActiveShellView"))?;
        let background: IDispatch = view
            .GetItemObject(SVGIO_BACKGROUND)
            .map_err(com("GetItemObject"))?;
        let folder_view: IShellFolderViewDual =
            background.cast().map_err(com("IShellFolderViewDual"))?;
        let app = folder_view.Application().map_err(com("Application"))?;
        let shell: IShellDispatch2 = app.cast().map_err(com("IShellDispatch2"))?;
        let args = match params {
            Some(p) => VARIANT::from(BSTR::from(p)),
            None => VARIANT::default(),
        };
        shell
            .ShellExecute(
                &BSTR::from(file),
                &args,
                &VARIANT::default(),
                &VARIANT::from(BSTR::from("open")),
                &VARIANT::from(SW_SHOWNORMAL.0),
            )
            .map_err(com("IShellDispatch2::ShellExecute"))
    }
}

/// Starts this executable again elevated (UAC prompt) with `args`. Returns
/// an error if the user declines.
pub fn relaunch_elevated(args: &[String]) -> Result<(), NtfsError> {
    let exe = std::env::current_exe()
        .map_err(|e| NtfsError::Protocol(format!("finding the executable: {e}")))?;
    let exe = exe.to_string_lossy();
    let params: Vec<String> = args.iter().map(|a| quote_arg(a)).collect();
    let params = params.join(" ");
    shell_execute(
        "runas",
        &exe,
        (!params.is_empty()).then_some(params.as_str()),
    )
}

/// Quotes one argument the way `CommandLineToArgvW` and the MSVC runtime
/// parse it back.
pub fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '"']) {
        return a.to_string();
    }
    let mut out = String::with_capacity(a.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in a.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_arg_round_trips_the_msvc_rules() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a b"), "\"a b\"");
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_arg(r"C:\dir with space\"), r#""C:\dir with space\\""#);
        assert_eq!(quote_arg(r"C:\x\y"), r"C:\x\y");
    }

    #[test]
    fn hostile_paths_are_refused_before_reaching_the_shell() {
        for bad in [
            "C:\\a\" \"C:\\Windows\\System32\\calc.exe",
            "C:\\a\nb.txt",
            "relative\\path.txt",
            "\\\\server\\share\\x.exe",
            "",
            "C:",
        ] {
            assert!(!shell_safe(bad), "{bad:?}");
            assert!(open_path(bad).is_err(), "{bad:?}");
            assert!(reveal_in_explorer(bad).is_err(), "{bad:?}");
        }
        assert!(shell_safe(r"C:\Users\me\a, b (1).txt"));
        assert!(shell_safe("D:\\Ünï 文件\\x"));
    }

    /// Starts a script through the desktop shell, the path an elevated
    /// window uses to open files, and checks it ran. It opens a console
    /// window briefly, so it only runs on request.
    #[test]
    #[ignore = "opens a console window on the desktop"]
    fn desktop_shell_hand_off_runs_the_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("ran.txt");
        let script = dir.path().join("probe.cmd");
        std::fs::write(
            &script,
            format!("@whoami /groups > \"{}\"\r\n", marker.display()),
        )?;
        shell_execute_as_desktop_user(&script.to_string_lossy(), None)?;
        let t = std::time::Instant::now();
        while !marker.exists() || std::fs::metadata(&marker)?.len() == 0 {
            assert!(
                t.elapsed() < std::time::Duration::from_secs(15),
                "script did not run"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        let groups = std::fs::read_to_string(&marker)?;
        assert!(groups.contains("Mandatory Level"), "{groups}");
        Ok(())
    }

    #[test]
    fn file_attributes_reads_size_and_time() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let p = dir.path().join("five.txt");
        std::fs::write(&p, b"12345")?;
        let a = file_attributes(&p.to_string_lossy())?;
        assert_eq!(a.size, 5);
        assert!(!a.is_dir);
        assert!(a.modified.is_some_and(|t| t.year >= 2020));
        let d = file_attributes(&dir.path().to_string_lossy())?;
        assert!(d.is_dir);
        assert!(file_attributes(&dir.path().join("missing").to_string_lossy()).is_err());
        Ok(())
    }
}
