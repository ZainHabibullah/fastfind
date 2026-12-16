//! Windows shell icons for result rows, loaded in the background.
//!
//! Most files share their type's icon, cached once per extension. Programs,
//! shortcuts and icon files carry their own icon, so those are cached per
//! path. A row shows the drawn fallback glyph until its icon has arrived;
//! the UI thread only looks up textures and uploads decoded icons.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, TextureOptions};
use fastfind_ntfs::{IconImage, IconSource};

/// Extensions whose files have their own icon.
const PER_FILE: &[&str] = &[".exe", ".lnk", ".ico", ".url", ".appref-ms", ".cpl", ".scr"];
/// Per-path icons are forgotten past this many (they are cheap to reload).
const MAX_PER_FILE: usize = 4000;
/// Icon textures uploaded per frame at most.
const UPLOADS_PER_FRAME: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Folder,
    Ext(String),
    File(String),
    /// The large icon of one path (file or folder), for the details pane.
    Large(String, bool),
}

enum Slot {
    Pending,
    Ready(TextureHandle),
    Failed,
}

pub struct IconCache {
    folder: Option<Slot>,
    by_ext: HashMap<String, Slot>,
    by_file: HashMap<String, Slot>,
    by_large: HashMap<String, Slot>,
    /// Whether files may be asked for their own icon (not when elevated).
    per_file: bool,
    tx: Sender<Key>,
    rx: Receiver<(Key, Option<IconImage>)>,
    ext_buf: String,
}

impl IconCache {
    pub fn start(ctx: egui::Context) -> Self {
        // Reading an icon out of a file runs shell icon handlers on that
        // file (and a shortcut's icon can point at a network path). An
        // elevated window therefore shows type icons only.
        let per_file = !fastfind_ntfs::is_elevated();
        let (req_tx, req_rx) = mpsc::channel::<Key>();
        let (res_tx, res_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("fastfind-icons".into())
            .spawn(move || {
                fastfind_ntfs::init_icon_thread();
                while let Ok(first) = req_rx.recv() {
                    for key in std::iter::once(first).chain(req_rx.try_iter()) {
                        let img = match &key {
                            Key::Folder => fastfind_ntfs::shell_icon(IconSource::Folder),
                            Key::Ext(e) => fastfind_ntfs::shell_icon(IconSource::Extension(e)),
                            Key::File(p) => fastfind_ntfs::shell_icon(IconSource::File(p)),
                            Key::Large(_, true) => {
                                fastfind_ntfs::shell_icon_large(IconSource::Folder)
                            }
                            Key::Large(p, false) if per_file => {
                                fastfind_ntfs::shell_icon_large(IconSource::File(p))
                            }
                            Key::Large(p, false) => {
                                let name = p.rsplit('\\').next().unwrap_or("");
                                let ext = name
                                    .rfind('.')
                                    .filter(|&d| d > 0)
                                    .map_or("", |d| &name[d..]);
                                fastfind_ntfs::shell_icon_large(IconSource::Extension(ext))
                            }
                        }
                        .ok();
                        if res_tx.send((key, img)).is_err() {
                            return;
                        }
                    }
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the icon thread; rows keep the drawn icons");
        }
        Self {
            folder: None,
            by_ext: HashMap::new(),
            by_file: HashMap::new(),
            by_large: HashMap::new(),
            per_file,
            tx: req_tx,
            rx: res_rx,
            ext_buf: String::new(),
        }
    }

    /// Uploads icons that arrived since the last frame, at most
    /// [`UPLOADS_PER_FRAME`] of them so a burst of new types (the empty query)
    /// is spread over a few frames; the rest wait for the next one.
    pub fn receive(&mut self, ctx: &egui::Context) {
        let mut n = 0;
        while n < UPLOADS_PER_FRAME {
            let Ok((key, img)) = self.rx.try_recv() else {
                return;
            };
            n += 1;
            let slot = match img {
                Some(i) => {
                    let image = ColorImage::from_rgba_unmultiplied([i.width, i.height], &i.rgba);
                    let name = format!("icon:{key:?}");
                    Slot::Ready(ctx.load_texture(name, image, TextureOptions::LINEAR))
                }
                None => Slot::Failed,
            };
            match key {
                Key::Folder => self.folder = Some(slot),
                Key::Ext(e) => {
                    self.by_ext.insert(e, slot);
                }
                Key::Large(p, _) => {
                    if self.by_large.len() >= 64 {
                        self.by_large.clear();
                    }
                    self.by_large.insert(p, slot);
                }
                Key::File(p) => {
                    if self.by_file.len() >= MAX_PER_FILE {
                        self.by_file.clear();
                    }
                    self.by_file.insert(p, slot);
                }
            }
        }
        // More may be waiting: come back next frame.
        ctx.request_repaint();
    }

    /// The large icon of `path` for the details pane, or `None` while it
    /// loads.
    pub fn get_large(&mut self, is_dir: bool, path: &str) -> Option<TextureId> {
        match self.by_large.get(path) {
            Some(Slot::Ready(t)) => Some(t.id()),
            Some(_) => None,
            None => {
                if self.tx.send(Key::Large(path.to_string(), is_dir)).is_ok() {
                    self.by_large.insert(path.to_string(), Slot::Pending);
                }
                None
            }
        }
    }

    /// The icon texture for a row, or `None` while it loads (or if the
    /// shell has none). `path` is the full path, `name` the file name.
    pub fn get(&mut self, is_dir: bool, name: &str, path: &str) -> Option<TextureId> {
        if is_dir {
            return match &self.folder {
                Some(Slot::Ready(t)) => Some(t.id()),
                Some(_) => None,
                None => {
                    if self.tx.send(Key::Folder).is_ok() {
                        self.folder = Some(Slot::Pending);
                    }
                    None
                }
            };
        }
        // Lower-case extension with its dot, built in a reused buffer.
        self.ext_buf.clear();
        if let Some(dot) = name.rfind('.').filter(|&d| d > 0) {
            self.ext_buf
                .extend(name[dot..].chars().flat_map(char::to_lowercase));
        }
        if self.per_file && PER_FILE.contains(&self.ext_buf.as_str()) {
            match self.by_file.get(path) {
                Some(Slot::Ready(t)) => return Some(t.id()),
                Some(Slot::Pending) => return None,
                // No icon of its own (e.g. access denied): use the type's.
                Some(Slot::Failed) => {}
                None => {
                    if self.tx.send(Key::File(path.to_string())).is_ok() {
                        self.by_file.insert(path.to_string(), Slot::Pending);
                    }
                    return None;
                }
            }
        }
        match self.by_ext.get(self.ext_buf.as_str()) {
            Some(Slot::Ready(t)) => Some(t.id()),
            Some(_) => None,
            None => {
                let ext = self.ext_buf.clone();
                if self.tx.send(Key::Ext(ext.clone())).is_ok() {
                    self.by_ext.insert(ext, Slot::Pending);
                }
                None
            }
        }
    }
}
