//! Page Composer workspace.
//!
//! Imports image files, image folders, PDFs and CBRs into one session, lets the
//! user reorder pages with the mouse or keyboard, and exports the exact order to
//! a `.cbz` archive.

use crate::app::{
    format_bytes, image_mode_controls, ACCENT, BG, CARD, CARD_ACTIVE, MUTED, ORANGE, PANEL,
};
use comic_crate::comic_archive;
use comic_crate::convert::{self, ImagePageInput};
use comic_crate::model::{
    comic_title, is_cbr_path, is_image_import_path, is_pdf_path, output_path_for, ConvertOptions,
    ImageOutputMode,
};
use comic_crate::pdf_image;
use eframe::egui::{
    self, Align2, Button, Color32, ColorImage, Context, CornerRadius, FontId, Frame, Label, Margin,
    ProgressBar, RichText, ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions,
    Ui, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Cursor, Read};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

const THUMB_WIDTH: u32 = 148;
const THUMB_HEIGHT: u32 = 176;
const GRID_CARD_WIDTH: f32 = 166.0;
const GRID_CARD_HEIGHT: f32 = 230.0;
const GRID_GAP: f32 = 10.0;
const MAX_THUMBNAIL_CACHE: usize = 240;
const MAX_PENDING_THUMBS: usize = 24;
const MAX_THUMB_SOURCE_PIXELS: u64 = 100_000_000;

#[derive(Default)]
pub struct ComposerAction {
    pub open_reader: Option<PathBuf>,
    pub reveal: Option<PathBuf>,
}

struct ComposerPage {
    id: u64,
    path: PathBuf,
    /// Display filename / original archive entry name.
    name: String,
    /// Natural-sort key (relative path for folders, filename otherwise).
    sort_key: String,
    bytes: u64,
}

struct CachedThumb {
    texture: TextureHandle,
    last_used: u64,
}

struct ThumbRequest {
    id: u64,
    generation: u64,
    path: PathBuf,
}

struct ThumbResult {
    id: u64,
    generation: u64,
    result: Result<ColorImage, String>,
}

struct ThumbnailService {
    tx: Sender<ThumbRequest>,
    rx: Receiver<ThumbResult>,
}

impl ThumbnailService {
    fn new() -> Self {
        let (tx, request_rx) = mpsc::channel::<ThumbRequest>();
        let (result_tx, rx) = mpsc::channel::<ThumbResult>();
        let _ = thread::Builder::new()
            .name("comiccrate-thumbnails".to_owned())
            .spawn(move || {
                while let Ok(request) = request_rx.recv() {
                    let result = make_thumbnail(&request.path);
                    if result_tx
                        .send(ThumbResult {
                            id: request.id,
                            generation: request.generation,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });
        Self { tx, rx }
    }

    fn request(&self, id: u64, generation: u64, path: PathBuf) -> bool {
        self.tx
            .send(ThumbRequest {
                id,
                generation,
                path,
            })
            .is_ok()
    }

    fn try_recv(&self) -> Result<ThumbResult, mpsc::TryRecvError> {
        self.rx.try_recv()
    }
}

fn make_thumbnail(path: &Path) -> Result<ColorImage, String> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(extension.as_str(), "jp2" | "j2k") {
        let bytes = fs::read(path).map_err(|error| format!("Could not read image: {error}"))?;
        let page = pdf_image::decode_jp2_rgba(&bytes)?;
        return thumbnail_from_rgba(page.width, page.height, page.rgba);
    }

    let reader = image::ImageReader::open(path)
        .map_err(|error| format!("Could not open image: {error}"))?
        .with_guessed_format()
        .map_err(|error| format!("Could not read image format: {error}"))?;
    let (width, height) = reader
        .into_dimensions()
        .map_err(|error| format!("Could not read image dimensions: {error}"))?;
    if width == 0 || height == 0 {
        return Err("image has zero dimensions".to_owned());
    }
    if u64::from(width).saturating_mul(u64::from(height)) > MAX_THUMB_SOURCE_PIXELS {
        return Err(format!(
            "image is too large to preview ({width} x {height})"
        ));
    }

    let image = image::ImageReader::open(path)
        .map_err(|error| format!("Could not open image: {error}"))?
        .with_guessed_format()
        .map_err(|error| format!("Could not read image format: {error}"))?
        .decode()
        .map_err(|error| format!("Could not decode image: {error}"))?;
    let thumbnail = image.thumbnail(THUMB_WIDTH, THUMB_HEIGHT).to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied(
        [thumbnail.width() as usize, thumbnail.height() as usize],
        &thumbnail.into_raw(),
    ))
}

fn thumbnail_from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Result<ColorImage, String> {
    let buffer = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "invalid image buffer".to_owned())?;
    let thumbnail = image::imageops::thumbnail(&buffer, THUMB_WIDTH, THUMB_HEIGHT);
    let (width, height) = thumbnail.dimensions();
    Ok(ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        &thumbnail.into_raw(),
    ))
}

struct ImportedPage {
    path: PathBuf,
    name: String,
    sort_key: String,
    bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Pdf,
    Cbr,
    Image,
    Folder,
}

struct SourceInfo {
    path: PathBuf,
    kind: SourceKind,
}

struct ImportResult {
    generation: u64,
    pages: Vec<ImportedPage>,
    temp_dirs: Vec<PathBuf>,
    errors: Vec<String>,
    warnings: Vec<String>,
    default_output: Option<PathBuf>,
    title: Option<String>,
    cancelled: bool,
}

fn cancelled_import(
    generation: u64,
    errors: Vec<String>,
    warnings: Vec<String>,
    temp_dirs: &[PathBuf],
) -> ImportResult {
    cleanup_dirs(temp_dirs);
    ImportResult {
        generation,
        pages: Vec::new(),
        temp_dirs: Vec::new(),
        errors,
        warnings,
        default_output: None,
        title: None,
        cancelled: true,
    }
}

enum ExportMessage {
    Progress { done: usize, total: usize },
    Finished(Result<comic_crate::model::ConvertOutcome, String>),
}

pub struct Composer {
    pages: Vec<ComposerPage>,
    selected: Option<u64>,
    next_page_id: u64,
    generation: u64,
    frame: u64,
    thumbs: HashMap<u64, CachedThumb>,
    thumb_pending: HashSet<u64>,
    thumb_errors: HashMap<u64, String>,
    thumb_service: ThumbnailService,
    title: String,
    output_text: String,
    output_edited: bool,
    last_output: Option<PathBuf>,
    status: String,
    issues: Vec<String>,
    import_rx: Option<Receiver<ImportResult>>,
    import_cancel: Option<Arc<AtomicBool>>,
    import_label: String,
    export_rx: Option<Receiver<ExportMessage>>,
    export_cancel: Option<Arc<AtomicBool>>,
    export_progress: (usize, usize),
    export_label: String,
    temp_dirs: Vec<PathBuf>,
}

