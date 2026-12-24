#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod efu;
mod icons;
mod preview;
mod shell;
mod theme;
mod tray;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anything_core::{SearchIndex, SizeDisplayUnit, format_size, format_size_with_unit, format_unix_secs};
use anything_ipc::{
    IpcDiskUsageEntry, IpcDupeMode, IpcDuplicateGroup, IpcExportFormat, IpcRequest, IpcResponse, IpcRow,
    IpcSearchModes, IpcSortDir, IpcSortField, connect_and_send,
};
use anything_query::{
    MAX_DISPLAY_HITS, QueryOptions, compute_all_folder_totals, execute_query, find_duplicates,
    query_disk_usage,
};
use eframe::egui::{self, Color32, CornerRadius, Key, Pos2, Rect, Stroke, Vec2};
use egui_extras::{Column, TableBuilder};
use regex::RegexBuilder;

use crate::config::{
    AppConfig, Bookmark, CustomFilter, HotkeyChoice, ThemeKind, default_custom_filters, default_excludes,
};
use crate::icons::{
    app_icon_data, paint_search_icon, paint_sort_chevron, paint_status_dot, paint_typed_entry_icon,
};
use crate::preview::{ItemPreview, PreviewWorker};
use crate::theme::{ThemePalette, apply_theme, install_fonts};
use crate::tray::{TrayEvent, TrayHost, acquire_single_instance};

pub const APP_ID: &str = "com.hrshd1eux.anything";
const PAGE_WINDOW: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppView {
    Search,
    DiskUsage,
    Duplicates,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeFilter {
    All,
    Folders,
    Files,
    Documents,
    Images,
    Audio,
    Video,
    Archives,
    Code,
}

impl TypeFilter {
    const ALL: [TypeFilter; 9] = [
        TypeFilter::All,
        TypeFilter::Folders,
        TypeFilter::Files,
        TypeFilter::Documents,
        TypeFilter::Images,
        TypeFilter::Audio,
        TypeFilter::Video,
        TypeFilter::Archives,
        TypeFilter::Code,
    ];

    fn label(self) -> &'static str {
        match self {
            TypeFilter::All => "全部",
            TypeFilter::Folders => "文件夹",
            TypeFilter::Files => "文件",
            TypeFilter::Documents => "文档",
            TypeFilter::Images => "图片",
            TypeFilter::Audio => "音频",
            TypeFilter::Video => "视频",
            TypeFilter::Archives => "压缩包",
            TypeFilter::Code => "代码",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            TypeFilter::All => "",
            TypeFilter::Folders => "dir:",
            TypeFilter::Files => "file:",
            TypeFilter::Documents => "ext:pdf;doc;docx;txt;md;rtf;odt;xlsx;csv;pptx",
            TypeFilter::Images => "ext:png;jpg;jpeg;webp;gif;bmp;svg;ico;tiff",
            TypeFilter::Audio => "ext:mp3;wav;flac;aac;ogg;m4a;opus",
            TypeFilter::Video => "ext:mp4;mkv;avi;mov;webm;wmv",
            TypeFilter::Archives => "ext:zip;7z;rar;tar;gz;xz;zst",
            TypeFilter::Code => "ext:rs;py;ts;tsx;js;jsx;c;cpp;h;hpp;go;java;cs;toml;json;yaml;sql",
        }
    }
}

#[derive(Clone)]
enum WorkerReq {
    Search {
        generation: u64,
        effective_query: String,
        sort_field: IpcSortField,
        sort_dir: IpcSortDir,
        fuzzy: bool,
        modes: IpcSearchModes,
        excludes: Vec<String>,
        offset: usize,
        limit: usize,
    },
    DiskUsage {
        parent_entry_id: Option<u32>,
    },
    Duplicates {
        query: String,
        excludes: Vec<String>,
        mode: IpcDupeMode,
        max_groups: usize,
        max_hash_mb: u64,
    },
    GetIncludes,
    SetIncludes {
        paths: Vec<String>,
    },
    ExportQuery {
        effective_query: String,
        sort_field: IpcSortField,
        sort_dir: IpcSortDir,
        fuzzy: bool,
        modes: IpcSearchModes,
        excludes: Vec<String>,
        format: IpcExportFormat,
        output_path: String,
    },
    GetHttpConfig,
    SetHttpConfig {
        enabled: bool,
        bind_addr: String,
    },
    GetEtpConfig,
    SetEtpConfig {
        enabled: bool,
        bind_addr: String,
    },
    OpenFileList(String),
    CloseFileList,
}

enum WorkerResp {
    Search {
        generation: u64,
        effective_query: String,
        sort_field: IpcSortField,
        sort_dir: IpcSortDir,
        fuzzy: bool,
        modes: IpcSearchModes,
        offset: usize,
        total_indexed: usize,
        total_hits: usize,
        elapsed_us: u64,
        rows: Vec<IpcRow>,
        indexing: bool,
        error: Option<String>,
    },
    DiskUsage {
        current_entry_id: Option<u32>,
        current_path: String,
        parent_entry_id: Option<u32>,
        total_size: u64,
        elapsed_us: u64,
        items: Vec<IpcDiskUsageEntry>,
        error: Option<String>,
    },
    Duplicates {
        total_groups: usize,
        total_wasted_bytes: u64,
        elapsed_us: u64,
        groups: Vec<IpcDuplicateGroup>,
        error: Option<String>,
    },
    Includes {
        paths: Vec<String>,
        added_entries: usize,
        error: Option<String>,
    },
    Exported {
        exported_count: usize,
        elapsed_us: u64,
        output_path: String,
        error: Option<String>,
    },
    HttpConfig {
        enabled: bool,
        bind_addr: String,
        running: bool,
        error: Option<String>,
    },
    EtpConfig {
        enabled: bool,
        bind_addr: String,
        running: bool,
        error: Option<String>,
    },
    FileListStatus {
        path: Option<String>,
        entries: usize,
        error: Option<String>,
    },
}

struct DaemonStatusInfo {
    total_indexed: usize,
    volumes: Vec<String>,
    indexing: bool,
    memory_mb: f64,
    revision: u64,
    error: Option<String>,
}

struct DiskUsageState {
    loading: bool,
    current_entry_id: Option<u32>,
    current_path: String,
    parent_entry_id: Option<u32>,
    total_size: u64,
    elapsed_us: u64,
    items: Arc<Vec<IpcDiskUsageEntry>>,
    error: Option<String>,
}

impl Default for DiskUsageState {
    fn default() -> Self {
        Self {
            loading: false,
            current_entry_id: None,
            current_path: "全部磁盘".into(),
            parent_entry_id: None,
            total_size: 0,
            elapsed_us: 0,
            items: Arc::new(Vec::new()),
            error: None,
        }
    }
}

struct DuplicatesState {
    loading: bool,
    limit_to_search: bool,
    scanned: bool,
    mode: IpcDupeMode,
    max_groups: usize,
    max_hash_mb: u64,
    total_groups: usize,
    total_wasted_bytes: u64,
    elapsed_us: u64,
    groups: Arc<Vec<IpcDuplicateGroup>>,
    error: Option<String>,
}

impl Default for DuplicatesState {
    fn default() -> Self {
        Self {
            loading: false,
            limit_to_search: true,
            scanned: false,
            mode: IpcDupeMode::SameSizeAndName,
            max_groups: 500,
            max_hash_mb: 2048,
            total_groups: 0,
            total_wasted_bytes: 0,
            elapsed_us: 0,
            groups: Arc::new(Vec::new()),
            error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Csv,
    Efu,
    Txt,
    M3u8,
    Json,
}

impl ExportFormat {
    fn ext(self) -> &'static str {
        match self {
            ExportFormat::Csv => "csv",
            ExportFormat::Efu => "efu",
            ExportFormat::Txt => "txt",
            ExportFormat::M3u8 => "m3u8",
            ExportFormat::Json => "json",
        }
    }

    fn to_ipc(self) -> IpcExportFormat {
        match self {
            ExportFormat::Csv => IpcExportFormat::Csv,
            ExportFormat::Efu => IpcExportFormat::Efu,
            ExportFormat::Txt => IpcExportFormat::Txt,
            ExportFormat::M3u8 => IpcExportFormat::M3u8,
            ExportFormat::Json => IpcExportFormat::Json,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameCaseMode {
    Keep,
    Lower,
    Upper,
}

#[derive(Clone)]
struct BatchRenameState {
    /// `(full_path, original_name)` pairs.
    items: Vec<(String, String)>,
    find: String,
    replace: String,
    use_regex: bool,
    prefix: String,
    suffix: String,
    counter_start: u32,
    counter_pad: usize,
    case_mode: RenameCaseMode,
}

struct SearchApp {
    config: AppConfig,
    pal: ThemePalette,
    view: AppView,
    query: String,
    type_filter: TypeFilter,
    active_custom_filter: Option<usize>,
    fuzzy_mode: bool,
    search_modes: IpcSearchModes,
    sort_field: IpcSortField,
    sort_dir: IpcSortDir,
    generation: u64,
    last_applied_generation: u64,

    total_indexed: usize,
    total_hits: usize,
    elapsed_us: u64,
    indexing: bool,
    status_error: Option<String>,
    is_standalone_walk: bool,

    cached_offset: usize,
    cached_rows: Vec<IpcRow>,
    selected_idx: Option<usize>,
    selection_anchor: Option<usize>,
    selected_rows: BTreeSet<usize>,
    hovered_row: Option<usize>,
    scroll_to_selected: bool,

    show_details_pane: bool,
    show_status_dialog: bool,
    show_excludes_dialog: bool,
    show_bookmarks_dialog: bool,
    show_custom_filters_dialog: bool,
    show_options_dialog: bool,
    settings_page: usize,
    show_help_dialog: bool,
    show_export_dialog: bool,
    show_efu_dialog: bool,

    new_exclude_draft: String,
    new_bookmark_name: String,
    new_filter_name: String,
    new_filter_query: String,
    new_include_draft: String,
    include_paths: Vec<String>,
    includes_loading: bool,
    export_path_draft: String,
    export_format: ExportFormat,
    export_loading: bool,
    efu_path_draft: String,
    active_efu_path: Option<String>,
    http_enabled: bool,
    http_bind_addr: String,
    http_running: bool,
    etp_enabled: bool,
    etp_bind_addr: String,
    etp_running: bool,
    daemon_status: Option<DaemonStatusInfo>,

    rename_target: Option<(String, String)>,
    rename_needs_focus: bool,
    batch_rename: Option<BatchRenameState>,
    rename_undo_stack: Vec<Vec<(String, String)>>,
    delete_targets: Vec<(String, String)>,
    toast: Option<(String, Instant)>,

    disk_usage: DiskUsageState,
    duplicates: DuplicatesState,

    preview_cache: Option<ItemPreview>,
    preview_worker: PreviewWorker,
    tray_host: TrayHost,
    window_visible: bool,
    applied_initial_topmost: bool,
    rev_rx: Receiver<(u64, bool)>,
    last_seen_revision: u64,
    last_auto_refresh: Instant,
    in_flight_window: Option<(usize, usize)>,

    req_tx: Sender<WorkerReq>,
    res_rx: Receiver<WorkerResp>,
    focus_search: bool,
    blur_search: bool,
    search_has_focus: bool,
    search_widget_id: Option<egui::Id>,
}

struct LaunchOptions {
    initial_query: Option<String>,
    initial_view: AppView,
    theme_override: Option<ThemeKind>,
}

impl SearchApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        local_index: Option<Arc<SearchIndex>>,
        launch: LaunchOptions,
    ) -> Self {
        let mut config = AppConfig::load();
        if let Some(t) = launch.theme_override {
            config.theme = t;
        }
        install_fonts(&cc.egui_ctx);
        let pal = apply_theme(&cc.egui_ctx, config.theme);

        let is_standalone_walk = local_index.is_some();
        let (req_tx, req_rx) = mpsc::channel::<WorkerReq>();
        let (res_tx, res_rx) = mpsc::channel::<WorkerResp>();
        let (rev_tx, rev_rx) = mpsc::channel::<(u64, bool)>();
        let ctx_clone = cc.egui_ctx.clone();
        let ctx_rev = cc.egui_ctx.clone();

        std::thread::Builder::new()
            .name("anything-query-worker".into())
            .spawn(move || worker_loop(req_rx, res_tx, ctx_clone, local_index))
            .expect("spawn query worker");

        if !is_standalone_walk {
            std::thread::Builder::new()
                .name("anything-rev-poller".into())
                .spawn(move || {
                    let mut last_rev = 0u64;
                    let mut was_online = false;
                    loop {
                        std::thread::sleep(Duration::from_millis(5000));
                        match connect_and_send(&IpcRequest::Status) {
                            Ok(IpcResponse::Status { revision, .. }) => {
                                if !was_online || (revision != 0 && revision != last_rev) {
                                    was_online = true;
                                    last_rev = revision;
                                    if rev_tx.send((revision, true)).is_err() {
                                        break;
                                    }
                                    ctx_rev.request_repaint();
                                }
                            }
                            _ => {
                                was_online = false;
                            }
                        }
                    }
                })
                .expect("spawn revision poller");
        }

        let preview_worker = PreviewWorker::spawn(cc.egui_ctx.clone());
        let tray_host = TrayHost::spawn(cc.egui_ctx.clone(), config.hotkey);
        let default_export = std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("Desktop")
            .join("anything_export.csv")
            .to_string_lossy()
            .into_owned();

        let mut app = Self {
            config,
            pal,
            view: launch.initial_view,
            query: launch.initial_query.unwrap_or_default(),
            type_filter: TypeFilter::All,
            active_custom_filter: None,
            fuzzy_mode: false,
            search_modes: IpcSearchModes::default(),
            sort_field: IpcSortField::Name,
            sort_dir: IpcSortDir::Asc,
            generation: 0,
            last_applied_generation: 0,
            total_indexed: 0,
            total_hits: 0,
            elapsed_us: 0,
            indexing: false,
            status_error: None,
            is_standalone_walk,
            cached_offset: 0,
            cached_rows: Vec::new(),
            selected_idx: None,
            selection_anchor: None,
            selected_rows: BTreeSet::new(),
            hovered_row: None,
            scroll_to_selected: false,
            show_details_pane: false,
            show_status_dialog: false,
            show_excludes_dialog: false,
            show_bookmarks_dialog: false,
            show_custom_filters_dialog: false,
            show_options_dialog: false,
            settings_page: 0,
            show_help_dialog: false,
            show_export_dialog: false,
            show_efu_dialog: false,
            new_exclude_draft: String::new(),
            new_bookmark_name: String::new(),
            new_filter_name: String::new(),
            new_filter_query: String::new(),
            new_include_draft: String::new(),
            include_paths: Vec::new(),
            includes_loading: false,
            export_path_draft: default_export,
            export_format: ExportFormat::Csv,
            export_loading: false,
            efu_path_draft: String::new(),
            active_efu_path: None,
            http_enabled: false,
            http_bind_addr: "127.0.0.1:8088".into(),
            http_running: false,
            etp_enabled: false,
            etp_bind_addr: "127.0.0.1:2121".into(),
            etp_running: false,
            daemon_status: None,
            rename_target: None,
            rename_needs_focus: false,
            batch_rename: None,
            rename_undo_stack: Vec::new(),
            delete_targets: Vec::new(),
            toast: None,
            disk_usage: DiskUsageState::default(),
            duplicates: DuplicatesState::default(),
            preview_cache: None,
            preview_worker,
            tray_host,
            window_visible: true,
            applied_initial_topmost: false,
            rev_rx,
            last_seen_revision: 0,
            last_auto_refresh: Instant::now(),
            in_flight_window: None,
            req_tx,
            res_rx,
            focus_search: true,
            blur_search: false,
            search_has_focus: true,
            search_widget_id: None,
        };
        match app.view {
            AppView::Search => {
                app.select_single_row(Some(0));
                app.dispatch_fetch(0);
            }
            AppView::DiskUsage => app.dispatch_disk_usage(None),
            AppView::Duplicates => app.dispatch_duplicates(),
        }
        app
    }

    fn set_theme(&mut self, ctx: &egui::Context, kind: ThemeKind) {
        self.config.theme = kind;
        self.pal = apply_theme(ctx, kind);
        self.config.save();
    }

    fn set_always_on_top(&mut self, ctx: &egui::Context, on_top: bool) {
        self.config.always_on_top = on_top;
        self.config.save();
        ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(if on_top {
            egui::WindowLevel::AlwaysOnTop
        } else {
            egui::WindowLevel::Normal
        }));
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn active_filter_label(&self) -> Option<String> {
        if let Some(idx) = self.active_custom_filter {
            if let Some(cf) = self.config.custom_filters.get(idx) {
                return Some(format!("类型 · {}", cf.name));
            }
        }
        if self.type_filter != TypeFilter::All {
            return Some(format!("类型 · {}", self.type_filter.label()));
        }
        None
    }

    fn has_active_narrowing(&self) -> bool {
        self.active_custom_filter.is_some()
            || self.type_filter != TypeFilter::All
            || self.fuzzy_mode
            || self.search_modes != IpcSearchModes::default()
    }

    fn reset_active_filters(&mut self) {
        self.type_filter = TypeFilter::All;
        self.active_custom_filter = None;
        self.fuzzy_mode = false;
        self.search_modes = IpcSearchModes::default();
        self.select_single_row(Some(0));
        self.dispatch_fetch(0);
    }

    fn effective_query(&self) -> String {
        let prefix = if let Some(idx) = self.active_custom_filter {
            self.config
                .custom_filters
                .get(idx)
                .map(|f| f.query.as_str())
                .unwrap_or("")
        } else {
            self.type_filter.prefix()
        };
        let q = self.query.trim();
        if prefix.is_empty() {
            q.to_string()
        } else if q.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix} {q}")
        }
    }

    fn select_single_row(&mut self, idx: Option<usize>) {
        self.selected_idx = idx;
        self.selection_anchor = idx;
        self.selected_rows.clear();
        if let Some(i) = idx {
            self.selected_rows.insert(i);
        }
    }

    fn toggle_row_selection(&mut self, idx: usize) {
        if self.selected_rows.contains(&idx) {
            self.selected_rows.remove(&idx);
            if self.selected_idx == Some(idx) {
                self.selected_idx = self.selected_rows.iter().next_back().copied();
            }
        } else {
            self.selected_rows.insert(idx);
            self.selected_idx = Some(idx);
            self.selection_anchor = Some(idx);
        }
    }

    fn range_select_to(&mut self, idx: usize) {
        let anchor = self.selection_anchor.unwrap_or(idx);
        let (lo, hi) = if anchor <= idx {
            (anchor, idx)
        } else {
            (idx, anchor)
        };
        self.selected_rows.clear();
        for i in lo..=hi {
            self.selected_rows.insert(i);
        }
        self.selected_idx = Some(idx);
    }

    fn selected_items_with_names(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for &idx in &self.selected_rows {
            if idx >= self.cached_offset && idx < self.cached_offset + self.cached_rows.len() {
                let r = &self.cached_rows[idx - self.cached_offset];
                out.push((join_parent_name(&r.parent_path, &r.name), r.name.clone()));
            }
        }
        if out.is_empty() {
            if let Some(r) = self.selected_row() {
                out.push((join_parent_name(&r.parent_path, &r.name), r.name.clone()));
            }
        }
        out
    }

