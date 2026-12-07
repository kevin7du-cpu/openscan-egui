// SPDX-License-Identifier: MIT OR Apache-2.0
//! The window and its dialogs.
//!
//! Nothing here does slow work. Scanning, clean-up, OCR and saving are handed to a worker
//! thread (see `pipeline`), which reports back through a channel read once per frame.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use egui::{
    Align, Button, ComboBox, Context, Id, Layout, Modal, RichText, ScrollArea, TextureHandle, Ui,
};

use openscan_core::backend::{self, Device, FILE_IMPORT_BACKEND};
use openscan_core::cleanup::Page;
use openscan_core::ocr::{self, OcrEngine};
use openscan_core::pipeline::{self, ScanProgress, Target};
use openscan_core::settings::{
    ColorMode, Level, OutputMode, PaperSize, Preset, PresetStore, RESOLUTIONS, ScanSettings, Sides,
    Source, TransferMechanism,
};
use openscan_core::settings_memory::{self, SettingsMemory};

use crate::OpenScanEvent;
use scan_module::{CancellationToken, ScanProfile, session::ScanSession};

const HOLDING_BUTTON_SCALE: f32 = 0.77;

enum Event {
    Log(String),
    ScanProgress(ScanProgress),
    Saved(Vec<PathBuf>),
    Failed(String),
    Retained(Vec<Page>, ScanSession, usize, bool),
    Moved(ScanSession, usize, usize),
    PageEdited(ScanSession, usize, Option<Page>),
    Accepted(ScanSession),
    Initialized(
        Vec<Device>,
        Vec<String>,
        PresetStore,
        Option<Arc<dyn OcrEngine>>,
        Vec<String>,
    ),
}

enum PageEdit {
    Rotate { clockwise: bool },
    Remove,
}

fn edit_held_page(
    session: &mut ScanSession,
    index: usize,
    mut page: Page,
    edit: PageEdit,
) -> anyhow::Result<Option<Page>> {
    let record_index = visible_record_index(session, index)
        .ok_or_else(|| anyhow::anyhow!("Select a held page first"))?;
    match edit {
        PageEdit::Remove => {
            session.delete_page(record_index)?;
            Ok(None)
        }
        PageEdit::Rotate { clockwise } => {
            let (image, angle) = if clockwise {
                (page.image.rotate90(), 90)
            } else {
                (page.image.rotate270(), 270)
            };
            let path = PathBuf::from(format!("processed/edit-{}.png", uuid::Uuid::new_v4()));
            let output = session.directory.join(&path);
            image.save(&output)?;
            let record = &mut session.pages[record_index];
            record.image_path = path;
            record.rotation = (record.rotation % 360 + angle) % 360;
            if let Err(error) = session.save() {
                let _ = std::fs::remove_file(output);
                return Err(error.into());
            }
            page.preview = Arc::new(image.thumbnail(1200, 1600).to_rgb8());
            page.image = Arc::new(image);
            Ok(Some(page))
        }
    }
}

fn visible_record_index(session: &ScanSession, index: usize) -> Option<usize> {
    session
        .pages
        .iter()
        .enumerate()
        .filter(|(_, record)| !record.excluded)
        .nth(index)
        .map(|(index, _)| index)
}
fn send(sender: &Sender<Event>, event: Event) {
    let _ = sender.send(event);
}

const SCANNER_FONT: &str = "OpenScan/Inter-Regular";

/// Add a private family without replacing the host's fonts or fallback chains.
fn scanner_font(ctx: &Context) -> egui::FontFamily {
    let family = egui::FontFamily::Name(SCANNER_FONT.into());
    let definitions = ctx.fonts(|fonts| {
        let definitions = fonts.definitions();
        (!definitions.families.contains_key(&family)).then(|| definitions.clone())
    });
    if let Some(mut definitions) = definitions {
        let mut stack = vec![SCANNER_FONT.to_owned()];
        if let Some(fallbacks) = definitions.families.get(&egui::FontFamily::Proportional) {
            stack.extend(fallbacks.iter().cloned());
        }
        definitions.font_data.insert(
            SCANNER_FONT.to_owned(),
            Arc::new(egui::FontData::from_static(include_bytes!(
                "../assets/Inter-Regular.ttf"
            ))),
        );
        definitions.families.insert(family.clone(), stack);
        ctx.set_fonts(definitions);
        ctx.request_repaint();
    }
    // A host may already have laid out text this pass. egui then installs the
    // new family at the next pass; keep the first pass safe in embedded panels.
    if ctx.fonts(|fonts| fonts.definitions().families.contains_key(&family)) {
        family
    } else {
        egui::FontFamily::Proportional
    }
}

/// A local control style: embedded scanners never change their host's zoom or theme.
fn configure_controls(ui: &mut Ui) {
    let family = scanner_font(ui.ctx());
    let mut style = egui::Style {
        visuals: egui::Visuals::light(),
        ..Default::default()
    };
    let ink = egui::Color32::from_rgb(24, 28, 34);
    style.visuals.override_text_color = Some(ink);
    style.visuals.weak_text_color = Some(egui::Color32::from_rgb(65, 72, 82));
    for widget in [
        &mut style.visuals.widgets.noninteractive,
        &mut style.visuals.widgets.inactive,
        &mut style.visuals.widgets.hovered,
        &mut style.visuals.widgets.active,
        &mut style.visuals.widgets.open,
    ] {
        widget.fg_stroke.color = ink;
    }
    for font in style.text_styles.values_mut() {
        font.family = family.clone();
        font.size *= 1.1;
    }
    style.spacing.interact_size *= 1.1;
    style.spacing.button_padding *= 1.1;
    style.spacing.item_spacing *= 1.1;
    crate::soft_3d::configure(&mut style);
    ui.set_style(style);
}

const DIALOG_WIDTH: f32 = 500.0;
const LABEL_WIDTH: f32 = 96.0;
const COMBO_WIDTH: f32 = 210.0;
const SIDE_BUTTON_WIDTH: f32 = 128.0;
const ROW_HEIGHT: f32 = 22.0;
/// Scale text, buttons and their hit areas together, independently of scan DPI.
#[cfg(test)]
fn configure_interface(ctx: &Context) {
    ctx.set_visuals(egui::Visuals::light());
    ctx.set_zoom_factor(1.1);
}

/// Keep every dialog reachable at 200% scale, including on smaller displays.
fn show_modal<R>(
    ctx: &Context,
    id: Id,
    contents: impl FnOnce(&mut Ui) -> R,
) -> egui::ModalResponse<R> {
    show_modal_with_width(ctx, id, DIALOG_WIDTH, contents)
}

fn show_modal_with_width<R>(
    ctx: &Context,
    id: Id,
    width: f32,
    contents: impl FnOnce(&mut Ui) -> R,
) -> egui::ModalResponse<R> {
    let available =
        (ctx.content_rect().size() - egui::vec2(32.0, 32.0)).max(egui::vec2(80.0, 80.0));
    Modal::new(id)
        .frame(crate::soft_3d::popup_frame())
        .show(ctx, |ui| {
            configure_controls(ui);
            crate::soft_3d::paint(ui, |ui| {
                // An Area remembers its previous size. Give the scroll viewport the
                // current display budget so it can grow after the initial sizing pass.
                ui.set_max_size(available);
                ScrollArea::both()
                    .id_salt(id.with("dialog-scroll"))
                    .max_width(available.x)
                    .max_height(available.y)
                    .show(ui, |ui| {
                        // Horizontal scrolling otherwise gives children unlimited width.
                        ui.set_width(width);
                        contents(ui)
                    })
                    .inner
            })
        })
}

/// Scroll long forms while leaving their title and action buttons visible.
fn scroll_scan_form<R>(ui: &mut Ui, contents: impl FnOnce(&mut Ui) -> R) -> R {
    let width = ui.available_width();
    let height = (ui.ctx().content_rect().height() - 110.0).max(80.0);
    ScrollArea::both()
        .id_salt("scan-form")
        .max_width(width)
        .max_height(height)
        .show(ui, |ui| {
            ui.set_width(width);
            contents(ui)
        })
        .inner
}

/// Which of the small option windows are open.
#[derive(Default)]
struct OptionWindows {
    /// Holds the choice being edited until OK or Cancel.
    scanner_options: Option<TransferMechanism>,
    /// The tabbed options window, and which tab it shows.
    tabs: Option<OptionsTab>,
    multiple_files: bool,
    /// Holds the name being typed for "Save as Preset".
    save_preset: Option<String>,
}

/// Tabs of the options window.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OptionsTab {
    ImageCorrections,
    Compression,
    Ocr,
}

/// A preset being created or edited.
struct PresetEditor {
    /// Position in the list when editing; `None` when creating.
    index: Option<usize>,
    name: String,
    settings: ScanSettings,
}

/// Buttons in the settings form that need the caller to do something.
#[derive(Default)]
struct FormRequests {
    scanner_options: bool,
    optimize_options: bool,
    ocr_options: bool,
    multiple_files_options: bool,
    browse_append: bool,
}

/// The accepted OpenScan interface, reusable inside any egui host.
#[derive(Clone)]
struct ScanBatch {
    start: usize,
    ids: Vec<String>,
}

pub struct App {
    storage: PathBuf,
    models: PathBuf,
    session: Option<ScanSession>,
    host_events: Vec<OpenScanEvent>,
    host_accept: bool,
    scan_notes: bool,
    initialized: bool,
    discovery_pending: bool,
    standalone: bool,
    injected: Option<Arc<backend::native::NativeBackend>>,
    cancel_token: CancellationToken,
    /// Compatibility export profile. Corrected session images are never cleaned again.
    pub profile: ScanProfile,
    startup_window_frames: u8,
    devices: Vec<Device>,
    presets: PresetStore,
    presets_path: PathBuf,
    /// Settings shown in the Scan dialog.
    settings: ScanSettings,
    settings_memory: Option<SettingsMemory>,
    ocr_engine: Option<Arc<dyn OcrEngine>>,
    ocr_languages: Vec<String>,

    scan_open: bool,
    presets_open: bool,
    selected_preset: Option<usize>,
    preset_editor: Option<PresetEditor>,
    options: OptionWindows,

    pages: Vec<Page>,
    previews: Vec<TextureHandle>,
    selected_page: usize,
    last_batch: Option<ScanBatch>,
    review: crate::review_canvas::ReviewCanvas,

    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    /// Description of the job in progress, if any.
    busy: Option<&'static str>,
    ask_more_pages: bool,
    scan_progress: Option<ScanProgress>,
    log: Vec<String>,
    status: String,
    error: Option<String>,
}

impl App {
    /// Storage is caller-owned; existing sessions and preset files are preserved.
    pub fn new(storage: PathBuf, models: PathBuf) -> Self {
        let devices = Vec::new();
        let presets_path = storage.join("presets-v3.json");
        let presets = PresetStore::default();
        let (settings_memory, settings_error) =
            match SettingsMemory::open(storage.join(settings_memory::FILE_NAME)) {
                Ok(memory) => (Some(memory), None),
                Err(error) => (
                    None,
                    Some(format!("Could not restore scanner settings: {error:#}")),
                ),
            };
        let mut settings = settings_memory
            .as_ref()
            .map(|memory| memory.current().clone())
            .unwrap_or_default();
        settings.prompt_more_pages = true;
        let (events_tx, events_rx) = channel();
        let ocr_engine = None;
        let ocr_languages = Vec::new();
        let mut app = Self {
            storage,
            models,
            session: None,
            host_events: Vec::new(),
            host_accept: true,
            scan_notes: false,
            initialized: false,
            discovery_pending: false,
            standalone: false,
            injected: None,
            cancel_token: CancellationToken::default(),
            profile: ScanProfile::default(),
            startup_window_frames: 2,
            devices,
            presets,
            presets_path,
            settings,
            settings_memory,
            ocr_engine,
            ocr_languages,
            // The Scan dialog is what the program is for: show it straight away.
            scan_open: true,
            presets_open: false,
            selected_preset: None,
            preset_editor: None,
            options: OptionWindows::default(),
            pages: Vec::new(),
            previews: Vec::new(),
            selected_page: 0,
            last_batch: None,
            review: Default::default(),
            events_tx,
            events_rx,
            busy: Some("Opening scanner"),
            ask_more_pages: false,
            scan_progress: None,
            log: Vec::new(),
            status: "Ready".to_owned(),
            error: settings_error,
        };
        // For development: open a dialog at start-up, e.g. SCAN_MODULE_SHOW=scan.
        match std::env::var("SCAN_MODULE_SHOW").as_deref() {
            Ok("scan") => app.scan_open = true,
            Ok("presets") => {
                app.scan_open = false;
                app.presets_open = true;
            }
            Ok("none") => app.scan_open = false,
            Ok("scanner-options") => {
                app.scan_open = true;
                app.options.scanner_options = Some(app.settings.transfer);
            }
            Ok("corrections") => {
                app.scan_open = true;
                app.options.tabs = Some(OptionsTab::ImageCorrections);
            }
            Ok("ocr") => {
                app.scan_open = true;
                app.options.tabs = Some(OptionsTab::Ocr);
            }
            _ => {}
        }
        app
    }