impl Composer {
    pub fn new() -> Self {
        Self {
            pages: Vec::new(),
            selected: None,
            next_page_id: 1,
            generation: 1,
            frame: 0,
            thumbs: HashMap::new(),
            thumb_pending: HashSet::new(),
            thumb_errors: HashMap::new(),
            thumb_service: ThumbnailService::new(),
            title: "Untitled comic".to_owned(),
            output_text: String::new(),
            output_edited: false,
            last_output: None,
            status: "Import images, a folder, PDF, or CBR to start a page session.".to_owned(),
            issues: Vec::new(),
            import_rx: None,
            import_cancel: None,
            import_label: String::new(),
            export_rx: None,
            export_cancel: None,
            export_progress: (0, 0),
            export_label: String::new(),
            temp_dirs: Vec::new(),
        }
    }

    pub fn is_busy(&self) -> bool {
        self.import_rx.is_some() || self.export_rx.is_some()
    }

    fn import_busy(&self) -> bool {
        self.import_rx.is_some()
    }

    fn export_busy(&self) -> bool {
        self.export_rx.is_some()
    }

    pub fn wants_repaint(&self) -> bool {
        self.is_busy() || !self.thumb_pending.is_empty()
    }

    pub fn import_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        if self.is_busy() {
            self.status = "Wait for the current import or export to finish.".to_owned();
            return;
        }