    fn dispatch_fetch(&mut self, offset: usize) {
        self.generation = self.generation.wrapping_add(1);
        let eff = self.effective_query();
        self.in_flight_window = Some((offset, offset + PAGE_WINDOW));
        let _ = self.req_tx.send(WorkerReq::Search {
            generation: self.generation,
            effective_query: eff,
            sort_field: self.sort_field,
            sort_dir: self.sort_dir,
            fuzzy: self.fuzzy_mode,
            modes: self.search_modes,
            excludes: self.config.active_excludes(),
            offset,
            limit: PAGE_WINDOW,
        });
    }

    fn dispatch_disk_usage(&mut self, parent_entry_id: Option<u32>) {
        self.disk_usage.loading = true;
        self.disk_usage.error = None;
        let _ = self.req_tx.send(WorkerReq::DiskUsage { parent_entry_id });
    }

    fn dispatch_duplicates(&mut self) {
        if self.duplicates.loading {
            return;
        }
        self.duplicates.loading = true;
        self.duplicates.error = None;
        let _ = self.req_tx.send(WorkerReq::Duplicates {
            query: if self.duplicates.limit_to_search {
                self.effective_query()
            } else {
                String::new()
            },
            excludes: self.config.active_excludes(),
            mode: self.duplicates.mode,
            max_groups: self.duplicates.max_groups,
            max_hash_mb: self.duplicates.max_hash_mb,
        });
    }

    fn dispatch_get_includes(&mut self) {
        if self.is_standalone_walk {
            return;
        }
        self.includes_loading = true;
        let _ = self.req_tx.send(WorkerReq::GetIncludes);
    }

    fn dispatch_set_includes(&mut self, paths: Vec<String>) {
        if self.is_standalone_walk {
            return;
        }
        self.includes_loading = true;
        let _ = self.req_tx.send(WorkerReq::SetIncludes { paths });
    }

    fn dispatch_export_query(&mut self) {
        self.export_loading = true;
        let _ = self.req_tx.send(WorkerReq::ExportQuery {
            effective_query: self.effective_query(),
            sort_field: self.sort_field,
            sort_dir: self.sort_dir,
            fuzzy: self.fuzzy_mode,
            modes: self.search_modes,
            excludes: self.config.active_excludes(),
            format: self.export_format.to_ipc(),
            output_path: self.export_path_draft.clone(),
        });
    }

    fn dispatch_get_http_config(&mut self) {
        if self.is_standalone_walk {
            return;
        }
        let _ = self.req_tx.send(WorkerReq::GetHttpConfig);
    }

    fn dispatch_set_http_config(&mut self, enabled: bool, bind_addr: String) {
        if self.is_standalone_walk {
            return;
        }
        let _ = self.req_tx.send(WorkerReq::SetHttpConfig { enabled, bind_addr });
    }

    fn dispatch_get_etp_config(&mut self) {
        if self.is_standalone_walk {
            return;
        }
        let _ = self.req_tx.send(WorkerReq::GetEtpConfig);
    }

    fn dispatch_set_etp_config(&mut self, enabled: bool, bind_addr: String) {
        if self.is_standalone_walk {
            return;
        }
        let _ = self.req_tx.send(WorkerReq::SetEtpConfig { enabled, bind_addr });
    }

    fn dispatch_open_efu(&mut self, path: String) {
        let _ = self.req_tx.send(WorkerReq::OpenFileList(path));
    }

    fn dispatch_close_efu(&mut self) {
        let _ = self.req_tx.send(WorkerReq::CloseFileList);
    }

    fn open_rename_for_selection(&mut self) {
        let items = self.selected_items_with_names();
        if items.len() > 1 {
            self.batch_rename = Some(BatchRenameState {
                items,
                find: String::new(),
                replace: String::new(),
                use_regex: false,
                prefix: String::new(),
                suffix: String::new(),
                counter_start: 1,
                counter_pad: 3,
                case_mode: RenameCaseMode::Keep,
            });
        } else if let Some((full, name)) = items.into_iter().next() {
            self.rename_target = Some((full, name));
            self.rename_needs_focus = true;
        }
    }

    fn undo_last_rename(&mut self) {
        let Some(ops) = self.rename_undo_stack.pop() else {
            self.set_toast("没有可撤销的重命名操作");
            return;
        };
        let mut undone = 0usize;
        let mut failed = 0usize;
        for (current_full, orig_name) in ops.iter().rev() {
            if shell::rename_item(current_full, orig_name).is_ok() {
                undone += 1;
            } else {
                failed += 1;
            }
        }
        if failed == 0 {
            self.set_toast(format!("已撤销 {undone} 项重命名"));
        } else {
            self.set_toast(format!("已撤销 {undone} 项，另有 {failed} 项失败"));
        }
        self.dispatch_fetch(self.cached_offset);
    }

    fn drain_results(&mut self) {
        if let Some(prev) = self.preview_worker.try_recv_latest() {
            if let Some(expected_path) = self.selected_full_path() {
                if prev.full_path == expected_path {
                    self.preview_cache = Some(prev);
                }
            }
        }

        let mut latest_rev = None;
        while let Ok((rev, came_online)) = self.rev_rx.try_recv() {
            latest_rev = Some((rev, came_online));
        }
        if let Some((rev, came_online)) = latest_rev {
            let daemon_reconnected =
                self.status_error.is_some() || (came_online && self.last_seen_revision == 0);
            let small_live_update = self.last_seen_revision != 0
                && rev != self.last_seen_revision
                && self.total_hits <= 5_000
                && self.last_auto_refresh.elapsed() >= Duration::from_secs(4);
            self.last_seen_revision = rev;

            if (daemon_reconnected || small_live_update)
                && self.window_visible
                && self.in_flight_window.is_none()
            {
                self.last_auto_refresh = Instant::now();
                match self.view {
                    AppView::Search => self.dispatch_fetch(self.cached_offset),
                    AppView::DiskUsage => self.dispatch_disk_usage(self.disk_usage.current_entry_id),
                    AppView::Duplicates => {}
                }
            }
        }

        let current_eff = self.effective_query();
        while let Ok(resp) = self.res_rx.try_recv() {
            match resp {
                WorkerResp::Search {
                    generation,
                    effective_query,
                    sort_field,
                    sort_dir,
                    fuzzy,
                    modes,
                    offset,
                    total_indexed,
                    total_hits,
                    elapsed_us,
                    rows,
                    indexing,
                    error,
                } => {
                    if generation < self.last_applied_generation
                        || effective_query != current_eff
                        || (sort_field, sort_dir, fuzzy, modes)
                            != (self.sort_field, self.sort_dir, self.fuzzy_mode, self.search_modes)
                    {
                        continue;
                    }
                    self.last_applied_generation = generation;
                    self.in_flight_window = None;
                    if let Some(err) = error {
                        self.status_error = Some(err);
                        continue;
                    }
                    self.status_error = None;
                    self.total_indexed = total_indexed;
                    self.total_hits = total_hits;
                    self.elapsed_us = elapsed_us;
                    self.indexing = indexing;
                    self.cached_offset = offset;
                    self.cached_rows = rows;

                    let display_cap = self.total_hits.min(MAX_DISPLAY_HITS);
                    self.selected_rows.retain(|&i| i < display_cap);
                    if display_cap == 0 {
                        self.select_single_row(None);
                        self.preview_cache = None;
                    } else if let Some(sel) = self.selected_idx {
                        if sel >= display_cap {
                            self.select_single_row(Some(display_cap - 1));
                        }
                    } else {
                        self.select_single_row(Some(0));
                    }
                    self.refresh_preview_if_needed();
                }
                WorkerResp::DiskUsage {
                    current_entry_id,
                    current_path,
                    parent_entry_id,
                    total_size,
                    elapsed_us,
                    items,
                    error,
                } => {
                    self.disk_usage.loading = false;
                    self.disk_usage.error = error;
                    if self.disk_usage.error.is_none() {
                        self.disk_usage.current_entry_id = current_entry_id;
                        self.disk_usage.current_path = current_path;
                        self.disk_usage.parent_entry_id = parent_entry_id;
                        self.disk_usage.total_size = total_size;
                        self.disk_usage.elapsed_us = elapsed_us;
                        self.disk_usage.items = Arc::new(items);
                    }
                }
                WorkerResp::Duplicates {
                    total_groups,
                    total_wasted_bytes,
                    elapsed_us,
                    groups,
                    error,
                } => {
                    self.duplicates.loading = false;
                    self.duplicates.error = error;
                    self.duplicates.scanned = true;
                    if self.duplicates.error.is_none() {
                        self.duplicates.total_groups = total_groups;
                        self.duplicates.total_wasted_bytes = total_wasted_bytes;
                        self.duplicates.elapsed_us = elapsed_us;
                        self.duplicates.groups = Arc::new(groups);
                    }
                }
                WorkerResp::Includes {
                    paths,
                    added_entries,
                    error,
                } => {
                    self.includes_loading = false;
                    if let Some(e) = error {
                        self.set_toast(format!("索引范围更新失败 · {e}"));
                    } else {
                        self.include_paths = paths;
                        if added_entries > 0 {
                            self.set_toast(format!("已新增 {added_entries} 个索引项"));
                            self.dispatch_fetch(self.cached_offset);
                        }
                    }
                }
                WorkerResp::Exported {
                    exported_count,
                    elapsed_us,
                    output_path,
                    error,
                } => {
                    self.export_loading = false;
                    if let Some(e) = error {
                        self.set_toast(format!("导出失败 · {e}"));
                    } else {
                        self.set_toast(format!(
                            "已导出 {} 项，耗时 {:.1} ms，位置 {}",
                            format_thousands(exported_count),
                            elapsed_us as f64 / 1000.0,
                            output_path
                        ));
                        self.show_export_dialog = false;
                    }
                }
                WorkerResp::HttpConfig {
                    enabled,
                    bind_addr,
                    running,
                    error,
                } => {
                    if let Some(e) = error {
                        self.set_toast(format!("HTTP 服务出错 · {e}"));
                    } else {
                        self.http_enabled = enabled;
                        self.http_bind_addr = bind_addr;
                        self.http_running = running;
                    }
                }
                WorkerResp::EtpConfig {
                    enabled,
                    bind_addr,
                    running,
                    error,
                } => {
                    if let Some(e) = error {
                        self.set_toast(format!("ETP 服务出错 · {e}"));
                    } else {
                        self.etp_enabled = enabled;
                        self.etp_bind_addr = bind_addr;
                        self.etp_running = running;
                    }
                }
                WorkerResp::FileListStatus { path, entries, error } => {
                    if let Some(e) = error {
                        self.set_toast(format!("文件列表出错 · {e}"));
                    } else if let Some(p) = path {
                        self.active_efu_path = Some(p.clone());
                        self.show_efu_dialog = false;
                        self.set_toast(format!("已打开文件列表，共 {} 项", format_thousands(entries)));
                        self.select_single_row(Some(0));
                        self.dispatch_fetch(0);
                    } else {
                        self.active_efu_path = None;
                        self.set_toast("已关闭文件列表，恢复实时索引");
                        self.select_single_row(Some(0));
                        self.dispatch_fetch(0);
                    }
                }
            }
        }
    }

    fn selected_row(&self) -> Option<&IpcRow> {
        let idx = self.selected_idx?;
        if idx >= self.cached_offset && idx < self.cached_offset + self.cached_rows.len() {
            Some(&self.cached_rows[idx - self.cached_offset])
        } else {
            None
        }
    }

    fn selected_full_path(&self) -> Option<String> {
        let r = self.selected_row()?;
        Some(join_parent_name(&r.parent_path, &r.name))
    }

    fn refresh_preview_if_needed(&mut self) {
        if !self.show_details_pane || self.view != AppView::Search {
            return;
        }
        let Some(row) = self.selected_row().cloned() else {
            self.preview_cache = None;
            return;
        };
        let full = join_parent_name(&row.parent_path, &row.name);
        if self
            .preview_cache
            .as_ref()
            .map(|p| p.full_path == full)
            .unwrap_or(false)
        {
            return;
        }
        self.preview_cache = Some(ItemPreview {
            full_path: full.clone(),
            text_snippet: None,
            note: None,
            is_dir: row.is_dir,
            child_count: None,
            loading: true,
        });
        self.preview_worker.request(full, row.is_dir);
    }

    fn row_at(&mut self, global_idx: usize) -> Option<&IpcRow> {
        if global_idx >= self.cached_offset && global_idx < self.cached_offset + self.cached_rows.len() {
            return Some(&self.cached_rows[global_idx - self.cached_offset]);
        }

        let target_offset = global_idx.saturating_sub(PAGE_WINDOW / 4);
        let already_fetching = self
            .in_flight_window
            .map(|(s, e)| global_idx >= s && global_idx < e)
            .unwrap_or(false);
        if !already_fetching {
            self.dispatch_fetch(target_offset);
        }
        None
    }

    fn toggle_sort(&mut self, field: IpcSortField) {
        if self.sort_field == field {
            self.sort_dir = match self.sort_dir {
                IpcSortDir::Asc => IpcSortDir::Desc,
                IpcSortDir::Desc => IpcSortDir::Asc,
            };
        } else {
            self.sort_field = field;
            self.sort_dir = match field {
                IpcSortField::Size | IpcSortField::Modified => IpcSortDir::Desc,
                IpcSortField::Name | IpcSortField::Path => IpcSortDir::Asc,
            };
        }
        self.dispatch_fetch(0);
    }

    fn query_daemon_status(&mut self) {
        if self.is_standalone_walk {
            self.daemon_status = Some(DaemonStatusInfo {
                total_indexed: self.total_indexed,
                volumes: vec!["本地文件夹".into()],
                indexing: false,
                memory_mb: 0.0,
                revision: 1,
                error: None,
            });
            return;
        }
        self.daemon_status = Some(match connect_and_send(&IpcRequest::Status) {
            Ok(IpcResponse::Status {
                total_indexed,
                volumes,
                indexing,
                memory_mb,
                revision,
            }) => DaemonStatusInfo {
                total_indexed,
                volumes,
                indexing,
                memory_mb,
                revision,
                error: None,
            },
            Ok(other) => DaemonStatusInfo {
                total_indexed: 0,
                volumes: Vec::new(),
                indexing: false,
                memory_mb: 0.0,
                revision: 0,
                error: Some(format!("索引服务返回异常 · {other:?}")),
            },
            Err(e) => DaemonStatusInfo {
                total_indexed: 0,
                volumes: Vec::new(),
                indexing: false,
                memory_mb: 0.0,
                revision: 0,
                error: Some(e.to_string()),
            },
        });
    }