    pub fn with_backend(
        storage: PathBuf,
        models: PathBuf,
        backend: Box<dyn scan_module::ScannerBackend>,
    ) -> Self {
        let mut app = Self::new(storage, models);
        app.injected = Some(Arc::new(backend::native::NativeBackend(backend)));
        app
    }
    /// Standalone hosts call this once. Embedded hosts retain their own window size.
    pub fn standalone(mut self) -> Self {
        self.standalone = true;
        self.host_accept = false;
        self
    }
    /// Done remains the visible label; hosts receive Accepted instead of a save dialog.
    pub fn set_accept_label(&mut self, _label: impl Into<String>) {
        self.host_accept = true;
    }
    pub fn enable_filing_formats(&mut self) {
        self.host_accept = true;
    }
    /// Enable the optional host-provided Convert2txt action (PaperDesk variant).
    pub fn enable_convert2txt(&mut self) {
        self.scan_notes = true;
    }
    /// Compatibility alias for existing hosts.
    pub fn enable_scan_notes(&mut self) {
        self.enable_convert2txt();
    }
    pub fn filing_format(&self) -> Option<scan_module::ScanFileFormat> {
        Some(scan_module::ScanFileFormat::Pdf)
    }
    pub fn take_events(&mut self) -> Vec<OpenScanEvent> {
        std::mem::take(&mut self.host_events)
    }
    pub fn session(&self) -> Option<&ScanSession> {
        self.session.as_ref()
    }
    pub fn is_busy(&self) -> bool {
        self.busy.is_some() || self.discovery_pending
    }
    fn refreshing_scanners(&self) -> bool {
        self.discovery_pending || matches!(self.busy, Some("Finding scanners" | "Opening scanner"))
    }
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub fn cancel(&self) {
        self.cancel_token.cancel();
    }
    /// Open the scan dialog without starting acquisition or resetting held pages/settings.
    /// Hosts call this when their Scan Page command is clicked, including after Cancel.
    pub fn open_scan_dialog(&mut self) {
        if !self.is_busy() {
            self.scan_open = true;
            // A scanner may have been connected or woken since the last dialog.
            // Coalesce repeated opens and keep discovery off the UI thread.
            self.discovery_pending = true;
        }
    }

    /// Clear the holding workspace only after a host has successfully opened/saved
    /// this exact accepted session. Recovery files and the host document are retained.
    pub fn complete_accept(&mut self, accepted: &ScanSession) -> bool {
        if self.busy.is_some_and(|job| job != "Finding scanners")
            || !self.session.as_ref().is_some_and(|current| {
                current.directory == accepted.directory && current.pages == accepted.pages
            })
        {
            return false;
        }
        self.clear_holding_workspace();
        true
    }

    fn clear_holding_workspace(&mut self) {
        self.session = None;
        self.pages.clear();
        self.previews.clear();
        self.selected_page = 0;
        self.last_batch = None;
        self.review = Default::default();
        self.ask_more_pages = false;
        self.scan_open = false;
        self.error = None;
        self.status = "Ready for a new scan".into();
    }

    fn restart_scan_dialog(&mut self) {
        if self.is_busy() {
            return;
        }
        // Re-Scan starts a new document. Retain the old session on disk for
        // recovery instead of deleting images when its holding list is cleared.
        self.clear_holding_workspace();
        self.open_scan_dialog();
    }

