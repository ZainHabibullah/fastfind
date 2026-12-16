//! Embeds the programs to install, the icon, version details and a manifest
//! that asks for administrator rights (so the Windows prompt names this
//! program, not a script host).
//!
//! The programs come from the folder named by `FASTFIND_PAYLOAD_DIR`, compressed
//! here with deflate, (set by
//! `installer\build.ps1` after the release build). Without it the setup is
//! built empty and only says how to build it properly, so `cargo build
//! --workspace` and the checks still work.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[path = "../gui/src/icon_art.rs"]
mod icon_art;

/// (program, compressed file written to OUT_DIR).
const PAYLOAD: [(&str, &str); 3] = [
    ("fastfind-gui.exe", "gui_len.deflate"),
    ("fastfind.exe", "cli_len.deflate"),
    ("fastfind-mcp.exe", "mcp_len.deflate"),
];
const SIZES: [usize; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0"
        processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
</assembly>
"#;

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../gui/src/icon_art.rs");
    println!("cargo:rerun-if-env-changed=FASTFIND_PAYLOAD_DIR");
    println!("cargo:rustc-check-cfg=cfg(payload)");
    let out_dir = std::env::var_os("OUT_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "OUT_DIR is not set"))?;
    if let Some(dir) = std::env::var_os("FASTFIND_PAYLOAD_DIR") {
        let dir = PathBuf::from(dir);
        let mut sizes = String::new();
        for (name, out) in PAYLOAD {
            let file = dir.join(name);
            println!("cargo:rerun-if-changed={}", file.display());
            let data = std::fs::read(&file).map_err(|e| {
                io::Error::new(e.kind(), format!("FASTFIND_PAYLOAD_DIR: {name}: {e}"))
            })?;
            let packed = miniz_oxide::deflate::compress_to_vec(&data, 10);
            std::fs::write(out_dir.join(out), &packed)?;
            sizes.push_str(&format!(
                "pub const {}: usize = {};\n",
                out.trim_end_matches(".deflate").to_uppercase(),
                data.len()
            ));
        }
        std::fs::write(out_dir.join("payload_sizes.rs"), sizes)?;
        println!("cargo:rustc-cfg=payload");
    }
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        return Ok(());
    }
    let ico = out_dir.join("fastfind-setup.ico");
    write_ico(&ico)?;
    let mut res = winresource::WindowsResource::new();
    res.set_icon(&ico.to_string_lossy());
    res.set("ProductName", "fastfind");
    res.set("FileDescription", "fastfind Setup");
    res.set("OriginalFilename", "fastfind-setup.exe");
    res.set_manifest(MANIFEST);
    res.compile()
}

/// Writes an .ico file holding one 32-bit image per entry of [`SIZES`]
/// (the same layout as the window app's build script).
fn write_ico(path: &Path) -> io::Result<()> {
    let images: Vec<Vec<u8>> = SIZES.iter().map(|&n| dib(n)).collect();
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0]);
    out.extend_from_slice(&(SIZES.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * SIZES.len();
    for (&n, image) in SIZES.iter().zip(&images) {
        let side = if n >= 256 { 0 } else { n as u8 };
        out.extend_from_slice(&[side, side, 0, 0]);
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&(image.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += image.len();
    }
    for image in &images {
        out.extend_from_slice(image);
    }
    std::fs::File::create(path)?.write_all(&out)
}

fn dib(n: usize) -> Vec<u8> {
    let rgba = icon_art::rgba(n);
    let mask_row = n.div_ceil(32) * 4;
    let mut out = Vec::with_capacity(40 + n * n * 4 + mask_row * n);
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(n as i32).to_le_bytes());
    out.extend_from_slice(&(2 * n as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]);
    for row in rgba.chunks_exact(n * 4).rev() {
        for px in row.as_chunks::<4>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    out.resize(out.len() + mask_row * n, 0);
    out
}
