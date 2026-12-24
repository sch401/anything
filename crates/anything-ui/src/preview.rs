use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};

use eframe::egui;
use anything_query::is_cloud_placeholder;

const MAX_PREVIEW_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Default)]
pub struct ItemPreview {
    pub full_path: String,
    pub text_snippet: Option<String>,
    pub note: Option<String>,
    pub is_dir: bool,
    pub child_count: Option<usize>,
    pub loading: bool,
}

pub struct PreviewWorker {
    req_tx: Sender<(String, bool)>,
    res_rx: Receiver<ItemPreview>,
}

impl PreviewWorker {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<(String, bool)>();
        let (res_tx, res_rx) = mpsc::channel::<ItemPreview>();

        std::thread::Builder::new()
            .name("anything-preview-worker".into())
            .spawn(move || {
                while let Ok(mut req) = req_rx.recv() {
                    // Coalesce rapid ArrowUp/ArrowDown navigation so only the latest selection is read.
                    while let Ok(newer) = req_rx.try_recv() {
                        req = newer;
                    }
                    let preview = load_item_preview(&req.0, req.1);
                    let _ = res_tx.send(preview);
                    ctx.request_repaint();
                }
            })
            .expect("spawn preview worker");

        Self { req_tx, res_rx }
    }

    pub fn request(&self, full_path: String, is_dir: bool) {
        let _ = self.req_tx.send((full_path, is_dir));
    }

    pub fn try_recv_latest(&self) -> Option<ItemPreview> {
        let mut latest = None;
        while let Ok(p) = self.res_rx.try_recv() {
            latest = Some(p);
        }
        latest
    }
}

pub fn load_item_preview(full_path: &str, is_dir: bool) -> ItemPreview {
    let path = Path::new(full_path);
    if is_dir {
        let child_count = std::fs::read_dir(path)
            .ok()
            .map(|rd| rd.take(5000).count());
        return ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: None,
            is_dir: true,
            child_count,
            loading: false,
        };
    }

    if is_cloud_placeholder(path) {
        return ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: Some("文件仅保存在云端，下载后可预览。".into()),
            is_dir: false,
            child_count: None,
            loading: false,
        };
    }

    let Ok(mut file) = File::open(path) else {
        return ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: Some("无法访问该文件。".into()),
            is_dir: false,
            child_count: None,
            loading: false,
        };
    };

    let mut buf = vec![0u8; MAX_PREVIEW_BYTES];
    let Ok(n) = file.read(&mut buf) else {
        return ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: Some("读取文件内容失败。".into()),
            is_dir: false,
            child_count: None,
            loading: false,
        };
    };
    buf.truncate(n);

    if buf.is_empty() {
        return ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: Some("空文件".into()),
            is_dir: false,
            child_count: None,
            loading: false,
        };
    }

    if buf.contains(&0) {
        return ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: Some("二进制文件，暂无文本预览。".into()),
            is_dir: false,
            child_count: None,
            loading: false,
        };
    }

    match std::str::from_utf8(&buf) {
        Ok(text) => ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: Some(text.to_string()),
            note: None,
            is_dir: false,
            child_count: None,
            loading: false,
        },
        Err(err) if err.valid_up_to() > 0 => {
            let valid = &buf[..err.valid_up_to()];
            let text = String::from_utf8_lossy(valid).into_owned();
            ItemPreview {
                full_path: full_path.to_string(),
                text_snippet: Some(text),
                note: None,
                is_dir: false,
                child_count: None,
                loading: false,
            }
        }
        Err(_) => ItemPreview {
            full_path: full_path.to_string(),
            text_snippet: None,
            note: Some("预览仅支持 UTF-8 文本。".into()),
            is_dir: false,
            child_count: None,
            loading: false,
        },
    }
}