    fn scan_label(&self) -> &'static str {
        if !self.pages.is_empty() {
            "Re-Scan"
        } else {
            "Scan"
        }
    }

    pub fn settings(&self) -> &ScanSettings {
        &self.settings
    }
    pub fn settings_mut(&mut self) -> &mut ScanSettings {
        &mut self.settings
    }
    fn remember_settings(&mut self) {
        if let Some(memory) = &mut self.settings_memory {
            let error = memory
                .update(self.settings.clone())
                .err()
                .map(|e| e.to_string())
                .or_else(|| memory.take_error());
            if let Some(error) = error {
                self.error = Some(error);
            }
        }
    }
    /// Finish saving last-used choices before the host closes the module.
    pub fn flush_settings(&mut self) -> anyhow::Result<()> {
        self.remember_settings();
        if let Some(memory) = &self.settings_memory
            && let Err(error) = memory.flush()
        {
            self.error = Some(error.to_string());
            return Err(error);
        }
        Ok(())
    }
    pub fn import_images(&mut self, paths: Vec<PathBuf>) {
        if self.busy.is_some() {
            return;
        }
        let device = Device {
            backend: FILE_IMPORT_BACKEND,
            id: "import".into(),
            name: "Image files (import)".into(),
        };
        self.start_scan_job(&Context::default(), true, device, paths);
    }
    pub fn open_session(&mut self, directory: PathBuf) {
        if self.busy.is_some() {
            return;
        }
        self.busy = Some("Opening saved pages");
        self.scan_open = false;
        let events = self.events_tx.clone();
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<_> {
                let session = ScanSession::load(&directory)?;
                let pages = openscan_core::session::pages(&session)?;
                Ok((pages, session))
            })();
            send(
                &events,
                match result {
                    Ok((pages, session)) => Event::Retained(pages, session, 0, false),
                    Err(e) => Event::Failed(format!("{e:#}")),
                },
            );
        });
    }
    fn refresh(&mut self, ctx: &Context, load_presets: bool) {
        self.discovery_pending = false;
        self.busy = Some("Finding scanners");
        self.status = "Refreshing scanners…".into();
        let events = self.events_tx.clone();
        let ctx = ctx.clone();
        let path = self.presets_path.clone();
        let models = self.models.clone();
        let existing = self.presets.clone();
        let injected = self.injected.clone();
        std::thread::spawn(move || {
            use backend::ScannerBackend;
            let (mut devices, mut problems) = if let Some(backend) = injected {
                match backend.list_devices() {
                    Ok(d) => (d, Vec::new()),
                    Err(e) => (Vec::new(), vec![e.to_string()]),
                }
            } else {
                backend::discover()
            };
            if !devices.iter().any(|d| d.backend == FILE_IMPORT_BACKEND) {
                devices.push(Device {
                    backend: FILE_IMPORT_BACKEND,
                    id: "import".into(),
                    name: "Image files (import)".into(),
                });
            }
            let presets = if load_presets {
                // Read the accepted standalone presets only as a migration fallback.
                // Each host subsequently writes its own v3 file, leaving the source intact.
                let source = if path.exists() {
                    path
                } else {
                    PresetStore::default_path()
                };
                match PresetStore::load(&source) {
                    Ok(p) => p,
                    Err(e) => {
                        problems.push(format!("Could not read presets: {e:#}"));
                        existing
                    }
                }
            } else {
                existing
            };
            let engine = ocr::find(Some(&models));
            let languages = engine.as_ref().map(|e| e.languages()).unwrap_or_default();
            send(
                &events,
                Event::Initialized(devices, problems, presets, engine, languages),
            );
            ctx.request_repaint();
        });
    }
    fn update_profile(&mut self) {
        self.profile.dpi = self.settings.resolution;
        self.profile.searchable_pdf = self.settings.ocr;
        self.profile.jpeg_quality = self.settings.optimize_opts.jpeg_quality.clamp(20, 100);
        self.profile.color = match self.settings.color_mode {
            ColorMode::BlackWhite => scan_module::ScanColor::BlackWhite,
            ColorMode::Grayscale => scan_module::ScanColor::Grayscale,
            _ => scan_module::ScanColor::Color,
        };
    }

    fn device_for(&self, settings: &ScanSettings) -> Option<Device> {
        self.devices
            .iter()
            .find(|device| device.key() == settings.device)
            .cloned()
    }

    /// The holding workspace opens at 65% of the monitor's width and height.
    /// Apply once, after the native backend provides monitor information, so
    /// later manual resizing remains under the user's control.
    fn size_initial_window(&mut self, ctx: &Context) {
        if self.startup_window_frames == 0 {
            return;
        }
        // Native monitor dimensions must first catch up with the initial 110%
        // egui zoom; otherwise resizing would apply that scale a second time.
        if self.startup_window_frames == 2 {
            self.startup_window_frames = 1;
            ctx.request_repaint();
            return;
        }
        if let Some(monitor) = ctx.input(|input| input.viewport().monitor_size)
            && monitor.is_finite()
            && monitor.x > 0.0
            && monitor.y > 0.0
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(monitor * 0.65));
            self.startup_window_frames = 0;
        }
    }

    fn save_presets(&mut self) {
        if let Err(error) = self.presets.save(&self.presets_path) {
            self.error = Some(format!("Could not save presets: {error:#}"));
        }
    }

    /// Starts a scan with the current settings. `keep_pages` adds to the pages already held.
    fn start_scan(&mut self, ctx: &Context, keep_pages: bool) {
        if self.busy.is_some() {
            return;
        }
        let Some(device) = self.device_for(&self.settings) else {
            self.error = Some("Choose a scanner first.".to_owned());
            return;
        };
        let input_files = if device.backend == FILE_IMPORT_BACKEND {
            let chosen = rfd::FileDialog::new()
                .set_title("Choose page images")
                .add_filter("Images", &["png", "jpg", "jpeg", "tif", "tiff", "bmp"])
                .pick_files();
            match chosen {
                Some(files) => files,
                None => return,
            }
        } else {
            Vec::new()
        };
        self.start_scan_job(ctx, keep_pages, device, input_files);
    }

    /// Shared worker entry point for acquisition and image import.
    fn start_scan_job(
        &mut self,
        ctx: &Context,
        keep_pages: bool,
        device: Device,
        input_files: Vec<PathBuf>,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.scan_open = false;
        self.busy = Some("Scanning");
        self.ask_more_pages = false;
        self.scan_progress = None;
        self.status = "Scanning...".to_owned();

        self.error = None;
        self.cancel_token = CancellationToken::default();
        let cancellation = self.cancel_token.clone();
        // Reordering the review pages invalidates the last-batch tail. Preserve
        // those reviewed pages when scanning again; Scan more Pages also appends.
        let keep_pages = keep_pages || (self.last_batch.is_none() && !self.pages.is_empty());
        let replacement = if keep_pages {
            None
        } else {
            self.last_batch.clone()
        };
        let keep_count = if keep_pages {
            self.pages.len()
        } else {
            replacement.as_ref().map_or(0, |b| b.start)
        };
        let previous = if keep_pages || replacement.is_some() {
            self.session.clone()
        } else {
            None
        };
        let storage = self.storage.clone();
        let injected = self.injected.clone();
        let settings = self.settings.clone();
        let events = self.events_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let log = |message: String| {
                send(&events, Event::Log(message));
                ctx.request_repaint();
            };
            let progress = |progress| {
                send(&events, Event::ScanProgress(progress));
                ctx.request_repaint();
            };
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> anyhow::Result<_> {
                    let pages =
                        if let Some(injected) = injected.filter(|_| device.backend == "Native") {
                            pipeline::scan_with_backend_and_progress(
                                injected.as_ref(),
                                &device,
                                &settings,
                                &input_files,
                                &log,
                                &progress,
                            )?
                        } else {
                            pipeline::scan_and_clean_with_progress(
                                &device,
                                &settings,
                                &input_files,
                                &log,
                                &progress,
                            )?
                        };
                    cancellation.check()?;
                    let session = if let (Some(previous), Some(batch)) =
                        (previous.as_ref(), replacement.as_ref())
                    {
                        openscan_core::session::write_settings(previous, &settings)?;
                        let (session, warnings) = openscan_core::session::replace_last_batch(
                            previous, &batch.ids, &pages,
                        )?;
                        for warning in warnings {
                            log(warning);
                        }
                        session
                    } else {
                        let session =
                            openscan_core::session::append(&storage, previous.as_ref(), &pages)?;
                        openscan_core::session::write_settings(&session, &settings)?;
                        session
                    };
                    Ok((pages, session))
                }));
            let event = match result {
                Ok(Ok((pages, session))) => Event::Retained(pages, session, keep_count, true),
                Ok(Err(error)) => Event::Failed(format!("{error:#}")),
                Err(_) => Event::Failed(
                    "Scanner processing stopped unexpectedly; saved pages are retained.".into(),
                ),
            };
            send(&events, event);
            ctx.request_repaint();
        });
    }

    fn edit_selected_page(&mut self, ctx: &Context, edit: PageEdit) {
        if self.is_busy() {
            return;
        }
        let index = self.selected_page;
        let (Some(mut session), Some(page)) =
            (self.session.clone(), self.pages.get(index).cloned())
        else {
            return;
        };
        self.busy = Some(match edit {
            PageEdit::Rotate { .. } => "Rotating page",
            PageEdit::Remove => "Removing page",
        });
        let events = self.events_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let event = match edit_held_page(&mut session, index, page, edit) {
                Ok(page) => Event::PageEdited(session, index, page),
                Err(error) => Event::Failed(format!("Could not edit the page: {error:#}")),
            };
            send(&events, event);
            ctx.request_repaint();
        });
    }

    fn move_page(&mut self, ctx: &Context, down: bool) {
        if self.is_busy() {
            return;
        }
        let from = self.selected_page;
        let to = if down {
            from.checked_add(1)
        } else {
            from.checked_sub(1)
        };
        let Some(to) = to.filter(|&to| from < self.pages.len() && to < self.pages.len()) else {
            return;
        };
        let Some(mut session) = self.session.clone() else {
            return;
        };
        let (Some(record_from), Some(record_to)) = (
            visible_record_index(&session, from),
            visible_record_index(&session, to),
        ) else {
            return;
        };
        self.busy = Some("Moving page");
        let events = self.events_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            session.pages.swap(record_from, record_to);
            let event = match session.save() {
                Ok(()) => Event::Moved(session, from, to),
                Err(error) => Event::Failed(format!("Could not move page: {error}")),
            };
            send(&events, event);
            ctx.request_repaint();
        });
    }

    /// Asks where to save if needed, then writes the pages held.
    fn start_save(&mut self, ctx: &Context) {
        if self.busy.is_some() || self.pages.is_empty() {
            return;
        }
        if self.host_accept && self.settings.output == OutputMode::NewPdf {
            self.update_profile();
            if let Some(session) = &self.session {
                let session = session.clone();
                let settings = self.settings.clone();
                let events = self.events_tx.clone();
                let ctx = ctx.clone();
                self.busy = Some("Preparing document");
                std::thread::spawn(move || {
                    let event = match openscan_core::session::write_settings(&session, &settings) {
                        Ok(()) => Event::Accepted(session),
                        Err(e) => Event::Failed(format!("{e:#}")),
                    };
                    send(&events, event);
                    ctx.request_repaint();
                });
            }
            return;
        }
        let target = match self.settings.output {
            OutputMode::NewPdf => {
                let chosen = rfd::FileDialog::new()
                    .set_title("Save scanned document")
                    .add_filter("PDF", &["pdf"])
                    .set_file_name("Scan.pdf")
                    .save_file();
                match chosen {
                    Some(path) => Target::NewPdf(path.with_extension("pdf")),
                    None => {
                        self.status = "Not saved. The pages are still here; use Done.".to_owned();
                        return;
                    }
                }
            }
            OutputMode::Append => match self.settings.append_path.clone() {
                Some(path) => Target::Append(path),
                None => {
                    self.error = Some("Choose the PDF to append to with Browse.".to_owned());
                    return;
                }
            },
            OutputMode::MultipleFiles => {
                let folder = self.settings.multi.folder.clone().or_else(|| {
                    rfd::FileDialog::new()
                        .set_title("Folder for the scanned files")
                        .pick_folder()
                });
                match folder {
                    Some(folder) => Target::MultipleFiles {
                        folder,
                        prefix: self.settings.multi.prefix.clone(),
                        pages_per_file: self.settings.multi.pages_per_file.max(1) as usize,
                    },
                    None => {
                        self.status = "Not saved. The pages are still here; use Done.".to_owned();
                        return;
                    }
                }
            }
        };
        self.start_save_job(ctx, target);
    }

    fn start_save_job(&mut self, ctx: &Context, target: Target) {
        if self.busy.is_some() || self.pages.is_empty() {
            return;
        }
        self.busy = Some("Saving");
        self.status = "Saving...".to_owned();

        let pages = self.pages.clone();
        let settings = self.settings.clone();
        let engine = self.ocr_engine.clone();
        let events = self.events_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let log = |message: String| {
                send(&events, Event::Log(message));
                ctx.request_repaint();
            };
            let engine = engine.as_deref().map(|engine| engine as &dyn OcrEngine);
            let event = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pipeline::save(&pages, &settings, &target, engine, &log)
            })) {
                Ok(Ok(files)) => Event::Saved(files),
                Ok(Err(error)) => Event::Failed(format!("{error:#}")),
                Err(_) => Event::Failed(
                    "PDF processing stopped unexpectedly; saved pages are retained.".into(),
                ),
            };
            send(&events, event);
            ctx.request_repaint();
        });
    }

    /// Handles everything the worker threads have reported since the last frame.
    fn read_events(&mut self, ctx: &Context) {
        while let Ok(event) = self.events_rx.try_recv() {
            match event {
                Event::Log(message) => self.log.push(message),
                Event::ScanProgress(progress) => self.scan_progress = Some(progress),
                Event::Initialized(devices, problems, presets, engine, languages) => {
                    self.devices = devices;
                    self.log.extend(problems);
                    self.presets = presets;
                    self.ocr_engine = engine;
                    self.ocr_languages = languages;
                    // Keep a remembered offline scanner selected by identity. Do
                    // not silently send the next document to a different device.
                    if self.settings.device.is_empty()
                        && let Some(device) = self
                            .devices
                            .iter()
                            .find(|d| d.backend != FILE_IMPORT_BACKEND)
                            .or_else(|| self.devices.first())
                    {
                        self.settings.device = device.key();
                    }
                    self.busy = None;
                    self.status = if self.pages.is_empty() {
                        "Ready to scan".into()
                    } else {
                        format!("{} page(s) ready", self.pages.len())
                    };
                }
                Event::Retained(pages, session, keep, new_batch) => {
                    self.scan_progress = None;
                    self.pages.truncate(keep);
                    self.previews.truncate(keep);
                    self.selected_page = keep;
                    self.last_batch = if new_batch {
                        Some(ScanBatch {
                            start: keep,
                            ids: session
                                .pages
                                .iter()
                                .skip(session.pages.len().saturating_sub(pages.len()))
                                .map(|p| p.id.clone())
                                .collect(),
                        })
                    } else {
                        None
                    };
                    if !new_batch
                        || self
                            .session
                            .as_ref()
                            .is_none_or(|previous| previous.directory != session.directory)
                    {
                        self.review = Default::default();
                    }
                    self.session = Some(session);
                    self.receive_pages(ctx, pages);
                    // Resuming a held document does not represent a new batch.
                    self.ask_more_pages = new_batch && !self.pages.is_empty();
                }
                Event::Accepted(session) => {
                    self.busy = None;
                    self.host_events.push(OpenScanEvent::Accepted(session));
                }
                Event::Moved(session, from, to) => {
                    self.session = Some(session);
                    self.pages.swap(from, to);
                    self.previews.swap(from, to);
                    self.selected_page = to;
                    self.last_batch = None;
                    self.busy = None;
                    self.status = "Page moved".into();
                }
                Event::PageEdited(session, index, replacement) => {
                    self.status = if let Some(page) = replacement {
                        self.previews[index] = preview_texture(ctx, &page, index);
                        self.pages[index] = page;
                        "Page rotated".into()
                    } else {
                        self.pages.remove(index);
                        drop(self.previews.remove(index));
                        self.selected_page = index.min(self.pages.len().saturating_sub(1));
                        if self.pages.is_empty() {
                            self.review = Default::default();
                        }
                        "Page removed".into()
                    };
                    self.session = Some(session);
                    self.last_batch = None;
                    self.busy = None;
                }
                Event::Saved(files) => {
                    self.busy = None;
                    let names: Vec<String> = files
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect();
                    self.host_events
                        .extend(files.into_iter().map(OpenScanEvent::Exported));
                    if let Some(accepted) = self.session.clone() {
                        self.complete_accept(&accepted);
                    }
                    self.status = format!("Saved {}", names.join(", "));
                    self.log.push(self.status.clone());
                }
                Event::Failed(message) => {
                    self.scan_progress = None;
                    self.busy = None;
                    self.status = "Failed".to_owned();
                    self.log.push(format!("Error: {message}"));
                    self.error = Some(message);
                }
            }
        }
    }

    fn receive_pages(&mut self, ctx: &Context, pages: Vec<Page>) {
        self.busy = None;
        for page in pages {
            self.previews
                .push(preview_texture(ctx, &page, self.previews.len()));
            self.pages.push(page);
        }
        self.status = format!("{} page(s) ready", self.pages.len());
    }

    fn main_window(&mut self, ui: &mut Ui) {
        let ctx = &ui.ctx().clone();
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let idle = self.busy.is_none();
                ui.add_enabled_ui(idle, |ui| {
                    if ui.button(self.scan_label()).on_hover_text("Start over: clear the holding list and open scan settings").clicked() {
                        self.restart_scan_dialog();
                    }
                    if ui
                        .add_enabled(
                            !self.pages.is_empty() && self.device_for(&self.settings).is_some(),
                            Button::new("Scan more Pages"),
                        )
                        .on_hover_text("Scan another batch using the current settings and add it to these pages")
                        .clicked()
                    {
                        self.start_scan(ctx, true);
                    }
                    if ui
                        .add_enabled(!self.pages.is_empty(), Button::new("Done"))
                        .on_hover_text("Save all pages in the current document")
                        .clicked()
                    {
                        self.start_save(ctx);
                    }
                    if self.scan_notes && ui.add_enabled(!self.pages.is_empty(), Button::new("Convert2txt")).clicked()
                        && let Some(session) = &self.session { self.host_events.push(OpenScanEvent::ScanNote(session.clone())); }
                });
                ui.separator();
                if self.scan_progress.is_none() {
                    ui.label(&self.status);
                }
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(90.0)
            .show(ui, |ui| {
                ui.label(RichText::new("Activity").strong());
                ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for line in &self.log {
                            ui.label(line);
                        }
                    });
            });

        egui::Panel::bottom("review-actions").show(ui, |ui| {
            let style = ui.style_mut();
            style.spacing.button_padding *= HOLDING_BUTTON_SCALE;
            style.spacing.item_spacing *= HOLDING_BUTTON_SCALE;
            style.spacing.interact_size *= HOLDING_BUTTON_SCALE;
            for font in style.text_styles.values_mut() {
                font.size *= HOLDING_BUTTON_SCALE;
            }
            ui.horizontal_wrapped(|ui| {
                let can_edit = !self.is_busy()
                    && self.session.is_some()
                    && self.selected_page < self.pages.len();
                for (clockwise, label) in [(false, "Rotate left"), (true, "Rotate right")] {
                    if rotation_button(ui, can_edit, clockwise, label) {
                        self.edit_selected_page(ctx, PageEdit::Rotate { clockwise });
                    }
                }
                for (down, label) in [(false, "Move up"), (true, "Move down")] {
                    let enabled = !self.is_busy()
                        && if down {
                            self.selected_page + 1 < self.pages.len()
                        } else {
                            self.selected_page > 0
                        };
                    let response = ui
                        .add_enabled(
                            enabled,
                            Button::new("").min_size(egui::vec2(34.0, 28.0) * HOLDING_BUTTON_SCALE),
                        )
                        .on_hover_text(label);
                    response.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, enabled, label)
                    });
                    // Hosts may lack arrow glyphs, so draw these icons directly.
                    let center = response.rect.center();
                    let dy = if down { 6.0 } else { -6.0 } * HOLDING_BUTTON_SCALE;
                    let tip = center + egui::vec2(0.0, dy);
                    let color = if enabled {
                        egui::Color32::from_rgb(24, 28, 34)
                    } else {
                        egui::Color32::from_gray(140)
                    };
                    let stroke = egui::Stroke::new(1.7 * HOLDING_BUTTON_SCALE, color);
                    for start in [
                        center - egui::vec2(0.0, dy),
                        tip + egui::vec2(-5.0 * HOLDING_BUTTON_SCALE, -dy),
                        tip + egui::vec2(5.0 * HOLDING_BUTTON_SCALE, -dy),
                    ] {
                        ui.painter().line_segment([start, tip], stroke);
                    }
                    if response.clicked() {
                        self.move_page(ctx, down);
                    }
                }
                if ui
                    .add_enabled(can_edit && !self.is_busy(), Button::new("Del"))
                    .on_hover_text("Remove page")
                    .clicked()
                {
                    self.edit_selected_page(ctx, PageEdit::Remove);
                }
                self.review.controls(ui, !self.pages.is_empty());
            });
        });

        egui::Panel::left("pages")
            .default_size(150.0)
            .show(ui, |ui| {
                ui.label(RichText::new("Pages").strong());
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for (index, texture) in self.previews.iter().enumerate() {
                            let image =
                                egui::Image::new(texture).max_size(egui::vec2(120.0, 160.0));
                            let button =
                                egui::Button::image(image).selected(index == self.selected_page);
                            let response = ui.add(button);
                            response.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::Role::Button,
                                    ui.is_enabled(),
                                    index == self.selected_page,
                                    format!("Select page {}", index + 1),
                                )
                            });
                            if response.clicked() {
                                self.selected_page = index;
                            }
                            ui.label(format!("Page {}", index + 1));
                            ui.add_space(6.0);
                        }
                    });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            match self
                .previews
                .get(self.selected_page)
                .zip(self.pages.get(self.selected_page))
            {
                Some((texture, page)) => {
                    self.review.show(ui, page, texture);
                }
                None => {
                    ui.centered_and_justified(|ui| {
                        ui.label("No pages yet. Click Scan to open the scan dialog.");
                    });
                }
            }
        });
    }

    fn scan_dialog(&mut self, ctx: &Context) {
        if !self.scan_open || self.preset_editor.is_some() {
            return;
        }
        let refreshing = self.refreshing_scanners();
        let mut requests = FormRequests::default();
        let mut close = false;
        let mut scan = false;
        let dialog = show_modal(ctx, Id::unique("scan_dialog"), |ui| {
            ui.set_width(DIALOG_WIDTH);
            close |= title_bar(
                ui,
                if self.scan_notes {
                    "OpenScan + Convert2txt"
                } else {
                    crate::DISPLAY_NAME
                },
            );
            if refreshing {
                ui.label("Refreshing scanners…");
            }
            scroll_scan_form(ui, |ui| {
                settings_form(
                    ui,
                    &mut self.settings,
                    &self.devices,
                    self.ocr_engine.is_some(),
                    &mut requests,
                );
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !refreshing,
                        Button::new("Manage Presets...").min_size(egui::vec2(120.0, 0.0)),
                    )
                    .clicked()
                {
                    self.presets_open = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let size = egui::vec2(100.0, 0.0);
                    close |= ui.add(Button::new("Cancel").min_size(size)).clicked();
                    scan = ui
                        .add_enabled(!self.is_busy(), Button::new("Scan").min_size(size))
                        .on_hover_text("Scan using these settings")
                        .clicked();
                    if ui
                        .add_enabled(!refreshing, Button::new("Save as Preset").min_size(size))
                        .clicked()
                    {
                        self.options.save_preset = Some(String::new());
                    }
                });
            });
        });
        // The modal records popup state before the dropdown handles Escape.
        let top_most = !dialog.any_popup_open && !self.presets_open && !self.any_option_window();
        if close || (top_most && escape_pressed(ctx)) {
            self.scan_open = false;
        }
        self.apply_form_requests(requests, false);
        if scan {
            self.start_scan(ctx, false);
        }
    }

    fn any_option_window(&self) -> bool {
        let options = &self.options;
        options.scanner_options.is_some()
            || options.tabs.is_some()
            || options.multiple_files
            || options.save_preset.is_some()
    }

    /// Opens whatever the settings form asked for. `for_editor` says which settings it was showing.
    fn apply_form_requests(&mut self, requests: FormRequests, for_editor: bool) {
        let settings = match (&mut self.preset_editor, for_editor) {
            (Some(editor), true) => &mut editor.settings,
            _ => &mut self.settings,
        };
        if requests.scanner_options {
            self.options.scanner_options = Some(settings.transfer);
        }
        if requests.optimize_options {
            self.options.tabs = Some(OptionsTab::Compression);
        }
        if requests.ocr_options {
            self.options.tabs = Some(OptionsTab::Ocr);
        }
        self.options.multiple_files |= requests.multiple_files_options;
        if requests.browse_append {
            let chosen = rfd::FileDialog::new()
                .set_title("PDF to append to")
                .add_filter("PDF", &["pdf"])
                .pick_file();
            if let Some(path) = chosen {
                settings.append_path = Some(path);
            }
        }
    }

    fn presets_dialog(&mut self, ctx: &Context) {
        if !self.presets_open || self.preset_editor.is_some() {
            return;
        }
        let mut close = false;
        show_modal(ctx, Id::unique("presets_dialog"), |ui| {
            ui.set_width(450.0);
            close |= title_bar(ui, "Manage Scan Presets");
            ui.label("Scan Presets");
            ui.add_space(4.0);
            ui.horizontal_top(|ui| {
                egui::Frame::group(ui.style())
                    .fill(ui.visuals().extreme_bg_color)
                    .show(ui, |ui| {
                        ui.set_width(310.0);
                        ui.set_height(200.0);
                        ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for (index, preset) in self.presets.presets.iter().enumerate() {
                                    let selected = self.selected_preset == Some(index);
                                    if ui.selectable_label(selected, &preset.name).clicked() {
                                        self.selected_preset = Some(index);
                                    }
                                }
                            });
                    });
                ui.with_layout(Layout::top_down_justified(Align::Center), |ui| {
                    ui.set_width(100.0);
                    let size = egui::vec2(100.0, 0.0);
                    let selected = self
                        .selected_preset
                        .filter(|&index| index < self.presets.presets.len());
                    let has_selection = selected.is_some();
                    if ui
                        .add_enabled(has_selection, Button::new("Edit").min_size(size))
                        .clicked()
                        && let Some(index) = selected
                    {
                        let preset = &self.presets.presets[index];
                        self.preset_editor = Some(PresetEditor {
                            index: Some(index),
                            name: preset.name.clone(),
                            settings: preset.settings.clone(),
                        });
                    }
                    ui.add_space(4.0);
                    if ui
                        .add_enabled(has_selection, Button::new("Delete").min_size(size))
                        .clicked()
                        && let Some(index) = selected
                    {
                        self.presets.presets.remove(index);
                        self.selected_preset = None;
                        self.save_presets();
                    }
                    ui.add_space(4.0);
                    if ui
                        .add_enabled(has_selection, Button::new("Move Up").min_size(size))
                        .clicked()
                        && let Some(index) = selected
                    {
                        self.selected_preset = Some(self.presets.move_up(index));
                        self.save_presets();
                    }
                    ui.add_space(4.0);
                    if ui
                        .add_enabled(has_selection, Button::new("Move Down").min_size(size))
                        .clicked()
                        && let Some(index) = selected
                    {
                        self.selected_preset = Some(self.presets.move_down(index));
                        self.save_presets();
                    }
                    ui.add_space(28.0);
                    if ui.add(Button::new("Create").min_size(size)).clicked() {
                        let mut settings = ScanSettings::default();
                        settings.device = self.settings.device.clone();
                        self.preset_editor = Some(PresetEditor {
                            index: None,
                            name: String::new(),
                            settings,
                        });
                    }
                    ui.add_space(4.0);
                    close |= ui.add(Button::new("Close").min_size(size)).clicked();
                });
            });
        });
        if close || escape_pressed(ctx) {
            self.presets_open = false;
        }
    }

    fn preset_editor_dialog(&mut self, ctx: &Context) {
        let Some(editor) = &mut self.preset_editor else {
            return;
        };
        let mut requests = FormRequests::default();
        let mut close = false;
        let mut save = false;
        let title = if editor.index.is_some() {
            "Edit Scan Preset"
        } else {
            "Create Scan Preset"
        };
        show_modal(ctx, Id::unique("preset_editor"), |ui| {
            ui.set_width(DIALOG_WIDTH);
            close |= title_bar(ui, title);
            scroll_scan_form(ui, |ui| {
                ui.horizontal(|ui| {
                    label_cell(ui, "Preset name:");
                    ui.add(egui::TextEdit::singleline(&mut editor.name).desired_width(COMBO_WIDTH));
                });
                ui.add_space(4.0);
                settings_form(
                    ui,
                    &mut editor.settings,
                    &self.devices,
                    self.ocr_engine.is_some(),
                    &mut requests,
                );
            });
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let size = egui::vec2(100.0, 0.0);
                close |= ui.add(Button::new("Cancel").min_size(size)).clicked();
                let named = !editor.name.trim().is_empty();
                save = ui
                    .add_enabled(named, Button::new("Save").min_size(size))
                    .clicked();
            });
        });
        if save {
            if let Some(editor) = self.preset_editor.take() {
                let preset = Preset {
                    name: editor.name.trim().to_owned(),
                    settings: editor.settings,
                };
                match editor.index {
                    Some(index) if index < self.presets.presets.len() => {
                        self.presets.presets[index] = preset
                    }
                    _ => self.presets.upsert(preset),
                }
                self.save_presets();
            }
            return;
        }
        if close || (!self.any_option_window() && escape_pressed(ctx)) {
            self.preset_editor = None;
            return;
        }
        self.apply_form_requests(requests, true);
    }

    fn option_dialogs(&mut self, ctx: &Context) {
        // These windows edit whichever settings the form underneath them is showing.
        let settings = match &mut self.preset_editor {
            Some(editor) => &mut editor.settings,
            None => &mut self.settings,
        };

        if let Some(choice) = &mut self.options.scanner_options {
            let mut ok = false;
            let mut close = false;
            show_modal(ctx, Id::unique("scanner_options"), |ui| {
                ui.set_width(320.0);
                close |= title_bar(ui, "Scanner Options");
                ui.horizontal(|ui| {
                    ui.label("Transfer Mechanism:");
                    outlined_dropdown(
                        ui,
                        ComboBox::from_id_salt("transfer")
                            .width(180.0)
                            .selected_text(choice.label()),
                        |ui| {
                            for &option in TransferMechanism::ALL {
                                ui.selectable_value(choice, option, option.label());
                            }
                        },
                    )
                    .response
                    .accessible_name("Transfer mechanism");
                });
                ui.add_space(8.0);
                (ok, close) = ok_cancel(ui, close);
            });
            if ok {
                settings.transfer = *choice;
            }
            if ok || close || escape_pressed(ctx) {
                self.options.scanner_options = None;
            }
        }

        if let Some(tab) = &mut self.options.tabs {
            let mut close = false;
            let engine_name = self.ocr_engine.as_ref().map(|engine| engine.name());
            show_modal(ctx, Id::unique("scan_options"), |ui| {
                ui.set_width(420.0);
                ui.set_min_height(250.0);
                close |= title_bar(ui, "Scan Options");
                ui.horizontal(|ui| {
                    ui.selectable_value(tab, OptionsTab::ImageCorrections, "Image Corrections");
                    ui.selectable_value(tab, OptionsTab::Compression, "Compression");
                    ui.selectable_value(tab, OptionsTab::Ocr, "OCR");
                });
                ui.separator();
                ui.add_space(4.0);
                match *tab {
                    OptionsTab::ImageCorrections => {
                        let options = &mut settings.optimize_opts;
                        ui.label("Each correction can be switched on or off:");
                        ui.add_space(4.0);
                        crate::selection_controls::checkbox(ui, &mut options.deskew, "Deskew")
                            .on_hover_text(
                                "Straighten pages that went through the scanner at an angle",
                            );
                        crate::selection_controls::checkbox(
                            ui,
                            &mut options.despeckle,
                            "Despeckle",
                        )
                        .on_hover_text(
                            "Remove stray dots that are too small to be part of a letter",
                        );
                        level_checkbox(
                            ui,
                            &mut options.background_removal,
                            "Remove wrinkle and crease shadows",
                        )
                        .on_hover_text(
                            "Even out shading from wrinkles, creases and uneven lighting",
                        );
                        crate::selection_controls::checkbox(ui, &mut options.descreen, "Descreen")
                            .on_hover_text("Smooth away the dot pattern of printed photographs");
                        level_checkbox(ui, &mut options.text_sharpening, "Sharpen text")
                            .on_hover_text("Make the edges of letters crisper");
                        crate::selection_controls::checkbox(ui, &mut options.crop_borders, "Crop")
                            .on_hover_text("Trim the black scanner background from the page edges");
                        crate::selection_controls::checkbox(
                            ui,
                            &mut options.remove_blank_pages,
                            "Remove blank pages",
                        )
                        .on_hover_text("Leave out pages with nothing on them");
                    }
                    OptionsTab::Compression => {
                        crate::selection_controls::checkbox(
                            ui,
                            &mut settings.optimize,
                            "Reduce size and optimize",
                        );
                        ui.add_space(4.0);
                        let options = &mut settings.optimize_opts;
                        ui.add_enabled_ui(settings.optimize, |ui| {
                            ui.add(
                                egui::Slider::new(&mut options.jpeg_quality, 10..=100)
                                    .text("Image quality"),
                            );
                            ui.horizontal(|ui| {
                                let mut reduce = options.downsample_dpi > 0;
                                if crate::selection_controls::checkbox(
                                    ui,
                                    &mut reduce,
                                    "Reduce resolution to",
                                )
                                .changed()
                                {
                                    options.downsample_dpi = if reduce { 150 } else { 0 };
                                }
                                if reduce {
                                    ui.add(
                                        egui::DragValue::new(&mut options.downsample_dpi)
                                            .range(50..=600)
                                            .suffix(" dpi"),
                                    );
                                } else {
                                    // Show a placeholder so the stored "off" value of 0 is not altered.
                                    let mut placeholder = 150;
                                    ui.add_enabled(
                                        false,
                                        egui::DragValue::new(&mut placeholder).suffix(" dpi"),
                                    );
                                }
                            });
                        });
                    }
                    OptionsTab::Ocr => {
                        let available = engine_name.is_some();
                        crate::selection_controls::checkbox_enabled(
                            ui,
                            available,
                            &mut settings.ocr,
                            "Make Searchable (run OCR)",
                        );
                        ui.label(format!(
                            "Engine: {}",
                            engine_name
                                .as_deref()
                                .unwrap_or("Tesseract (not installed)")
                        ));
                        ui.add_space(4.0);
                        let options = &mut settings.ocr_opts;
                        ui.add_enabled_ui(available && settings.ocr, |ui| {
                            ui.horizontal(|ui| {
                                label_cell(ui, "Language:");
                                outlined_dropdown(
                                    ui,
                                    ComboBox::from_id_salt("ocr_language")
                                        .width(160.0)
                                        .selected_text(&options.language),
                                    |ui| {
                                        for language in &self.ocr_languages {
                                            ui.selectable_value(
                                                &mut options.language,
                                                language.clone(),
                                                language,
                                            );
                                        }
                                    },
                                )
                                .response
                                .accessible_name("OCR language");
                            });
                            ui.horizontal(|ui| {
                                label_cell(ui, "Page layout:");
                                let layouts = [
                                    (3u8, "Automatic"),
                                    (4, "Single column"),
                                    (6, "Single block of text"),
                                    (11, "Sparse text"),
                                ];
                                let current = layouts
                                    .iter()
                                    .find(|(mode, _)| *mode == options.page_seg_mode)
                                    .map_or("Automatic", |(_, name)| name);
                                outlined_dropdown(
                                    ui,
                                    ComboBox::from_id_salt("ocr_layout")
                                        .width(160.0)
                                        .selected_text(current),
                                    |ui| {
                                        for (mode, name) in layouts {
                                            ui.selectable_value(
                                                &mut options.page_seg_mode,
                                                mode,
                                                name,
                                            );
                                        }
                                    },
                                )
                                .response
                                .accessible_name("OCR page layout");
                            });
                        });
                    }
                }
                ui.add_space(10.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close |= ui
                        .add(Button::new("Close").min_size(egui::vec2(90.0, 0.0)))
                        .clicked();
                });
            });
            if close || escape_pressed(ctx) {
                self.options.tabs = None;
            }
        }

        if self.options.multiple_files {
            let mut close = false;
            show_modal(ctx, Id::unique("multiple_files_options"), |ui| {
                ui.set_width(420.0);
                close |= title_bar(ui, "Save Multiple Files");
                let options = &mut settings.multi;
                ui.horizontal(|ui| {
                    label_cell(ui, "Folder:");
                    let shown = options
                        .folder
                        .as_ref()
                        .map_or("(ask when saving)".to_owned(), |path| {
                            path.display().to_string()
                        });
                    ui.add(egui::Label::new(shown).truncate());
                });
                ui.horizontal(|ui| {
                    label_cell(ui, "");
                    if ui.button("Browse...").clicked()
                        && let Some(folder) = rfd::FileDialog::new().pick_folder()
                    {
                        options.folder = Some(folder);
                    }
                    if ui.button("Clear").clicked() {
                        options.folder = None;
                    }
                });
                ui.horizontal(|ui| {
                    label_cell(ui, "File name:");
                    ui.add(egui::TextEdit::singleline(&mut options.prefix).desired_width(140.0));
                    ui.label("_001.pdf");
                });
                ui.horizontal(|ui| {
                    label_cell(ui, "Pages per file:");
                    ui.add(egui::DragValue::new(&mut options.pages_per_file).range(1..=999));
                });
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close |= ui
                        .add(Button::new("Close").min_size(egui::vec2(90.0, 0.0)))
                        .clicked();
                });
            });
            if close || escape_pressed(ctx) {
                self.options.multiple_files = false;
            }
        }

        if let Some(name) = &mut self.options.save_preset {
            let mut ok = false;
            let mut close = false;
            show_modal(ctx, Id::unique("save_preset"), |ui| {
                ui.set_width(320.0);
                close |= title_bar(ui, "Save as Preset");
                ui.horizontal(|ui| {
                    ui.label("Preset name:");
                    ui.add(egui::TextEdit::singleline(name).desired_width(200.0))
                        .request_focus();
                });
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let size = egui::vec2(90.0, 0.0);
                    close |= ui.add(Button::new("Cancel").min_size(size)).clicked();
                    let named = !name.trim().is_empty();
                    ok = ui
                        .add_enabled(named, Button::new("OK").min_size(size))
                        .clicked();
                });
            });
            if ok {
                let preset = Preset {
                    name: name.trim().to_owned(),
                    settings: settings.clone(),
                };
                self.presets.upsert(preset);
                if let Err(error) = self.presets.save(&self.presets_path) {
                    self.error = Some(format!("Could not save presets: {error:#}"));
                }
            }
            if ok || close || escape_pressed(ctx) {
                self.options.save_preset = None;
            }
        }
    }

    fn status_dialogs(&mut self, ctx: &Context) {
        if let Some(progress) = self.scan_progress {
            show_modal_with_width(ctx, Id::unique("scan_cleanup"), 276.0, |ui| {
                ui.label(RichText::new("Processing scanned pages").strong());
                ui.label(progress.label());
                ui.add(egui::ProgressBar::new(progress.fraction()).show_percentage())
                    .accessible_name("Scan cleanup progress");
            });
        } else if let Some(job) = self.busy.filter(|_| !self.refreshing_scanners()) {
            show_modal(ctx, Id::unique("busy"), |ui| {
                ui.set_width(360.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("{job}..."));
                });
                if let Some(last) = self.log.last() {
                    ui.label(RichText::new(last).weak());
                }
            });
        }

        if self.ask_more_pages && self.busy.is_none() {
            let mut more = false;
            let mut finish = false;
            show_modal_with_width(ctx, Id::unique("more_pages"), 272.0, |ui| {
                finish |= title_bar(ui, "Scan");
                ui.label(format!("{} page(s) scanned so far.", self.pages.len()));
                ui.add(
                    egui::Label::new("Add More Pages and Press Scan or Done if Complete").wrap(),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    more = ui
                        .add(Button::new("Scan").min_size(egui::vec2(100.0, 0.0)))
                        .clicked();
                    finish |= ui
                        .add(Button::new("Done").min_size(egui::vec2(100.0, 0.0)))
                        .clicked();
                });
            });
            if more {
                self.ask_more_pages = false;
                self.start_scan(ctx, true);
            } else if finish {
                self.ask_more_pages = false;
                self.scan_open = false;
                // Done finishes acquisition; exporting/accepting belongs to the
                // holding page after the user has reviewed every batch.
            }
        }

        if let Some(message) = self.error.clone() {
            let mut close = false;
            show_modal(ctx, Id::unique("error"), |ui| {
                ui.set_width(420.0);
                close |= title_bar(ui, "Scan Module");
                ui.label(&message);
                ui.add_space(8.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close |= ui
                        .add(Button::new("OK").min_size(egui::vec2(90.0, 0.0)))
                        .clicked();
                });
            });
            if close || escape_pressed(ctx) {
                self.error = None;
            }
        }
    }
}