        let label = if paths.len() == 1 {
            paths[0]
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| paths[0].display().to_string())
        } else {
            format!("{} items", paths.len())
        };

        let generation = self.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<ImportResult>();
        let spawn = thread::Builder::new()
            .name("comiccrate-import".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    build_import(paths, generation, &cancel_thread)
                }))
                .unwrap_or_else(|_| ImportResult {
                    generation,
                    pages: Vec::new(),
                    temp_dirs: Vec::new(),
                    errors: vec!["Internal error while importing pages.".to_owned()],
                    warnings: Vec::new(),
                    default_output: None,
                    title: None,
                    cancelled: false,
                });
                let _ = tx.send(result);
            });
        if spawn.is_err() {
            self.status = "Could not start the import worker.".to_owned();
            return;
        }

        self.import_rx = Some(rx);
        self.import_cancel = Some(cancel);
        self.import_label = label.clone();
        self.status = format!("Importing {label}...");
        self.issues.clear();
    }

    fn cancel_import(&mut self) {
        if let Some(cancel) = &self.import_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.status = "Stopping import...".to_owned();
        }
    }

    fn poll_import(&mut self) {
        let received = self.import_rx.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(result) => Some(Some(result)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(None),
        });
        match received {
            Some(Some(result)) => self.finish_import(result),
            Some(None) => {
                self.import_rx = None;
                self.import_cancel = None;
                self.status = "Import worker stopped unexpectedly.".to_owned();
            }
            None => {}
        }
    }

    fn finish_import(&mut self, result: ImportResult) {
        self.import_rx = None;
        self.import_cancel = None;
        if result.generation != self.generation {
            cleanup_dirs(&result.temp_dirs);
            return;
        }
        if result.cancelled {
            cleanup_dirs(&result.temp_dirs);
            self.status = "Import cancelled.".to_owned();
            return;
        }

        let was_empty = self.pages.is_empty();
        let added = result.pages.len();
        for page in result.pages {
            let id = self.next_page_id;
            self.next_page_id += 1;
            self.pages.push(ComposerPage {
                id,
                path: page.path,
                name: page.name,
                sort_key: page.sort_key,
                bytes: page.bytes,
            });
        }
        self.temp_dirs.extend(result.temp_dirs);

        let mut issues = result.errors;
        issues.extend(
            result
                .warnings
                .into_iter()
                .map(|warning| format!("Note: {warning}")),
        );
        self.issues = issues;

        if added > 0 {
            self.last_output = None;
            if was_empty {
                if let Some(title) = result.title {
                    self.title = title;
                }
                if !self.output_edited || self.output_text.trim().is_empty() {
                    if let Some(output) = result.default_output {
                        self.output_text = output.display().to_string();
                    }
                }
                self.selected = self.pages.first().map(|page| page.id);
            } else if self.selected.is_none() {
                self.selected = self.pages.first().map(|page| page.id);
            }
            self.status = if self.issues.is_empty() {
                format!("Imported {added} page(s).")
            } else {
                format!("Imported {added} page(s); see messages below.")
            };
        } else {
            self.status = if self.issues.is_empty() {
                "No pages were imported.".to_owned()
            } else {
                "Import failed; see messages below.".to_owned()
            };
        }
    }

    fn clear_workspace(&mut self) {
        if self.is_busy() {
            return;
        }
        cleanup_dirs(&self.temp_dirs);
        self.temp_dirs.clear();
        self.generation = self.generation.wrapping_add(1);
        self.pages.clear();
        self.selected = None;
        self.thumbs.clear();
        self.thumb_pending.clear();
        self.thumb_errors.clear();
        self.title = "Untitled comic".to_owned();
        self.output_text.clear();
        self.output_edited = false;
        self.last_output = None;
        self.issues.clear();
        self.status = "Workspace cleared.".to_owned();
    }

    fn poll_thumbnails(&mut self, ctx: &Context) {
        loop {
            let next = self.thumb_service.try_recv();
            let result = match next {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.thumb_pending.clear();
                    break;
                }
            };
            if result.generation != self.generation {
                continue;
            }
            self.thumb_pending.remove(&result.id);
            if !self.pages.iter().any(|page| page.id == result.id) {
                continue;
            }
            match result.result {
                Ok(image) => {
                    let texture = ctx.load_texture(
                        format!("composer-thumb-{}-{}", result.id, self.generation),
                        image,
                        TextureOptions::LINEAR,
                    );
                    self.thumb_errors.remove(&result.id);
                    if self.thumbs.len() >= MAX_THUMBNAIL_CACHE {
                        if let Some(oldest) = self
                            .thumbs
                            .iter()
                            .min_by_key(|(_, cached)| cached.last_used)
                            .map(|(id, _)| *id)
                        {
                            self.thumbs.remove(&oldest);
                        }
                    }
                    self.thumbs.insert(
                        result.id,
                        CachedThumb {
                            texture,
                            last_used: self.frame,
                        },
                    );
                }
                Err(error) => {
                    self.thumb_errors.insert(result.id, error);
                }
            }
        }
    }

    fn request_thumbnails(&mut self, ids: &[u64]) {
        for &id in ids {
            if self.thumbs.contains_key(&id)
                || self.thumb_pending.contains(&id)
                || self.thumb_errors.contains_key(&id)
            {
                continue;
            }
            if self.thumb_pending.len() >= MAX_PENDING_THUMBS {
                break;
            }
            let Some(page) = self.pages.iter().find(|page| page.id == id) else {
                continue;
            };
            let path = page.path.clone();
            if self.thumb_service.request(id, self.generation, path) {
                self.thumb_pending.insert(id);
            } else {
                self.thumb_errors
                    .insert(id, "Thumbnail worker is unavailable.".to_owned());
            }
        }
    }

    fn move_selected_up(&mut self) {
        if let Some(id) = self.selected {
            if let Some(index) = self.pages.iter().position(|page| page.id == id) {
                if index > 0 {
                    self.pages.swap(index, index - 1);
                    self.last_output = None;
                }
            }
        }
    }

    fn move_selected_down(&mut self) {
        if let Some(id) = self.selected {
            if let Some(index) = self.pages.iter().position(|page| page.id == id) {
                if index + 1 < self.pages.len() {
                    self.pages.swap(index, index + 1);
                    self.last_output = None;
                }
            }
        }
    }

    fn move_selected_to(&mut self, target: usize) {
        let Some(id) = self.selected else {
            return;
        };
        let Some(index) = self.pages.iter().position(|page| page.id == id) else {
            return;
        };
        if index == target || target >= self.pages.len() {
            return;
        }
        let page = self.pages.remove(index);
        self.pages.insert(target.min(self.pages.len()), page);
        self.last_output = None;
    }

    fn remove_selected(&mut self) {
        let Some(id) = self.selected else {
            return;
        };
        let Some(index) = self.pages.iter().position(|page| page.id == id) else {
            return;
        };
        self.pages.remove(index);
        self.thumbs.remove(&id);
        self.thumb_pending.remove(&id);
        self.thumb_errors.remove(&id);
        self.last_output = None;
        if self.pages.is_empty() {
            self.selected = None;
            self.title = "Untitled comic".to_owned();
            self.output_text.clear();
            self.output_edited = false;
            cleanup_dirs(&self.temp_dirs);
            self.temp_dirs.clear();
        } else {
            let next = index.min(self.pages.len() - 1);
            self.selected = Some(self.pages[next].id);
        }
        self.status = "Removed page.".to_owned();
    }

    fn reorder_by_drop(&mut self, source_id: u64, target_id: u64) {
        let Some(from) = self.pages.iter().position(|page| page.id == source_id) else {
            return;
        };
        let Some(to) = self.pages.iter().position(|page| page.id == target_id) else {
            return;
        };
        if from == to {
            return;
        }
        let page = self.pages.remove(from);
        self.pages.insert(to.min(self.pages.len()), page);
        self.selected = Some(source_id);
        self.last_output = None;
        self.status = "Page moved.".to_owned();
    }

    fn reset_sort(&mut self) {
        self.pages.sort_by(|left, right| {
            comic_archive::natural_cmp(&left.sort_key, &right.sort_key)
                .then_with(|| left.name.cmp(&right.name))
        });
        self.last_output = None;
        self.status = "Re-sorted pages by original filename.".to_owned();
    }

    fn handle_shortcuts(&mut self, ctx: &Context) {
        if ctx.text_edit_focused() || self.is_busy() || self.selected.is_none() {
            return;
        }
        let (up, down, home, end, remove) = ctx.input_mut(|input| {
            (
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowUp),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::ArrowDown),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::Home),
                input.consume_key(egui::Modifiers::COMMAND, egui::Key::End),
                input.consume_key(egui::Modifiers::NONE, egui::Key::Delete),
            )
        });
        if up {
            self.move_selected_up();
        }
        if down {
            self.move_selected_down();
        }
        if home {
            self.move_selected_to(0);
        }
        if end {
            self.move_selected_to(self.pages.len().saturating_sub(1));
        }
        if remove {
            self.remove_selected();
        }
    }

    fn choose_output_file(&mut self) {
        let current = self.output_text.trim().to_owned();
        let mut dialog = rfd::FileDialog::new().add_filter("CBZ archive", &["cbz"]);
        if !current.is_empty() {
            let path = Path::new(&current);
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    dialog = dialog.set_directory(parent);
                }
            }
            if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                dialog = dialog.set_file_name(name);
            }
        } else {
            dialog = dialog.set_file_name(format!("{}.cbz", sanitize_filename(&self.title)));
        }
        if let Some(path) = dialog.save_file() {
            self.output_text = path.display().to_string();
            self.output_edited = true;
        }
    }

    fn start_export(&mut self, base_options: &ConvertOptions) {
        if self.is_busy() {
            return;
        }
        if self.pages.is_empty() {
            self.status = "Add some pages before exporting.".to_owned();
            return;
        }
        let text = self.output_text.trim().to_owned();
        if text.is_empty() {
            self.status = "Choose an output .cbz path first.".to_owned();
            return;
        }
        let mut output = PathBuf::from(text);
        match output.extension().and_then(|extension| extension.to_str()) {
            None => {
                output.set_extension("cbz");
                self.output_text = output.display().to_string();
            }
            Some(extension) if extension.eq_ignore_ascii_case("cbz") => {}
            Some(_) => {
                self.status = "Output filename must end with .cbz.".to_owned();
                return;
            }
        }

        let mut options = base_options.clone();
        options.delete_source = false;
        options.output_dir = None;
        options.output_override = Some(output.clone());
        let pages: Vec<ImagePageInput> = self
            .pages
            .iter()
            .map(|page| ImagePageInput {
                path: page.path.clone(),
                name: page.name.clone(),
            })
            .collect();
        let title = self.title.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel::<ExportMessage>();
        let progress_tx = tx.clone();
        let thread_output = output.clone();
        let spawn = thread::Builder::new()
            .name("comiccrate-export".to_owned())
            .spawn(move || {
                let progress = move |done: usize, total: usize| {
                    let _ = progress_tx.send(ExportMessage::Progress { done, total });
                };
                let result = catch_unwind(AssertUnwindSafe(|| {
                    convert::convert_image_pages(
                        &title,
                        &pages,
                        &thread_output,
                        &options,
                        &cancel_thread,
                        &progress,
                    )
                }))
                .unwrap_or_else(|_| Err("Internal error while exporting pages.".to_owned()));
                let _ = tx.send(ExportMessage::Finished(result));
            });
        if spawn.is_err() {
            self.status = "Could not start the export worker.".to_owned();
            return;
        }

        self.export_rx = Some(rx);
        self.export_cancel = Some(cancel);
        self.export_progress = (0, self.pages.len());
        self.export_label = output
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| output.display().to_string());
        self.status = format!("Exporting {} page(s)...", self.pages.len());
        self.issues.clear();
        self.last_output = None;
    }

    fn cancel_export(&mut self) {
        if let Some(cancel) = &self.export_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.status = "Stopping after the current page...".to_owned();
        }
    }

    fn poll_export(&mut self) {
        let mut messages = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.export_rx {
            loop {
                match rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for message in messages {
            match message {
                ExportMessage::Progress { done, total } => {
                    self.export_progress = (done, total);
                }
                ExportMessage::Finished(result) => self.finish_export(result),
            }
        }
        if disconnected && self.export_rx.is_some() {
            self.export_rx = None;
            self.export_cancel = None;
            self.status = "Export worker stopped unexpectedly.".to_owned();
        }
    }

    fn finish_export(&mut self, result: Result<comic_crate::model::ConvertOutcome, String>) {
        self.export_rx = None;
        self.export_cancel = None;
        match result {
            Ok(outcome) if outcome.skipped => {
                self.status =
                    "Export skipped: output already exists (enable Overwrite).".to_owned();
                self.export_progress = (0, 0);
            }
            Ok(outcome) => {
                self.last_output = Some(outcome.output.clone());
                self.export_progress = (outcome.extracted_pages, outcome.total_pages);
                self.issues = outcome.warnings;
                self.status = format!(
                    "Exported {} page(s) \u{2192} {}",
                    outcome.total_pages,
                    outcome.output.display()
                );
            }
            Err(error) => {
                self.export_progress = (0, 0);
                if error.to_lowercase().contains("cancelled") {
                    self.status = "Export cancelled.".to_owned();
                } else {
                    self.status = "Export failed; see messages below.".to_owned();
                    self.issues = vec![error];
                }
            }
        }
    }

    pub fn ui(&mut self, root: &mut Ui, options: &mut ConvertOptions) -> ComposerAction {
        let ctx = root.ctx().clone();
        self.frame = self.frame.wrapping_add(1);
        self.poll_import();
        self.poll_export();
        self.poll_thumbnails(&ctx);
        self.handle_shortcuts(&ctx);

        let mut action = ComposerAction::default();
        self.draw_options_panel(root, options);
        self.draw_bottom_panel(root, options, &mut action);

        let export_busy = self.export_busy();
        let import_busy = self.import_busy();
        let busy = export_busy || import_busy;

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(18, 14)),
            )
            .show(root, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Composer").size(17.0).strong());
                    if !self.pages.is_empty() {
                        ui.label(
                            RichText::new(format!("({} pages)", self.pages.len()))
                                .small()
                                .color(MUTED),
                        );
                    }
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if let Some(id) = self.selected {
                                if let Some(index) =
                                    self.pages.iter().position(|page| page.id == id)
                                {
                                    ui.label(
                                        RichText::new(format!(
                                            "Selected: page {} / {}",
                                            index + 1,
                                            self.pages.len()
                                        ))
                                        .small()
                                        .color(MUTED),
                                    );
                                }
                            }
                        },
                    );
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(!busy, Button::new("Add images / comics..."))
                        .on_hover_text("Add image files, PDFs, or CBRs to this session")
                        .clicked()
                    {
                        if let Some(files) = rfd::FileDialog::new()
                            .add_filter(
                                "Images and comics",
                                &["png", "jpg", "jpeg", "webp", "pdf", "cbr"],
                            )
                            .pick_files()
                        {
                            self.import_paths(files);
                        }
                    }
                    if ui
                        .add_enabled(!busy, Button::new("Add folder..."))
                        .on_hover_text("Add all supported images from a folder")
                        .clicked()
                    {
                        if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                            self.import_paths(vec![folder]);
                        }
                    }
                    ui.separator();
                    if ui
                        .add_enabled(!busy && self.pages.len() > 1, Button::new("Reset sort"))
                        .on_hover_text("Re-apply natural alphanumeric filename sorting")
                        .clicked()
                    {
                        self.reset_sort();
                    }
                    let has_selection = self.selected.is_some();
                    if ui
                        .add_enabled(!busy && has_selection, Button::new("Move Up"))
                        .on_hover_text("Ctrl+Up")
                        .clicked()
                    {
                        self.move_selected_up();
                    }
                    if ui
                        .add_enabled(!busy && has_selection, Button::new("Move Down"))
                        .on_hover_text("Ctrl+Down")
                        .clicked()
                    {
                        self.move_selected_down();
                    }
                    if ui
                        .add_enabled(!busy && has_selection, Button::new("Move to Top"))
                        .on_hover_text("Ctrl+Home")
                        .clicked()
                    {
                        self.move_selected_to(0);
                    }
                    if ui
                        .add_enabled(!busy && has_selection, Button::new("Move to Bottom"))
                        .on_hover_text("Ctrl+End")
                        .clicked()
                    {
                        self.move_selected_to(self.pages.len().saturating_sub(1));
                    }
                    if ui
                        .add_enabled(!busy && has_selection, Button::new("Remove page"))
                        .on_hover_text("Delete")
                        .clicked()
                    {
                        self.remove_selected();
                    }
                });

                if import_busy {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new(format!("Importing {}...", self.import_label))
                                .small()
                                .color(MUTED),
                        );
                        if ui.button("Cancel import").clicked() {
                            self.cancel_import();
                        }
                    });
                }

                if !self.issues.is_empty() {
                    ui.add_space(4.0);
                    egui::CollapsingHeader::new(format!("Messages ({})", self.issues.len()))
                        .id_salt("composer_issues")
                        .show(ui, |ui| {
                            for issue in &self.issues {
                                ui.add(
                                    Label::new(
                                        RichText::new(issue).small().color(ORANGE),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                }

                ui.add_space(6.0);

                if self.pages.is_empty() {
                    ui.add_space(70.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("Drop images, a PDF/CBR, or a folder of scans here")
                                .size(22.0)
                                .strong()
                                .color(Color32::from_rgb(210, 215, 226)),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "Pages are sorted naturally by filename; drag cards or use the buttons to reorder.",
                            )
                            .color(MUTED),
                        );
                        ui.add_space(18.0);
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    !busy,
                                    Button::new(RichText::new("Add images / comics...").strong())
                                        .min_size(Vec2::new(160.0, 34.0)),
                                )
                                .clicked()
                            {
                                if let Some(files) = rfd::FileDialog::new()
                                    .add_filter(
                                        "Images and comics",
                                        &["png", "jpg", "jpeg", "webp", "pdf", "cbr"],
                                    )
                                    .pick_files()
                                {
                                    self.import_paths(files);
                                }
                            }
                            if ui
                                .add_enabled(
                                    !busy,
                                    Button::new(RichText::new("Add folder...").strong())
                                        .min_size(Vec2::new(130.0, 34.0)),
                                )
                                .clicked()
                            {
                                if let Some(folder) = rfd::FileDialog::new().pick_folder() {
                                    self.import_paths(vec![folder]);
                                }
                            }
                        });
                    });
                    return;
                }

                let (select_id, drop_move, visible_ids) = {
                    let pages = &self.pages;
                    let thumbs = &self.thumbs;
                    let thumb_errors = &self.thumb_errors;
                    let selected = self.selected;
                    let mut select_id = None;
                    let mut drop_move = None;
                    let mut visible_ids = Vec::new();

                    let old_spacing = ui.spacing().item_spacing;
                    ui.spacing_mut().item_spacing = Vec2::new(GRID_GAP, GRID_GAP);
                    let available_width = ui.available_width();
                    let columns = (((available_width + GRID_GAP)
                        / (GRID_CARD_WIDTH + GRID_GAP))
                        .floor()
                        .max(1.0)) as usize;
                    let total_rows = pages.len().div_ceil(columns);

                    ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show_rows(
                            ui,
                            GRID_CARD_HEIGHT,
                            total_rows,
                            |ui, row_range| {
                                for row in row_range {
                                    ui.horizontal(|ui| {
                                        let start = row * columns;
                                        let end = ((row + 1) * columns).min(pages.len());
                                        for (offset, page) in pages[start..end].iter().enumerate() {
                                            let index = start + offset;
                                            visible_ids.push(page.id);
                                            let thumb = thumbs.get(&page.id);
                                            let error = thumb_errors
                                                .get(&page.id)
                                                .map(String::as_str);
                                            let (clicked, dropped) = draw_page_card(
                                                ui,
                                                index,
                                                page,
                                                selected == Some(page.id),
                                                thumb,
                                                error,
                                            );
                                            if clicked {
                                                select_id = Some(page.id);
                                            }
                                            if let Some(dragged) = dropped {
                                                if dragged != page.id {
                                                    drop_move = Some((dragged, page.id));
                                                }
                                            }
                                        }
                                    });
                                }
                            },
                        );
                    ui.spacing_mut().item_spacing = old_spacing;
                    (select_id, drop_move, visible_ids)
                };

                if let Some(id) = select_id {
                    self.selected = Some(id);
                }
                if let Some((from, to)) = drop_move {
                    self.reorder_by_drop(from, to);
                }
                let frame = self.frame;
                for id in &visible_ids {
                    if let Some(cached) = self.thumbs.get_mut(id) {
                        cached.last_used = frame;
                    }
                }
                self.request_thumbnails(&visible_ids);
            });

        action
    }

    fn draw_options_panel(&mut self, root: &mut Ui, options: &mut ConvertOptions) {
        let enabled = !self.is_busy();
        egui::Panel::right("composer_options")
            .resizable(false)
            .exact_size(310.0)
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(16, 14)),
            )
            .show(root, |ui| {
                ui.label(RichText::new("Export options").size(17.0).strong());
                ui.add_space(4.0);
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Output .cbz").strong());
                        let edit = ui.add_enabled(
                            enabled,
                            egui::TextEdit::singleline(&mut self.output_text)
                                .hint_text("Path to .cbz file")
                                .desired_width(ui.available_width()),
                        );
                        if edit.changed() {
                            self.output_edited = true;
                        }
                        edit.on_hover_text(
                            "Folder imports default to <parent>/<FolderName>.cbz. Loose images default to their common parent folder.",
                        );
                        if ui
                            .add_enabled(enabled, Button::new("Browse..."))
                            .clicked()
                        {
                            self.choose_output_file();
                        }
                        ui.label(
                            RichText::new(
                                "Source images are never deleted. Folder imports write beside the folder; loose images write in their common parent folder.",
                            )
                            .small()
                            .color(MUTED),
                        );

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.add_enabled_ui(enabled, |ui| {
                            ui.checkbox(&mut options.overwrite, "Overwrite existing .cbz");
                            ui.checkbox(&mut options.comic_info, "Include basic ComicInfo.xml");
                        });

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        image_mode_controls(ui, options, enabled, false);

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("{} page(s) in this session", self.pages.len()))
                                .small()
                                .color(MUTED),
                        );
                        if !self.pages.is_empty() {
                            ui.label(
                                RichText::new(format!("Title: {}", self.title))
                                    .small()
                                    .color(MUTED),
                            );
                        }
                    });
            });
    }

    fn draw_bottom_panel(
        &mut self,
        root: &mut Ui,
        options: &mut ConvertOptions,
        action: &mut ComposerAction,
    ) {
        egui::Panel::bottom("composer_actions")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(18, 12)),
            )
            .show(root, |ui| {
                if self.export_busy() {
                    let (done, total) = self.export_progress;
                    let fraction = if total == 0 {
                        0.0
                    } else {
                        (done as f32 / total as f32).clamp(0.0, 1.0)
                    };
                    ui.add(
                        ProgressBar::new(fraction)
                            .desired_width(ui.available_width())
                            .text(format!(
                                "{} \u{00b7} {} / {} pages",
                                self.export_label, done, total
                            ))
                            .animate(true),
                    );
                    ui.add_space(4.0);
                }

                ui.horizontal(|ui| {
                    let can_export = !self.is_busy() && !self.pages.is_empty();
                    let export_fill = if can_export {
                        ACCENT
                    } else {
                        Color32::from_rgb(40, 43, 52)
                    };
                    if ui
                        .add_enabled(
                            can_export,
                            Button::new(RichText::new("Export .cbz").strong())
                                .fill(export_fill)
                                .min_size(Vec2::new(120.0, 32.0)),
                        )
                        .clicked()
                    {
                        self.start_export(options);
                    }

                    if self.export_busy() {
                        if ui
                            .add(Button::new("Stop export").min_size(Vec2::new(100.0, 32.0)))
                            .clicked()
                        {
                            self.cancel_export();
                        }
                    } else if self.import_busy() {
                        if ui
                            .add(Button::new("Cancel import").min_size(Vec2::new(110.0, 32.0)))
                            .clicked()
                        {
                            self.cancel_import();
                        }
                    } else {
                        if ui
                            .add_enabled(
                                !self.pages.is_empty(),
                                Button::new("Clear workspace").min_size(Vec2::new(0.0, 32.0)),
                            )
                            .clicked()
                        {
                            self.clear_workspace();
                        }
                        if let Some(output) = &self.last_output {
                            if ui
                                .add(Button::new("Open in Reader").min_size(Vec2::new(0.0, 32.0)))
                                .on_hover_text("Open the exported .cbz in the built-in reader")
                                .clicked()
                            {
                                action.open_reader = Some(output.clone());
                            }
                            if ui
                                .add(Button::new("Show").min_size(Vec2::new(0.0, 32.0)))
                                .on_hover_text("Show the exported .cbz in its folder")
                                .clicked()
                            {
                                action.reveal = Some(output.clone());
                            }
                        }
                    }

                    if self.import_busy() {
                        ui.spinner();
                    }
                    if !self.status.is_empty() {
                        ui.add(
                            Label::new(RichText::new(self.status.clone()).small().color(MUTED))
                                .truncate(),
                        );
                    }
                });
            });
    }
}

