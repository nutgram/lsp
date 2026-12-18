//! LSP server implementation.
#![allow(deprecated)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::RwLock;
use mago_allocator::LocalArena;
use tower_lsp_server::jsonrpc::Result;
use tower_lsp_server::ls_types::*;
use tower_lsp_server::{Client, LanguageServer};
use walkdir::WalkDir;

use crate::diagnostics;
use crate::features::Analysis;
use crate::index::{index_file, FileIndex, Origin, Workspace};
use crate::laravel::LaravelInfo;
use crate::line_index::LineIndex;
use crate::php;

pub struct Doc {
    pub text: String,
    pub line_index: LineIndex,
    pub version: Option<i32>,
}

#[derive(Default)]
pub struct State {
    pub root: RwLock<Option<PathBuf>>,
    pub docs: RwLock<HashMap<Uri, Doc>>,
    pub ws: RwLock<Workspace>,
    pub laravel: RwLock<LaravelInfo>,
    pub snippets: AtomicBool,
    pub dynamic_watchers: AtomicBool,
}

pub struct Backend {
    pub client: Client,
    pub state: Arc<State>,
}

/// Directories never indexed (vendor is handled separately).
const SKIP_DIRS: &[&str] = &[
    "vendor", "node_modules", ".git", ".idea", ".vscode", ".fleet", "storage", "cache", ".cache",
    "target", ".phpunit.cache",
];

const MAX_FILE_SIZE: u64 = 2 * 1024 * 1024;

pub fn origin_for(path: &Path) -> Origin {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.contains("/vendor/nutgram/nutgram/") {
        Origin::VendorNutgram
    } else if s.contains("/vendor/nutgram/laravel/") {
        Origin::VendorLaravel
    } else {
        Origin::Project
    }
}

fn is_php(path: &Path) -> bool {
    path.extension().map(|e| e == "php").unwrap_or(false)
}

fn index_text(uri: &Uri, text: &str, origin: Origin) -> Option<FileIndex> {
    Some(index_file(uri, text, origin))
}