impl App {
    /// Advance background work even when the host window is hidden or collapsed.
    /// `show` also calls this; repeated calls never start duplicate discovery jobs.
    pub fn poll(&mut self, ctx: &Context) {
        if !self.initialized {
            self.initialized = true;
            self.refresh(ctx, true);
        } else if self.discovery_pending && self.busy.is_none() {
            self.refresh(ctx, false);
        }
        self.read_events(ctx);
        if self.busy.is_some_and(|job| job != "Finding scanners") {
            ctx.request_repaint_after(std::time::Duration::from_millis(30));
        }
    }

    pub fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.poll(&ctx);
        if self.standalone {
            self.size_initial_window(&ctx);
        }
        ui.scope(|ui| {
            configure_controls(ui);
            crate::soft_3d::paint(ui, |ui| self.main_window(ui));
        });
        self.scan_dialog(&ctx);
        self.presets_dialog(&ctx);
        self.preset_editor_dialog(&ctx);
        self.option_dialogs(&ctx);
        self.status_dialogs(&ctx);
        self.update_profile();
        self.remember_settings();
    }
}

/// The settings shared by the Scan dialog and the preset editor.
fn settings_form(
    ui: &mut Ui,
    settings: &mut ScanSettings,
    devices: &[Device],
    ocr_available: bool,
    requests: &mut FormRequests,
) {
    ui.horizontal(|ui| {
        label_cell(ui, "Scanner:");
        // Match the inset of the grouped dropdown rows below.
        ui.add_space(egui::Frame::group(ui.style()).total_margin().left);
        let current = devices
            .iter()
            .find(|device| device.key() == settings.device);
        let shown = current.map_or("(no scanner selected)", |device| device.name.as_str());
        // ComboBox::width sets a minimum. Bound the child UI as well so a
        // long device name cannot grow beneath the Advanced Options button.
        ui.allocate_ui_with_layout(
            egui::vec2(COMBO_WIDTH, ROW_HEIGHT),
            Layout::left_to_right(Align::Center),
            |ui| {
                outlined_dropdown(
                    ui,
                    ComboBox::from_id_salt("scanner")
                        .width(COMBO_WIDTH)
                        .truncate()
                        .selected_text(shown),
                    |ui| {
                        for device in devices {
                            ui.selectable_value(&mut settings.device, device.key(), &device.name);
                        }
                    },
                )
                .response
                .accessible_name("Scanner")
                .on_hover_text(shown);
            },
        );
        requests.scanner_options |= side_button(ui, "Advanced Options...", true);
    });

    group_box(ui, "Configure scanner", |ui| {
        crate::selection_controls::checkbox(
            ui,
            &mut settings.use_native_ui,
            "Configure scanner using scanner's interface",
        );
        // Continuation is now a standard step after every successful batch.
        settings.prompt_more_pages = true;
        // With the scanner's own window in charge, the choices below belong to it.
        let own = !settings.use_native_ui;
        combo_row(
            ui,
            "Sides:",
            "sides",
            &mut settings.sides,
            Sides::ALL,
            |v| v.label().to_owned(),
            true,
        );
        combo_row(
            ui,
            "Source:",
            "source",
            &mut settings.source,
            Source::ALL,
            |v| v.label().to_owned(),
            own,
        );
        combo_row(
            ui,
            "Color Mode:",
            "color",
            &mut settings.color_mode,
            ColorMode::ALL,
            |v| v.label().to_owned(),
            own,
        );
        combo_row(
            ui,
            "Paper Size:",
            "paper",
            &mut settings.paper_size,
            PaperSize::ALL,
            |v| v.label().to_owned(),
            own,
        );
        combo_row(
            ui,
            "Resolution:",
            "dpi",
            &mut settings.resolution,
            RESOLUTIONS,
            |v| format!("{v} dpi"),
            own,
        );
    });

    group_box(ui, "Output", |ui| {
        crate::selection_controls::radio_value(
            ui,
            &mut settings.output,
            OutputMode::NewPdf,
            OutputMode::NewPdf.label(),
        );
        ui.horizontal(|ui| {
            crate::selection_controls::radio_value(
                ui,
                &mut settings.output,
                OutputMode::Append,
                OutputMode::Append.label(),
            );
            let appending = settings.output == OutputMode::Append;
            let shown = settings
                .append_path
                .as_ref()
                .and_then(|path| path.file_name())
                .map_or(String::new(), |name| name.to_string_lossy().into_owned());
            ui.add_enabled_ui(appending, |ui| {
                let mut text = shown;
                ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .desired_width(200.0)
                        .interactive(false),
                );
            });
            requests.browse_append |= side_button(ui, "Browse...", appending);
        });
        ui.horizontal(|ui| {
            crate::selection_controls::radio_value(
                ui,
                &mut settings.output,
                OutputMode::MultipleFiles,
                OutputMode::MultipleFiles.label(),
            );
            let enabled = settings.output == OutputMode::MultipleFiles;
            requests.multiple_files_options |= side_button(ui, "Options...", enabled);
        });
    });

    group_box(ui, "Optimize Scanned PDF", |ui| {
        ui.horizontal(|ui| {
            crate::selection_controls::checkbox(
                ui,
                &mut settings.optimize,
                "Reduce size and optimize",
            );
            requests.optimize_options |= side_button(ui, "Options...", true);
        });
        ui.horizontal(|ui| {
            crate::selection_controls::checkbox_enabled(
                ui,
                ocr_available,
                &mut settings.ocr,
                "Make Searchable (run OCR)",
            );
            requests.ocr_options |= side_button(ui, "Options...", true);
        });
        if !ocr_available {
            ui.label(RichText::new("Install Tesseract or OCR models to enable OCR.").weak());
        }
    });
}

