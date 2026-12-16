//! The Windows side of setup. Every `unsafe` block is a single Win32 call
//! wrapped in a safe function.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::strings::{s, S};
use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, IPersistFile, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::LibraryLoader::{
    SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
    KEY_WOW64_64KEY, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
};
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_ProgramFiles, FOLDERID_System, IShellLinkW, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MessageBoxW, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_ICONQUESTION, MB_OK, MB_SETFOREGROUND,
    MB_YESNO, MESSAGEBOX_STYLE,
};

const APP: &str = "fastfind";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const UNINSTALL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\fastfind";
const GUI: &str = "fastfind-gui.exe";
const CLI: &str = "fastfind.exe";
const MCP: &str = "fastfind-mcp.exe";
const README: &str = "README.md";
const UNINSTALLER: &str = "uninstall.exe";
/// Left by the PowerShell installer of earlier builds.
const OLD_FILES: [&str; 1] = ["uninstall.ps1"];
/// `CREATE_NO_WINDOW`.
const NO_WINDOW: u32 = 0x0800_0000;

#[cfg(payload)]
mod payload {
    include!(concat!(env!("OUT_DIR"), "/payload_sizes.rs"));
    pub const GUI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/gui_len.deflate"));
    pub const CLI: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/cli_len.deflate"));
    pub const MCP: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mcp_len.deflate"));
}
#[cfg(not(payload))]
mod payload {
    pub const GUI_LEN: usize = 0;
    pub const CLI_LEN: usize = 0;
    pub const MCP_LEN: usize = 0;
    pub const GUI: &[u8] = &[];
    pub const CLI: &[u8] = &[];
    pub const MCP: &[u8] = &[];
}

/// Unpacks one embedded program and checks its length.
fn unpack(packed: &[u8], len: usize, name: &str) -> Result<Vec<u8>> {
    let data = miniz_oxide::inflate::decompress_to_vec_with_limit(packed, len)
        .map_err(|e| anyhow::anyhow!("the setup program is damaged ({name}: {:?})", e.status))?;
    if data.len() != len {
        bail!("the setup program is damaged ({name}: wrong length)");
    }
    Ok(data)
}
const README_BYTES: &[u8] = include_bytes!("../../../README.md");

pub fn main() -> i32 {
    restrict_dll_search();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quiet = args.iter().any(|a| a == "--quiet" || a == "/quiet");
    let uninstall = args.iter().any(|a| a == "--uninstall" || a == "/uninstall");
    let result = if uninstall {
        run_uninstall(quiet)
    } else {
        run_install(quiet)
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            let what = if uninstall {
                S::UninstallFailed
            } else {
                S::SetupFailed
            };
            note(quiet, &format!("{}\n\n{e:#}", s(what)), MB_ICONERROR);
            1
        }
    }
}

/// Loads later DLLs from System32 only. Setup usually runs from a downloads
/// folder, where a planted DLL would otherwise run with administrator rights.
fn restrict_dll_search() {
    // SAFETY: plain flag call with no pointers.
    if let Err(e) = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) } {
        // Not fatal: every DLL this program imports is a system DLL.
        let _ = e;
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn message(text: &str, style: MESSAGEBOX_STYLE) -> i32 {
    let title = HSTRING::from(s(S::Title));
    let text = HSTRING::from(text);
    // SAFETY: both strings are valid NUL-terminated wide strings that live
    // for the duration of the call; no owner window.
    unsafe { MessageBoxW(None, &text, &title, style | MB_SETFOREGROUND) }.0
}

fn note(quiet: bool, text: &str, icon: MESSAGEBOX_STYLE) {
    if !quiet {
        message(text, MB_OK | icon);
    }
}

fn folder(id: &windows::core::GUID) -> Result<PathBuf> {
    fastfind_ntfs::known_folder(id).context("could not find a system folder")
}

fn install_dir() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_ProgramFiles)?.join(APP))
}

fn shortcut_path() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_CommonPrograms)?.join(format!("{APP}.lnk")))
}

fn is_link(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_attributes() & REPARSE_POINT != 0)
}