impl Drop for Composer {
    fn drop(&mut self) {
        if let Some(cancel) = &self.import_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = &self.export_cancel {
            cancel.store(true, Ordering::Relaxed);
        }
        cleanup_dirs(&self.temp_dirs);
    }
}

fn draw_page_card(
    ui: &mut Ui,
    index: usize,
    page: &ComposerPage,
    selected: bool,
    thumb: Option<&CachedThumb>,
    thumb_error: Option<&str>,
) -> (bool, Option<u64>) {
    let fill = if selected { CARD_ACTIVE } else { CARD };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT)
    } else {
        Stroke::new(1.0, Color32::from_rgb(44, 47, 57))
    };
    let frame_response = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::same(7))
        .show(ui, |ui| {
            ui.set_width(GRID_CARD_WIDTH - 14.0);
            ui.set_min_height(GRID_CARD_HEIGHT - 14.0);
            ui.vertical(|ui| {
                let (thumb_rect, thumb_response) = ui.allocate_exact_size(
                    Vec2::new(THUMB_WIDTH as f32, THUMB_HEIGHT as f32),
                    Sense::hover(),
                );
                ui.painter().rect_filled(
                    thumb_rect,
                    CornerRadius::same(4),
                    Color32::from_rgb(11, 12, 16),
                );
                if let Some(cached) = thumb {
                    let size = cached.texture.size_vec2();
                    let scale = (thumb_rect.width() / size.x).min(thumb_rect.height() / size.y);
                    let draw_size = size * scale;
                    let draw_rect = egui::Rect::from_center_size(thumb_rect.center(), draw_size);
                    let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
                    ui.painter()
                        .image(cached.texture.id(), draw_rect, uv, Color32::WHITE);
                } else {
                    let message = if thumb_error.is_some() {
                        "Preview unavailable"
                    } else {
                        "Loading preview..."
                    };
                    ui.painter().text(
                        thumb_rect.center(),
                        Align2::CENTER_CENTER,
                        message,
                        FontId::proportional(12.0),
                        MUTED,
                    );
                    if let Some(error) = thumb_error {
                        let _ = thumb_response.clone().on_hover_text(error);
                    }
                }

                let badge_text = format!("{}", index + 1);
                let badge_rect = egui::Rect::from_min_size(
                    thumb_rect.min + egui::vec2(6.0, 6.0),
                    egui::vec2(28.0, 18.0),
                );
                ui.painter().rect_filled(
                    badge_rect,
                    CornerRadius::same(4),
                    Color32::from_rgba_unmultiplied(10, 11, 14, 225),
                );
                ui.painter().text(
                    badge_rect.center(),
                    Align2::CENTER_CENTER,
                    badge_text,
                    FontId::proportional(12.0),
                    Color32::from_rgb(238, 241, 248),
                );

                ui.add_space(4.0);
                let display_name = Path::new(&page.name)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| page.name.clone());
                ui.add(Label::new(RichText::new(display_name).small()).truncate())
                    .on_hover_text(format!("{}\n{}", page.name, format_bytes(page.bytes)));
            });
        });

    let rect = frame_response.response.rect;
    let interaction = ui.interact(
        rect,
        egui::Id::unique(("composer-page-card", page.id)),
        Sense::click_and_drag(),
    );
    interaction.dnd_set_drag_payload(page.id);
    if interaction.dnd_hover_payload::<u64>().is_some() {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(2.0, ACCENT),
            StrokeKind::Inside,
        );
    }
    let clicked = interaction.clicked();
    let dropped = interaction.dnd_release_payload::<u64>().map(|id| *id);
    (clicked, dropped)
}

