//! Embeds the application icon and version details in `fastfind-gui.exe`, so Explorer, the Start menu,
//! the taskbar and "Apps & features" show them. The icon comes from the same code as the window icon.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[path = "src/icon_art.rs"]
mod icon_art;

/// Sizes Windows asks for at 100% to 250% scaling, plus the large Explorer view.
const SIZES: [usize; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/icon_art.rs");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return Ok(());
    }
    let out_dir = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "OUT_DIR is not set"))?;
    let ico = out_dir.join("fastfind.ico");
    write_ico(&ico)?;

    let mut res = winresource::WindowsResource::new();
    res.set_icon(&ico.to_string_lossy());
    res.set("ProductName", "fastfind");
    res.set("FileDescription", "fastfind");
    res.compile()
}

/// Writes an .ico file holding one 32-bit image per entry of [`SIZES`].
fn write_ico(path: &Path) -> io::Result<()> {
    let images: Vec<Vec<u8>> = SIZES.iter().map(|&n| dib(n)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(SIZES.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * SIZES.len();
    for (&n, image) in SIZES.iter().zip(&images) {
        // A width or height of 256 is stored as 0.
        let side = if n >= 256 { 0 } else { n as u8 };
        out.extend_from_slice(&[side, side, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(image.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += image.len();
    }
    for image in &images {
        out.extend_from_slice(image);
    }
    std::fs::File::create(path)?.write_all(&out)
}

/// One icon image: a BITMAPINFOHEADER, BGRA rows bottom-up, then an all-zero 1-bit mask (the alpha
/// channel carries the transparency).
fn dib(n: usize) -> Vec<u8> {
    let rgba = icon_art::rgba(n);
    let mask_row = n.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + n * n * 4 + mask_row * n);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(n as i32).to_le_bytes());
    out.extend_from_slice(&(2 * n as i32).to_le_bytes()); // colour rows + mask rows
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]); // no compression; the remaining fields may be zero
    for row in rgba.chunks_exact(n * 4).rev() {
        for px in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    out.resize(out.len() + mask_row * n, 0);
    out
}
