//! Shell icons for the GUI: the small icon Explorer shows for a file type,
//! for folders, or for one file (programs and shortcuts carry their own).
//!
//! Icons by type use `SHGFI_USEFILEATTRIBUTES`, so the shell answers from the
//! registry without touching the disk. Icons of one file read that file, in
//! the read-only way Explorer does. Call [`init_icon_thread`] once on the
//! thread that fetches icons (the shell needs COM there), and fetch from one
//! thread only: concurrent calls from two threads sometimes got no icon for a
//! file path (seen in the tests, which therefore take turns).

use windows::core::HSTRING;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
use windows::Win32::UI::Shell::{
    SHGetFileInfoW, SHGetImageList, SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON, SHGFI_SMALLICON,
    SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHIL_EXTRALARGE, SHIL_JUMBO,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};

use crate::error::NtfsError;

/// Largest icon side accepted (small icons are 16–32 px).
const MAX_SIDE: i32 = 256;

/// Which icon to fetch.
#[derive(Clone, Copy, Debug)]
pub enum IconSource<'a> {
    /// The icon of a file type, by extension including the dot (`.pdf`).
    /// An empty string means "a file with no extension".
    Extension(&'a str),
    /// The generic folder icon.
    Folder,
    /// The icon of one file (absolute path), e.g. a program or shortcut.
    File(&'a str),
}

/// A decoded icon: straight (not premultiplied) RGBA, row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IconImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Initialises COM (single-threaded apartment) on the calling thread, as
/// the shell requires. Harmless if already initialised.
pub fn init_icon_thread() {
    // SAFETY: no reserved pointer; a repeated call on the same thread only
    // returns S_FALSE or RPC_E_CHANGED_MODE, both of which are fine here.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
}

/// Owns an HICON and destroys it once.
struct Icon(HICON);
impl Drop for Icon {
    fn drop(&mut self) {
        // SAFETY: the icon came from SHGetFileInfoW with SHGFI_ICON or from
        // IImageList::GetIcon, which the caller must destroy; it is destroyed exactly once, here.
        let _ = unsafe { DestroyIcon(self.0) };
    }
}

/// Owns a GDI bitmap and deletes it once.
struct Bitmap(HBITMAP);
impl Drop for Bitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: the bitmap came from GetIconInfo, whose caller owns
            // it; it is deleted exactly once, here.
            let _ = unsafe { DeleteObject(HGDIOBJ(self.0 .0)) };
        }
    }
}

/// Owns a memory DC and deletes it once.
struct MemDc(HDC);
impl Drop for MemDc {
    fn drop(&mut self) {
        // SAFETY: created by CreateCompatibleDC; deleted exactly once.
        let _ = unsafe { DeleteDC(self.0) };
    }
}

/// The small (16 px at 100% scale) shell icon for `src`.
pub fn shell_icon(src: IconSource<'_>) -> Result<IconImage, NtfsError> {
    icon_of(src, SHGFI_SMALLICON)
}

/// The large (32 px at 100% scale) shell icon for `src`.
pub fn shell_icon_large(src: IconSource<'_>) -> Result<IconImage, NtfsError> {
    // SHGFI_LARGEICON is the zero flag.
    icon_of(src, SHGFI_FLAGS(0))
}

/// The 48 px shell icon for `src` (Explorer's "Medium icons").
pub fn shell_icon_48(src: IconSource<'_>) -> Result<IconImage, NtfsError> {
    list_icon(src, SHIL_EXTRALARGE)
}

/// The 256 px shell icon for `src` (Explorer's "Extra large icons"). An icon
/// that has no picture that large comes back as its 48 px picture in the
/// top-left corner of an otherwise transparent 256 px image.
pub fn shell_icon_256(src: IconSource<'_>) -> Result<IconImage, NtfsError> {
    list_icon(src, SHIL_JUMBO)
}

/// The icon of `src` from one of the shell's larger image lists.
fn list_icon(src: IconSource<'_>, list: u32) -> Result<IconImage, NtfsError> {
    let index = file_info(src, SHGFI_SYSICONINDEX)?.iIcon;
    // SAFETY: `list` is one of the SHIL_* constants; the interface pointer
    // is returned as an owned, reference-counted IImageList.
    let images: IImageList =
        unsafe { SHGetImageList(list as i32) }.map_err(|source| NtfsError::Win32 {
            op: "SHGetImageList",
            source,
        })?;
    // SAFETY: `images` is a live image list; an index it does not hold makes
    // the call fail, it is not dereferenced here.
    let icon =
        unsafe { images.GetIcon(index, ILD_TRANSPARENT.0) }.map_err(|source| NtfsError::Win32 {
            op: "IImageList::GetIcon",
            source,
        })?;
    if icon.is_invalid() {
        return Err(NtfsError::Protocol("the shell returned no icon".into()));
    }
    icon_to_rgba(&Icon(icon))
}

fn icon_of(src: IconSource<'_>, size: SHGFI_FLAGS) -> Result<IconImage, NtfsError> {
    let info = file_info(src, SHGFI_ICON | size)?;
    if info.hIcon.is_invalid() {
        return Err(NtfsError::Protocol("the shell returned no icon".into()));
    }
    icon_to_rgba(&Icon(info.hIcon))
}