fn build_import(paths: Vec<PathBuf>, generation: u64, cancel: &AtomicBool) -> ImportResult {
    let mut pages = Vec::new();
    let mut temp_dirs = Vec::new();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();
    let mut sources = Vec::new();

    for path in paths {
        if cancel.load(Ordering::Relaxed) {
            return cancelled_import(generation, errors, warnings, &temp_dirs);
        }

        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                errors.push(format!("Could not read {}: {error}", path.display()));
                continue;
            }
        };

        if metadata.is_dir() {
            let mut image_paths = Vec::new();
            collect_images(&path, &path, &mut image_paths, 0);
            if image_paths.is_empty() {
                errors.push(format!(
                    "No supported images found in folder {}.",
                    path.display()
                ));
                continue;
            }
            let mut added = 0usize;
            for image_path in image_paths {
                if cancel.load(Ordering::Relaxed) {
                    return cancelled_import(generation, errors, warnings, &temp_dirs);
                }
                match validate_import_image(&image_path) {
                    Ok(bytes) => {
                        let relative = relative_path_string(&path, &image_path);
                        pages.push(ImportedPage {
                            path: image_path,
                            name: relative.clone(),
                            sort_key: relative,
                            bytes,
                        });
                        added += 1;
                    }
                    Err(error) => errors.push(format!("{}: {error}", image_path.display())),
                }
            }
            if added > 0 {
                sources.push(SourceInfo {
                    path,
                    kind: SourceKind::Folder,
                });
            } else {
                errors.push(format!(
                    "No readable images found in folder {}.",
                    path.display()
                ));
            }
            continue;
        }

        if !metadata.is_file() {
            errors.push(format!("Unsupported item: {}", path.display()));
            continue;
        }

        if is_image_import_path(&path) {
            match validate_import_image(&path) {
                Ok(bytes) => {
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "image".to_owned());
                    pages.push(ImportedPage {
                        path: path.clone(),
                        name: name.clone(),
                        sort_key: name,
                        bytes,
                    });
                    sources.push(SourceInfo {
                        path,
                        kind: SourceKind::Image,
                    });
                }
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        } else if is_pdf_path(&path) {
            match stage_pdf(&path, cancel, &mut temp_dirs, &mut warnings) {
                Ok(mut staged) if !staged.is_empty() => {
                    pages.append(&mut staged);
                    sources.push(SourceInfo {
                        path,
                        kind: SourceKind::Pdf,
                    });
                }
                Ok(_) => errors.push(format!("{}: PDF contains no images.", path.display())),
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        } else if is_cbr_path(&path) {
            match stage_cbr(&path, cancel, &mut temp_dirs, &mut warnings) {
                Ok(mut staged) if !staged.is_empty() => {
                    pages.append(&mut staged);
                    sources.push(SourceInfo {
                        path,
                        kind: SourceKind::Cbr,
                    });
                }
                Ok(_) => errors.push(format!("{}: CBR contains no images.", path.display())),
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        } else {
            errors.push(format!("Unsupported file: {}", path.display()));
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return cancelled_import(generation, errors, warnings, &temp_dirs);
    }

    pages.sort_by(|left, right| {
        comic_archive::natural_cmp(&left.sort_key, &right.sort_key)
            .then_with(|| left.name.cmp(&right.name))
    });
    let (default_output, title) = default_output_for_sources(&sources);
    ImportResult {
        generation,
        pages,
        temp_dirs,
        errors,
        warnings,
        default_output,
        title,
        cancelled: false,
    }
}

fn validate_import_image(path: &Path) -> Result<u64, String> {
    pdf_image::validate_image_file(path)?;
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| format!("Could not read image metadata: {error}"))
}