    fn apply_bookmark(&mut self, bm: &Bookmark) {
        self.view = AppView::Search;
        self.query = bm.query.clone();
        self.fuzzy_mode = bm.fuzzy;
        self.type_filter = TypeFilter::All;
        self.active_custom_filter = None;
        self.select_single_row(Some(0));
        self.dispatch_fetch(0);
        self.focus_search = true;
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let modifiers = ctx.input(|i| i.modifiers);

        if ctx.input(|i| i.key_pressed(Key::F1)) {
            self.show_options_dialog = false;
            self.show_help_dialog = !self.show_help_dialog;
        }
        if modifiers.ctrl && !modifiers.shift && ctx.input(|i| i.key_pressed(Key::L) || i.key_pressed(Key::F))
        {
            if self.view != AppView::Search {
                self.view = AppView::Search;
                self.dispatch_fetch(0);
            }
            self.focus_search = true;
        }
        if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::P)) {
            self.toggle_settings();
        }
        if self.view == AppView::Search {
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::O)) {
                self.show_efu_dialog = !self.show_efu_dialog;
            }
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::S)) {
                self.show_export_dialog = true;
            }
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::D)) {
                self.new_bookmark_name = if self.query.trim().is_empty() {
                    "新书签".into()
                } else {
                    self.query.trim().to_string()
                };
                self.show_bookmarks_dialog = true;
            }
            if modifiers.ctrl && modifiers.shift && ctx.input(|i| i.key_pressed(Key::B)) {
                self.show_bookmarks_dialog = !self.show_bookmarks_dialog;
            }
            if modifiers.ctrl && modifiers.shift && ctx.input(|i| i.key_pressed(Key::F)) {
                self.show_custom_filters_dialog = !self.show_custom_filters_dialog;
            }
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::I)) {
                self.search_modes.match_case = !self.search_modes.match_case;
                self.dispatch_fetch(0);
            }
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::U)) {
                self.search_modes.match_path = !self.search_modes.match_path;
                self.dispatch_fetch(0);
            }
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::B)) && !modifiers.shift {
                self.search_modes.whole_word = !self.search_modes.whole_word;
                self.dispatch_fetch(0);
            }
            if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::R)) {
                self.search_modes.regex_mode = !self.search_modes.regex_mode;
                self.dispatch_fetch(0);
            }
            if modifiers.alt && ctx.input(|i| i.key_pressed(Key::P)) {
                self.show_details_pane = !self.show_details_pane;
                self.refresh_preview_if_needed();
            }
        }
        if ctx.input(|i| i.key_pressed(Key::F5)) {
            self.refresh_current_view();
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            if self.rename_target.is_some()
                || self.batch_rename.is_some()
                || !self.delete_targets.is_empty()
                || self.show_status_dialog
                || self.show_excludes_dialog
                || self.show_bookmarks_dialog
                || self.show_custom_filters_dialog
                || self.show_options_dialog
                || self.show_help_dialog
                || self.show_export_dialog
                || self.show_efu_dialog
            {
                self.rename_target = None;
                self.batch_rename = None;
                self.delete_targets.clear();
                self.show_status_dialog = false;
                self.show_excludes_dialog = false;
                self.show_bookmarks_dialog = false;
                self.show_custom_filters_dialog = false;
                self.show_options_dialog = false;
                self.show_help_dialog = false;
                self.show_export_dialog = false;
                self.show_efu_dialog = false;
            } else if self.view == AppView::Search && (!self.query.is_empty() || self.has_active_narrowing())
            {
                self.query.clear();
                self.type_filter = TypeFilter::All;
                self.active_custom_filter = None;
                self.fuzzy_mode = false;
                self.search_modes = IpcSearchModes::default();
                self.select_single_row(Some(0));
                self.dispatch_fetch(0);
            }
            self.focus_search = true;
        }

        let display_cap = self.total_hits.min(MAX_DISPLAY_HITS);
        if self.view != AppView::Search
            || self.show_status_dialog
            || self.rename_target.is_some()
            || self.batch_rename.is_some()
            || !self.delete_targets.is_empty()
            || self.show_excludes_dialog
            || self.show_bookmarks_dialog
            || self.show_custom_filters_dialog
            || self.show_options_dialog
            || self.show_help_dialog
            || self.show_export_dialog
            || self.show_efu_dialog
        {
            return;
        }

        if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::Z)) && !self.search_has_focus {
            self.undo_last_rename();
        }

        // Ctrl+A selects all currently cached rows when table is focused (or Ctrl+Shift+A anywhere)
        if modifiers.ctrl
            && ctx.input(|i| i.key_pressed(Key::A))
            && (!self.search_has_focus || modifiers.shift)
            && !self.cached_rows.is_empty()
        {
            self.selected_rows.clear();
            let start = self.cached_offset;
            let end = self.cached_offset + self.cached_rows.len();
            for i in start..end {
                self.selected_rows.insert(i);
            }
            self.selected_idx = Some(start);
            self.selection_anchor = Some(start);
            self.set_toast(format!("已选择 {} 项", self.selected_rows.len()));
        }

        // Down arrow in search box moves directly into the results table for effortless keyboard navigation
        let down_pressed = ctx.input(|i| i.key_pressed(Key::ArrowDown));
        if self.search_has_focus && down_pressed && display_cap > 0 {
            self.blur_search = true;
            if self.selected_idx.is_none() {
                self.select_single_row(Some(0));
            }
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
            return;
        }

        if down_pressed && display_cap > 0 {
            let next = match self.selected_idx {
                Some(i) => (i + 1).min(display_cap - 1),
                None => 0,
            };
            if modifiers.shift {
                self.range_select_to(next);
            } else {
                self.select_single_row(Some(next));
            }
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
        }
        if ctx.input(|i| i.key_pressed(Key::ArrowUp)) && display_cap > 0 {
            let prev = match self.selected_idx {
                Some(i) => i.saturating_sub(1),
                None => 0,
            };
            if modifiers.shift {
                self.range_select_to(prev);
            } else {
                self.select_single_row(Some(prev));
            }
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
        }
        if ctx.input(|i| i.key_pressed(Key::PageDown)) && display_cap > 0 {
            let next = match self.selected_idx {
                Some(i) => (i + 20).min(display_cap - 1),
                None => 0,
            };
            self.select_single_row(Some(next));
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
        }
        if ctx.input(|i| i.key_pressed(Key::PageUp)) && display_cap > 0 {
            let prev = match self.selected_idx {
                Some(i) => i.saturating_sub(20),
                None => 0,
            };
            self.select_single_row(Some(prev));
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
        }
        if !self.search_has_focus && ctx.input(|i| i.key_pressed(Key::Home)) && display_cap > 0 {
            self.select_single_row(Some(0));
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
        }
        if !self.search_has_focus && ctx.input(|i| i.key_pressed(Key::End)) && display_cap > 0 {
            self.select_single_row(Some(display_cap - 1));
            self.scroll_to_selected = true;
            self.refresh_preview_if_needed();
        }
        if ctx.input(|i| i.key_pressed(Key::Enter)) {
            if let Some(full) = self.selected_full_path() {
                if modifiers.ctrl {
                    shell::reveal_in_explorer(&full);
                } else {
                    shell::open_item(&full);
                }
            }
        }
        if ctx.input(|i| i.key_pressed(Key::F2)) {
            self.open_rename_for_selection();
        }
        if !self.search_has_focus && ctx.input(|i| i.key_pressed(Key::Delete)) {
            let items = self.selected_items_with_names();
            if !items.is_empty() {
                self.delete_targets = items;
            }
        }
        if modifiers.ctrl && ctx.input(|i| i.key_pressed(Key::C)) {
            let items = self.selected_items_with_names();
            if modifiers.shift {
                if !items.is_empty() {
                    let paths: Vec<String> = items.into_iter().map(|(p, _)| p).collect();
                    let count = paths.len();
                    ctx.copy_text(paths.join("\n"));
                    self.set_toast(if count > 1 {
                        format!("已复制 {count} 个完整路径")
                    } else {
                        "已复制完整路径".into()
                    });
                }
            } else if !self.search_has_focus && !items.is_empty() {
                let paths: Vec<String> = items.into_iter().map(|(p, _)| p).collect();
                let count = paths.len();
                if shell::copy_files_hdrop(&paths) {
                    self.set_toast(if count > 1 {
                        format!("已复制 {count} 个文件")
                    } else {
                        "已复制文件".into()
                    });
                }
            }
        }
    }

    fn refresh_current_view(&mut self) {
        match self.view {
            AppView::Search => self.dispatch_fetch(self.cached_offset),
            AppView::DiskUsage => self.dispatch_disk_usage(self.disk_usage.current_entry_id),
            AppView::Duplicates => self.dispatch_duplicates(),
        }
    }

    fn toggle_settings(&mut self) {
        self.show_help_dialog = false;
        self.show_options_dialog = !self.show_options_dialog;
        if self.show_options_dialog {
            self.dispatch_get_includes();
            self.dispatch_get_http_config();
            self.dispatch_get_etp_config();
        }
    }

    fn render_navigation(&mut self, ui: &mut egui::Ui) {
        let p = self.pal;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (mode, icon, label) in [
                (AppView::Search, "\u{E721}", "文件搜索"),
                (AppView::DiskUsage, "\u{EB05}", "磁盘空间"),
                (AppView::Duplicates, "\u{E8C8}", "重复文件"),
            ] {
                let active = self.view == mode;
                let response = ui.add(tool_button(ui, icon, label, active, p).min_size(Vec2::new(0.0, 29.0)));
                if response.clicked() && !active {
                    self.view = mode;
                    self.show_options_dialog = false;
                    self.focus_search = mode == AppView::Search;
                    self.refresh_current_view();
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(tool_button(ui, "\u{E713}", "设置", self.show_options_dialog, p))
                    .on_hover_text("设置   Ctrl+P")
                    .clicked()
                {
                    self.toggle_settings();
                }
                if ui
                    .add(tool_button(ui, "\u{E897}", "帮助", self.show_help_dialog, p))
                    .on_hover_text("快捷键与搜索语法   F1")
                    .clicked()
                {
                    self.show_options_dialog = false;
                    self.show_help_dialog = !self.show_help_dialog;
                }
            });
        });
    }

    fn render_search_input(&mut self, ui: &mut egui::Ui, box_w: f32) {
        let p = self.pal;
        let frame_w = box_w.max(120.0);
        let field = egui::Frame::NONE
            .fill(p.bg_surface)
            .corner_radius(CornerRadius::same(7))
            .stroke(Stroke::new(1.0, p.border_input))
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_width(frame_w - 22.0);
                ui.spacing_mut().interact_size.y = 24.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    paint_search_icon(
                        ui,
                        if self.search_has_focus {
                            p.accent_blue
                        } else {
                            p.text_muted
                        },
                    );
                    let edit_w =
                        (ui.available_width() - if self.query.is_empty() { 0.0 } else { 38.0 }).max(60.0);
                    let edit = egui::TextEdit::singleline(&mut self.query)
                        .frame(false)
                        .desired_width(edit_w)
                        .hint_text(egui::RichText::new("搜索文件或文件夹").color(p.text_muted))
                        .font(egui::FontId::proportional(15.0))
                        .text_color(p.text_primary);
                    let resp = ui.add(edit);
                    self.search_widget_id = Some(resp.id);
                    self.search_has_focus = resp.has_focus();
                    if self.blur_search {
                        resp.surrender_focus();
                        self.blur_search = false;
                    } else if self.focus_search {
                        resp.request_focus();
                        self.focus_search = false;
                    }
                    if resp.changed() && self.view == AppView::Search {
                        self.select_single_row(Some(0));
                        self.dispatch_fetch(0);
                    }

                    if !self.query.is_empty() {
                        let clr = ui.add(
                            egui::Button::new(egui::RichText::new("清空").size(12.0).color(p.text_muted))
                                .frame(false),
                        );
                        if clr.clicked() {
                            self.query.clear();
                            self.select_single_row(Some(0));
                            if self.view == AppView::Search {
                                self.dispatch_fetch(0);
                            }
                            self.focus_search = true;
                        }
                    }
                });
            });
        if self.search_has_focus {
            let r = field.response.rect.shrink(3.0);
            ui.painter()
                .hline(r.x_range(), r.bottom() + 2.0, Stroke::new(2.0, p.accent_blue));
        }
    }

    fn select_filter(&mut self, filter: TypeFilter, custom: Option<usize>) {
        self.type_filter = filter;
        self.active_custom_filter = custom;
        self.select_single_row(Some(0));
        self.dispatch_fetch(0);
    }

    fn filter_menu(&mut self, ui: &mut egui::Ui) {
        let p = self.pal;
        ui.set_width(260.0);
        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, p.border_input);
        ui.visuals_mut().widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent_blue);
        ui.spacing_mut().button_padding = Vec2::new(6.0, 2.0);
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
        ui.label(egui::RichText::new("其他文件类型").size(12.0).color(p.text_muted));
        ui.horizontal_wrapped(|ui| {
            for filter in TypeFilter::ALL {
                if QUICK_TYPES.contains(&filter) {
                    continue;
                }
                let active = self.type_filter == filter && self.active_custom_filter.is_none();
                if ui.add(toggle_pill(filter.label(), active, p)).clicked() {
                    self.select_filter(filter, None);
                    ui.close_menu();
                }
            }
        });
        if !self.config.custom_filters.is_empty() {
            egui::ScrollArea::vertical().max_height(84.0).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for i in 0..self.config.custom_filters.len() {
                        let cf = &self.config.custom_filters[i];
                        if ui
                            .add(toggle_pill(&cf.name, self.active_custom_filter == Some(i), p))
                            .on_hover_text(&cf.query)
                            .clicked()
                        {
                            self.select_filter(TypeFilter::All, Some(i));
                            ui.close_menu();
                        }
                    }
                });
            });
        }
        ui.separator();
        ui.label(egui::RichText::new("匹配规则").size(12.0).color(p.text_muted));
        let old = (self.search_modes, self.fuzzy_mode);
        egui::Grid::new("match_rules")
            .num_columns(2)
            .spacing([20.0, 6.0])
            .show(ui, |ui| {
                ui.checkbox(&mut self.search_modes.match_case, "区分大小写")
                    .on_hover_text("Ctrl+I");
                ui.checkbox(&mut self.search_modes.match_path, "匹配路径")
                    .on_hover_text("Ctrl+U");
                ui.end_row();
                ui.checkbox(&mut self.search_modes.whole_word, "全词匹配")
                    .on_hover_text("Ctrl+B");
                ui.checkbox(&mut self.search_modes.regex_mode, "正则表达式")
                    .on_hover_text("Ctrl+R");
                ui.end_row();
                ui.checkbox(&mut self.fuzzy_mode, "模糊搜索");
            });
        if old != (self.search_modes, self.fuzzy_mode) {
            self.select_single_row(Some(0));
            self.dispatch_fetch(0);
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("管理分类").clicked() {
                self.show_custom_filters_dialog = true;
                ui.close_menu();
            }
            if ui.button("排除规则").clicked() {
                self.show_excludes_dialog = true;
                ui.close_menu();
            }
            if ui
                .add_enabled(self.has_active_narrowing(), egui::Button::new("重置"))
                .clicked()
            {
                self.reset_active_filters();
                ui.close_menu();
            }
        });
    }

    fn search_tools(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(196.0);
        ui.spacing_mut().button_padding = Vec2::new(7.0, 3.0);
        if ui
            .add(egui::Button::new("搜索书签").shortcut_text("Ctrl+Shift+B"))
            .clicked()
        {
            self.show_bookmarks_dialog = true;
            ui.close_menu();
        }
        ui.separator();
        if ui
            .add(egui::Button::new("导出结果").shortcut_text("Ctrl+S"))
            .clicked()
        {
            self.show_export_dialog = true;
            ui.close_menu();
        }
        if self.active_efu_path.is_some() {
            if ui.button("关闭 EFU 文件列表").clicked() {
                self.dispatch_close_efu();
                ui.close_menu();
            }
        } else if ui
            .add(egui::Button::new("打开 EFU 文件列表").shortcut_text("Ctrl+O"))
            .clicked()
        {
            self.show_efu_dialog = true;
            ui.close_menu();
        }
    }

    fn render_top_header(&mut self, ctx: &egui::Context) {
        let p = self.pal;
        egui::TopBottomPanel::top("main_header")
            .frame(
                egui::Frame::NONE
                    .fill(p.bg_chrome)
                    .inner_margin(egui::Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                ui.spacing_mut().button_padding = Vec2::new(9.0, 3.0);
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
                self.render_navigation(ui);
                if self.view != AppView::Search {
                    return;
                }
                self.render_search_input(ui, ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for filter in QUICK_TYPES {
                        let active = self.type_filter == filter && self.active_custom_filter.is_none();
                        if text_tab(ui, filter.label(), active, p).clicked() {
                            self.select_filter(filter, None);
                        }
                    }
                    let special =
                        self.active_custom_filter.is_some() || !QUICK_TYPES.contains(&self.type_filter);
                    let rules = self.search_modes != IpcSearchModes::default() || self.fuzzy_mode;
                    let mut title = if special {
                        self.active_custom_filter
                            .and_then(|i| self.config.custom_filters.get(i))
                            .map(|cf| cf.name.chars().take(7).collect::<String>())
                            .unwrap_or_else(|| self.type_filter.label().to_owned())
                    } else {
                        "筛选".to_owned()
                    };
                    if rules {
                        title.push_str(" · 已启用");
                    }
                    let controls = |ui: &mut egui::Ui| {
                        egui::menu::menu_custom_button(
                            ui,
                            tool_button(ui, "\u{E712}", "工具", false, p),
                            |ui| self.search_tools(ui),
                        );
                        if ui
                            .add(tool_button(ui, "\u{E8A0}", "详情", self.show_details_pane, p))
                            .on_hover_text("文件详情与预览   Alt+P")
                            .clicked()
                        {
                            self.show_details_pane = !self.show_details_pane;
                            self.refresh_preview_if_needed();
                        }
                        egui::menu::menu_custom_button(
                            ui,
                            tool_button(ui, "\u{E71C}", &title, special || rules, p),
                            |ui| self.filter_menu(ui),
                        );
                    };
                    if ui.available_width() < 285.0 {
                        ui.end_row();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), controls);
                });
            });
    }

    fn render_status_bar(&mut self, ctx: &egui::Context) {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(3))
        {
            self.toast = None;
        }
        let p = self.pal;
        let (state, color) = if self.status_error.is_some() {
            ("索引未连接", p.status_err)
        } else if self.active_efu_path.is_some() {
            ("EFU 文件列表", p.accent_blue)
        } else if self.indexing {
            ("正在索引", p.status_warn)
        } else if self.is_standalone_walk {
            ("本地索引", p.status_ok)
        } else {
            ("索引就绪", p.status_ok)
        };
        let summary = if let Some((msg, _)) = &self.toast {
            msg.clone()
        } else {
            match self.view {
                AppView::Search => {
                    let mut text = format!("{} 个结果", format_thousands(self.total_hits));
                    if self.total_hits > MAX_DISPLAY_HITS {
                        text += &format!(" · 显示前 {} 项", format_thousands(MAX_DISPLAY_HITS));
                    }
                    if self.selected_rows.len() > 1 {
                        text += &format!("    ·    已选 {} 项", self.selected_rows.len());
                    }
                    text += &format!("    ·    {:.2} ms", self.elapsed_us as f64 / 1000.0);
                    text
                }
                AppView::DiskUsage => format!(
                    "{} 项    ·    已索引 {}",
                    self.disk_usage.items.len(),
                    format_size(self.disk_usage.total_size, false)
                ),
                AppView::Duplicates if self.duplicates.loading => "正在查找重复文件…".into(),
                AppView::Duplicates if !self.duplicates.scanned => "等待扫描".into(),
                AppView::Duplicates => format!(
                    "{} 组    ·    预计可节省 {}",
                    self.duplicates.total_groups,
                    format_size(self.duplicates.total_wasted_bytes, false)
                ),
            }
        };
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::NONE
                    .fill(p.bg_chrome)
                    .inner_margin(egui::Margin::symmetric(14, 3)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().interact_size.y = 23.0;
                    paint_status_dot(ui, color);
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new(state).size(12.0).color(p.text_secondary))
                                .frame(false),
                        )
                        .on_hover_text(format!(
                            "查看索引状态 · 已索引 {} 项",
                            format_thousands(self.total_indexed)
                        ))
                        .clicked()
                    {
                        self.query_daemon_status();
                        self.show_status_dialog = true;
                    }
                    ui.add_space(5.0);
                    ui.add(
                        egui::Label::new(egui::RichText::new(&summary).size(12.0).color(p.text_secondary))
                            .truncate(),
                    )
                    .on_hover_text(&summary);
                    if ui.available_width() > 160.0 {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let key = self.config.hotkey.label();
                            if self.tray_host.is_hotkey_registered() {
                                ui.label(
                                    egui::RichText::new(format!("唤起窗口    {key}"))
                                        .size(12.0)
                                        .color(p.text_muted),
                                );
                            } else {
                                ui.label(
                                    egui::RichText::new(format!("{key} 已被占用"))
                                        .size(12.0)
                                        .color(p.status_warn),
                                );
                            }
                        });
                    }
                });
            });
    }

    fn render_details_pane(&mut self, ctx: &egui::Context) {
        if !self.show_details_pane || self.view != AppView::Search || self.status_error.is_some() {
            return;
        }
        let p = self.pal;
        let default_w = (ctx.screen_rect().width() * 0.25).clamp(220.0, 290.0);
        egui::SidePanel::right("details_pane")
            .resizable(true)
            .default_width(default_w)
            .min_width(210.0)
            .max_width((ctx.screen_rect().width() * 0.42).clamp(210.0, 480.0))
            .frame(
                egui::Frame::NONE
                    .fill(p.bg_panel)
                    .inner_margin(egui::Margin::same(12))
                    .stroke(Stroke::new(1.0, p.border_subtle)),
            )
            .show(ctx, |ui| {
                let Some(row) = self.selected_row().cloned() else {
                    ui.centered_and_justified(|ui| {
                        ui.label(
                            egui::RichText::new("选择文件或文件夹查看详情")
                                .size(12.5)
                                .color(p.text_muted),
                        );
                    });
                    return;
                };

                let full_path = join_parent_name(&row.parent_path, &row.name);

                ui.horizontal(|ui| {
                    paint_typed_entry_icon(ui, &row.name, row.is_dir);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&row.name)
                                .size(14.5)
                                .strong()
                                .color(p.text_primary),
                        )
                        .wrap(),
                    );
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                    if ui.add(primary_button("打开", p)).clicked() {
                        shell::open_item(&full_path);
                    }
                    if ui.button("打开所在位置").clicked() {
                        shell::reveal_in_explorer(&full_path);
                    }

                    egui::menu::menu_custom_button(ui, toggle_pill("操作", false, p), |ui| {
                        if ui.button("复制文件").clicked() {
                            if shell::copy_file_hdrop(&full_path) {
                                self.set_toast("已复制文件");
                            }
                            ui.close_menu();
                        }
                        if ui.button("重命名").clicked() {
                            self.rename_target = Some((full_path.clone(), row.name.clone()));
                            self.rename_needs_focus = true;
                            ui.close_menu();
                        }
                        if ui.button("移至回收站").clicked() {
                            self.delete_targets = vec![(full_path.clone(), row.name.clone())];
                            ui.close_menu();
                        }
                    });
                });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);

                egui::Grid::new("detail_props")
                    .num_columns(2)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("类型").size(12.0).color(p.text_muted));
                        ui.label(
                            egui::RichText::new(if row.is_dir { "文件夹" } else { "文件" })
                                .size(12.0)
                                .color(p.text_primary),
                        );
                        ui.end_row();

                        if !row.is_dir {
                            ui.label(egui::RichText::new("大小").size(12.0).color(p.text_muted));
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format_size_with_unit(
                                        row.size,
                                        false,
                                        self.config.size_unit,
                                    ))
                                    .size(12.0)
                                    .color(p.text_primary),
                                )
                                .wrap(),
                            );
                            ui.end_row();
                        }

                        ui.label(egui::RichText::new("修改时间").size(12.0).color(p.text_muted));
                        ui.label(
                            egui::RichText::new(format_unix_secs(row.modified_unix))
                                .size(12.0)
                                .color(p.text_primary),
                        );
                        ui.end_row();

                        ui.label(egui::RichText::new("位置").size(12.0).color(p.text_muted));
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&row.parent_path)
                                    .size(11.5)
                                    .color(p.text_secondary),
                            )
                            .wrap(),
                        );
                        ui.end_row();
                    });

                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("预览")
                        .size(12.0)
                        .strong()
                        .color(p.text_secondary),
                );
                ui.add_space(4.0);

                if let Some(prev) = &self.preview_cache {
                    if prev.loading {
                        ui.label(
                            egui::RichText::new("正在加载预览…")
                                .size(12.0)
                                .color(p.text_muted),
                        );
                    } else if prev.is_dir {
                        let count_str = match prev.child_count {
                            Some(n) => format!("包含 {n} 个直接子项"),
                            None => "无法读取文件夹".to_string(),
                        };
                        ui.label(egui::RichText::new(count_str).size(12.0).color(p.text_muted));
                    } else if let Some(text) = &prev.text_snippet {
                        egui::Frame::NONE
                            .fill(p.bg_surface)
                            .corner_radius(CornerRadius::same(6))
                            .stroke(Stroke::new(1.0, p.border_subtle))
                            .inner_margin(egui::Margin::same(10))
                            .show(ui, |ui| {
                                egui::ScrollArea::both()
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(text)
                                                    .monospace()
                                                    .size(11.5)
                                                    .color(p.text_primary),
                                            )
                                            .extend(),
                                        );
                                    });
                            });
                    } else if let Some(note) = &prev.note {
                        ui.label(egui::RichText::new(note).size(12.0).color(p.text_muted));
                    }
                }
            });
    }

    fn render_offline_card(&mut self, ui: &mut egui::Ui, err: &str) {
        let p = self.pal;
        ui.add_space(48.0);
        ui.vertical_centered(|ui| {
            egui::Frame::NONE
                .fill(p.bg_panel)
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0, p.border_subtle))
                .inner_margin(egui::Margin::same(24))
                .show(ui, |ui| {
                    ui.set_max_width(480.0);
                    ui.label(
                        egui::RichText::new("索引服务未连接")
                            .size(15.0)
                            .strong()
                            .color(p.text_primary),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(
                            "启动索引服务后，可搜索本机磁盘上的文件。安装或启动服务需要管理员权限。",
                        )
                        .size(12.5)
                        .color(p.text_secondary),
                    );
                    ui.add_space(14.0);
                    ui.horizontal_wrapped(|ui| {
                        let primary = egui::Button::new(
                            egui::RichText::new("安装并启动服务")
                                .size(12.5)
                                .color(p.bg_surface),
                        )
                        .fill(p.accent_blue)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6));
                        if ui.add(primary).clicked() {
                            match shell::launch_elevated_service("--install") {
                                Ok(()) => self.set_toast("正在安装并连接索引服务…"),
                                Err(e) => self.set_toast(e),
                            }
                        }

                        if ui.button("临时启动索引").clicked() {
                            match shell::launch_elevated_service("--console") {
                                Ok(()) => self.set_toast("正在连接临时索引…"),
                                Err(e) => self.set_toast(e),
                            }
                        }

                        if ui.button("重新连接").clicked() {
                            self.refresh_current_view();
                        }
                    });
                    ui.add_space(8.0);
                    ui.label(egui::RichText::new(err).size(11.0).color(p.text_muted));
                });
        });
    }

    fn render_search_table(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.status_error.clone() {
            self.render_offline_card(ui, &err);
            return;
        }

        let p = self.pal;
        if self.total_hits == 0 && self.in_flight_window.is_none() && !self.indexing {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                egui::Frame::NONE
                    .fill(p.bg_panel)
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(1.0, p.border_subtle))
                    .inner_margin(egui::Margin::same(22))
                    .show(ui, |ui| {
                        ui.set_max_width(480.0);
                        ui.label(
                            egui::RichText::new(if self.query.trim().is_empty() {
                                "没有符合条件的文件".to_string()
                            } else {
                                format!("没有找到“{}”", self.query.trim())
                            })
                            .size(14.5)
                            .strong()
                            .color(p.text_primary),
                        );
                        let mut hints = Vec::new();
                        if let Some(f) = self.active_filter_label() {
                            hints.push(f);
                        }
                        if self.fuzzy_mode {
                            hints.push("模糊搜索".into());
                        }
                        if self.search_modes.match_case {
                            hints.push("区分大小写".into());
                        }
                        if self.search_modes.match_path {
                            hints.push("匹配路径".into());
                        }
                        if self.search_modes.whole_word {
                            hints.push("全词匹配".into());
                        }
                        if self.search_modes.regex_mode {
                            hints.push("正则表达式".into());
                        }
                        if self.config.excludes_enabled && !self.config.excludes.is_empty() {
                            hints.push(format!("{} 条排除规则", self.config.excludes.len()));
                        }
                        if !hints.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(format!("当前筛选 · {}", hints.join("  ·  ")))
                                    .size(12.0)
                                    .color(p.text_secondary),
                            );
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                if self.has_active_narrowing() && ui.button("重置筛选").clicked() {
                                    self.reset_active_filters();
                                }
                                if self.config.excludes_enabled && ui.button("停用排除规则").clicked() {
                                    self.config.excludes_enabled = false;
                                    self.config.save();
                                    self.dispatch_fetch(0);
                                }
                            });
                        }
                    });
            });
            return;
        }

        table_style(ui);
        let avail_w = ui.available_width();
        let resized = table_resized(ui, "result_width");
        let show_ext = self.config.show_ext_col && avail_w >= 570.0;
        let show_date = avail_w >= 540.0;
        let show_size = avail_w >= 360.0;
        let ext_w = if show_ext { 68.0 } else { 0.0 };
        let size_w = if show_size { 94.0 } else { 0.0 };
        let mod_w = if show_date { 148.0 } else { 0.0 };
        let rem = (avail_w - ext_w - size_w - mod_w - 14.0).max(240.0);
        let name_w = (rem * 0.42).max(138.0);
        let path_w = (rem - name_w).max(100.0);

        let table_ctx = ui.ctx().clone();
        let scroll_target = if self.scroll_to_selected {
            self.scroll_to_selected = false;
            self.selected_idx
        } else {
            None
        };

        let mut table = TableBuilder::new(ui)
            .striped(false)
            .resizable(true)
            .sense(egui::Sense::click_and_drag())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(name_w).at_least(120.0).clip(true));
        if show_ext {
            table = table.column(Column::initial(ext_w).at_least(48.0).clip(true));
        }

        table = table.column(Column::initial(path_w).at_least(100.0).clip(true));
        if show_size {
            table = table.column(Column::initial(size_w).at_least(72.0).clip(true));
        }
        if show_date {
            table = table.column(Column::initial(mod_w).at_least(120.0).clip(true));
        }
        if resized {
            table.reset();
        }

        if let Some(target_row) = scroll_target {
            table = table.scroll_to_row(target_row, None);
        }

        let display_rows = self.total_hits.min(MAX_DISPLAY_HITS);
        let prev_hovered = self.hovered_row;
        self.hovered_row = None;

        table
            .header(28.0, |mut header| {
                let mut cols: Vec<(&str, Option<IpcSortField>, bool)> =
                    vec![("名称", Some(IpcSortField::Name), false)];
                if show_ext {
                    cols.push(("扩展名", None, false));
                }
                cols.push(("路径", Some(IpcSortField::Path), false));
                if show_size {
                    cols.push(("大小", Some(IpcSortField::Size), true));
                }
                if show_date {
                    cols.push(("修改日期", Some(IpcSortField::Modified), true));
                }

                for (label, field_opt, right_align) in cols {
                    header.col(|ui| {
                        let rect = ui.max_rect();
                        let click_rect = Rect::from_min_max(
                            Pos2::new(rect.left() + 2.0, rect.top()),
                            Pos2::new((rect.right() - 5.0).max(rect.left() + 2.0), rect.bottom()),
                        );
                        let hdr_resp = ui.interact(
                            click_rect,
                            ui.id().with(("search_hdr", label)),
                            egui::Sense::click(),
                        );
                        let hovered = hdr_resp.hovered() && field_opt.is_some();
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::ZERO,
                            if hovered { p.bg_hover } else { p.bg_header },
                        );
                        ui.painter().line_segment(
                            [rect.left_bottom(), rect.right_bottom()],
                            Stroke::new(1.0, p.border_subtle),
                        );
                        if hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }

                        let layout = if right_align {
                            egui::Layout::right_to_left(egui::Align::Center)
                        } else {
                            egui::Layout::left_to_right(egui::Align::Center)
                        };
                        let header_title = if field_opt == Some(IpcSortField::Size)
                            && self.config.size_unit != SizeDisplayUnit::AutoBytes
                        {
                            format!("大小 · {}", self.config.size_unit.id_str())
                        } else {
                            label.to_string()
                        };
                        ui.with_layout(layout, |ui| {
                            ui.add_space(if label == "名称" { 16.0 } else { 8.0 });
                            let is_active = field_opt.is_some_and(|f| self.sort_field == f);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(header_title).size(12.0).strong().color(
                                        if is_active {
                                            p.text_primary
                                        } else {
                                            p.text_secondary
                                        },
                                    ),
                                )
                                .sense(egui::Sense::hover()),
                            );
                            if is_active {
                                ui.add_space(6.0);
                                paint_sort_chevron(ui, self.sort_dir == IpcSortDir::Asc, p.text_muted);
                            }
                        });
                        if let Some(field) = field_opt {
                            if hdr_resp.clicked() {
                                self.toggle_sort(field);
                            }
                            if field == IpcSortField::Size {
                                hdr_resp.context_menu(|ui| {
                                    ui.label(egui::RichText::new("大小显示单位").strong().size(11.5));
                                    ui.separator();
                                    let mut picked = None;
                                    for unit in SizeDisplayUnit::ALL {
                                        if ui
                                            .selectable_label(self.config.size_unit == unit, unit_text(unit))
                                            .clicked()
                                        {
                                            picked = Some(unit);
                                            ui.close_menu();
                                        }
                                    }
                                    if let Some(u) = picked {
                                        self.config.size_unit = u;
                                        self.config.save();
                                    }
                                });
                            }
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(29.0, display_rows, |mut row_ui| {
                    let row_idx = row_ui.index();
                    let is_primary = self.selected_idx == Some(row_idx);
                    let is_selected = is_primary || self.selected_rows.contains(&row_idx);
                    row_ui.set_selected(is_selected);

                    let row_data = self.row_at(row_idx).cloned();
                    let Some(r) = row_data else {
                        row_ui.col(|ui| {
                            ui.label(egui::RichText::new("正在读取…").color(p.text_muted));
                        });
                        if show_ext {
                            row_ui.col(|_| {});
                        }
                        row_ui.col(|_| {});
                        row_ui.col(|_| {});
                        row_ui.col(|_| {});
                        return;
                    };

                    let is_hovered = prev_hovered == Some(row_idx);
                    let row_bg = if is_selected {
                        p.bg_selected
                    } else if is_hovered {
                        p.bg_hover
                    } else {
                        p.bg_surface
                    };

                    let full_path = join_parent_name(&r.parent_path, &r.name);
                    let mut double_clicked = false;
                    let mut drag_started = false;
                    let mut action_req: Option<RowAction> = None;

                    row_ui.col(|ui| {
                        let rect = ui.max_rect();
                        ui.painter().rect_filled(rect, CornerRadius::ZERO, row_bg);
                        if is_selected {
                            let accent_bar = Rect::from_min_max(
                                rect.left_top(),
                                Pos2::new(rect.left() + 3.0, rect.bottom()),
                            );
                            ui.painter()
                                .rect_filled(accent_bar, CornerRadius::ZERO, p.accent_blue);
                        }
                        ui.add_space(16.0);
                        paint_typed_entry_icon(ui, &r.name, r.is_dir);
                        ui.add_space(8.0);
                        let job = build_highlighted_job(&r.name, &r.highlight_spans, p);
                        ui.add(egui::Label::new(job).truncate().sense(egui::Sense::hover()))
                            .on_hover_text(&r.name);
                    });

                    if show_ext {
                        let ext_str = if r.is_dir {
                            ""
                        } else {
                            match r.name.rfind('.') {
                                Some(dot) if dot > 0 && dot + 1 < r.name.len() => &r.name[dot + 1..],
                                _ => "",
                            }
                        };
                        row_ui.col(|ui| {
                            ui.painter()
                                .rect_filled(ui.max_rect(), CornerRadius::ZERO, row_bg);
                            ui.add(
                                egui::Label::new(egui::RichText::new(ext_str).size(11.5).color(p.text_muted))
                                    .truncate()
                                    .sense(egui::Sense::hover()),
                            );
                        });
                    }

                    row_ui.col(|ui| {
                        ui.painter()
                            .rect_filled(ui.max_rect(), CornerRadius::ZERO, row_bg);
                        ui.add_space(8.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(compact_path(ui, &r.parent_path))
                                    .size(12.5)
                                    .color(p.text_secondary),
                            )
                            .truncate()
                            .sense(egui::Sense::hover()),
                        )
                        .on_hover_text(&r.parent_path);
                    });

                    if show_size {
                        row_ui.col(|ui| {
                            ui.painter()
                                .rect_filled(ui.max_rect(), CornerRadius::ZERO, row_bg);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                let sz = format_size_with_unit(r.size, r.is_dir, self.config.size_unit);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(sz).size(12.0).color(p.text_secondary),
                                    )
                                    .truncate()
                                    .sense(egui::Sense::hover()),
                                );
                            });
                        });
                    }

                    if show_date {
                        row_ui.col(|ui| {
                            ui.painter()
                                .rect_filled(ui.max_rect(), CornerRadius::ZERO, row_bg);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(10.0);
                                let dt = format_unix_secs(r.modified_unix);
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(dt).size(12.0).color(p.text_secondary),
                                    )
                                    .truncate()
                                    .sense(egui::Sense::hover()),
                                );
                            });
                        });
                    }

                    let row_resp = row_ui.response();
                    if row_resp.hovered() {
                        self.hovered_row = Some(row_idx);
                    }
                    let mods = table_ctx.input(|i| i.modifiers);
                    if row_resp.clicked() {
                        if mods.shift {
                            self.range_select_to(row_idx);
                        } else if mods.ctrl {
                            self.toggle_row_selection(row_idx);
                        } else {
                            self.select_single_row(Some(row_idx));
                        }
                        self.refresh_preview_if_needed();
                    } else if row_resp.secondary_clicked() && !self.selected_rows.contains(&row_idx) {
                        self.select_single_row(Some(row_idx));
                        self.refresh_preview_if_needed();
                    }
                    if row_resp.double_clicked() {
                        double_clicked = true;
                    }
                    if row_resp.drag_started_by(egui::PointerButton::Primary) {
                        drag_started = true;
                    }
                    row_resp.context_menu(|ui| {
                        action_req = context_menu_items(ui, &r.name, &full_path);
                    });

                    if drag_started {
                        shell::start_drag_drop(full_path.clone());
                    }
                    if double_clicked {
                        shell::open_item(&full_path);
                    }
                    if let Some(act) = action_req {
                        match act {
                            RowAction::CopyFile => {
                                let paths: Vec<String> = self
                                    .selected_items_with_names()
                                    .into_iter()
                                    .map(|(p, _)| p)
                                    .collect();
                                let cnt = paths.len();
                                if shell::copy_files_hdrop(&paths) {
                                    self.set_toast(if cnt > 1 {
                                        format!("已复制 {cnt} 个文件")
                                    } else {
                                        "已复制文件".into()
                                    });
                                }
                            }
                            RowAction::CopyPath => {
                                let paths: Vec<String> = self
                                    .selected_items_with_names()
                                    .into_iter()
                                    .map(|(p, _)| p)
                                    .collect();
                                let cnt = paths.len();
                                table_ctx.copy_text(paths.join("\n"));
                                self.set_toast(if cnt > 1 {
                                    format!("已复制 {cnt} 个完整路径")
                                } else {
                                    "已复制完整路径".into()
                                });
                            }
                            RowAction::Rename => {
                                self.open_rename_for_selection();
                            }
                            RowAction::OpenTerminal => {
                                shell::open_terminal_here(&full_path);
                            }
                            RowAction::Delete => {
                                let items = self.selected_items_with_names();
                                self.delete_targets = if items.is_empty() {
                                    vec![(full_path, r.name)]
                                } else {
                                    items
                                };
                            }
                        }
                    }
                });
            });
    }

    fn render_disk_usage_view(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.disk_usage.error.clone() {
            self.render_offline_card(ui, &err);
            return;
        }
        let p = self.pal;
        let is_all_volumes = self.disk_usage.current_entry_id.is_none();
        let items = Arc::clone(&self.disk_usage.items);

        let sum_vol_total: u64 = items.iter().map(|i| i.volume_total_bytes).sum();
        let sum_vol_free: u64 = items.iter().map(|i| i.volume_free_bytes).sum();
        let sum_vol_used: u64 = items
            .iter()
            .map(|i| {
                if i.volume_total_bytes > 0 {
                    i.volume_total_bytes.saturating_sub(i.volume_free_bytes)
                } else {
                    i.size
                }
            })
            .sum();
        let sum_indexed: u64 = items.iter().map(|i| i.size).sum();

        page_toolbar(ui, p, |ui| {
            ui.horizontal_wrapped(|ui| {
                if !is_all_volumes {
                    if ui.add(tool_button(ui, "\u{E74A}", "上一级", false, p)).clicked() {
                        self.dispatch_disk_usage(self.disk_usage.parent_entry_id);
                    }
                    if ui.button("全部磁盘").clicked() {
                        self.dispatch_disk_usage(None);
                    }
                }
                if ui.add(tool_button(ui, "\u{E72C}", "刷新", false, p)).clicked() {
                    self.dispatch_disk_usage(self.disk_usage.current_entry_id);
                }
                if self.disk_usage.loading {
                    ui.spinner();
                    ui.label("正在计算…");
                } else {
                    let summary = if !is_all_volumes {
                        self.disk_usage.current_path.clone()
                    } else if sum_vol_total > 0 {
                        format!(
                            "总容量 {}     ·     已用 {} · {:.1}%     ·     可用 {}",
                            format_size(sum_vol_total, false),
                            format_size(sum_vol_used, false),
                            sum_vol_used as f64 * 100.0 / sum_vol_total as f64,
                            format_size(sum_vol_free, false)
                        )
                    } else {
                        format!("已索引文件占用 {}", format_size(sum_indexed, false))
                    };
                    ui.add(
                        egui::Label::new(egui::RichText::new(&summary).color(p.text_secondary)).truncate(),
                    )
                    .on_hover_text(&summary);
                }
            });
        });
        table_style(ui);

        let total = self.disk_usage.total_size.max(1);
        let avail_w = ui.available_width();
        let du_ctx = ui.ctx().clone();
        let resized = table_resized(ui, "disk_width");

        if is_all_volumes {
            let count_w = 74.0;
            let cap_w = 88.0;
            let free_w = 88.0;
            let used_w = 88.0;
            let bar_w = (avail_w * 0.24).clamp(140.0, 230.0);
            let name_w = (avail_w - bar_w - used_w - free_w - cap_w - count_w - 14.0).max(100.0);
            let track_w = (bar_w - 68.0).clamp(52.0, 140.0);

            let table = TableBuilder::new(ui)
                .striped(false)
                .resizable(true)
                .sense(egui::Sense::click())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::initial(name_w).at_least(100.0).clip(true))
                .column(Column::initial(bar_w).at_least(130.0).clip(true))
                .column(Column::initial(used_w).at_least(80.0).clip(true))
                .column(Column::initial(free_w).at_least(80.0).clip(true))
                .column(Column::initial(cap_w).at_least(80.0).clip(true))
                .column(Column::initial(count_w).at_least(70.0).clip(true));
            if resized {
                table.reset();
            }
            table
                .header(28.0, |mut h| {
                    for (lbl, right) in [
                        ("磁盘", false),
                        ("已用比例", false),
                        ("已用空间", true),
                        ("可用空间", true),
                        ("总容量", true),
                        ("项目数", true),
                    ] {
                        h.col(|ui| {
                            let rect = ui.max_rect();
                            ui.painter().rect_filled(rect, CornerRadius::ZERO, p.bg_header);
                            ui.painter().line_segment(
                                [rect.left_bottom(), rect.right_bottom()],
                                Stroke::new(1.0, p.border_subtle),
                            );
                            let layout = if right {
                                egui::Layout::right_to_left(egui::Align::Center)
                            } else {
                                egui::Layout::left_to_right(egui::Align::Center)
                            };
                            ui.with_layout(layout, |ui| {
                                ui.add_space(if matches!(lbl, "磁盘" | "名称") {
                                    16.0
                                } else {
                                    8.0
                                });
                                ui.label(
                                    egui::RichText::new(lbl)
                                        .size(12.0)
                                        .strong()
                                        .color(p.text_secondary),
                                );
                            });
                        });
                    }
                })
                .body(|body| {
                    body.rows(29.0, items.len(), |mut row_ui| {
                        let item = &items[row_ui.index()];
                        let has_cap = item.volume_total_bytes > 0;
                        let used = if has_cap {
                            item.volume_total_bytes.saturating_sub(item.volume_free_bytes)
                        } else {
                            item.size
                        };
                        let pct = if has_cap {
                            (used as f64 / item.volume_total_bytes as f64).clamp(0.0, 1.0)
                        } else {
                            (item.size as f64 / total as f64).clamp(0.0, 1.0)
                        };
                        let mut drill = false;

                        row_ui.col(|ui| {
                            ui.add_space(16.0);
                            paint_typed_entry_icon(ui, &item.name, item.is_dir);
                            ui.add_space(8.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&item.name)
                                        .size(13.0)
                                        .strong()
                                        .color(p.text_primary),
                                )
                                .truncate()
                                .sense(egui::Sense::hover()),
                            );
                        });

                        row_ui.col(|ui| {
                            ui.horizontal(|ui| {
                                ui.add_space(8.0);
                                let (track, _) =
                                    ui.allocate_exact_size(Vec2::new(track_w, 8.0), egui::Sense::hover());
                                ui.painter()
                                    .rect_filled(track, CornerRadius::same(4), p.bg_bar_track);
                                let fill_w =
                                    (track.width() * pct as f32).max(if used > 0 { 3.0 } else { 0.0 });
                                let fill = Rect::from_min_max(
                                    track.left_top(),
                                    Pos2::new(track.left() + fill_w, track.bottom()),
                                );
                                ui.painter()
                                    .rect_filled(fill, CornerRadius::same(4), p.bg_bar_fill);
                                ui.add_space(7.0);
                                ui.label(
                                    egui::RichText::new(format!("{:.1}%", pct * 100.0))
                                        .size(11.5)
                                        .color(p.text_secondary),
                                );
                            });
                        });

                        row_ui.col(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(format_size_with_unit(
                                        used,
                                        false,
                                        self.config.size_unit,
                                    ))
                                    .size(12.0)
                                    .strong()
                                    .color(p.text_primary),
                                )
                                .on_hover_text(format!(
                                    "已索引文件占用 {}",
                                    format_size_with_unit(item.size, false, self.config.size_unit)
                                ));
                            });
                        });

                        row_ui.col(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                let free_str = if has_cap {
                                    format_size_with_unit(
                                        item.volume_free_bytes,
                                        false,
                                        self.config.size_unit,
                                    )
                                } else {
                                    "-".into()
                                };
                                ui.label(egui::RichText::new(free_str).size(12.0).color(p.text_secondary));
                            });
                        });

                        row_ui.col(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                let cap_str = if has_cap {
                                    format_size_with_unit(
                                        item.volume_total_bytes,
                                        false,
                                        self.config.size_unit,
                                    )
                                } else {
                                    "-".into()
                                };
                                ui.label(egui::RichText::new(cap_str).size(12.0).color(p.text_secondary));
                            });
                        });

                        row_ui.col(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(format_thousands(item.item_count as usize))
                                        .size(12.0)
                                        .color(p.text_muted),
                                );
                            });
                        });

                        let row_resp = row_ui.response();
                        if row_resp.double_clicked() || (item.is_dir && row_resp.clicked()) {
                            drill = true;
                        }
                        let mut copy_du_path = false;
                        row_resp.context_menu(|ui| {
                            if ui.button("打开").clicked() {
                                shell::open_item(&item.full_path);
                                ui.close_menu();
                            }
                            if ui.button("打开所在位置").clicked() {
                                shell::reveal_in_explorer(&item.full_path);
                                ui.close_menu();
                            }
                            if ui.button("复制完整路径").clicked() {
                                copy_du_path = true;
                                ui.close_menu();
                            }
                            if ui.button("属性").clicked() {
                                shell::show_properties(&item.full_path);
                                ui.close_menu();
                            }
                        });
                        if copy_du_path {
                            du_ctx.copy_text(item.full_path.clone());
                            self.set_toast("已复制完整路径");
                        }

                        if drill {
                            if item.is_dir {
                                self.dispatch_disk_usage(Some(item.entry_id));
                            } else {
                                shell::open_item(&item.full_path);
                            }
                        }
                    });
                });
        } else {
            let bar_w = (avail_w * 0.24).clamp(140.0, 220.0);
            let size_w = 100.0;
            let count_w = 90.0;
            let name_w = (avail_w - bar_w - size_w - count_w - 14.0).max(120.0);
            let track_w = (bar_w - 68.0).clamp(52.0, 140.0);

            let table = TableBuilder::new(ui)
                .striped(false)
                .resizable(true)
                .sense(egui::Sense::click())
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::initial(name_w).at_least(120.0).clip(true))
                .column(Column::initial(bar_w).at_least(120.0).clip(true))
                .column(Column::initial(size_w).at_least(80.0).clip(true))
                .column(Column::initial(count_w).at_least(70.0).clip(true));
            if resized {
                table.reset();
            }
            table
                .header(28.0, |mut h| {
                    for (lbl, right) in [
                        ("名称", false),
                        ("空间占比", false),
                        ("大小", true),
                        ("项目数", true),
                    ] {
                        h.col(|ui| {
                            let rect = ui.max_rect();
                            ui.painter().rect_filled(rect, CornerRadius::ZERO, p.bg_header);
                            ui.painter().line_segment(
                                [rect.left_bottom(), rect.right_bottom()],
                                Stroke::new(1.0, p.border_subtle),
                            );
                            let layout = if right {
                                egui::Layout::right_to_left(egui::Align::Center)
                            } else {
                                egui::Layout::left_to_right(egui::Align::Center)
                            };
                            ui.with_layout(layout, |ui| {
                                ui.add_space(if matches!(lbl, "磁盘" | "名称") {
                                    16.0
                                } else {
                                    8.0
                                });
                                ui.label(
                                    egui::RichText::new(lbl)
                                        .size(12.0)
                                        .strong()
                                        .color(p.text_secondary),
                                );
                            });
                        });
                    }
                })
                .body(|body| {
                    body.rows(29.0, items.len(), |mut row_ui| {
                        let item = &items[row_ui.index()];
                        let pct = (item.size as f64 / total as f64).clamp(0.0, 1.0);
                        let mut drill = false;

                        row_ui.col(|ui| {
                            ui.add_space(16.0);
                            paint_typed_entry_icon(ui, &item.name, item.is_dir);
                            ui.add_space(8.0);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&item.name).size(13.0).color(p.text_primary),
                                )
                                .truncate()
                                .sense(egui::Sense::hover()),
                            );
                        });

                        row_ui.col(|ui| {
                            ui.horizontal(|ui| {
                                ui.add_space(8.0);
                                let (track, _) =
                                    ui.allocate_exact_size(Vec2::new(track_w, 8.0), egui::Sense::hover());
                                ui.painter()
                                    .rect_filled(track, CornerRadius::same(4), p.bg_bar_track);
                                let fill_w =
                                    (track.width() * pct as f32).max(if item.size > 0 { 3.0 } else { 0.0 });
                                let fill = Rect::from_min_max(
                                    track.left_top(),
                                    Pos2::new(track.left() + fill_w, track.bottom()),
                                );
                                ui.painter()
                                    .rect_filled(fill, CornerRadius::same(4), p.bg_bar_fill);
                                ui.add_space(7.0);
                                ui.label(
                                    egui::RichText::new(format!("{:.1}%", pct * 100.0))
                                        .size(11.5)
                                        .color(p.text_secondary),
                                );
                            });
                        });

                        row_ui.col(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(format_size_with_unit(
                                        item.size,
                                        false,
                                        self.config.size_unit,
                                    ))
                                    .size(12.0)
                                    .color(p.text_primary),
                                );
                            });
                        });

                        row_ui.col(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(format_thousands(item.item_count as usize))
                                        .size(12.0)
                                        .color(p.text_muted),
                                );
                            });
                        });

                        let row_resp = row_ui.response();
                        if row_resp.double_clicked() || (item.is_dir && row_resp.clicked()) {
                            drill = true;
                        }
                        let mut copy_du_path = false;
                        row_resp.context_menu(|ui| {
                            if ui.button("打开").clicked() {
                                shell::open_item(&item.full_path);
                                ui.close_menu();
                            }
                            if ui.button("打开所在位置").clicked() {
                                shell::reveal_in_explorer(&item.full_path);
                                ui.close_menu();
                            }
                            if ui.button("复制完整路径").clicked() {
                                copy_du_path = true;
                                ui.close_menu();
                            }
                            if ui.button("属性").clicked() {
                                shell::show_properties(&item.full_path);
                                ui.close_menu();
                            }
                        });
                        if copy_du_path {
                            du_ctx.copy_text(item.full_path.clone());
                            self.set_toast("已复制完整路径");
                        }

                        if drill {
                            if item.is_dir {
                                self.dispatch_disk_usage(Some(item.entry_id));
                            } else {
                                shell::open_item(&item.full_path);
                            }
                        }
                    });
                });
        }
    }

    fn render_duplicates_view(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.duplicates.error.clone() {
            self.render_offline_card(ui, &err);
            return;
        }
        let p = self.pal;

        let modes = [
            (IpcDupeMode::SameSizeAndName, "名称和大小相同"),
            (IpcDupeMode::SameSizeOnly, "大小相同"),
            (IpcDupeMode::FuzzyName, "名称相似"),
            (IpcDupeMode::SimilarImages, "图片相似"),
            (IpcDupeMode::ExactBlake3, "内容相同 · BLAKE3"),
        ];
        let query = self.effective_query();
        let mut changed = false;
        page_toolbar(ui, p, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("匹配方式");
                ui.add_enabled_ui(!self.duplicates.loading, |ui| {
                    let selected = modes.iter().find(|(m, _)| *m == self.duplicates.mode).unwrap().1;
                    select_box("dupe_mode", selected).width(164.0).show_ui(ui, |ui| {
                        for (mode, name) in modes {
                            changed |= ui
                                .selectable_value(&mut self.duplicates.mode, mode, name)
                                .changed();
                        }
                    });
                });
                if !query.is_empty() {
                    ui.add_enabled_ui(!self.duplicates.loading, |ui| {
                        changed |= ui
                            .checkbox(&mut self.duplicates.limit_to_search, "仅当前搜索")
                            .on_hover_text(&query)
                            .changed();
                    });
                }
                egui::menu::menu_custom_button(
                    ui,
                    tool_button(ui, "\u{E71C}", "扫描选项", false, p),
                    |ui| {
                        ui.set_min_width(180.0);
                        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, p.border_input);
                        ui.add_enabled_ui(!self.duplicates.loading, |ui| {
                            ui.vertical(|ui| {
                                ui.label("最多显示");
                                for (g, text) in
                                    [(200, "200 组"), (500, "500 组"), (1000, "1,000 组"), (0, "不限")]
                                {
                                    changed |=
                                        ui.radio_value(&mut self.duplicates.max_groups, g, text).changed();
                                }
                                if matches!(
                                    self.duplicates.mode,
                                    IpcDupeMode::ExactBlake3 | IpcDupeMode::SimilarImages
                                ) {
                                    ui.separator();
                                    ui.label("单个文件大小上限");
                                    for (mb, text) in [(512, "512 MB"), (2048, "2 GB"), (0, "不限")] {
                                        changed |= ui
                                            .radio_value(&mut self.duplicates.max_hash_mb, mb, text)
                                            .changed();
                                    }
                                }
                            });
                        });
                    },
                );
                if changed {
                    self.duplicates.groups = Arc::new(Vec::new());
                    self.duplicates.total_groups = 0;
                    self.duplicates.total_wasted_bytes = 0;
                    self.duplicates.scanned = false;
                }
                if self.duplicates.loading {
                    ui.spinner();
                    ui.label("正在扫描…");
                } else if ui
                    .add(primary_button(
                        if self.duplicates.scanned {
                            "重新扫描"
                        } else {
                            "开始扫描"
                        },
                        p,
                    ))
                    .clicked()
                {
                    self.dispatch_duplicates();
                }
            });
        });
        if self.duplicates.loading {
            return;
        }

        let groups = Arc::clone(&self.duplicates.groups);
        if groups.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new(if self.duplicates.scanned {
                        "没有发现符合条件的文件"
                    } else {
                        "选择匹配方式后，点击“开始扫描”"
                    })
                    .size(13.0)
                    .color(p.text_muted),
                );
            });
            return;
        }

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for g in groups.iter() {
                    egui::Frame::NONE
                        .fill(p.bg_header)
                        .inner_margin(egui::Margin::symmetric(16, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let head = format!(
                                "{} 个文件    ·    每个 {}    ·    预计可节省 {}",
                                g.items.len(),
                                format_size(g.size, false),
                                format_size(g.wasted_bytes, false)
                            );
                            let title =
                                ui.label(egui::RichText::new(head).color(p.text_secondary).size(12.0));
                            if let Some(hash) = &g.hash_hex {
                                title.on_hover_text(hash);
                            }
                        });
                    for item in &g.items {
                        let full = join_parent_name(&item.parent_path, &item.name);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            paint_typed_entry_icon(ui, &item.name, false);
                            let width = (ui.available_width() - 80.0).max(140.0);
                            let name = ui
                                .allocate_ui(Vec2::new(width * 0.37, 32.0), |ui| {
                                    ui.add(
                                        egui::Label::new(&item.name)
                                            .truncate()
                                            .sense(egui::Sense::click()),
                                    )
                                    .on_hover_text(&full)
                                })
                                .inner;
                            if name.double_clicked() {
                                shell::open_item(&full);
                            }
                            ui.allocate_ui(Vec2::new(width * 0.63, 32.0), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(compact_path(ui, &item.parent_path))
                                            .size(12.5)
                                            .color(p.text_secondary),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&item.parent_path);
                            });
                            egui::menu::menu_custom_button(ui, toggle_pill("操作", false, p), |ui| {
                                if ui.button("打开").clicked() {
                                    shell::open_item(&full);
                                    ui.close_menu();
                                }
                                if ui.button("打开所在位置").clicked() {
                                    shell::reveal_in_explorer(&full);
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("移至回收站").clicked() {
                                    self.delete_targets = vec![(full.clone(), item.name.clone())];
                                    ui.close_menu();
                                }
                            });
                        });
                    }
                }
            });
    }

    fn render_dialogs(&mut self, ctx: &egui::Context) {
        let p = self.pal;

        if self.show_excludes_dialog {
            let mut open = self.show_excludes_dialog;
            let mut changed = false;
            egui::Window::new("排除规则")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .fixed_size(Vec2::new(420.0, 320.0))
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .checkbox(&mut self.config.excludes_enabled, "启用排除规则")
                            .changed()
                        {
                            changed = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("恢复默认").clicked() {
                                self.config.excludes = default_excludes();
                                self.config.excludes_enabled = true;
                                changed = true;
                            }
                        });
                    });
                    ui.label(
                        egui::RichText::new("输入文件名、路径或通配符，例如 node_modules 或 *.tmp")
                            .size(12.0)
                            .color(p.text_muted),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.new_exclude_draft).desired_width(290.0));
                        if ui.add(primary_button("添加", p)).clicked() {
                            let val = self.new_exclude_draft.trim().to_string();
                            if !val.is_empty() && !self.config.excludes.contains(&val) {
                                self.config.excludes.push(val);
                                self.new_exclude_draft.clear();
                                changed = true;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                        let mut remove_idx = None;
                        for (i, item) in self.config.excludes.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(item).monospace().size(12.0));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("移除").clicked() {
                                        remove_idx = Some(i);
                                    }
                                });
                            });
                        }
                        if let Some(i) = remove_idx {
                            self.config.excludes.remove(i);
                            changed = true;
                        }
                    });
                });
            if !open {
                self.show_excludes_dialog = false;
            }
            if changed {
                self.config.save();
                self.dispatch_fetch(0);
            }
        }

        if self.show_bookmarks_dialog {
            let mut open = self.show_bookmarks_dialog;
            let mut changed = false;
            egui::Window::new("搜索书签")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .fixed_size(Vec2::new(430.0, 300.0))
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(format!("当前搜索 “{}”", self.query))
                            .size(12.0)
                            .color(p.text_secondary),
                    );
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_bookmark_name)
                                .desired_width(280.0)
                                .hint_text("书签名称"),
                        );
                        if ui.add(primary_button("保存搜索", p)).clicked() {
                            let name = self.new_bookmark_name.trim().to_string();
                            if !name.is_empty() {
                                self.config.bookmarks.push(Bookmark {
                                    name,
                                    query: self.query.clone(),
                                    fuzzy: self.fuzzy_mode,
                                });
                                self.new_bookmark_name.clear();
                                changed = true;
                            }
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                        let mut remove_idx = None;
                        let mut load_bm: Option<Bookmark> = None;
                        for (i, bm) in self.config.bookmarks.iter().enumerate() {
                            ui.horizontal(|ui| {
                                if ui.button(&bm.name).clicked() {
                                    load_bm = Some(bm.clone());
                                }
                                ui.label(
                                    egui::RichText::new(&bm.query)
                                        .monospace()
                                        .size(12.0)
                                        .color(p.text_muted),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("删除").clicked() {
                                        remove_idx = Some(i);
                                    }
                                });
                            });
                        }
                        if let Some(bm) = load_bm {
                            self.apply_bookmark(&bm);
                            self.show_bookmarks_dialog = false;
                        }
                        if let Some(i) = remove_idx {
                            self.config.bookmarks.remove(i);
                            changed = true;
                        }
                    });
                });
            if !open {
                self.show_bookmarks_dialog = false;
            }
            if changed {
                self.config.save();
            }
        }

        if let Some((old_full, mut draft)) = self.rename_target.clone() {
            let mut close = false;
            let mut commit = false;
            egui::Window::new("重命名")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .fixed_size(Vec2::new(380.0, 110.0))
                .show(ctx, |ui| {
                    ui.label(egui::RichText::new("新名称").size(12.0).color(p.text_secondary));
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut draft)
                            .desired_width(f32::INFINITY)
                            .font(egui::FontId::proportional(13.5)),
                    );
                    if self.rename_needs_focus {
                        resp.request_focus();
                        self.rename_needs_focus = false;
                    }
                    if ctx.input(|i| i.key_pressed(Key::Enter)) {
                        commit = true;
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add(primary_button("重命名", p)).clicked() {
                            commit = true;
                        }
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });

            if commit {
                let old_name = std::path::Path::new(&old_full)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match shell::rename_item(&old_full, &draft) {
                    Ok(new_full) => {
                        if !old_name.is_empty() {
                            self.rename_undo_stack.push(vec![(new_full, old_name)]);
                        }
                        self.set_toast(format!("已重命名为 {draft}，按 Ctrl+Z 可撤销"));
                        self.rename_target = None;
                        self.dispatch_fetch(self.cached_offset);
                    }
                    Err(e) => {
                        self.set_toast(format!("重命名失败 · {e}"));
                        self.rename_target = None;
                    }
                }
            } else if close {
                self.rename_target = None;
            } else {
                self.rename_target = Some((old_full, draft));
            }
        }

        if let Some(mut batch) = self.batch_rename.take() {
            let mut close = false;
            let mut commit = false;
            let preview_names = compute_batch_rename_preview(&batch);
            let mut open = true;

            egui::Window::new(format!("批量重命名 · {} 项", batch.items.len()))
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size(Vec2::new(620.0, 420.0))
                .show(ctx, |ui| {
                    egui::Grid::new("batch_rename_grid")
                        .num_columns(4)
                        .spacing([8.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("查找");
                            ui.add(egui::TextEdit::singleline(&mut batch.find).desired_width(170.0));
                            ui.label("替换为");
                            ui.add(egui::TextEdit::singleline(&mut batch.replace).desired_width(170.0));
                            ui.end_row();

                            ui.label("前缀");
                            ui.add(egui::TextEdit::singleline(&mut batch.prefix).desired_width(170.0));
                            ui.label("文件名后缀");
                            ui.add(egui::TextEdit::singleline(&mut batch.suffix).desired_width(170.0));
                            ui.end_row();
                        });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut batch.use_regex, "正则表达式");
                        ui.separator();
                        ui.label("大小写");
                        for (mode, lbl) in [
                            (RenameCaseMode::Keep, "保持原样"),
                            (RenameCaseMode::Lower, "小写"),
                            (RenameCaseMode::Upper, "大写"),
                        ] {
                            let active = batch.case_mode == mode;
                            if ui.add(toggle_pill(lbl, active, p)).clicked() {
                                batch.case_mode = mode;
                            }
                        }
                        ui.separator();
                        ui.label("起始编号");
                        ui.add(egui::DragValue::new(&mut batch.counter_start).range(0..=999_999));
                        ui.label("位数");
                        ui.add(egui::DragValue::new(&mut batch.counter_pad).range(1..=6));
                    });
                    ui.label(
                        egui::RichText::new("在替换内容、前缀或后缀中输入 {n} 可连续编号，例如 photo_{n}。")
                            .size(12.0)
                            .color(p.text_muted),
                    );
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(210.0).show(ui, |ui| {
                        egui::Grid::new("batch_rename_preview")
                            .num_columns(2)
                            .spacing([18.0, 4.0])
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new("原名称").strong().size(12.0));
                                ui.label(egui::RichText::new("新名称").strong().size(12.0));
                                ui.end_row();
                                for ((_, old_name), new_name) in batch.items.iter().zip(preview_names.iter())
                                {
                                    ui.label(
                                        egui::RichText::new(old_name).size(12.0).color(p.text_secondary),
                                    );
                                    let changed = old_name != new_name;
                                    ui.label(egui::RichText::new(new_name).size(12.0).color(if changed {
                                        p.accent_blue
                                    } else {
                                        p.text_muted
                                    }));
                                    ui.end_row();
                                }
                            });
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add(primary_button("应用重命名", p)).clicked() {
                            commit = true;
                        }
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });

            if commit {
                let mut undo_ops = Vec::new();
                let mut renamed = 0usize;
                let mut failed = 0usize;
                for ((old_full, old_name), new_name) in batch.items.iter().zip(preview_names.into_iter()) {
                    if old_name == &new_name {
                        continue;
                    }
                    match shell::rename_item(old_full, &new_name) {
                        Ok(new_full) => {
                            renamed += 1;
                            undo_ops.push((new_full, old_name.clone()));
                        }
                        Err(_) => failed += 1,
                    }
                }
                if !undo_ops.is_empty() {
                    self.rename_undo_stack.push(undo_ops);
                }
                if failed == 0 {
                    self.set_toast(format!("已重命名 {renamed} 项，按 Ctrl+Z 可撤销"));
                } else {
                    self.set_toast(format!("已重命名 {renamed} 项，另有 {failed} 项失败"));
                }
                self.dispatch_fetch(self.cached_offset);
            } else if !close && open {
                self.batch_rename = Some(batch);
            }
        }

        if !self.delete_targets.is_empty() {
            let targets = self.delete_targets.clone();
            let mut close = false;
            let mut confirm = false;
            egui::Window::new("移至回收站")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .fixed_size(Vec2::new(400.0, 120.0))
                .show(ctx, |ui| {
                    let prompt = if targets.len() == 1 {
                        format!("将“{}”移至回收站？", targets[0].1)
                    } else {
                        format!("将选中的 {} 项移至回收站？", targets.len())
                    };
                    ui.label(egui::RichText::new(prompt).size(13.0).color(p.text_primary));
                    let preview_path = if targets.len() == 1 {
                        targets[0].0.clone()
                    } else {
                        format!("{}, ...", targets[0].0)
                    };
                    ui.label(egui::RichText::new(preview_path).size(12.0).color(p.text_muted));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let del_btn =
                            egui::Button::new(egui::RichText::new("移至回收站").color(Color32::WHITE))
                                .fill(p.status_err)
                                .stroke(Stroke::NONE);
                        if ui.add(del_btn).clicked() {
                            confirm = true;
                        }
                        if ui.button("取消").clicked() {
                            close = true;
                        }
                    });
                });

            if confirm {
                let paths: Vec<String> = targets.iter().map(|(p, _)| p.clone()).collect();
                let cnt = paths.len();
                match shell::recycle_items(&paths) {
                    Ok(()) => {
                        self.set_toast(if cnt == 1 {
                            format!("已将 {} 移至回收站", targets[0].1)
                        } else {
                            format!("已将 {cnt} 项移至回收站")
                        });
                        if self.view == AppView::Duplicates {
                            self.dispatch_duplicates();
                        } else {
                            self.dispatch_fetch(self.cached_offset);
                        }
                    }
                    Err(e) => self.set_toast(e),
                }
                self.delete_targets.clear();
            } else if close {
                self.delete_targets.clear();
            }
        }

        if self.show_custom_filters_dialog {
            let mut open = self.show_custom_filters_dialog;
            let mut changed = false;
            egui::Window::new("自定义分类")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .fixed_size(Vec2::new(470.0, 340.0))
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new("每个分类对应一条搜索条件，例如用 ext:xls;xlsx;csv 查找表格。")
                            .size(12.0)
                            .color(p.text_muted),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_filter_name)
                                .desired_width(110.0)
                                .hint_text("分类名称"),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_filter_query)
                                .desired_width(240.0)
                                .hint_text("搜索条件，例如 ext:xls;xlsx"),
                        );
                        if ui.add(primary_button("添加", p)).clicked() {
                            let n = self.new_filter_name.trim().to_string();
                            let q = self.new_filter_query.trim().to_string();
                            if !n.is_empty() && !q.is_empty() {
                                self.config
                                    .custom_filters
                                    .push(CustomFilter { name: n, query: q });
                                self.new_filter_name.clear();
                                self.new_filter_query.clear();
                                changed = true;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if ui.small_button("恢复预设").clicked() {
                            self.config.custom_filters = default_custom_filters();
                            self.active_custom_filter = None;
                            changed = true;
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                        let mut remove_idx = None;
                        for (i, cf) in self.config.custom_filters.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(&cf.name).strong().size(12.0));
                                ui.label(
                                    egui::RichText::new(&cf.query)
                                        .monospace()
                                        .size(12.0)
                                        .color(p.text_muted),
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("删除").clicked() {
                                        remove_idx = Some(i);
                                    }
                                });
                            });
                        }
                        if let Some(i) = remove_idx {
                            self.config.custom_filters.remove(i);
                            if self.active_custom_filter == Some(i) {
                                self.active_custom_filter = None;
                            }
                            changed = true;
                        }
                    });
                });
            if !open {
                self.show_custom_filters_dialog = false;
            }
            if changed {
                self.config.save();
                self.dispatch_fetch(0);
            }
        }

        if self.show_options_dialog {
            let mut save_cfg = false;
            let had_popup = ctx.memory(|m| m.any_popup_open());
            let settings = egui::Window::new("设置")
                .title_bar(false)
                .resizable(false)
                .anchor(egui::Align2::RIGHT_TOP, Vec2::new(-12.0, 41.0))
                .default_width(278.0)
                .frame(egui::Frame::window(&ctx.style()).inner_margin(egui::Margin::symmetric(14, 12)))
                .show(ctx, |ui| {
                    ui.set_width(278.0);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 7.0);
                    ui.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
                    ui.horizontal(|ui| {
                        for (i, label) in ["常规", "索引范围", "网络服务"].into_iter().enumerate() {
                            if text_tab(ui, label, self.settings_page == i, p).clicked() {
                                self.settings_page = i;
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("×").size(18.0).color(p.text_muted),
                                    )
                                    .frame(false)
                                    .min_size(Vec2::splat(24.0)),
                                )
                                .on_hover_text("关闭")
                                .clicked()
                            {
                                self.show_options_dialog = false;
                            }
                        });
                    });
                    ui.separator();
                    match self.settings_page {
                        0 => {
                            setting_row(ui, "外观", |ui| {
                                let mut kind = self.config.theme;
                                let title = match kind {
                                    ThemeKind::Light => "浅色",
                                    ThemeKind::Dark => "深色",
                                    ThemeKind::Classic => "经典",
                                };
                                select_box("appearance", title).show_ui(ui, |ui| {
                                    ui.selectable_value(&mut kind, ThemeKind::Light, "浅色");
                                    ui.selectable_value(&mut kind, ThemeKind::Dark, "深色");
                                    ui.selectable_value(&mut kind, ThemeKind::Classic, "经典");
                                });
                                if kind != self.config.theme {
                                    self.set_theme(ctx, kind);
                                }
                            });
                            setting_row(ui, "唤起快捷键", |ui| {
                                let mut hk = self.config.hotkey;
                                select_box("global_hotkey", hk.label()).show_ui(ui, |ui| {
                                    for choice in HotkeyChoice::ALL {
                                        ui.selectable_value(&mut hk, choice, choice.label());
                                    }
                                });
                                if hk != self.config.hotkey {
                                    self.config.hotkey = hk;
                                    self.tray_host.rebind_hotkey(hk);
                                    save_cfg = true;
                                }
                            });
                            if !self.tray_host.is_hotkey_registered() {
                                ui.colored_label(p.status_warn, "快捷键已被其他程序占用");
                            }
                            setting_row(ui, "大小单位", |ui| {
                                select_box("size_display", unit_text(self.config.size_unit)).show_ui(
                                    ui,
                                    |ui| {
                                        for unit in SizeDisplayUnit::ALL {
                                            save_cfg |= ui
                                                .selectable_value(
                                                    &mut self.config.size_unit,
                                                    unit,
                                                    unit_text(unit),
                                                )
                                                .changed();
                                        }
                                    },
                                );
                            });
                            ui.separator();
                            let mut top = self.config.always_on_top;
                            if switch_row(ui, "窗口置顶", &mut top, p) {
                                self.set_always_on_top(ctx, top);
                            }
                            save_cfg |= switch_row(ui, "显示扩展名列", &mut self.config.show_ext_col, p);
                        }
                        1 => {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("额外索引文件夹").strong().size(13.0));
                                if self.includes_loading {
                                    ui.label(
                                        egui::RichText::new("正在同步…").size(12.0).color(p.accent_blue),
                                    );
                                }
                            });
                            if self.is_standalone_walk {
                                ui.label(
                                    egui::RichText::new("启动索引服务后可添加网络共享或其他文件夹。")
                                        .size(12.0)
                                        .color(p.text_muted),
                                );
                            } else {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(&mut self.new_include_draft)
                                            .desired_width(201.0)
                                            .hint_text(r"例如 D:\Archive"),
                                    );
                                    if ui.add(primary_button("添加", p)).clicked() {
                                        let p_str = self.new_include_draft.trim().to_string();
                                        if !p_str.is_empty() && !self.include_paths.contains(&p_str) {
                                            let mut next = self.include_paths.clone();
                                            next.push(p_str);
                                            self.new_include_draft.clear();
                                            self.dispatch_set_includes(next);
                                        }
                                    }
                                });
                                egui::ScrollArea::vertical().max_height(130.0).show(ui, |ui| {
                                    if self.include_paths.is_empty() {
                                        ui.label(
                                            egui::RichText::new("默认索引本机所有固定磁盘。")
                                                .size(12.0)
                                                .color(p.text_muted),
                                        );
                                    }
                                    let mut rem_idx = None;
                                    for (i, path_s) in self.include_paths.iter().enumerate() {
                                        ui.horizontal(|ui| {
                                            ui.allocate_ui(Vec2::new(203.0, 26.0), |ui| {
                                                ui.add(egui::Label::new(path_s).truncate())
                                                    .on_hover_text(path_s);
                                            });
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui.small_button("移除").clicked() {
                                                        rem_idx = Some(i);
                                                    }
                                                },
                                            );
                                        });
                                    }
                                    if let Some(i) = rem_idx {
                                        let mut next = self.include_paths.clone();
                                        next.remove(i);
                                        self.dispatch_set_includes(next);
                                    }
                                });
                            }

                            ui.add_space(8.0);
                            if ui.button("管理排除规则").clicked() {
                                self.show_options_dialog = false;
                                self.show_excludes_dialog = true;
                            }
                        }
                        _ => {
                            if self.is_standalone_walk {
                                ui.label("启动索引服务后可配置网络访问。");
                            } else {
                                if server_settings(
                                    ui,
                                    "HTTP",
                                    &mut self.http_enabled,
                                    &mut self.http_bind_addr,
                                    self.http_running,
                                    p,
                                ) {
                                    self.dispatch_set_http_config(
                                        self.http_enabled,
                                        self.http_bind_addr.clone(),
                                    );
                                }
                                ui.separator();
                                if server_settings(
                                    ui,
                                    "ETP/FTP",
                                    &mut self.etp_enabled,
                                    &mut self.etp_bind_addr,
                                    self.etp_running,
                                    p,
                                ) {
                                    self.dispatch_set_etp_config(
                                        self.etp_enabled,
                                        self.etp_bind_addr.clone(),
                                    );
                                }
                            }
                        }
                    }
                });
            if !had_popup
                && !ctx.memory(|m| m.any_popup_open())
                && settings.is_some_and(|w| w.response.clicked_elsewhere())
                && ctx.pointer_interact_pos().is_some_and(|pos| pos.y > 41.0)
            {
                self.show_options_dialog = false;
            }

            if save_cfg {
                self.config.save();
            }
        }

        if self.show_export_dialog {
            let mut open = self.show_export_dialog;
            let mut do_export = false;
            egui::Window::new("导出搜索结果")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .fixed_size(Vec2::new(500.0, 175.0))
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "导出全部 {} 个匹配项",
                            format_thousands(self.total_hits)
                        ))
                        .size(12.0)
                        .color(p.text_secondary),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label("文件格式");
                        for (fmt, lbl) in [
                            (ExportFormat::Csv, "CSV"),
                            (ExportFormat::Efu, "EFU"),
                            (ExportFormat::Txt, "TXT"),
                            (ExportFormat::M3u8, "M3U8"),
                            (ExportFormat::Json, "JSON"),
                        ] {
                            let active = self.export_format == fmt;
                            if ui.add(toggle_pill(lbl, active, p)).clicked() {
                                self.export_format = fmt;
                                let pb = PathBuf::from(&self.export_path_draft);
                                self.export_path_draft =
                                    pb.with_extension(fmt.ext()).to_string_lossy().into_owned();
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.export_path_draft).desired_width(f32::INFINITY),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!self.export_loading, primary_button("导出", p))
                            .clicked()
                        {
                            do_export = true;
                        }
                        if self.export_loading {
                            ui.label(egui::RichText::new("正在导出…").size(12.0).color(p.accent_blue));
                        }
                        if ui.button("取消").clicked() {
                            self.show_export_dialog = false;
                        }
                    });
                });
            if do_export {
                self.dispatch_export_query();
            } else if !open {
                self.show_export_dialog = false;
            }
        }

        if self.show_efu_dialog {
            let mut open = self.show_efu_dialog;
            let mut do_open = false;
            egui::Window::new("打开文件列表")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .fixed_size(Vec2::new(490.0, 145.0))
                .show(ctx, |ui| {
                    ui.label(
                        egui::RichText::new("选择要载入的 EFU 文件。关闭文件列表后可回到实时索引。")
                            .size(12.0)
                            .color(p.text_secondary),
                    );
                    ui.add_space(6.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.efu_path_draft)
                            .desired_width(f32::INFINITY)
                            .hint_text(r"输入 .efu 文件的完整路径"),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add(primary_button("打开文件列表", p)).clicked()
                            && !self.efu_path_draft.trim().is_empty()
                        {
                            do_open = true;
                        }
                        if self.active_efu_path.is_some() && ui.button("关闭当前文件列表").clicked() {
                            self.dispatch_close_efu();
                            self.show_efu_dialog = false;
                        }
                        if ui.button("取消").clicked() {
                            self.show_efu_dialog = false;
                        }
                    });
                });
            if do_open {
                let p = self.efu_path_draft.trim().to_string();
                self.dispatch_open_efu(p);
            } else if !open {
                self.show_efu_dialog = false;
            }
        }

        if self.show_help_dialog {
            let mut open = self.show_help_dialog;
            egui::Window::new("帮助")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_size(Vec2::new(540.0, 430.0)).max_height(ctx.screen_rect().height() - 85.0)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.label(egui::RichText::new("键盘快捷键").strong().size(13.0));
                        ui.add_space(4.0);
                        egui::Grid::new("help_shortcuts_grid")
                            .num_columns(2)
                            .spacing([20.0, 4.0])
                            .show(ui, |ui| {
                                for (k, v) in [
                                    (self.config.hotkey.label(), "显示或隐藏窗口"),
                                    ("Ctrl+L / Ctrl+F", "聚焦搜索框"),
                                    ("↓", "从搜索框进入结果列表"),
                                    ("Up / Down / PgUp / PgDn", "浏览结果，按住 Shift 可连续选择"),
                                    ("Home / End", "跳至第一项或最后一项"),
                                    ("Ctrl+A / Ctrl+Shift+A", "全选已加载的结果"),
                                    ("Enter / Ctrl+Enter", "打开文件或所在位置"),
                                    ("Ctrl+C / Ctrl+Shift+C", "复制文件或完整路径"),
                                    ("F2 / Ctrl+Z / Del", "重命名、撤销重命名、移至回收站"),
                                    ("Ctrl+I / Ctrl+U / Ctrl+R", "区分大小写、匹配路径、正则表达式"),
                                    ("Ctrl+B", "切换全词匹配"),
                                    ("Ctrl+D / Ctrl+Shift+B", "保存或管理搜索书签"),
                                    ("Ctrl+Shift+F", "管理自定义分类"),
                                    ("Ctrl+S / Ctrl+O", "导出结果或打开 EFU 文件列表"),
                                    ("Alt+P", "展开或收起详情"),
                                    ("Ctrl+P", "打开设置"),
                                    ("F5 / Esc / F1", "刷新、清空或关闭、帮助"),
                                ] {
                                    ui.label(egui::RichText::new(k).monospace().size(12.0));
                                    ui.label(egui::RichText::new(v).size(12.0).color(p.text_secondary));
                                    ui.end_row();
                                }
                            });

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("搜索语法").strong().size(13.0));
                        ui.add_space(4.0);
                        egui::Grid::new("help_syntax_grid")
                            .num_columns(2)
                            .spacing([20.0, 4.0])
                            .show(ui, |ui| {
                                for (k, v) in [
                                    ("foo bar | baz !tmp", "空格表示同时满足，| 表示任选，! 表示排除"),
                                    ("ext:rs;toml;pdf", "匹配一个或多个扩展名"),
                                    ("size:>50mb  size:>1pb", "按大小筛选"),
                                    ("dm:today  dm:2026-01-01", "按修改日期筛选"),
                                    ("path:projects", "匹配完整路径中的文字"),
                                    ("file: / dir:", "只查找文件或文件夹"),
                                    ("fuzzy:query", "模糊搜索"),
                                    ("regex:^lib_.*\\.rs$", "正则表达式"),
                                    ("ww:main  case:README", "全词匹配或区分大小写"),
                                    ("content:\"TODO\"", "查找文本内容，限 32 MB 以内的本地文件"),
                                    ("width:>=1920 height:1080", "按图片宽度和高度筛选"),
                                    ("empty: / childcount:>10", "空文件、空文件夹或直接子项数量"),
                                    ("depth:<=3 / attrib:h", "目录深度或文件属性"),
                                ] {
                                    ui.label(egui::RichText::new(k).monospace().size(12.0));
                                    ui.label(egui::RichText::new(v).size(12.0).color(p.text_secondary));
                                    ui.end_row();
                                }
                            });

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new("关于与许可").strong().size(13.0));
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "Anything v{} ({}) — GNU GPLv3",
                                env!("CARGO_PKG_VERSION"),
                                APP_ID,
                            ))
                            .size(12.0)
                            .color(p.text_primary),
                        );
                        ui.label(
                            egui::RichText::new(
                                "Copyright (C) 2026 HrshD1eux <hrshd1eux@proton.me>. All rights reserved. Licensed under GNU GPL v3.0.",
                            )
                            .size(11.0)
                            .color(p.text_muted),
                        );
                    });
                });
            if !open {
                self.show_help_dialog = false;
            }
        }

        if self.show_status_dialog {
            let mut open = self.show_status_dialog;
            egui::Window::new("索引状态")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .fixed_size(Vec2::new(330.0, 188.0))
                .show(ctx, |ui| {
                    if let Some(info) = &self.daemon_status {
                        if let Some(err) = &info.error {
                            ui.label(egui::RichText::new(err).color(p.status_err));
                        } else {
                            egui::Grid::new("status_grid")
                                .num_columns(2)
                                .spacing([16.0, 5.0])
                                .show(ui, |ui| {
                                    ui.label("索引项目");
                                    ui.label(format_thousands(info.total_indexed));
                                    ui.end_row();
                                    ui.label("磁盘");
                                    ui.label(if info.volumes.is_empty() {
                                        "-".into()
                                    } else {
                                        info.volumes.join(", ")
                                    });
                                    ui.end_row();
                                    ui.label("内存占用");
                                    ui.label(format!("{:.1} MB", info.memory_mb));
                                    ui.end_row();
                                    ui.label("索引版本");
                                    ui.label(info.revision.to_string());
                                    ui.end_row();
                                    ui.label("当前状态");
                                    ui.label(if info.indexing { "正在索引" } else { "就绪" });
                                    ui.end_row();
                                });
                        }
                    }
                    ui.add_space(10.0);
                    ui.separator();

                    ui.horizontal(|ui| {
                        if ui.button("刷新").clicked() {
                            self.query_daemon_status();
                        }
                        if ui.button("最小化到托盘").clicked() {
                            self.window_visible = false;
                            self.show_status_dialog = false;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                    });
                });
            if !open {
                self.show_status_dialog = false;
            }
        }
    }
}