/// Asks the shell about `src`; `what` says which fields to fill.
fn file_info(src: IconSource<'_>, what: SHGFI_FLAGS) -> Result<SHFILEINFOW, NtfsError> {
    let (path, attrs, flags): (String, FILE_FLAGS_AND_ATTRIBUTES, SHGFI_FLAGS) = match src {
        IconSource::Extension(ext) => (
            if ext.is_empty() {
                "file".into()
            } else {
                ext.to_string()
            },
            FILE_ATTRIBUTE_NORMAL,
            what | SHGFI_USEFILEATTRIBUTES,
        ),
        IconSource::Folder => (
            "folder".into(),
            FILE_ATTRIBUTE_DIRECTORY,
            what | SHGFI_USEFILEATTRIBUTES,
        ),
        IconSource::File(p) => (p.to_string(), FILE_FLAGS_AND_ATTRIBUTES(0), what),
    };
    let wide = HSTRING::from(path);
    let mut info = SHFILEINFOW::default();
    // SAFETY: `wide` is NUL-terminated and outlives the call; `info` is a
    // live SHFILEINFOW whose exact size is passed.
    let ok = unsafe {
        SHGetFileInfoW(
            &wide,
            attrs,
            Some(&mut info),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if ok == 0 {
        return Err(NtfsError::Protocol("the shell returned no icon".into()));
    }
    Ok(info)
}

fn bitmap_size(bmp: &Bitmap) -> Option<(i32, i32)> {
    let mut b = BITMAP::default();
    // SAFETY: `bmp` is a valid bitmap handle; `b` is a live BITMAP whose
    // size is passed.
    let n = unsafe {
        GetObjectW(
            HGDIOBJ(bmp.0 .0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut b as *mut BITMAP).cast()),
        )
    };
    (n != 0).then_some((b.bmWidth, b.bmHeight))
}

/// Reads `bmp` as 32-bit top-down BGRA.
fn read_bgra(dc: &MemDc, bmp: &Bitmap, w: i32, h: i32) -> Option<Vec<u8>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u8; (w * h * 4) as usize];
    // SAFETY: `dc` is a valid memory DC and `bmp` a valid bitmap not
    // selected into any DC; `buf` holds exactly w*h 32-bit pixels, matching
    // the header (32 bpp, `h` top-down rows of `w`).
    let lines = unsafe {
        GetDIBits(
            dc.0,
            bmp.0,
            0,
            h as u32,
            Some(buf.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    (lines == h).then_some(buf)
}

fn icon_to_rgba(icon: &Icon) -> Result<IconImage, NtfsError> {
    let mut ii = ICONINFO::default();
    // SAFETY: `icon` holds a valid HICON; `ii` is a live ICONINFO.
    unsafe { GetIconInfo(icon.0, &mut ii) }.map_err(|source| NtfsError::Win32 {
        op: "GetIconInfo",
        source,
    })?;
    let color = Bitmap(ii.hbmColor);
    let mask = Bitmap(ii.hbmMask);
    if color.0.is_invalid() {
        return Err(NtfsError::Protocol("monochrome icon".into()));
    }
    let (w, h) = bitmap_size(&color).ok_or_else(|| NtfsError::Protocol("icon size".into()))?;
    if w <= 0 || h <= 0 || w > MAX_SIDE || h > MAX_SIDE {
        return Err(NtfsError::Protocol(format!("unexpected icon size {w}x{h}")));
    }
    // SAFETY: a memory DC compatible with the screen; no input handle.
    let dc = MemDc(unsafe { CreateCompatibleDC(None) });
    if dc.0.is_invalid() {
        return Err(NtfsError::Protocol("CreateCompatibleDC failed".into()));
    }
    let mut px = read_bgra(&dc, &color, w, h)
        .ok_or_else(|| NtfsError::Protocol("GetDIBits (colour) failed".into()))?;
    // Older icons have no alpha channel: take transparency from the mask
    // (black = opaque).
    let has_alpha = px.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
    if !has_alpha {
        let m = if mask.0.is_invalid() {
            None
        } else {
            read_bgra(&dc, &mask, w, h)
        };
        for (i, p) in px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let opaque = m.as_ref().is_none_or(|m| m[i * 4] == 0);
            p[3] = if opaque { 255 } else { 0 };
        }
    }
    for p in px.as_chunks_mut::<4>().0 {
        p.swap(0, 2); // BGRA -> RGBA
    }
    Ok(IconImage {
        width: w as usize,
        height: h as usize,
        rgba: px,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// The shell is called from one thread at a time (see the module docs).
    static SHELL: Mutex<()> = Mutex::new(());

    #[test]
    fn type_and_folder_icons_decode() -> Result<(), NtfsError> {
        let _turn = SHELL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        init_icon_thread();
        for src in [
            IconSource::Extension(".txt"),
            IconSource::Extension(".exe"),
            IconSource::Extension(""),
            IconSource::Folder,
        ] {
            let img = shell_icon(src)?;
            assert!(img.width >= 16 && img.height >= 16, "{src:?}: {img:?}");
            assert_eq!(img.rgba.len(), img.width * img.height * 4);
            assert!(
                img.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0),
                "{src:?} is blank"
            );
        }
        Ok(())
    }

    #[test]
    fn file_icon_of_a_program() -> Result<(), NtfsError> {
        let _turn = SHELL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        init_icon_thread();
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        let img = shell_icon(IconSource::File(&format!(r"{windir}\notepad.exe")))?;
        assert!(img.width >= 16);
        for src in [IconSource::Folder, IconSource::Extension(".txt")] {
            let medium = shell_icon_48(src)?;
            assert!(medium.width >= 48, "{src:?}: {}", medium.width);
            let jumbo = shell_icon_256(src)?;
            assert_eq!((jumbo.width, jumbo.height), (256, 256), "{src:?}");
            assert!(jumbo.rgba.as_chunks::<4>().0.iter().any(|p| p[3] > 0));
        }
        Ok(())
    }
}