fn collect_images(dir: &Path, root: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 12 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    children.sort();
    for child in children {
        let relative = child.strip_prefix(root).unwrap_or(&child);
        let relative_text = relative.to_string_lossy().replace('\\', "/");
        if comic_archive::is_junk_entry(&relative_text) {
            continue;
        }
        let Ok(metadata) = fs::metadata(&child) else {
            continue;
        };
        if metadata.is_dir() {
            collect_images(&child, root, out, depth + 1);
        } else if metadata.is_file() && is_image_import_path(&child) {
            out.push(child);
        }
    }
}

fn stage_pdf(
    path: &Path,
    cancel: &AtomicBool,
    temp_dirs: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) -> Result<Vec<ImportedPage>, String> {
    let temp_dir = create_temp_dir("pdf")?;
    let result = (|| -> Result<Vec<ImportedPage>, String> {
        let temp_cbz = temp_dir.join("staged.cbz");
        let options = ConvertOptions {
            overwrite: true,
            comic_info: false,
            image_mode: ImageOutputMode::Original,
            output_override: Some(temp_cbz.clone()),
            ..ConvertOptions::default()
        };
        let outcome = convert::convert_pdf(path, &options, cancel, &|_, _| {})?;
        warnings.extend(outcome.warnings);
        let bytes = comic_archive::read_archive_bytes(&outcome.output)?;
        let _ = fs::remove_file(&outcome.output);
        let mut archive = ZipArchive::new(Cursor::new(bytes.as_slice()))
            .map_err(|error| format!("Could not read staged PDF pages: {error}"))?;
        let mut pages = Vec::new();
        for index in 0..archive.len() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Import cancelled.".to_owned());
            }
            let mut entry = archive
                .by_index(index)
                .map_err(|error| format!("Could not read staged PDF page: {error}"))?;
            if entry.is_dir() {
                continue;
            }
            let name = entry
                .name()
                .map_err(|error| format!("Invalid staged PDF entry name: {error}"))?
                .into_owned();
            if !comic_archive::is_image_name(&name) {
                continue;
            }
            let extension = Path::new(&name)
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_lowercase())
                .filter(|extension| {
                    !extension.is_empty()
                        && extension
                            .chars()
                            .all(|character| character.is_ascii_alphanumeric())
                })
                .unwrap_or_else(|| "img".to_owned());
            let page_path = temp_dir.join(format!("page-{index:05}.{extension}"));
            let mut page_bytes = Vec::new();
            entry
                .by_ref()
                .take(comic_archive::MAX_IMAGE_BYTES + 1)
                .read_to_end(&mut page_bytes)
                .map_err(|error| format!("Could not extract staged PDF page {name}: {error}"))?;
            if page_bytes.len() as u64 > comic_archive::MAX_IMAGE_BYTES {
                return Err(format!("Staged PDF page {name} is too large."));
            }
            fs::write(&page_path, &page_bytes)
                .map_err(|error| format!("Could not write staged PDF page {name}: {error}"))?;
            pages.push(ImportedPage {
                path: page_path,
                name: name.clone(),
                sort_key: name,
                bytes: page_bytes.len() as u64,
            });
        }
        if pages.is_empty() {
            return Err("PDF contains no extractable images.".to_owned());
        }
        Ok(pages)
    })();
    match result {
        Ok(pages) => {
            temp_dirs.push(temp_dir);
            Ok(pages)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_dir);
            Err(error)
        }
    }
}