impl eframe::App for SearchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.applied_initial_topmost {
            self.applied_initial_topmost = true;
            if self.config.always_on_top {
                ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            }
        }

        for ev in self.tray_host.poll_events() {
            match ev {
                TrayEvent::ToggleVisible => {
                    self.window_visible = !self.window_visible;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(!self.window_visible));
                    if self.window_visible {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        self.focus_search = true;
                        if self.view == AppView::Search {
                            self.dispatch_fetch(self.cached_offset);
                        }
                    }
                }
                TrayEvent::Show => {
                    self.window_visible = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    self.focus_search = true;
                }
                TrayEvent::Exit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        self.drain_results();
        self.handle_shortcuts(ctx);

        self.render_top_header(ctx);
        self.render_status_bar(ctx);
        self.render_details_pane(ctx);

        let bg = self.pal.bg_surface;
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(bg))
            .show(ctx, |ui| match self.view {
                AppView::Search => self.render_search_table(ui),
                AppView::DiskUsage => self.render_disk_usage_view(ui),
                AppView::Duplicates => self.render_duplicates_view(ui),
            });

        self.render_dialogs(ctx);
    }
}

fn text_tab(ui: &mut egui::Ui, label: &str, active: bool, p: ThemePalette) -> egui::Response {
    let color = if active { p.accent_blue } else { p.text_secondary };
    let tab = ui.add(egui::Button::new(egui::RichText::new(label).color(color))
        .fill(Color32::TRANSPARENT).stroke(Stroke::NONE));
    if active || tab.hovered() || tab.has_focus() {
        let r = tab.rect.shrink2(Vec2::new(8.0, 0.0));
        ui.painter().hline(
            r.x_range(),
            r.bottom(),
            Stroke::new(2.0, if active { p.accent_blue } else { p.border_input }),
        );
    }
    tab
}