/// A checkbox for a filter with strengths: ticking it chooses Medium.
fn level_checkbox(ui: &mut Ui, level: &mut Level, text: &str) -> egui::Response {
    let mut on = *level != Level::Off;
    let response = crate::selection_controls::checkbox(ui, &mut on, text);
    if response.changed() {
        *level = if on { Level::Medium } else { Level::Off };
    }
    response
}

/// Whether Escape was pressed this frame. Dialogs close on Escape, their X or Cancel, but not
/// on a click beside them: the click that starts the program can land there and would close
/// the Scan dialog before it is seen.
fn escape_pressed(ctx: &Context) -> bool {
    ctx.input(|input| input.key_pressed(egui::Key::Escape))
}

/// A dialog's heading row. Returns whether its close button was clicked.
fn title_bar(ui: &mut Ui, title: &str) -> bool {
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).strong());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            close = ui
                .add(Button::new("X").frame(false))
                .on_hover_text("Close")
                .clicked();
        });
    });
    ui.separator();
    ui.add_space(2.0);
    close
}

/// OK and Cancel at the right edge. Returns `(ok, cancel)`, keeping an earlier cancel.
fn ok_cancel(ui: &mut Ui, cancelled: bool) -> (bool, bool) {
    let mut ok = false;
    let mut cancel = cancelled;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let size = egui::vec2(90.0, 0.0);
        cancel |= ui.add(Button::new("Cancel").min_size(size)).clicked();
        ok = ui.add(Button::new("OK").min_size(size)).clicked();
    });
    (ok, cancel)
}

/// A captioned frame around related settings.
fn group_box(ui: &mut Ui, title: &str, add_contents: impl FnOnce(&mut Ui)) {
    ui.add_space(6.0);
    ui.label(title);
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        add_contents(ui);
    });
}

/// A left-aligned label of fixed width, so the controls after it line up.
fn label_cell(ui: &mut Ui, text: &str) {
    ui.allocate_ui_with_layout(
        egui::vec2(LABEL_WIDTH, ROW_HEIGHT),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(LABEL_WIDTH);
            ui.label(text);
        },
    );
}

/// A button pushed to the right edge of the current row. Returns whether it was clicked.
fn side_button(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.add_enabled(
            enabled,
            Button::new(text).min_size(egui::vec2(SIDE_BUTTON_WIDTH, 0.0)),
        )
        .clicked()
    })
    .inner
}