fn stage_cbr(
    path: &Path,
    cancel: &AtomicBool,
    temp_dirs: &mut Vec<PathBuf>,
    warnings: &mut Vec<String>,
) -> Result<Vec<ImportedPage>, String> {
    let extracted = comic_archive::read_cbr(path, cancel)?;
    warnings.extend(extracted.warnings);
    if extracted.images.is_empty() {
        return Err("CBR contains no supported images.".to_owned());
    }
    let temp_dir = create_temp_dir("cbr")?;
    let result = (|| -> Result<Vec<ImportedPage>, String> {
        let mut pages = Vec::new();
        for (index, image) in extracted.images.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Import cancelled.".to_owned());
            }
            let extension = Path::new(&image.name)
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_ascii_lowercase())
                .filter(|extension| {
                    !extension.is_empty()
                        && extension
                            .chars()
                            .all(|character| character.is_ascii_alphanumeric())
                })
                .unwrap_or_else(|| "img".to_owned());
            let page_path = temp_dir.join(format!("page-{index:05}.{extension}"));
            let byte_count = image.bytes.len() as u64;
            fs::write(&page_path, &image.bytes)
                .map_err(|error| format!("Could not stage {}: {error}", image.name))?;
            pages.push(ImportedPage {
                path: page_path,
                name: image.name.clone(),
                sort_key: image.name,
                bytes: byte_count,
            });
        }
        Ok(pages)
    })();
    match result {
        Ok(pages) => {
            temp_dirs.push(temp_dir);
            Ok(pages)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&temp_dir);
            Err(error)
        }
    }
}

fn create_temp_dir(tag: &str) -> Result<PathBuf, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let dir = std::env::temp_dir().join(format!(
            "comiccrate-{tag}-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!("Could not create a temporary folder: {error}"));
            }
        }
    }
    Err("Could not create a unique temporary folder.".to_owned())
}

fn cleanup_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = fs::remove_dir_all(dir);
    }
}

fn relative_path_string(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn default_output_for_sources(sources: &[SourceInfo]) -> (Option<PathBuf>, Option<String>) {
    if sources.is_empty() {
        return (None, None);
    }
    if sources.len() == 1 {
        let source = &sources[0];
        return match source.kind {
            SourceKind::Pdf | SourceKind::Cbr => (
                Some(output_path_for(&source.path, None)),
                Some(comic_title(&source.path)),
            ),
            SourceKind::Image => {
                let stem = source
                    .path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .filter(|stem| !stem.trim().is_empty())
                    .unwrap_or_else(|| "comic".to_owned());
                let parent = source
                    .path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                (Some(parent.join(format!("{stem}.cbz"))), Some(stem))
            }
            SourceKind::Folder => {
                let name = source
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| "comic".to_owned());
                let parent = source
                    .path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from("."));
                (Some(parent.join(format!("{name}.cbz"))), Some(name))
            }
        };
    }

    let directory = common_source_parent(sources)
        .or_else(|| {
            sources[0]
                .path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from("."));
    let name = directory
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "comic".to_owned());
    (Some(directory.join(format!("{name}.cbz"))), Some(name))
}