fn select_box(id: &str, text: &str) -> egui::ComboBox {
    egui::ComboBox::from_id_salt(id)
        .selected_text(text)
        .width(148.0)
        .icon(|ui, rect, visuals, _, _| {
            let center = rect.center();
            ui.painter().add(egui::Shape::line(
                vec![
                    center + Vec2::new(-3.5, -1.5),
                    center + Vec2::new(0.0, 2.0),
                    center + Vec2::new(3.5, -1.5),
                ],
                Stroke::new(1.2, visuals.fg_stroke.color),
            ));
        })
}

fn setting_row(ui: &mut egui::Ui, label: &str, control: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui(Vec2::new(124.0, 27.0), |ui| {
            ui.set_width(124.0);
            ui.label(label);
        });
        control(ui);
    });
}

fn switch_row(ui: &mut egui::Ui, label: &str, value: &mut bool, p: ThemePalette) -> bool {
    let (rect, mut response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), egui::Sense::click());
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, ui.is_enabled(), *value, label)
    });
    ui.painter().text(
        rect.left_center(),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.0),
        p.text_primary,
    );
    let track = Rect::from_center_size(rect.right_center() - Vec2::new(16.0, 0.0), Vec2::new(32.0, 17.0));
    let stroke = if response.has_focus() || response.hovered() {
        p.accent_blue
    } else {
        p.text_muted
    };
    ui.painter().rect(
        track,
        9,
        if *value { p.accent_blue } else { p.bg_panel },
        Stroke::new(1.0, if *value { p.accent_blue } else { stroke }),
        egui::StrokeKind::Inside,
    );
    let offset = if *value { 7.5 } else { -7.5 };
    ui.painter().circle_filled(
        track.center() + Vec2::new(offset, 0.0),
        5.0,
        if *value { p.bg_surface } else { stroke },
    );
    response.changed()
}