/// Indexes the project files and the Nutgram packages in vendor/.
pub fn scan(root: &Path) -> Vec<FileIndex> {
    let mut paths = Vec::new();
    let walker = WalkDir::new(root).follow_links(false).into_iter().filter_entry(|e| {
        if e.depth() == 0 || !e.file_type().is_dir() {
            return true;
        }
        let name = e.file_name().to_string_lossy();
        !SKIP_DIRS.contains(&name.as_ref())
    });
    for entry in walker.flatten() {
        if entry.file_type().is_file() && is_php(entry.path()) {
            paths.push(entry.into_path());
        }
    }
    for pkg in ["nutgram", "laravel"] {
        let dir = root.join("vendor").join("nutgram").join(pkg).join("src");
        for entry in WalkDir::new(dir).into_iter().flatten() {
            if entry.file_type().is_file() && is_php(entry.path()) {
                paths.push(entry.into_path());
            }
        }
    }

    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
    let chunk = paths.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|chunk| {
                s.spawn(move || {
                    let mut out = Vec::new();
                    for path in chunk {
                        if std::fs::metadata(path).map(|m| m.len() > MAX_FILE_SIZE).unwrap_or(true) {
                            continue;
                        }
                        let Ok(text) = std::fs::read_to_string(path) else { continue };
                        let Some(uri) = Uri::from_file_path(path) else { continue };
                        if let Some(f) = index_text(&uri, &text, origin_for(path)) {
                            out.push(f);
                        }
                    }
                    out
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    })
}

impl Backend {
    pub fn new(client: Client) -> Self {
        Backend { client, state: Arc::new(State::default()) }
    }

    fn root(&self) -> Option<PathBuf> {
        self.state.root.read().clone()
    }

    fn refresh_laravel(&self) {
        if let Some(root) = self.root() {
            *self.state.laravel.write() = LaravelInfo::detect(&root);
        }
    }

    /// Stores and indexes an open document.
    fn set_doc(&self, uri: Uri, text: String, version: Option<i32>) {
        let origin = uri.to_file_path().map(|p| origin_for(&p)).unwrap_or(Origin::Project);
        let index = index_file(&uri, &text, origin);
        self.state.ws.write().update(index);
        let line_index = LineIndex::new(&text);
        self.state
            .docs
            .write()
            .insert(uri, Doc { text, line_index, version });
    }

    fn with_analysis<T>(&self, uri: &Uri, f: impl FnOnce(&Analysis) -> T) -> Option<T> {
        let docs = self.state.docs.read();
        let doc = docs.get(uri)?;
        let ws = self.state.ws.read();
        let laravel = self.state.laravel.read();
        let root = self.state.root.read();
        let path = uri.to_file_path().map(|p| p.into_owned());
        let arena = LocalArena::new();
        let parsed = php::parse(&arena, &doc.text);
        let analysis = Analysis {
            ws: &ws,
            laravel: &laravel,
            root: root.as_deref(),
            path: path.as_deref(),
            uri,
            text: &doc.text,
            parsed: &parsed,
            line_index: &doc.line_index,
            snippets: self.state.snippets.load(Ordering::Relaxed),
        };
        Some(f(&analysis))
    }

    async fn publish_diagnostics(&self, uri: Uri) {
        let version = self.state.docs.read().get(&uri).and_then(|d| d.version);
        let result = self.with_analysis(&uri, diagnostics::diagnostics);
        if let Some(diags) = result {
            self.client.publish_diagnostics(uri, diags, version).await;
        }
    }

    async fn publish_all(&self) {
        let uris: Vec<Uri> = self.state.docs.read().keys().cloned().collect();
        for uri in uris {
            self.publish_diagnostics(uri).await;
        }
    }

    fn offset(&self, uri: &Uri, pos: Position) -> Option<usize> {
        let docs = self.state.docs.read();
        let doc = docs.get(uri)?;
        Some(doc.line_index.offset(&doc.text, pos))
    }

    fn reindex_from_disk(&self, uri: &Uri) {
        if self.state.docs.read().contains_key(uri) {
            return;
        }
        let Some(path) = uri.to_file_path() else { return };
        match std::fs::read_to_string(&*path) {
            Ok(text) => {
                if let Some(f) = index_text(uri, &text, origin_for(&path)) {
                    self.state.ws.write().update(f);
                }
            }
            Err(_) => self.state.ws.write().remove(uri),
        }
    }

    fn is_laravel_trigger(&self, uri: &Uri) -> bool {
        let Some(path) = uri.to_file_path() else { return false };
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        name == "composer.json"
            || name == "composer.lock"
            || crate::laravel::is_config_file(self.root().as_deref(), &path)
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let root = params
            .workspace_folders
            .as_ref()
            .and_then(|f| f.first())
            .and_then(|f| f.uri.to_file_path().map(|p| p.into_owned()))
            .or_else(|| params.root_uri.as_ref().and_then(|u| u.to_file_path().map(|p| p.into_owned())))
            .or_else(|| params.root_path.as_ref().map(PathBuf::from));
        *self.state.root.write() = root;

        let caps = &params.capabilities;
        let snippets = caps
            .text_document
            .as_ref()
            .and_then(|t| t.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref())
            .and_then(|i| i.snippet_support)
            .unwrap_or(false);
        self.state.snippets.store(snippets, Ordering::Relaxed);
        let dynamic = caps
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|d| d.dynamic_registration)
            .unwrap_or(false);
        self.state.dynamic_watchers.store(dynamic, Ordering::Relaxed);

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                text_document_sync: Some(TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::FULL),
                    save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                        include_text: Some(false),
                    })),
                    ..Default::default()
                })),
                completion_provider: Some(CompletionOptions {
                    trigger_characters: Some(
                        [">", ":", "$", "'", "\"", "@"].iter().map(|s| s.to_string()).collect(),
                    ),
                    resolve_provider: Some(false),
                    ..Default::default()
                }),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "nutgram-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
            ..Default::default()
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        if self.state.dynamic_watchers.load(Ordering::Relaxed) {
            let watchers = ["**/*.php", "**/composer.json", "**/composer.lock"]
                .iter()
                .map(|g| FileSystemWatcher { glob_pattern: GlobPattern::String(g.to_string()), kind: None })
                .collect();
            let options = DidChangeWatchedFilesRegistrationOptions { watchers };
            let registration = Registration {
                id: "nutgram-lsp-watchers".to_string(),
                method: "workspace/didChangeWatchedFiles".to_string(),
                register_options: serde_json::to_value(options).ok(),
            };
            let _ = self.client.register_capability(vec![registration]).await;
        }

        let Some(root) = self.root() else {
            self.client
                .log_message(MessageType::WARNING, "Nutgram LSP: no workspace folder, indexing disabled")
                .await;
            return;
        };
        let scan_root = root.clone();
        let started = std::time::Instant::now();
        let files = tokio::task::spawn_blocking(move || {
            let laravel = LaravelInfo::detect(&scan_root);
            (scan(&scan_root), laravel)
        })
        .await;
        let Ok((files, laravel)) = files else { return };
        let count = files.len();
        {
            let open: Vec<Uri> = self.state.docs.read().keys().cloned().collect();
            let mut ws = self.state.ws.write();
            for f in files {
                // Open documents are newer than their disk version.
                if !open.contains(&f.uri) {
                    ws.update(f);
                }
            }
        }
        *self.state.laravel.write() = laravel;
        let (installed, mixins) = {
            let l = self.state.laravel.read();
            (l.installed, l.mixins)
        };
        self.client
            .log_message(
                MessageType::INFO,
                format!(
                    "Nutgram LSP: indexed {} files in {} ms (laravel: {}, mixins: {})",
                    count,
                    started.elapsed().as_millis(),
                    installed,
                    mixins
                ),
            )
            .await;
        self.publish_all().await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let doc = params.text_document;
        self.set_doc(doc.uri.clone(), doc.text, Some(doc.version));
        if self.is_laravel_trigger(&doc.uri) {
            self.refresh_laravel();
        }
        self.publish_diagnostics(doc.uri).await;
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let Some(change) = params.content_changes.into_iter().last() else { return };
        let uri = params.text_document.uri;
        self.set_doc(uri.clone(), change.text, Some(params.text_document.version));
        self.publish_diagnostics(uri).await;
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        if self.is_laravel_trigger(&params.text_document.uri) {
            self.refresh_laravel();
            self.publish_all().await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        self.state.docs.write().remove(&uri);
        self.reindex_from_disk(&uri);
        self.client.publish_diagnostics(uri, Vec::new(), None).await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut laravel = false;
        for change in params.changes {
            if self.is_laravel_trigger(&change.uri) {
                laravel = true;
            }
            let is_php_file = change.uri.as_str().ends_with(".php");
            if !is_php_file {
                continue;
            }
            if change.typ == FileChangeType::DELETED {
                if !self.state.docs.read().contains_key(&change.uri) {
                    self.state.ws.write().remove(&change.uri);
                }
            } else {
                self.reindex_from_disk(&change.uri);
            }
        }
        if laravel {
            self.refresh_laravel();
        }
        self.publish_all().await;
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = params.text_document_position.text_document.uri;
        let Some(offset) = self.offset(&uri, params.text_document_position.position) else {
            return Ok(None);
        };
        let items = self.with_analysis(&uri, |a| a.completion(offset)).unwrap_or_default();
        if items.is_empty() {
            return Ok(None);
        }
        Ok(Some(CompletionResponse::List(CompletionList { is_incomplete: false, items })))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = params.text_document_position_params.text_document.uri;
        let Some(offset) = self.offset(&uri, params.text_document_position_params.position) else {
            return Ok(None);
        };
        Ok(self.with_analysis(&uri, |a| a.hover(offset)).flatten())
    }

    async fn goto_definition(&self, params: GotoDefinitionParams) -> Result<Option<GotoDefinitionResponse>> {
        let uri = params.text_document_position_params.text_document.uri;
        let Some(offset) = self.offset(&uri, params.text_document_position_params.position) else {
            return Ok(None);
        };
        let locations = self.with_analysis(&uri, |a| a.definition(offset)).flatten();
        Ok(locations.map(GotoDefinitionResponse::Array))
    }
}