fn run_install(quiet: bool) -> Result<()> {
    if payload::GUI.is_empty() || payload::CLI.is_empty() || payload::MCP.is_empty() {
        bail!("this setup was built without the programs; build it with installer\\build.ps1");
    }
    if !fastfind_ntfs::is_elevated() {
        bail!("administrator rights are needed to install {APP}");
    }
    let dir = install_dir()?;
    if dir.exists() {
        if is_link(&dir) {
            bail!(
                "{} is a link, not a folder. Remove it and run setup again.",
                dir.display()
            );
        }
    } else {
        std::fs::create_dir(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    }

    // The window app first: if it is running, its file cannot be replaced and
    // nothing else has been changed yet.
    let gui_bytes = unpack(payload::GUI, payload::GUI_LEN, GUI)?;
    let cli_bytes = unpack(payload::CLI, payload::CLI_LEN, CLI)?;
    let mcp_bytes = unpack(payload::MCP, payload::MCP_LEN, MCP)?;
    let gui = dir.join(GUI);
    std::fs::write(&gui, &gui_bytes)
        .map_err(|e| anyhow::anyhow!("{}\n\n{e}", s(S::CloseAndRetry)))?;
    std::fs::write(dir.join(CLI), &cli_bytes).context("could not write fastfind.exe")?;
    // A running MCP server (started by Claude) holds its file open: say so.
    std::fs::write(dir.join(MCP), &mcp_bytes)
        .context("could not write fastfind-mcp.exe (close Claude if it is using fastfind, then run setup again)")?;
    std::fs::write(dir.join(README), README_BYTES).context("could not write README.md")?;
    let me = std::env::current_exe().context("could not find this setup program")?;
    let uninstaller = dir.join(UNINSTALLER);
    if me != uninstaller {
        std::fs::copy(&me, &uninstaller).context("could not write uninstall.exe")?;
    }
    for old in OLD_FILES {
        let _ = std::fs::remove_file(dir.join(old));
    }

    create_shortcut(&shortcut_path()?, &gui, &dir)
        .context("could not add the Start menu shortcut")?;
    register(&dir, &gui, &uninstaller).context("could not add the Apps & features entry")?;

    if !quiet {
        // Success is shown by opening the app, as the normal user (never with
        // this process's administrator token).
        if fastfind_ntfs::open_path(&gui.to_string_lossy()).is_err() {
            note(
                quiet,
                &s(S::Installed).replace("{v}", VERSION),
                MB_ICONINFORMATION,
            );
        }
    }
    Ok(())
}

/// Creates (or replaces) a shortcut at `link` to `target`.
fn create_shortcut(link: &Path, target: &Path, workdir: &Path) -> Result<()> {
    // SAFETY: initializes COM for this thread; a repeated call is harmless.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // SAFETY: creates the shell's ShellLink object; the CLSID is valid.
    let sl: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }?;
    let target_w = HSTRING::from(target.as_os_str());
    let workdir_w = HSTRING::from(workdir.as_os_str());
    let desc = HSTRING::from("Find files by name");
    // SAFETY: each argument is a valid NUL-terminated wide string that lives
    // for the duration of its call.
    unsafe {
        sl.SetPath(&target_w)?;
        sl.SetWorkingDirectory(&workdir_w)?;
        sl.SetDescription(&desc)?;
    }
    let file: IPersistFile = sl.cast()?;
    let link_w = HSTRING::from(link.as_os_str());
    // SAFETY: `link_w` is a valid NUL-terminated wide string.
    unsafe { file.Save(&link_w, true) }?;
    Ok(())
}

/// An open registry key, closed on drop.
struct Key(HKEY);