fn server_settings(
    ui: &mut egui::Ui,
    name: &str,
    enabled: &mut bool,
    addr: &mut String,
    running: bool,
    p: ThemePalette,
) -> bool {
    ui.push_id(name, |ui| {
        switch_row(ui, name, enabled, p);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(addr)
                    .desired_width(154.0)
                    .hint_text("地址和端口"),
            );
            ui.label(
                egui::RichText::new(if running { "运行中" } else { "已关闭" })
                    .size(12.0)
                    .color(if running { p.status_ok } else { p.text_muted }),
            );
            ui.button("应用").clicked()
        })
        .inner
    })
    .inner
}

const QUICK_TYPES: [TypeFilter; 4] = [
    TypeFilter::All,
    TypeFilter::Documents,
    TypeFilter::Images,
    TypeFilter::Folders,
];

fn tool_button(
    ui: &egui::Ui,
    icon: &str,
    label: &str,
    active: bool,
    p: ThemePalette,
) -> egui::Button<'static> {
    let color = if active { p.accent_blue } else { p.text_secondary };
    let mut job = egui::text::LayoutJob::default();
    let family = egui::FontFamily::Name("fluent".into());
    if ui.fonts(|fonts| fonts.families().contains(&family)) {
        job.append(
            icon,
            0.0,
            egui::TextFormat::simple(egui::FontId::new(14.0, family), color),
        );
    }
    job.append(
        label,
        if job.text.is_empty() { 0.0 } else { 7.0 },
        egui::TextFormat::simple(egui::FontId::proportional(13.0), color),
    );
    let button = egui::Button::new(job)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6));
    if active {
        button.fill(p.bg_pill_active)
    } else {
        button
    }
}