/// White dropdown fields with a visible border; other controls keep their style.
fn outlined_dropdown<R>(
    ui: &mut Ui,
    combo: ComboBox<'_>,
    menu_contents: impl FnOnce(&mut Ui) -> R,
) -> egui::InnerResponse<Option<R>> {
    ui.scope(|ui| {
        let widgets = &mut ui.style_mut().visuals.widgets;
        for state in [
            &mut widgets.noninteractive,
            &mut widgets.inactive,
            &mut widgets.hovered,
            &mut widgets.active,
            &mut widgets.open,
        ] {
            state.bg_fill = crate::soft_3d::FIELD_FILL;
            state.weak_bg_fill = crate::soft_3d::FIELD_FILL;
            state.bg_stroke = egui::Stroke::new(1.0, crate::soft_3d::EDGE);
        }
        // Show interaction through the outline, keeping the field white.
        let focus_outline = egui::Stroke::new(1.0, crate::soft_3d::FOCUS);
        widgets.hovered.bg_stroke = focus_outline;
        widgets.active.bg_stroke = focus_outline;
        widgets.open.bg_stroke = focus_outline;
        // egui opens the menu in a separate Area using the host's default style.
        // Carry this field's exact font and ink into its list as well.
        let popup_style = ui.style().clone();
        combo.show_ui(ui, |ui| {
            ui.set_style(popup_style);
            crate::soft_3d::paint(ui, menu_contents)
        })
    })
    .inner
}

/// A labelled drop-down list. When disabled it shows nothing, as its value is not in use.
fn combo_row<T: Copy + PartialEq>(
    ui: &mut Ui,
    label: &str,
    id: &str,
    value: &mut T,
    choices: &[T],
    text: impl Fn(T) -> String,
    enabled: bool,
) {
    ui.horizontal(|ui| {
        label_cell(ui, label);
        ui.add_enabled_ui(enabled, |ui| {
            let shown = if enabled { text(*value) } else { String::new() };
            outlined_dropdown(
                ui,
                ComboBox::from_id_salt(id)
                    .width(COMBO_WIDTH)
                    .selected_text(shown),
                |ui| {
                    for &choice in choices {
                        ui.selectable_value(value, choice, text(choice));
                    }
                },
            )
            .response
            .accessible_name(label);
        });
    });
}

/// Uploads a reduced copy of the page for the page list and preview.
fn rotation_button(ui: &mut Ui, enabled: bool, clockwise: bool, label: &str) -> bool {
    let response = ui
        .add_enabled(
            enabled,
            Button::new("").min_size(egui::vec2(34.0, 28.0) * HOLDING_BUTTON_SCALE),
        )
        .on_hover_text(label);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    let center = response.rect.center();
    let direction = if clockwise { 1.0 } else { -1.0 };
    let points: Vec<_> = (0..=16)
        .map(|step| {
            let angle = -2.0 + step as f32 * 0.31;
            center
                + egui::vec2(direction * angle.sin(), -angle.cos()) * (6.0 * HOLDING_BUTTON_SCALE)
        })
        .collect();
    let stroke = egui::Stroke::new(
        1.7 * HOLDING_BUTTON_SCALE,
        ui.style().interact(&response).fg_stroke.color,
    );
    if let [.., before, tip] = points.as_slice() {
        let back = (*before - *tip).normalized();
        let spread = egui::vec2(-back.y, back.x) * (2.6 * HOLDING_BUTTON_SCALE);
        for wing in [spread, -spread] {
            ui.painter().line_segment(
                [*tip, *tip + back * (4.0 * HOLDING_BUTTON_SCALE) + wing],
                stroke,
            );
        }
    }
    ui.painter().add(egui::Shape::line(points, stroke));
    response.clicked()
}

fn preview_texture(ctx: &Context, page: &Page, index: usize) -> TextureHandle {
    let small = &page.preview;
    let size = [small.width() as usize, small.height() as usize];
    let image = egui::ColorImage::from_rgb(size, small.as_raw());
    ctx.load_texture(format!("page-{index}"), image, egui::TextureOptions::LINEAR)
}