impl Key {
    fn create(path: &str) -> Result<Self> {
        let path_w = HSTRING::from(path);
        let mut key = HKEY::default();
        // SAFETY: `path_w` is a valid wide string and `key` a live out
        // pointer; no class, security attributes or disposition are passed.
        unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                &path_w,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE | KEY_WOW64_64KEY,
                None,
                &mut key,
                None,
            )
        }
        .ok()
        .context("RegCreateKeyExW")?;
        Ok(Self(key))
    }

    fn set_str(&self, name: &str, value: &str) -> Result<()> {
        let data = wide(OsStr::new(value));
        let bytes: Vec<u8> = data.iter().flat_map(|u| u.to_le_bytes()).collect();
        self.set(name, REG_SZ, &bytes)
    }

    fn set_dword(&self, name: &str, value: u32) -> Result<()> {
        self.set(name, REG_DWORD, &value.to_le_bytes())
    }

    fn set(
        &self,
        name: &str,
        kind: windows::Win32::System::Registry::REG_VALUE_TYPE,
        bytes: &[u8],
    ) -> Result<()> {
        let name_w = HSTRING::from(name);
        // SAFETY: `self.0` is an open key; `name_w` and `bytes` live for the
        // duration of the call.
        unsafe { RegSetValueExW(self.0, &name_w, None, kind, Some(bytes)) }
            .ok()
            .with_context(|| format!("RegSetValueExW {name}"))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: the key was opened by `Key::create` and is closed once.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn register(dir: &Path, gui: &Path, uninstaller: &Path) -> Result<()> {
    let size_kb: u64 = [GUI, CLI, MCP, README, UNINSTALLER]
        .iter()
        .filter_map(|f| std::fs::metadata(dir.join(f)).ok())
        .map(|m| m.len())
        .sum::<u64>()
        / 1024;
    let key = Key::create(UNINSTALL_KEY)?;
    key.set_str("DisplayName", APP)?;
    key.set_str("DisplayVersion", VERSION)?;
    key.set_str("DisplayIcon", &gui.to_string_lossy())?;
    key.set_str("InstallLocation", &dir.to_string_lossy())?;
    key.set_str(
        "UninstallString",
        &format!("\"{}\" --uninstall", uninstaller.display()),
    )?;
    key.set_str(
        "QuietUninstallString",
        &format!("\"{}\" --uninstall --quiet", uninstaller.display()),
    )?;
    key.set_dword("EstimatedSize", u32::try_from(size_kb).unwrap_or(u32::MAX))?;
    key.set_dword("NoModify", 1)?;
    key.set_dword("NoRepair", 1)?;
    Ok(())
}

fn unregister() -> Result<()> {
    let path_w = HSTRING::from(UNINSTALL_KEY);
    // SAFETY: `path_w` is a valid wide string; HKLM is a predefined key.
    let r = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &path_w) };
    // ERROR_FILE_NOT_FOUND: already gone.
    if r.is_err() && r.0 != 2 {
        r.ok().context("RegDeleteTreeW")?;
    }
    Ok(())
}

/// Removes a folder tree if it exists. `remove_dir_all` deletes links inside
/// the tree without following them.
fn remove_tree(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not remove {}", path.display())),
    }
}

fn run_uninstall(quiet: bool) -> Result<()> {
    if !fastfind_ntfs::is_elevated() {
        bail!("administrator rights are needed to uninstall {APP}");
    }
    if !quiet && message(s(S::ConfirmRemove), MB_YESNO | MB_ICONQUESTION) != IDYES.0 {
        return Ok(());
    }
    let dir = install_dir()?;
    if is_link(&dir) {
        bail!(
            "{} is a link, not a folder. Nothing was removed.",
            dir.display()
        );
    }
    // The window app first: while it runs its file cannot be deleted, and
    // nothing else has been removed yet.
    match std::fs::remove_file(dir.join(GUI)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => bail!("{}", s(S::RunningNothingRemoved)),
    }
    for f in [CLI, MCP, README].iter().chain(OLD_FILES.iter()) {
        let _ = std::fs::remove_file(dir.join(f));
    }
    let link = shortcut_path()?;
    if link.exists() {
        std::fs::remove_file(&link).context("could not remove the Start menu shortcut")?;
    }
    unregister()?;
    remove_tree(&fastfind_ntfs::program_data()?.join(APP))?;
    remove_tree(&fastfind_ntfs::local_app_data()?.join(APP))?;

    // This program cannot delete itself while it runs: if it runs from the
    // install folder, a hidden command removes the folder once it has exited.
    let me = std::env::current_exe().ok();
    if me.as_deref().is_some_and(|m| m.starts_with(&dir)) {
        remove_dir_after_exit(&dir)?;
    } else {
        remove_tree(&dir)?;
    }
    note(quiet, s(S::Removed), MB_ICONINFORMATION);
    Ok(())
}

fn remove_dir_after_exit(dir: &Path) -> Result<()> {
    let shown = dir.to_string_lossy();
    if shown.contains('"') || shown.chars().any(char::is_control) {
        bail!("unexpected characters in {shown}");
    }
    let cmd = folder(&FOLDERID_System)?.join("cmd.exe");
    std::process::Command::new(cmd)
        .raw_arg(format!(
            "/d /c ping -n 3 127.0.0.1 >nul & rd /s /q \"{shown}\""
        ))
        .creation_flags(NO_WINDOW)
        .current_dir(folder(&FOLDERID_System)?)
        .spawn()
        .context("could not schedule removal of the program folder")?;
    Ok(())
}