fn toggle_pill(label: &str, active: bool, p: ThemePalette) -> egui::Button<'_> {
    let color = if active { p.accent_blue } else { p.text_secondary };
    egui::Button::new(egui::RichText::new(label).size(13.0).color(color))
        .fill(if active {
            p.bg_pill_active
        } else {
            Color32::TRANSPARENT
        })
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6))
}

fn unit_text(unit: SizeDisplayUnit) -> &'static str {
    match unit {
        SizeDisplayUnit::AutoBytes => "自动按字节",
        SizeDisplayUnit::AutoBits => "自动按比特",
        SizeDisplayUnit::Bits => "比特 · b",
        SizeDisplayUnit::Bytes => "字节 · B",
        _ => unit.label(),
    }
}

fn primary_button(label: &str, p: ThemePalette) -> egui::Button<'_> {
    egui::Button::new(egui::RichText::new(label).color(p.bg_surface))
        .fill(p.accent_blue)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6))
}

fn page_toolbar(ui: &mut egui::Ui, p: ThemePalette, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::NONE
        .fill(p.bg_chrome)
        .inner_margin(egui::Margin::symmetric(14, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.x = 12.0;
            ui.visuals_mut().widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
            contents(ui);
        });
}

fn table_style(ui: &mut egui::Ui) {
    // Selectable labels capture clicks and drags before the table row receives them.
    ui.style_mut().interaction.selectable_labels = false;
    ui.visuals_mut().widgets.noninteractive.bg_stroke = Stroke::NONE;
    ui.spacing_mut().item_spacing = Vec2::ZERO;
}

// Keep manually adjusted widths until the available space changes.
fn table_resized(ui: &egui::Ui, name: &str) -> bool {
    let id = ui.id().with(name);
    let width = ui.available_width().round();
    ui.data_mut(|data| {
        let old = data.get_temp::<f32>(id);
        data.insert_temp(id, width);
        old != Some(width)
    })
}

fn compact_path<'a>(ui: &egui::Ui, path: &'a str) -> std::borrow::Cow<'a, str> {
    let width = (ui.available_width() - 10.0).max(50.0);
    let font = egui::FontId::proportional(12.5);
    // Keep the drive and as many complete trailing folders as the column can show.
    ui.fonts(|fonts| {
        let measure = |ch| fonts.glyph_width(&font, ch);
        let Some(first) = path.find(['\\', '/']) else {
            return path.into();
        };
        let root = &path[..=first];
        let mut left = width - root.chars().map(measure).sum::<f32>();
        let reserve = measure('…');
        let mut cut = path.len();
        let mut folder = path.len();
        for (idx, ch) in path.char_indices().rev() {
            if idx <= first {
                return path.into();
            }
            left -= measure(ch);
            if left < 0.0 {
                let from = if folder < path.len() { folder } else { cut };
                return format!("{root}…{}", &path[from..]).into();
            }
            if left >= reserve {
                cut = idx;
                if matches!(ch, '\\' | '/') {
                    folder = idx;
                }
            }
        }
        path.into()
    })
}

#[derive(Clone, Copy)]
enum RowAction {
    CopyFile,
    CopyPath,
    Rename,
    Delete,
    OpenTerminal,
}

fn context_menu_items(ui: &mut egui::Ui, name: &str, full_path: &str) -> Option<RowAction> {
    let mut act = None;
    if ui.button("打开").clicked() {
        shell::open_item(full_path);
        ui.close_menu();
    }
    if ui.button("打开所在位置").clicked() {
        shell::reveal_in_explorer(full_path);
        ui.close_menu();
    }
    if ui.button("在此处打开终端").clicked() {
        act = Some(RowAction::OpenTerminal);
        ui.close_menu();
    }
    ui.separator();
    if ui.button("复制文件\tCtrl+C").clicked() {
        act = Some(RowAction::CopyFile);
        ui.close_menu();
    }
    if ui.button("复制完整路径\tCtrl+Shift+C").clicked() {
        act = Some(RowAction::CopyPath);
        ui.close_menu();
    }
    if ui.button("复制名称").clicked() {
        ui.ctx().copy_text(name.to_string());
        ui.close_menu();
    }
    ui.separator();
    if ui.button("重命名\tF2").clicked() {
        act = Some(RowAction::Rename);
        ui.close_menu();
    }
    if ui.button("移至回收站\tDel").clicked() {
        act = Some(RowAction::Delete);
        ui.close_menu();
    }
    ui.separator();
    if ui.button("属性").clicked() {
        shell::show_properties(full_path);
        ui.close_menu();
    }
    act
}