fn common_source_parent(sources: &[SourceInfo]) -> Option<PathBuf> {
    let mut parents = sources.iter().map(|source| {
        source
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    });
    let first = parents.next()?;
    let mut common: Vec<Component<'_>> = first.components().collect();
    for parent in parents {
        let components: Vec<Component<'_>> = parent.components().collect();
        let matching = common
            .iter()
            .zip(components.iter())
            .take_while(|(left, right)| left == right)
            .count();
        common.truncate(matching);
    }
    if common.is_empty() {
        None
    } else {
        Some(common.iter().collect())
    }
}

fn sanitize_filename(name: &str) -> String {
    let mut safe = String::new();
    for ch in name.chars() {
        if ch.is_alphanumeric() || matches!(ch, '-' | '_' | ' ') {
            safe.push(ch);
        } else {
            safe.push('_');
        }
    }
    let safe = safe.trim().to_string();
    if safe.is_empty() {
        "comic".to_owned()
    } else {
        safe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(path: &str, kind: SourceKind) -> SourceInfo {
        SourceInfo {
            path: PathBuf::from(path),
            kind,
        }
    }

    #[test]
    fn default_outputs_match_folder_and_loose_file_rules() {
        let (folder_output, folder_title) =
            default_output_for_sources(&[source("scans/Issue 1", SourceKind::Folder)]);
        assert_eq!(folder_output, Some(PathBuf::from("scans/Issue 1.cbz")));
        assert_eq!(folder_title.as_deref(), Some("Issue 1"));

        let (single_image_output, single_image_title) =
            default_output_for_sources(&[source("scans/001.png", SourceKind::Image)]);
        assert_eq!(single_image_output, Some(PathBuf::from("scans/001.cbz")));
        assert_eq!(single_image_title.as_deref(), Some("001"));

        let (pdf_output, pdf_title) =
            default_output_for_sources(&[source("comics/Comic.pdf", SourceKind::Pdf)]);
        assert_eq!(pdf_output, Some(PathBuf::from("comics/Comic.cbz")));
        assert_eq!(pdf_title.as_deref(), Some("Comic"));

        let (loose_output, loose_title) = default_output_for_sources(&[
            source("scans/001.png", SourceKind::Image),
            source("scans/002.png", SourceKind::Image),
        ]);
        assert_eq!(loose_output, Some(PathBuf::from("scans/scans.cbz")));
        assert_eq!(loose_title.as_deref(), Some("scans"));
    }

    #[test]
    fn reorder_helpers_keep_exact_order() {
        let mut composer = Composer::new();
        for (index, name) in ["page10.png", "page2.png", "page1.png"].iter().enumerate() {
            let id = index as u64 + 1;
            composer.pages.push(ComposerPage {
                id,
                path: PathBuf::from(name),
                name: (*name).to_owned(),
                sort_key: (*name).to_owned(),
                bytes: 1,
            });
        }
        composer.reset_sort();
        let names: Vec<&str> = composer
            .pages
            .iter()
            .map(|page| page.name.as_str())
            .collect();
        assert_eq!(names, vec!["page1.png", "page2.png", "page10.png"]);

        composer.selected = Some(1);
        composer.move_selected_up();
        let names: Vec<&str> = composer
            .pages
            .iter()
            .map(|page| page.name.as_str())
            .collect();
        assert_eq!(names, vec!["page1.png", "page10.png", "page2.png"]);

        composer.move_selected_to(0);
        let names: Vec<&str> = composer
            .pages
            .iter()
            .map(|page| page.name.as_str())
            .collect();
        assert_eq!(names, vec!["page10.png", "page1.png", "page2.png"]);

        composer.move_selected_to(2);
        let names: Vec<&str> = composer
            .pages
            .iter()
            .map(|page| page.name.as_str())
            .collect();
        assert_eq!(names, vec!["page1.png", "page2.png", "page10.png"]);

        composer.reorder_by_drop(1, 2);
        let names: Vec<&str> = composer
            .pages
            .iter()
            .map(|page| page.name.as_str())
            .collect();
        assert_eq!(names, vec!["page1.png", "page10.png", "page2.png"]);
    }

    #[test]
    fn folder_import_naturally_sorts_images_and_uses_parent_output() {
        let root = tempfile::tempdir().unwrap();
        let scans = root.path().join("Issue 1");
        fs::create_dir_all(&scans).unwrap();
        for name in ["10.png", "2.png", "00 Front.png"] {
            let image = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
            image.save(scans.join(name)).unwrap();
        }
        fs::create_dir_all(scans.join("__MACOSX")).unwrap();
        fs::write(scans.join("__MACOSX").join("._00 Front.png"), b"junk").unwrap();

        let result = build_import(vec![scans.clone()], 7, &AtomicBool::new(false));
        assert!(!result.cancelled);
        assert!(
            result.errors.is_empty(),
            "unexpected errors: {:?}",
            result.errors
        );
        let names: Vec<&str> = result.pages.iter().map(|page| page.name.as_str()).collect();
        assert_eq!(names, vec!["00 Front.png", "2.png", "10.png"]);
        assert_eq!(result.default_output, Some(root.path().join("Issue 1.cbz")));
        assert_eq!(result.title.as_deref(), Some("Issue 1"));
    }

    #[test]
    fn empty_folder_and_bad_images_are_reported() {
        let root = tempfile::tempdir().unwrap();
        let empty = root.path().join("Empty");
        fs::create_dir_all(&empty).unwrap();
        let empty_result = build_import(vec![empty], 1, &AtomicBool::new(false));
        assert!(empty_result.pages.is_empty());
        assert!(
            empty_result
                .errors
                .iter()
                .any(|error| error.contains("No supported images")),
            "unexpected errors: {:?}",
            empty_result.errors
        );

        let mixed = root.path().join("Mixed");
        fs::create_dir_all(&mixed).unwrap();
        image::RgbImage::from_pixel(2, 2, image::Rgb([1, 2, 3]))
            .save(mixed.join("good.png"))
            .unwrap();
        fs::write(mixed.join("bad.png"), b"not an image").unwrap();
        let mixed_result = build_import(vec![mixed], 1, &AtomicBool::new(false));
        assert_eq!(mixed_result.pages.len(), 1);
        assert!(
            mixed_result
                .errors
                .iter()
                .any(|error| error.contains("bad.png")),
            "unexpected errors: {:?}",
            mixed_result.errors
        );
    }
}