#[cfg(test)]
mod layout_tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};
    use openscan_core::settings::DialogLayout;

    struct NoHardware;
    impl scan_module::ScannerBackend for NoHardware {
        fn capabilities(&self) -> scan_module::Capabilities {
            scan_module::Capabilities {
                name: "test",
                driver_dialog: false,
                programmatic_settings: false,
                cancellation_note: "test",
            }
        }
        fn devices(&self) -> Result<Vec<scan_module::Device>, scan_module::ScanError> {
            Ok(Vec::new())
        }
        fn acquire(
            &self,
            _: &scan_module::ScanRequest,
            _: &CancellationToken,
            _: &mut dyn FnMut(scan_module::Progress),
        ) -> Result<scan_module::ScanBatch, scan_module::ScanError> {
            Err(scan_module::ScanError::Unsupported(
                "No hardware in layout tests".into(),
            ))
        }
    }

    fn settle_discovery(harness: &mut Harness<'_, App>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            harness.run_steps(1);
            if !harness.state().is_busy() {
                harness.run_steps(3);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "scanner discovery did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn test_app() -> App {
        let device = Device {
            backend: FILE_IMPORT_BACKEND,
            id: "import".to_owned(),
            name: "Image files (import)".to_owned(),
        };
        let settings = ScanSettings {
            device: device.key(),
            ocr: false,
            prompt_more_pages: true,
            ..Default::default()
        };
        let (events_tx, events_rx) = channel();
        App {
            models: PathBuf::new(),
            storage: std::env::temp_dir().join(format!("openscan-ui-{}", uuid::Uuid::new_v4())),
            session: None,
            host_events: Vec::new(),
            host_accept: false,
            scan_notes: false,
            initialized: true,
            discovery_pending: false,
            standalone: true,
            injected: Some(Arc::new(backend::native::NativeBackend(Box::new(
                NoHardware,
            )))),
            cancel_token: CancellationToken::default(),
            profile: ScanProfile::default(),
            startup_window_frames: 2,
            devices: vec![device],
            presets: PresetStore::default(),
            presets_path: PathBuf::new(),
            settings,
            settings_memory: None,
            ocr_engine: None,
            ocr_languages: Vec::new(),
            scan_open: false,
            presets_open: false,
            selected_preset: None,
            preset_editor: None,
            options: OptionWindows::default(),
            pages: Vec::new(),
            previews: Vec::new(),
            selected_page: 0,
            last_batch: None,
            review: Default::default(),
            events_tx,
            events_rx,
            busy: None,
            ask_more_pages: false,
            scan_progress: None,
            log: Vec::new(),
            status: "Ready".to_owned(),
            error: None,
        }
    }

    fn input_for_pixels(ctx: &Context, size: egui::Vec2) -> egui::RawInput {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                size / ctx.zoom_factor(),
            )),
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(1.0);
        input
    }

    fn wait_for_worker(app: &mut App, ctx: &Context) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while app.busy.is_some() {
            app.read_events(ctx);
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn selections_survive_cancel_and_module_restart_without_scanning() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();
        app.storage = dir.path().to_path_buf();
        app.settings_memory =
            Some(SettingsMemory::open(dir.path().join(settings_memory::FILE_NAME)).unwrap());
        app.scan_open = true;
        app.settings.sides = Sides::Both;
        app.settings.color_mode = ColorMode::Grayscale;
        app.settings.resolution = 600;
        app.settings.paper_size = PaperSize::A4;
        app.settings.optimize_opts.jpeg_quality = 73;
        app.settings.ocr_opts.language = "eng+fra".into();
        let expected = app.settings.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_ui_state(|ui, app: &mut App| app.show(ui), app);
        harness.run_steps(3);
        harness.get_by_label("Cancel").click();
        harness.run_steps(3);
        assert!(!harness.state().scan_open);
        assert!(harness.state().session.is_none());
        drop(harness);
        let reopened = App::new(dir.path().to_path_buf(), dir.path().join("models"));
        assert_eq!(reopened.settings(), &expected);
        assert!(reopened.error.is_none());
    }

    #[test]
    fn dropdown_menu_matches_the_selected_field_font_and_dark_ink() {
        fn appearance(output: &egui::FullOutput, label: &str) -> (egui::FontId, egui::Color32) {
            fn find(shape: &egui::Shape, label: &str) -> Option<(egui::FontId, egui::Color32)> {
                match shape {
                    egui::Shape::Text(text) if text.galley.job.text == label => {
                        let format = &text.galley.job.sections.first()?.format;
                        let color = text.override_text_color.unwrap_or(
                            if format.color == egui::Color32::PLACEHOLDER {
                                text.fallback_color
                            } else {
                                format.color
                            },
                        );
                        Some((format.font_id.clone(), color))
                    }
                    egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, label)),
                    _ => None,
                }
            }
            output
                .shapes
                .iter()
                .find_map(|shape| find(&shape.shape, label))
                .expect("Visible text")
        }
        let mut harness = Harness::builder()
            .with_size(egui::vec2(600.0, 400.0))
            .build_ui_state(
                |ui, value: &mut bool| {
                    configure_controls(ui);
                    outlined_dropdown(
                        ui,
                        ComboBox::from_id_salt("font-test").selected_text("Automatic"),
                        |ui| {
                            ui.selectable_value(value, true, "Popup choice");
                        },
                    )
                    .response
                    .accessible_name("Font test");
                },
                false,
            );
        harness.run_steps(4);
        let closed = appearance(harness.output(), "Automatic");
        harness
            .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Font test")
            .click();
        harness.run_steps(4);
        let popup = appearance(harness.output(), "Popup choice");
        assert_eq!(popup, closed);
        assert_eq!(popup.1, egui::Color32::from_rgb(24, 28, 34));
    }

    #[test]
    fn escape_closes_scan_dropdown_before_form() {
        let mut app = test_app();
        app.scan_open = true;
        app.settings.sides = Sides::Front;
        let expected = app.settings.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_ui_state(|ui, app: &mut App| app.show(ui), app);
        harness.run_steps(3);
        harness
            .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Sides:")
            .click();
        harness.run_steps(3);
        harness.get_by_label(Sides::Both.label());

        harness.key_press(egui::Key::Escape);
        harness.run_steps(3);
        assert!(
            harness.state().scan_open,
            "Escape should leave the form open"
        );
        assert!(harness.query_by_label(Sides::Both.label()).is_none());
        assert_eq!(harness.state().settings, expected);

        harness.key_press(egui::Key::Escape);
        harness.run_steps(3);
        assert!(!harness.state().scan_open);
    }

    #[test]
    fn holding_progress_shows_the_cleanup_stage_and_clears_on_failure() {
        let mut app = test_app();
        app.busy = Some("Scanning");
        let bounds = std::cell::Cell::new(None);
        let viewport_center = std::cell::Cell::new(egui::Pos2::ZERO);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_ui_state(
                |ui, app| {
                    app.show(ui);
                    viewport_center.set(ui.ctx().content_rect().center());
                    bounds.set(
                        ui.ctx()
                            .memory(|memory| memory.area_rect(Id::unique("scan_cleanup"))),
                    );
                },
                app,
            );
        send(
            &harness.state().events_tx,
            Event::ScanProgress(ScanProgress::Page {
                stage: openscan_core::cleanup::CleanupStage::Deskewing,
                page: 2,
                total: 4,
            }),
        );
        harness.run_steps(3);
        let dialog = harness.get_by_role(egui::accesskit::Role::Dialog);
        dialog.get_by_label("Deskewing page 2 of 4");
        dialog.get_by_label("Scan cleanup progress");
        let bounds = bounds.get().expect("cleanup popup should have a layout");
        assert!(
            bounds.width() < 340.0 && bounds.height() < 160.0,
            "{bounds:?}"
        );
        assert!(bounds.center().distance(viewport_center.get()) < 2.0);
        assert!(harness.state().is_busy());

        send(
            &harness.state().events_tx,
            Event::Failed("Scanner processing failed".into()),
        );
        harness.run_steps(3);
        assert!(harness.query_by_label("Scan cleanup progress").is_none());
        assert!(!harness.state().is_busy());
        assert_eq!(harness.state().error(), Some("Scanner processing failed"));
    }

    #[test]
    fn batch_prompt_scan_appends_and_done_only_returns_to_holding() {
        #[derive(Default)]
        struct Synthetic(std::sync::atomic::AtomicBool);
        impl scan_module::ScannerBackend for Synthetic {
            fn capabilities(&self) -> scan_module::Capabilities {
                NoHardware.capabilities()
            }
            fn devices(&self) -> scan_module::Result<Vec<scan_module::Device>> {
                Ok(vec![scan_module::Device {
                    id: "synthetic".into(),
                    name: "Synthetic".into(),
                }])
            }
            fn acquire(
                &self,
                request: &scan_module::ScanRequest,
                cancel: &CancellationToken,
                _: &mut dyn FnMut(scan_module::Progress),
            ) -> scan_module::Result<scan_module::ScanBatch> {
                cancel.check()?;
                std::fs::create_dir_all(&request.output_dir)?;
                let mut pages = Vec::new();
                let levels = if self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    [200, 75]
                } else {
                    [130, 25]
                };
                for level in levels {
                    let path = request.output_dir.join(format!("page-{level}.png"));
                    image::RgbImage::from_pixel(60, 80, image::Rgb([level, 80, 130]))
                        .save(&path)
                        .map_err(|error| scan_module::ScanError::Backend(error.to_string()))?;
                    pages.push(path);
                }
                Ok(scan_module::ScanBatch {
                    pages,
                    cancelled: false,
                    warning: None,
                    dpi: Some(300),
                })
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let ctx = Context::default();
        let mut app = test_app();
        app.storage = directory.path().to_path_buf();
        app.injected = Some(Arc::new(backend::native::NativeBackend(Box::new(
            Synthetic::default(),
        ))));
        app.devices = vec![Device {
            backend: "Native",
            id: "synthetic".into(),
            name: "Synthetic".into(),
        }];
        app.settings.device = app.devices[0].key();
        // Old profiles cannot suppress the new standard continuation step.
        app.settings.prompt_more_pages = false;
        app.host_accept = true;
        app.start_scan(&ctx, false);
        wait_for_worker(&mut app, &ctx);
        assert!(app.ask_more_pages);
        assert_eq!(app.pages.len(), 2);
        assert_eq!(app.pages[0].original.to_rgb8().get_pixel(0, 0)[0], 130);
        assert_eq!(app.pages[1].original.to_rgb8().get_pixel(0, 0)[0], 25);
        let first_batch = app.session.as_ref().unwrap().pages.clone();
        let bounds = std::cell::Cell::new(None);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_ui_state(
                |ui, app: &mut App| {
                    app.show(ui);
                    bounds.set(
                        ui.ctx()
                            .memory(|memory| memory.area_rect(Id::unique("more_pages"))),
                    );
                },
                app,
            );
        harness.run_steps(3);
        harness.get_by_label("Add More Pages and Press Scan or Done if Complete");
        let bounds = bounds.get().expect("prompt should be laid out");
        assert!(
            bounds.width() < 320.0 && bounds.height() < 150.0,
            "{bounds:?}"
        );
        harness
            .get_by_role(egui::accesskit::Role::Dialog)
            .get_by_role_and_label(egui::accesskit::Role::Button, "Scan")
            .click();
        settle_discovery(&mut harness);
        let order: Vec<_> = harness
            .state()
            .pages
            .iter()
            .map(|page| page.original.to_rgb8().get_pixel(0, 0)[0])
            .collect();
        assert_eq!(order, [130, 25, 200, 75]);
        assert_eq!(
            harness.state().session.as_ref().unwrap().pages[..2],
            first_batch
        );
        assert!(harness.state().ask_more_pages);
        harness
            .get_by_role(egui::accesskit::Role::Dialog)
            .get_by_role_and_label(egui::accesskit::Role::Button, "Done")
            .click();
        harness.run_steps(4);
        assert!(!harness.state().ask_more_pages && !harness.state().scan_open);
        assert!(!harness.state().is_busy());
        assert_eq!(harness.state().pages.len(), 4);
        assert!(
            harness.state().host_events.is_empty(),
            "Done must not export or accept the document before review"
        );
        let held = harness.state().session.as_ref().unwrap();
        assert_eq!(ScanSession::load(&held.directory).unwrap().pages.len(), 4);
        let path = held.directory.clone();
        harness.state_mut().open_session(path);
        settle_discovery(&mut harness);
        assert!(
            !harness.state().ask_more_pages,
            "Reopening held pages is not a new scan"
        );
    }

    #[test]
    fn discovery_keeps_remembered_identity_when_devices_move_or_disconnect() {
        let ctx = Context::default();
        let mut app = test_app();
        let first = Device {
            backend: FILE_IMPORT_BACKEND,
            id: "first".into(),
            name: "First".into(),
        };
        let second = Device {
            backend: FILE_IMPORT_BACKEND,
            id: "second".into(),
            name: "Second".into(),
        };
        app.settings.device = second.key();
        for devices in [
            vec![first.clone(), second.clone()],
            vec![second.clone(), first.clone()],
            vec![first],
        ] {
            app.events_tx
                .send(Event::Initialized(
                    devices,
                    Vec::new(),
                    PresetStore::default(),
                    None,
                    Vec::new(),
                ))
                .unwrap();
            app.read_events(&ctx);
            assert_eq!(app.settings.device, second.key());
        }
        assert!(app.device_for(&app.settings).is_none());
    }

    #[test]
    fn scan_more_preserves_pages_on_failure_then_done_saves_both_batches() {
        let directory = std::env::temp_dir().join(format!(
            "scan-module-ui-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let first = directory.join("first.png");
        let second = directory.join("second.png");
        let output = directory.join("both.pdf");
        for (path, start) in [(&first, 30), (&second, 90)] {
            let image = image::GrayImage::from_fn(180, 220, |x, y| {
                image::Luma([
                    if (start..start + 30).contains(&x) && (30..190).contains(&y) {
                        0
                    } else {
                        255
                    },
                ])
            });
            image.save(path).unwrap();
        }
        let original_first = std::fs::read(&first).unwrap();
        let original_second = std::fs::read(&second).unwrap();
        let ctx = Context::default();
        let mut app = test_app();
        let device = app.devices[0].clone();

        app.start_scan_job(&ctx, false, device.clone(), vec![first.clone()]);
        wait_for_worker(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.pages.len(), 1);
        assert_eq!(app.previews.len(), 1);
        assert_eq!(app.status, "1 page(s) ready");
        let held = app.pages[0].image.clone();

        app.start_scan_job(
            &ctx,
            true,
            device.clone(),
            vec![directory.join("missing.png")],
        );
        wait_for_worker(&mut app, &ctx);
        assert!(app.error.take().is_some());
        assert_eq!(app.pages.len(), 1);
        assert_eq!(app.pages[0].image, held);

        app.start_scan_job(&ctx, true, device.clone(), vec![second.clone()]);
        // A second click during acquisition must not clear or start another document.
        app.start_scan_job(&ctx, false, device, vec![first.clone()]);
        wait_for_worker(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.pages.len(), 2);
        assert_eq!(app.previews.len(), 2);
        assert_eq!(app.pages[0].image, held);
        assert_ne!(app.pages[1].image, held);
        assert_eq!(app.status, "2 page(s) ready");
        assert!(
            !output.exists(),
            "scanning must wait for Done before saving"
        );

        let retained_session = app.session.clone().unwrap();
        app.start_save_job(&ctx, Target::NewPdf(output.clone()));
        wait_for_worker(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(lopdf::Document::load(&output).unwrap().get_pages().len(), 2);
        assert!(app.pages.is_empty() && app.session().is_none());
        app.open_session(retained_session.directory);
        wait_for_worker(&mut app, &ctx);
        assert_eq!(app.pages.len(), 2);
        assert_eq!(app.pages[0].image, held);
        assert_eq!(std::fs::read(&first).unwrap(), original_first);
        assert_eq!(std::fs::read(&second).unwrap(), original_second);
        // The same Done button hands a durable session to embedded hosts.
        app.host_accept = true;
        app.start_save(&ctx);
        wait_for_worker(&mut app, &ctx);
        let accepted = app
            .take_events()
            .into_iter()
            .find_map(|e| match e {
                OpenScanEvent::Accepted(session) => Some(session),
                _ => None,
            })
            .expect("Done must notify the host");
        assert_eq!(accepted.pages.len(), 2);
        assert!(
            openscan_core::session::settings(&accepted)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            std::fs::read(accepted.resolve(&accepted.pages[0].original_path).unwrap()).unwrap(),
            original_first
        );
        std::fs::remove_dir_all(&app.storage).unwrap();
        for path in [first, second, output] {
            std::fs::remove_file(path).unwrap();
        }
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn holding_row_rotates_and_removes_the_selected_page() {
        let dir = tempfile::tempdir().unwrap();
        let page = Page::from_image(image::GrayImage::new(60, 80).into(), 300);
        let session =
            openscan_core::session::append(dir.path(), None, &[page.clone(), page.clone()])
                .unwrap();
        let original = session.resolve(&session.pages[0].original_path).unwrap();
        let original_bytes = std::fs::read(&original).unwrap();
        let mut app = test_app();
        app.session = Some(session);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1100.0, 780.0))
            .build_ui_state(
                |ui, app: &mut App| {
                    if app.previews.is_empty() && app.session.as_ref().unwrap().pages.len() == 2 {
                        app.receive_pages(ui.ctx(), vec![page.clone(), page.clone()]);
                    }
                    app.show(ui);
                },
                app,
            );
        for (button, angle, size) in [
            ("Rotate left", 270, (80, 60)),
            ("Rotate right", 0, (60, 80)),
        ] {
            harness.get_by_label(button).click();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                harness.run_steps(1);
                if harness.state().session.as_ref().unwrap().pages[0].rotation == angle {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let dir = &harness.state().session.as_ref().unwrap().directory;
            let reloaded = ScanSession::load(dir).unwrap();
            let pages = openscan_core::session::pages(&reloaded).unwrap();
            assert_eq!((pages[0].image.width(), pages[0].image.height()), size);
            assert!(pages[0].image.as_luma8().is_some());
        }
        harness.get_by_label("Del").click();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while harness.state().pages.len() != 1 {
            harness.run_steps(1);
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let app = harness.state();
        assert_eq!(app.previews.len(), 1);
        assert_eq!(
            ScanSession::load(&app.session.as_ref().unwrap().directory)
                .unwrap()
                .pages
                .len(),
            1
        );
        assert_eq!(std::fs::read(original).unwrap(), original_bytes);
    }

    #[test]
    fn restart_clears_every_batch_and_move_arrows_preserve_the_selected_page() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.png");
        image::RgbImage::from_pixel(60, 80, image::Rgb([30, 90, 140]))
            .save(&input)
            .unwrap();
        let ctx = Context::default();
        let mut app = test_app();
        app.storage = dir.path().join("sessions");
        let device = app.devices[0].clone();
        app.start_scan_job(&ctx, false, device.clone(), vec![input.clone()]);
        wait_for_worker(&mut app, &ctx);
        app.start_scan_job(
            &ctx,
            true,
            device.clone(),
            vec![input.clone(), input.clone()],
        );
        wait_for_worker(&mut app, &ctx);
        let previous = app.session.clone().unwrap();
        assert_eq!(previous.pages.len(), 3);
        let selected = previous.pages[app.selected_page].id.clone();
        app.move_page(&ctx, false);
        wait_for_worker(&mut app, &ctx);
        assert_eq!(app.selected_page, 0);
        assert_eq!(app.session.as_ref().unwrap().pages[0].id, selected);
        app.move_page(&ctx, true);
        wait_for_worker(&mut app, &ctx);
        assert_eq!(app.session.as_ref().unwrap().pages, previous.pages);
        assert_eq!(app.scan_label(), "Re-Scan");
        app.restart_scan_dialog();
        assert!(app.scan_open && app.discovery_pending);
        assert!(app.pages.is_empty() && app.previews.is_empty() && app.session.is_none());
        assert_eq!(app.selected_page, 0);
        assert_eq!(app.scan_label(), "Scan");
        assert_eq!(
            ScanSession::load(&previous.directory).unwrap().pages,
            previous.pages
        );
        // Discovery itself is covered separately; do not query physical scanners here.
        app.discovery_pending = false;
        app.start_scan_job(&ctx, false, device, vec![input]);
        wait_for_worker(&mut app, &ctx);
        assert_eq!(app.pages.len(), 1);
        assert_eq!(app.selected_page, 0);
        assert_ne!(app.session.as_ref().unwrap().directory, previous.directory);
    }

    #[test]
    fn rescan_replaces_the_latest_batch_and_accept_clears_only_that_session() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.png");
        image::RgbImage::from_pixel(100, 140, image::Rgb([255; 3]))
            .save(&input)
            .unwrap();
        let ctx = Context::default();
        let mut app = test_app();
        app.storage = dir.path().join("sessions");
        let device = app.devices[0].clone();
        assert_eq!(app.scan_label(), "Scan");
        app.start_scan_job(&ctx, false, device.clone(), vec![input.clone()]);
        wait_for_worker(&mut app, &ctx);
        let first_session = app.session.clone().unwrap();
        assert_eq!(app.scan_label(), "Re-Scan");
        app.start_scan_job(
            &ctx,
            true,
            device.clone(),
            vec![input.clone(), input.clone()],
        );
        wait_for_worker(&mut app, &ctx);
        assert_eq!(app.pages.len(), 3);
        assert!(
            !app.complete_accept(&first_session),
            "A stale host acknowledgement must not discard newly appended pages"
        );
        let old = app.session.clone().unwrap();
        let discarded = old.resolve(&old.pages[1].image_path).unwrap();
        app.start_scan_job(
            &ctx,
            false,
            device.clone(),
            vec![dir.path().join("missing.png")],
        );
        wait_for_worker(&mut app, &ctx);
        assert!(app.error.take().is_some());
        assert_eq!(app.pages.len(), 3);
        assert!(discarded.is_file());
        app.start_scan_job(&ctx, false, device, vec![input.clone()]);
        wait_for_worker(&mut app, &ctx);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.pages.len(), 2);
        assert_eq!(app.previews.len(), 2);
        assert_eq!(app.selected_page, 1);
        let accepted = app.session.clone().unwrap();
        assert_eq!(accepted.pages[0].id, first_session.pages[0].id);
        assert!(
            !discarded.exists(),
            "Replaced scan files must be removed after the replacement is committed"
        );
        assert!(input.is_file(), "Imported source files are never deleted");
        assert!(app.complete_accept(&accepted));
        assert!(app.session().is_none() && app.pages.is_empty() && app.previews.is_empty());
        assert_eq!(app.scan_label(), "Scan");
        assert!(
            ScanSession::load(&accepted.directory).is_ok(),
            "Done clears the workspace while retaining recovery files"
        );
    }

    #[test]
    fn imports_keep_file_order_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Context::default();
        let mut app = test_app();
        app.storage = dir.path().join("sessions");
        let inputs: Vec<_> = (1..=3)
            .map(|n| {
                let path = dir.path().join(format!("page-{n}.png"));
                image::RgbImage::from_pixel(24, 32, image::Rgb([n * 50, 80, 140]))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();
        let device = app.devices[0].clone();
        app.start_scan_job(&ctx, false, device.clone(), inputs.clone());
        wait_for_worker(&mut app, &ctx);
        let before = app.session.clone().unwrap();
        app.start_scan_job(&ctx, true, device, vec![inputs[0].clone()]);
        wait_for_worker(&mut app, &ctx);
        assert_eq!(app.pages.len(), 4);
        assert_eq!(&app.session.as_ref().unwrap().pages[..3], &before.pages);
        for (page, input) in before.pages.iter().zip(inputs) {
            assert_eq!(
                std::fs::read(before.resolve(&page.original_path).unwrap()).unwrap(),
                std::fs::read(input).unwrap()
            );
        }
    }

    #[test]
    fn scan_review_zoom_changes_display_without_modifying_scan_pixels() {
        let ctx = Context::default();
        let mut app = test_app();
        app.scan_open = false;
        let page = Page::from_image(
            image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                2000,
                2800,
                image::Rgb([255; 3]),
            )),
            300,
        );
        let original = page.image.clone();
        app.receive_pages(&ctx, vec![page]);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_ui_state(|ui, app| app.show(ui), app);
        harness.run_steps(5);
        let initial_width = harness.get_by_label("Scanned page preview").rect().width();
        assert!((initial_width - 620.0).abs() < 2.0, "{initial_width}");
        assert!(harness.query_by_label("Convert2txt").is_none());
        harness.state_mut().enable_convert2txt();
        harness.run_steps(3);
        harness.get_by_label("Convert2txt");
        assert!(harness.query_by_label("Scan Note").is_none());
        harness.get_by_label("Fit scanned page").click();
        harness.run_steps(3);
        let fit = harness.get_by_label("Scanned page preview").rect();
        let fit_width = fit.width();
        assert!(harness.query_by_label("Magnifier (250%)").is_none());
        harness.hover_at(fit.center());
        harness.run_steps(3);
        assert_eq!(
            harness.output().platform_output.cursor_icon,
            egui::CursorIcon::None
        );
        assert_eq!(harness.get_by_label("Scanned page preview").rect(), fit);
        harness.hover_at(egui::pos2(1.0, 1.0));
        harness.run_steps(3);
        assert_ne!(
            harness.output().platform_output.cursor_icon,
            egui::CursorIcon::None
        );
        harness.get_by_label("Scan preview actual size").click();
        harness.run_steps(3);
        let actual_width = harness.get_by_label("Scanned page preview").rect().width();
        assert!(actual_width > fit_width * 2.0);
        harness.get_by_label("Zoom in scanned page").click();
        harness.run_steps(3);
        assert!(harness.get_by_label("Scanned page preview").rect().width() > actual_width);
        harness.get_by_label("Fit scanned page").click();
        harness.run_steps(3);
        assert!(
            (harness.get_by_label("Scanned page preview").rect().width() - fit_width).abs() < 2.0
        );
        assert_eq!(harness.state().pages[0].image.as_ref(), original.as_ref());
    }

    #[test]
    fn interface_defaults_to_110_percent_text_and_buttons() {
        let ctx = Context::default();
        let zoom = ctx.zoom_factor();
        let mut sizes = Vec::new();
        let mut output = ctx.run_ui(input_for_pixels(&ctx, egui::vec2(1280.0, 720.0)), |ui| {
            let base = egui::Style::default();
            for scaled in [false, true] {
                ui.scope(|ui| {
                    ui.set_style(base.clone());
                    if scaled {
                        configure_controls(ui);
                    }
                    sizes.push((
                        egui::TextStyle::Button.resolve(ui.style()).size,
                        ui.spacing().interact_size,
                    ));
                });
            }
        });
        output.textures_delta.clear();
        assert_eq!(sizes[1].0, sizes[0].0 * 1.1);
        assert_eq!(sizes[1].1, sizes[0].1 * 1.1);
        assert_eq!(ctx.zoom_factor(), zoom);
    }

    #[test]
    fn holding_window_uses_65_percent_of_monitor_only_after_initial_zoom_settles() {
        let ctx = Context::default();
        let mut app = test_app();
        let mut input = input_for_pixels(&ctx, egui::vec2(1100.0, 780.0));
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .monitor_size = Some(egui::vec2(1920.0, 1080.0));
        let mut output = ctx.run_pass(input.clone(), |ctx| app.size_initial_window(ctx));
        output.textures_delta.clear();
        assert!(
            !output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::InnerSize(_)))
        );
        let mut output = ctx.run_pass(input.clone(), |ctx| app.size_initial_window(ctx));
        output.textures_delta.clear();
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands.contains(&egui::ViewportCommand::InnerSize(egui::vec2(1248.0, 702.0))));
        assert!(commands.contains(&egui::ViewportCommand::Maximized(false)));
        let mut output = ctx.run_pass(input, |ctx| app.size_initial_window(ctx));
        output.textures_delta.clear();
        assert!(
            !output.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::InnerSize(_)))
        );
    }

    fn visible_text_bounds(output: &egui::FullOutput, label: &str) -> egui::Rect {
        fn find(shape: &egui::Shape, label: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == label => {
                    Some(text.galley.rect.translate(text.pos.to_vec2()))
                }
                egui::Shape::Vec(shapes) => {
                    shapes.iter().rev().find_map(|shape| find(shape, label))
                }
                _ => None,
            }
        }
        let (bounds, clip) = output
            .shapes
            .iter()
            .rev()
            .find_map(|shape| find(&shape.shape, label).map(|bounds| (bounds, shape.clip_rect)))
            .unwrap_or_else(|| panic!("missing label: {label}"));
        assert!(
            clip.expand(1.0).contains_rect(bounds),
            "{label} is clipped: {bounds:?} beyond {clip:?}"
        );
        bounds
    }

    #[test]
    fn scan_dialog_fits_small_and_full_hd_screens_with_either_legacy_preference() {
        for (pixels, zoom) in [
            (egui::vec2(960.0, 460.0), 1.1),
            (egui::vec2(1280.0, 720.0), 2.0),
            (egui::vec2(1920.0, 1080.0), 2.0),
        ] {
            for layout in [DialogLayout::Classic, DialogLayout::Compact] {
                let ctx = Context::default();
                configure_interface(&ctx);
                // Larger user-selected zoom still needs reachable footer actions.
                ctx.set_zoom_factor(zoom);
                let mut app = test_app();
                app.scan_open = true;
                app.presets.layout = layout;
                let mut output = egui::FullOutput::default();
                for _ in 0..4 {
                    output.textures_delta.clear();
                    output = ctx.run_ui(input_for_pixels(&ctx, pixels), |ui| {
                        ui.scope(|ui| {
                            configure_controls(ui);
                            app.main_window(ui);
                        });
                        app.scan_dialog(ui.ctx());
                    });
                }
                output.textures_delta.clear();
                let more = visible_text_bounds(&output, "Scan more Pages");
                let done = visible_text_bounds(&output, "Done");
                assert!(more.right() < done.left());
                assert!((more.center().y - done.center().y).abs() < 1.0);
                visible_text_bounds(&output, "Scan");
                visible_text_bounds(&output, "Cancel");
                // Old preset files may still store Compact. Only the single
                // scan dialog is shown, without changing their scan settings.
                visible_text_bounds(&output, "Manage Presets...");
                let id = "scan_dialog";
                let bounds = ctx
                    .memory(|memory| memory.area_rect(Id::unique(id)))
                    .unwrap();
                assert!(
                    ctx.content_rect().expand(1.0).contains_rect(bounds),
                    "{layout:?} at {pixels:?}: {bounds:?} beyond {:?}",
                    ctx.content_rect()
                );
            }
        }
    }

    #[test]
    fn long_scanner_names_stay_clear_of_advanced_options() {
        for name in [
            "HP8C8647 (HP Smart Tank 7600 series)".to_owned(),
            format!("Office scanner {}", "long device name ".repeat(14)),
        ] {
            let device = Device {
                backend: "sane",
                id: "net:office:scanner".to_owned(),
                name,
            };
            let mut settings = ScanSettings {
                device: device.key(),
                ..Default::default()
            };
            let devices = vec![device];
            let mut harness = Harness::builder()
                .with_size(egui::vec2(1100.0, 780.0))
                .build_ui(move |ui| {
                    show_modal(ui.ctx(), Id::unique("layout-regression"), |ui| {
                        title_bar(ui, "Scan");
                        let mut requests = FormRequests::default();
                        settings_form(ui, &mut settings, &devices, true, &mut requests);
                    });
                });
            harness.run();
            let scanner = harness
                .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Scanner")
                .rect();
            let advanced = harness.get_by_label("Advanced Options...").rect();
            assert!(
                scanner.right() + 4.0 <= advanced.left(),
                "Scanner {scanner:?} overlaps Advanced Options {advanced:?}"
            );
            assert!((scanner.center().y - advanced.center().y).abs() < 2.0);
            assert!(scanner.width() <= COMBO_WIDTH + 1.0);
            for label in [
                "Sides:",
                "Source:",
                "Color Mode:",
                "Paper Size:",
                "Resolution:",
            ] {
                let below = harness
                    .get_by_role_and_label(egui::accesskit::Role::ComboBox, label)
                    .rect();
                assert!(
                    (scanner.left() - below.left()).abs() < 1.0
                        && (scanner.right() - below.right()).abs() < 1.0,
                    "Scanner {scanner:?} is not aligned with {label} {below:?}"
                );
            }
        }
    }

    #[test]
    fn scan_dialog_is_visible_and_cancellable_while_scanners_refresh() {
        let mut app = test_app();
        app.scan_open = true;
        // Hold the worker result back deterministically: a slow device search
        // must never hide the acquisition form or prevent Cancel.
        app.busy = Some("Finding scanners");
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_ui_state(|ui, app: &mut App| app.show(ui), app);
        harness.run_steps(3);
        harness.get_by_label("Configure scanner");
        harness.get_by_label("Refreshing scanners…");
        assert!(harness.state().is_busy());
        harness.get_by_label("Cancel").click();
        harness.run_steps(3);
        assert!(!harness.state().scan_open);
        let app = harness.state();
        app.events_tx
            .send(Event::Initialized(
                app.devices.clone(),
                Vec::new(),
                app.presets.clone(),
                None,
                Vec::new(),
            ))
            .unwrap();
        harness.run_steps(3);
        assert!(!harness.state().is_busy());
        assert!(
            !harness.state().scan_open,
            "Discovery completion must not reopen a cancelled dialog"
        );
    }

    #[test]
    fn scan_page_and_button_reopen_the_single_dialog_after_cancel() {
        let mut app = test_app();
        app.standalone = false;
        app.presets.layout = DialogLayout::Compact;
        app.settings.resolution = 600;
        let settings = app.settings.clone();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1200.0, 800.0))
            .build_ui_state(
                |ui, app: &mut App| {
                    egui::Panel::top("host-toolbar").show(ui, |ui| {
                        if ui.button("Scan Page").clicked() {
                            app.open_scan_dialog();
                        }
                    });
                    app.show(ui);
                },
                app,
            );
        settle_discovery(&mut harness);
        // Every host command opens the dialog, including a second visit after Cancel.
        for _ in 0..2 {
            harness.get_by_label("Scan Page").click();
            settle_discovery(&mut harness);
            harness.get_by_label("Configure scanner");
            harness.get_by_label("Manage Presets...");
            assert!(harness.state().scan_open);
            harness.get_by_label("Cancel").click();
            settle_discovery(&mut harness);
            harness.run_steps(3);
            assert!(!harness.state().scan_open);
            assert_eq!(harness.state().settings, settings);
        }
        for removed in [
            "From Scanner     ",
            "Scan...",
            "Open saved pages...",
            "Manage Presets...",
            "Scan dialog: Layout 1",
            "Scan dialog: Layout 2",
        ] {
            assert!(harness.query_by_label(removed).is_none(), "{removed}");
        }
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Scan")
            .click();
        settle_discovery(&mut harness);
        assert!(harness.state().scan_open);
        assert_eq!(harness.state().settings, settings);
        assert!(harness.state().pages.is_empty());
        assert!(!harness.state().is_busy());
        harness.get_by_label("Manage Presets...").click();
        settle_discovery(&mut harness);
        harness.get_by_label("Manage Scan Presets");
    }
    #[test]
    #[ignore = "Optional wgpu render; set OPENSCAN_CAPTURE to a new output directory"]
    fn capture_accepted_interface() {
        let output = std::env::var_os("OPENSCAN_CAPTURE")
            .map(PathBuf::from)
            .expect("OPENSCAN_CAPTURE");
        std::fs::create_dir_all(&output).unwrap();
        for scan in [false, true] {
            let mut app = test_app();
            app.scan_open = scan;
            if !scan {
                let ctx = Context::default();
                app.receive_pages(
                    &ctx,
                    vec![Page::from_image(
                        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                            240,
                            320,
                            image::Rgb([240, 245, 250]),
                        )),
                        300,
                    )],
                );
            }
            let mut harness = egui_kittest::Harness::builder()
                .with_size(egui::vec2(1200.0, 800.0))
                .build_ui(move |ui| app.show(ui));
            harness.run_steps(4);
            harness
                .render()
                .unwrap()
                .save(output.join(if scan { "scan.png" } else { "holding.png" }))
                .unwrap();
        }
    }
}