fn build_highlighted_job(text: &str, spans: &[(u16, u16)], p: ThemePalette) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let normal = egui::TextFormat {
        font_id: egui::FontId::proportional(13.0),
        color: p.text_primary,
        ..Default::default()
    };
    let highlight = egui::TextFormat {
        font_id: egui::FontId::proportional(13.0),
        color: p.text_primary,
        background: p.bg_match_pill,
        ..Default::default()
    };

    if spans.is_empty() {
        job.append(text, 0.0, normal);
        return job;
    }

    let mut cursor = 0usize;
    for &(s, e) in spans {
        let start = (s as usize).min(text.len());
        let end = (e as usize).min(text.len());
        if start < cursor || start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        if start > cursor {
            job.append(&text[cursor..start], 0.0, normal.clone());
        }
        job.append(&text[start..end], 0.0, highlight.clone());
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, normal);
    }
    job
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn worker_loop(
    rx: Receiver<WorkerReq>,
    tx: Sender<WorkerResp>,
    ctx: egui::Context,
    local_index: Option<Arc<SearchIndex>>,
) {
    let mut file_list_index: Option<Arc<SearchIndex>> = None;
    while let Ok(mut req) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            req = newer;
        }

        let active_local = file_list_index.as_ref().or(local_index.as_ref());

        let resp = match req {
            WorkerReq::Search {
                generation,
                effective_query,
                sort_field,
                sort_dir,
                fuzzy,
                modes,
                excludes,
                offset,
                limit,
            } => {
                if let Some(idx) = active_local {
                    let opts = QueryOptions {
                        sort_field: sort_field.into(),
                        sort_dir: sort_dir.into(),
                        fuzzy_mode: fuzzy,
                        modes: modes.into(),
                        excludes,
                        offset,
                        limit,
                    };
                    let out = execute_query(idx, &effective_query, &opts, None);
                    WorkerResp::Search {
                        generation,
                        effective_query,
                        sort_field,
                        sort_dir,
                        fuzzy,
                        modes,
                        offset,
                        total_indexed: out.total_indexed,
                        total_hits: out.total_hits,
                        elapsed_us: out.elapsed_us,
                        rows: out.rows.into_iter().map(IpcRow::from).collect(),
                        indexing: false,
                        error: None,
                    }
                } else {
                    let ipc_req = IpcRequest::Query {
                        query: effective_query.clone(),
                        sort_field,
                        sort_dir,
                        fuzzy,
                        modes,
                        excludes,
                        offset,
                        limit,
                    };
                    match connect_and_send(&ipc_req) {
                        Ok(IpcResponse::QueryResult {
                            total_indexed,
                            total_hits,
                            elapsed_us,
                            rows,
                            indexing,
                        }) => WorkerResp::Search {
                            generation,
                            effective_query,
                            sort_field,
                            sort_dir,
                            fuzzy,
                            modes,
                            offset,
                            total_indexed,
                            total_hits,
                            elapsed_us,
                            rows,
                            indexing,
                            error: None,
                        },
                        Ok(IpcResponse::Error(msg)) => WorkerResp::Search {
                            generation,
                            effective_query,
                            sort_field,
                            sort_dir,
                            fuzzy,
                            modes,
                            offset,
                            total_indexed: 0,
                            total_hits: 0,
                            elapsed_us: 0,
                            rows: Vec::new(),
                            indexing: false,
                            error: Some(msg),
                        },
                        Ok(_) => WorkerResp::Search {
                            generation,
                            effective_query,
                            sort_field,
                            sort_dir,
                            fuzzy,
                            modes,
                            offset,
                            total_indexed: 0,
                            total_hits: 0,
                            elapsed_us: 0,
                            rows: Vec::new(),
                            indexing: false,
                            error: Some("unexpected response".into()),
                        },
                        Err(e) => WorkerResp::Search {
                            generation,
                            effective_query,
                            sort_field,
                            sort_dir,
                            fuzzy,
                            modes,
                            offset,
                            total_indexed: 0,
                            total_hits: 0,
                            elapsed_us: 0,
                            rows: Vec::new(),
                            indexing: false,
                            error: Some(e.to_string()),
                        },
                    }
                }
            }
            WorkerReq::DiskUsage { parent_entry_id } => {
                if let Some(idx) = active_local {
                    let totals = compute_all_folder_totals(idx);
                    let du = query_disk_usage(idx, &totals, parent_entry_id, 500);
                    WorkerResp::DiskUsage {
                        current_entry_id: du.current_entry_id,
                        current_path: du.current_path,
                        parent_entry_id: du.parent_entry_id,
                        total_size: du.total_size,
                        elapsed_us: du.elapsed_us,
                        items: du.items.into_iter().map(IpcDiskUsageEntry::from).collect(),
                        error: None,
                    }
                } else {
                    match connect_and_send(&IpcRequest::DiskUsage {
                        parent_entry_id,
                        limit: 500,
                    }) {
                        Ok(IpcResponse::DiskUsage {
                            current_entry_id,
                            current_path,
                            parent_entry_id,
                            total_size,
                            elapsed_us,
                            items,
                        }) => WorkerResp::DiskUsage {
                            current_entry_id,
                            current_path,
                            parent_entry_id,
                            total_size,
                            elapsed_us,
                            items,
                            error: None,
                        },
                        Ok(IpcResponse::Error(e)) => WorkerResp::DiskUsage {
                            current_entry_id: None,
                            current_path: String::new(),
                            parent_entry_id: None,
                            total_size: 0,
                            elapsed_us: 0,
                            items: Vec::new(),
                            error: Some(e),
                        },
                        Err(e) => WorkerResp::DiskUsage {
                            current_entry_id: None,
                            current_path: String::new(),
                            parent_entry_id: None,
                            total_size: 0,
                            elapsed_us: 0,
                            items: Vec::new(),
                            error: Some(e.to_string()),
                        },
                        _ => WorkerResp::DiskUsage {
                            current_entry_id: None,
                            current_path: String::new(),
                            parent_entry_id: None,
                            total_size: 0,
                            elapsed_us: 0,
                            items: Vec::new(),
                            error: Some("unexpected response".into()),
                        },
                    }
                }
            }
            WorkerReq::Duplicates {
                query,
                excludes,
                mode,
                max_groups,
                max_hash_mb,
            } => {
                if let Some(idx) = active_local {
                    let out =
                        find_duplicates(idx, &query, &excludes, mode.into(), max_groups, max_hash_mb, None);
                    WorkerResp::Duplicates {
                        total_groups: out.total_groups,
                        total_wasted_bytes: out.total_wasted_bytes,
                        elapsed_us: out.elapsed_us,
                        groups: out.groups.into_iter().map(IpcDuplicateGroup::from).collect(),
                        error: None,
                    }
                } else {
                    match connect_and_send(&IpcRequest::FindDuplicates {
                        query,
                        excludes,
                        mode,
                        max_groups,
                        max_hash_mb,
                    }) {
                        Ok(IpcResponse::Duplicates {
                            total_groups,
                            total_wasted_bytes,
                            elapsed_us,
                            groups,
                        }) => WorkerResp::Duplicates {
                            total_groups,
                            total_wasted_bytes,
                            elapsed_us,
                            groups,
                            error: None,
                        },
                        Ok(IpcResponse::Error(e)) => WorkerResp::Duplicates {
                            total_groups: 0,
                            total_wasted_bytes: 0,
                            elapsed_us: 0,
                            groups: Vec::new(),
                            error: Some(e),
                        },
                        Err(e) => WorkerResp::Duplicates {
                            total_groups: 0,
                            total_wasted_bytes: 0,
                            elapsed_us: 0,
                            groups: Vec::new(),
                            error: Some(e.to_string()),
                        },
                        _ => WorkerResp::Duplicates {
                            total_groups: 0,
                            total_wasted_bytes: 0,
                            elapsed_us: 0,
                            groups: Vec::new(),
                            error: Some("unexpected response".into()),
                        },
                    }
                }
            }
            WorkerReq::GetIncludes => match connect_and_send(&IpcRequest::GetIncludes) {
                Ok(IpcResponse::Includes { paths, added_entries }) => WorkerResp::Includes {
                    paths,
                    added_entries,
                    error: None,
                },
                Ok(IpcResponse::Error(e)) => WorkerResp::Includes {
                    paths: Vec::new(),
                    added_entries: 0,
                    error: Some(e),
                },
                Err(e) => WorkerResp::Includes {
                    paths: Vec::new(),
                    added_entries: 0,
                    error: Some(e.to_string()),
                },
                _ => WorkerResp::Includes {
                    paths: Vec::new(),
                    added_entries: 0,
                    error: Some("unexpected response".into()),
                },
            },
            WorkerReq::SetIncludes { paths } => match connect_and_send(&IpcRequest::SetIncludes { paths }) {
                Ok(IpcResponse::Includes { paths, added_entries }) => WorkerResp::Includes {
                    paths,
                    added_entries,
                    error: None,
                },
                Ok(IpcResponse::Error(e)) => WorkerResp::Includes {
                    paths: Vec::new(),
                    added_entries: 0,
                    error: Some(e),
                },
                Err(e) => WorkerResp::Includes {
                    paths: Vec::new(),
                    added_entries: 0,
                    error: Some(e.to_string()),
                },
                _ => WorkerResp::Includes {
                    paths: Vec::new(),
                    added_entries: 0,
                    error: Some("unexpected response".into()),
                },
            },
            WorkerReq::ExportQuery {
                effective_query,
                sort_field,
                sort_dir,
                fuzzy,
                modes,
                excludes,
                format,
                output_path,
            } => {
                let fmt = match format {
                    IpcExportFormat::Csv => ExportFormat::Csv,
                    IpcExportFormat::Efu => ExportFormat::Efu,
                    IpcExportFormat::Txt => ExportFormat::Txt,
                    IpcExportFormat::M3u8 => ExportFormat::M3u8,
                    IpcExportFormat::Json => ExportFormat::Json,
                };
                if let Some(idx) = active_local {
                    let out = execute_query(
                        idx,
                        &effective_query,
                        &QueryOptions {
                            sort_field: sort_field.into(),
                            sort_dir: sort_dir.into(),
                            fuzzy_mode: fuzzy,
                            modes: modes.into(),
                            excludes,
                            offset: 0,
                            limit: usize::MAX,
                        },
                        None,
                    );
                    let rows: Vec<IpcRow> = out.rows.into_iter().map(IpcRow::from).collect();
                    match export_rows_to_path(&output_path, fmt, &rows) {
                        Ok(exported_count) => WorkerResp::Exported {
                            exported_count,
                            elapsed_us: out.elapsed_us,
                            output_path,
                            error: None,
                        },
                        Err(e) => WorkerResp::Exported {
                            exported_count: 0,
                            elapsed_us: 0,
                            output_path,
                            error: Some(e),
                        },
                    }
                } else {
                    let t0 = Instant::now();
                    let mut collected: Vec<IpcRow> = Vec::new();
                    let mut offset = 0usize;
                    let mut err_msg: Option<String> = None;
                    const CHUNK: usize = 25_000;
                    loop {
                        match connect_and_send(&IpcRequest::ExportChunk {
                            query: effective_query.clone(),
                            sort_field,
                            sort_dir,
                            fuzzy,
                            modes,
                            excludes: excludes.clone(),
                            offset,
                            limit: CHUNK,
                        }) {
                            Ok(IpcResponse::QueryResult { total_hits, rows, .. }) => {
                                let got = rows.len();
                                collected.extend(rows);
                                offset += got;
                                if got < CHUNK || collected.len() >= total_hits {
                                    break;
                                }
                            }
                            Ok(IpcResponse::Error(e)) => {
                                err_msg = Some(e);
                                break;
                            }
                            Err(e) => {
                                err_msg = Some(e.to_string());
                                break;
                            }
                            _ => {
                                err_msg = Some("unexpected response".into());
                                break;
                            }
                        }
                    }
                    if let Some(e) = err_msg {
                        WorkerResp::Exported {
                            exported_count: 0,
                            elapsed_us: 0,
                            output_path,
                            error: Some(e),
                        }
                    } else {
                        match export_rows_to_path(&output_path, fmt, &collected) {
                            Ok(exported_count) => WorkerResp::Exported {
                                exported_count,
                                elapsed_us: t0.elapsed().as_micros() as u64,
                                output_path,
                                error: None,
                            },
                            Err(e) => WorkerResp::Exported {
                                exported_count: 0,
                                elapsed_us: 0,
                                output_path,
                                error: Some(e),
                            },
                        }
                    }
                }
            }
            WorkerReq::GetHttpConfig => match connect_and_send(&IpcRequest::GetHttpConfig) {
                Ok(IpcResponse::HttpConfig {
                    enabled,
                    bind_addr,
                    running,
                }) => WorkerResp::HttpConfig {
                    enabled,
                    bind_addr,
                    running,
                    error: None,
                },
                Ok(IpcResponse::Error(e)) => WorkerResp::HttpConfig {
                    enabled: false,
                    bind_addr: String::new(),
                    running: false,
                    error: Some(e),
                },
                Err(e) => WorkerResp::HttpConfig {
                    enabled: false,
                    bind_addr: String::new(),
                    running: false,
                    error: Some(e.to_string()),
                },
                _ => WorkerResp::HttpConfig {
                    enabled: false,
                    bind_addr: String::new(),
                    running: false,
                    error: Some("unexpected response".into()),
                },
            },
            WorkerReq::SetHttpConfig { enabled, bind_addr } => {
                match connect_and_send(&IpcRequest::SetHttpConfig { enabled, bind_addr }) {
                    Ok(IpcResponse::HttpConfig {
                        enabled,
                        bind_addr,
                        running,
                    }) => WorkerResp::HttpConfig {
                        enabled,
                        bind_addr,
                        running,
                        error: None,
                    },
                    Ok(IpcResponse::Error(e)) => WorkerResp::HttpConfig {
                        enabled: false,
                        bind_addr: String::new(),
                        running: false,
                        error: Some(e),
                    },
                    Err(e) => WorkerResp::HttpConfig {
                        enabled: false,
                        bind_addr: String::new(),
                        running: false,
                        error: Some(e.to_string()),
                    },
                    _ => WorkerResp::HttpConfig {
                        enabled: false,
                        bind_addr: String::new(),
                        running: false,
                        error: Some("unexpected response".into()),
                    },
                }
            }
            WorkerReq::GetEtpConfig => match connect_and_send(&IpcRequest::GetEtpConfig) {
                Ok(IpcResponse::EtpConfig {
                    enabled,
                    bind_addr,
                    running,
                }) => WorkerResp::EtpConfig {
                    enabled,
                    bind_addr,
                    running,
                    error: None,
                },
                Ok(IpcResponse::Error(e)) => WorkerResp::EtpConfig {
                    enabled: false,
                    bind_addr: String::new(),
                    running: false,
                    error: Some(e),
                },
                Err(e) => WorkerResp::EtpConfig {
                    enabled: false,
                    bind_addr: String::new(),
                    running: false,
                    error: Some(e.to_string()),
                },
                _ => WorkerResp::EtpConfig {
                    enabled: false,
                    bind_addr: String::new(),
                    running: false,
                    error: Some("unexpected response".into()),
                },
            },
            WorkerReq::SetEtpConfig { enabled, bind_addr } => {
                match connect_and_send(&IpcRequest::SetEtpConfig { enabled, bind_addr }) {
                    Ok(IpcResponse::EtpConfig {
                        enabled,
                        bind_addr,
                        running,
                    }) => WorkerResp::EtpConfig {
                        enabled,
                        bind_addr,
                        running,
                        error: None,
                    },
                    Ok(IpcResponse::Error(e)) => WorkerResp::EtpConfig {
                        enabled: false,
                        bind_addr: String::new(),
                        running: false,
                        error: Some(e),
                    },
                    Err(e) => WorkerResp::EtpConfig {
                        enabled: false,
                        bind_addr: String::new(),
                        running: false,
                        error: Some(e.to_string()),
                    },
                    _ => WorkerResp::EtpConfig {
                        enabled: false,
                        bind_addr: String::new(),
                        running: false,
                        error: Some("unexpected response".into()),
                    },
                }
            }
            WorkerReq::OpenFileList(path) => match efu::load_efu_index(PathBuf::from(&path).as_path()) {
                Ok(idx) => {
                    let entries = idx.live_count;
                    file_list_index = Some(Arc::new(idx));
                    WorkerResp::FileListStatus {
                        path: Some(path),
                        entries,
                        error: None,
                    }
                }
                Err(e) => WorkerResp::FileListStatus {
                    path: None,
                    entries: 0,
                    error: Some(e),
                },
            },
            WorkerReq::CloseFileList => {
                file_list_index = None;
                WorkerResp::FileListStatus {
                    path: None,
                    entries: 0,
                    error: None,
                }
            }
        };

        let _ = tx.send(resp);
        ctx.request_repaint();
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn export_rows_to_path(path: &str, fmt: ExportFormat, rows: &[IpcRow]) -> Result<usize, String> {
    use std::io::Write;
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    match fmt {
        ExportFormat::Csv => {
            writeln!(file, "Name,Path,Size,Modified,IsDir").map_err(|e| e.to_string())?;
            for r in rows {
                let full = join_parent_name(&r.parent_path, &r.name);
                writeln!(
                    file,
                    "\"{}\",\"{}\",{},{},{}",
                    r.name.replace('"', "\"\""),
                    full.replace('"', "\"\""),
                    r.size,
                    r.modified_unix,
                    r.is_dir
                )
                .map_err(|e| e.to_string())?;
            }
        }
        ExportFormat::Efu => {
            writeln!(file, "Filename,Size,Date Modified,Date Created,Attributes")
                .map_err(|e| e.to_string())?;
            for r in rows {
                let full = join_parent_name(&r.parent_path, &r.name);
                let attr = if r.is_dir { 16 } else { 32 };
                let ft = if r.modified_unix > 0 {
                    (r.modified_unix + 11_644_473_600) * 10_000_000
                } else {
                    0
                };
                writeln!(
                    file,
                    "\"{}\",{},{},{},{}",
                    full.replace('"', "\"\""),
                    r.size,
                    ft,
                    ft,
                    attr
                )
                .map_err(|e| e.to_string())?;
            }
        }
        ExportFormat::Txt => {
            for r in rows {
                writeln!(file, "{}", join_parent_name(&r.parent_path, &r.name)).map_err(|e| e.to_string())?;
            }
        }
        ExportFormat::M3u8 => {
            writeln!(file, "#EXTM3U").map_err(|e| e.to_string())?;
            for r in rows {
                if !r.is_dir {
                    writeln!(file, "{}", join_parent_name(&r.parent_path, &r.name))
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        ExportFormat::Json => {
            writeln!(file, "[").map_err(|e| e.to_string())?;
            for (i, r) in rows.iter().enumerate() {
                let comma = if i + 1 < rows.len() { "," } else { "" };
                let full = join_parent_name(&r.parent_path, &r.name)
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"");
                writeln!(
                    file,
                    "  {{\"path\":\"{}\",\"size\":{},\"modified\":{},\"is_dir\":{}}}{}",
                    full, r.size, r.modified_unix, r.is_dir, comma
                )
                .map_err(|e| e.to_string())?;
            }
            writeln!(file, "]").map_err(|e| e.to_string())?;
        }
    }
    Ok(rows.len())
}

fn compute_batch_rename_preview(batch: &BatchRenameState) -> Vec<String> {
    let re = if batch.use_regex && !batch.find.is_empty() {
        RegexBuilder::new(&batch.find).build().ok()
    } else {
        None
    };

    batch
        .items
        .iter()
        .enumerate()
        .map(|(i, (_, orig))| {
            let num = format!(
                "{:0width$}",
                batch.counter_start + i as u32,
                width = batch.counter_pad
            );
            let repl = batch.replace.replace("{n}", &num);
            let pref = batch.prefix.replace("{n}", &num);
            let suff = batch.suffix.replace("{n}", &num);

            let mut out = if let Some(ref r) = re {
                r.replace_all(orig, repl.as_str()).into_owned()
            } else if !batch.find.is_empty() {
                orig.replace(&batch.find, &repl)
            } else {
                orig.clone()
            };

            if !pref.is_empty() {
                out = format!("{pref}{out}");
            }
            if !suff.is_empty() {
                if let Some(dot) = out.rfind('.') {
                    if dot > 0 {
                        let (stem, ext) = out.split_at(dot);
                        out = format!("{stem}{suff}{ext}");
                    } else {
                        out.push_str(&suff);
                    }
                } else {
                    out.push_str(&suff);
                }
            }
            match batch.case_mode {
                RenameCaseMode::Keep => out,
                RenameCaseMode::Lower => out.to_lowercase(),
                RenameCaseMode::Upper => out.to_uppercase(),
            }
        })
        .collect()
}

fn join_parent_name(parent: &str, name: &str) -> String {
    if parent == "/" {
        format!("/{name}")
    } else if parent.ends_with('\\') || parent.ends_with('/') {
        format!("{parent}{name}")
    } else {
        let sep = if parent.contains('/') && !parent.contains('\\') {
            '/'
        } else {
            std::path::MAIN_SEPARATOR
        };
        format!("{parent}{sep}{name}")
    }
}

fn install_ui_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let dir = crate::config::AppConfig::config_path()
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("ui_crash.log"), format!("{info}\n"));
    }));
}

fn main() -> eframe::Result<()> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    for arg in &raw_args {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "Anything {}\nUsage: anything [--walk <PATH>] [--query <QUERY>] [--view search|disk|dupes] [--theme light|dark|classic]",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            "-V" | "--version" => {
                println!("anything {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            _ => {}
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        eprintln!(
            "anything {}: no graphical display detected (DISPLAY/WAYLAND_DISPLAY unset). Use anything-cli or pass --help.",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }

    install_ui_panic_hook();
    shell::set_app_user_model_id(APP_ID);

    let Some(_single_instance) = acquire_single_instance() else {
        return Ok(());
    };

    let mut args = raw_args.into_iter();
    let mut walk_path: Option<PathBuf> = None;
    let mut initial_query: Option<String> = None;
    let mut initial_view = AppView::Search;
    let mut theme_override: Option<ThemeKind> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--walk" => walk_path = args.next().map(PathBuf::from),
            "--query" => initial_query = args.next(),
            "--theme" => theme_override = args.next().map(|s| ThemeKind::from_str_lossy(&s)),
            "--view" => {
                if let Some(v) = args.next() {
                    initial_view = match v.trim().to_ascii_lowercase().as_str() {
                        "disk" | "disk-usage" | "diskusage" => AppView::DiskUsage,
                        "dupes" | "duplicates" => AppView::Duplicates,
                        _ => AppView::Search,
                    };
                }
            }
            _ => {}
        }
    }

    let local_index = walk_path.and_then(|p| {
        let mut idx = SearchIndex::with_capacity(64_000);
        anything_fs::index_directory_walk(&mut idx, &p).ok()?;
        Some(Arc::new(idx))
    });

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([810.0, 540.0])
            .with_min_inner_size([620.0, 400.0])
            .with_icon(Arc::new(app_icon_data()))
            .with_title("Anything"),
        ..Default::default()
    };

    let launch = LaunchOptions {
        initial_query,
        initial_view,
        theme_override,
    };

    eframe::run_native(
        "Anything",
        options,
        Box::new(move |cc| Ok(Box::new(SearchApp::new(cc, local_index, launch)))),
    )
}
