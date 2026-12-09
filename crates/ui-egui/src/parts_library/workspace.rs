//! Browsing reads one expanded folder at a time. A search reads the library once and filters
//! relative paths in memory while the user types. Both views keep the source file's real path.
use super::{Entry, Kind, MAX_ENTRIES};
use crate::ui_kit::{Row, StatusTone, status_line, tree_row};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};

/// Bound all entries inspected, including unsupported files and hidden folders, on a large share.
const SCAN_LIMIT: usize = 100_000;
const FOLDER_LIMIT: usize = MAX_ENTRIES;

#[derive(Default)]
struct Scan {
    read_at_ms: f64,
    entries: Vec<Entry>,
    error: Option<String>,
    truncated: bool,
}

impl Scan {
    fn error(&mut self, path: &Path, error: std::io::Error) {
        self.error.get_or_insert_with(|| format!("{}: {error}", path.display()));
    }

    fn notices(&self, ui: &mut egui::Ui) {
        if let Some(error) = &self.error {
            status_line(ui, error, StatusTone::Warning);
        }
        if self.truncated {
            status_line(ui, solidcraft_ui_text::tr_by_id("parts_library.workspace_partial"), StatusTone::Warning);
        }
    }
}

#[derive(Clone)]
enum Request {
    Folders(PathBuf),
    Files,
}

/// Handle symlinks inside a library. Avoid walking outside the root or through a link to an
/// ancestor. The recursive scan additionally deduplicates folders reached by multiple routes.
fn directory_key(root: &Path, path: &Path, scan: &mut Scan) -> Option<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(real) => real.starts_with(root).then_some(real),
        Err(error) => {
            scan.error(path, error);
            None
        }
    }
}

fn scan(root: &Path, request: &Request, cancel: &AtomicBool, limit: usize) -> Scan {
    let mut out = Scan::default();
    let root_key = match std::fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) => {
            out.error(root, error);
            return out;
        }
    };
    let start = match request {
        Request::Folders(folder) => folder.as_path(),
        Request::Files => root,
    };
    let mut queue = VecDeque::from([start.to_owned()]);
    let mut visited = HashSet::new();
    let mut remaining = limit;
    // A single-folder request must also recognize an ancestor reached through a symlink.
    if matches!(request, Request::Folders(_)) {
        for parent in start.ancestors().skip(1).take_while(|p| p.starts_with(root)) {
            if let Some(key) = directory_key(&root_key, parent, &mut out) {
                visited.insert(key);
            }
        }
    }
    while let Some(folder) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Some(key) = directory_key(&root_key, &folder, &mut out) else { continue };
        if !visited.insert(key) {
            continue;
        }
        if visited.len() > FOLDER_LIMIT {
            out.truncated = true;
            break;
        }
        let read = match std::fs::read_dir(&folder) {
            Ok(read) => read,
            Err(error) => {
                out.error(&folder, error);
                continue;
            }
        };
        let mut children = Vec::new();
        for item in read {
            if remaining == 0 || cancel.load(Ordering::Relaxed) {
                out.truncated = remaining == 0;
                break;
            }
            remaining -= 1;
            let item = match item {
                Ok(item) => item,
                Err(error) => {
                    out.error(&folder, error);
                    continue;
                }
            };
            let name = item.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(['.', '~']) {
                continue;
            }
            let path = item.path();
            let ty = match item.file_type() {
                Ok(ty) => ty,
                Err(error) => {
                    out.error(&path, error);
                    continue;
                }
            };
            // Only follow a link when it resolves to a file or folder in this library.
            let (is_dir, is_file) = if ty.is_symlink() {
                let Some(key) = directory_key(&root_key, &path, &mut out) else { continue };
                if visited.contains(&key) {
                    continue;
                }
                match std::fs::metadata(&key) {
                    Ok(metadata) => (metadata.is_dir(), metadata.is_file()),
                    Err(error) => {
                        out.error(&path, error);
                        continue;
                    }
                }
            } else {
                (ty.is_dir(), ty.is_file())
            };
            if is_dir {
                match request {
                    Request::Folders(_) => out.entries.push(Entry { path, name: name.into_owned(), kind: Kind::Folder, count: 0, modified: None }),
                    Request::Files => children.push(path),
                }
            } else if is_file
                && matches!(request, Request::Files)
                && let Some(kind) = Kind::of(&path)
            {
                let name = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
                let modified = item.metadata().ok().and_then(|m| m.modified().ok());
                out.entries.push(Entry { name, path, kind, count: 0, modified });
            }
        }
        if out.truncated {
            break;
        }
        children.sort();
        queue.extend(children);
    }
    out.entries.sort_by_cached_key(|e| (e.name.to_lowercase(), e.path.clone()));
    if matches!(request, Request::Folders(_)) && out.entries.len() > MAX_ENTRIES {
        out.entries.truncate(MAX_ENTRIES);
        out.truncated = true;
    }
    out
}

/// Use a slash in a typed query on every platform. The displayed path keeps its platform spelling.
fn matching(entries: &[Entry], query: &str) -> (Vec<Entry>, bool) {
    let needle = query.trim().replace(std::path::MAIN_SEPARATOR, "/").to_lowercase();
    let mut hits = entries.iter().filter(|entry| entry.name.replace(std::path::MAIN_SEPARATOR, "/").to_lowercase().contains(&needle));
    let visible = hits.by_ref().take(MAX_ENTRIES).cloned().collect();
    (visible, hits.next().is_some())
}

struct Pending {
    request: Request,
    results: Receiver<Scan>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub(super) struct Workspace {
    root: PathBuf,
    current: PathBuf,
    expanded: HashSet<PathBuf>,
    folders: HashMap<PathBuf, Scan>,
    files: Option<Scan>,
    // A large library needs matching once per edit, not once per frame.
    last_query: Option<String>,
    limited_results: bool,
    pending: Option<Pending>,
}

impl Workspace {
    pub(super) fn refresh(&mut self) {
        self.pending = None;
        self.files = None;
        self.clear_search();
        self.folders.clear();
    }

    fn accept(&mut self, request: Request, mut scan: Scan) {
        scan.read_at_ms = crate::now_ms();
        match request {
            Request::Files => {
                self.files = Some(scan);
                self.clear_search();
            }
            Request::Folders(folder) => {
                self.folders.insert(folder, scan);
            }
        }
    }

    fn update(&mut self, root: &Path) {
        if self.root != root {
            *self = Self { root: root.to_owned(), expanded: HashSet::from([root.to_owned()]), ..Default::default() };
        }
        if let Some(job) = &self.pending {
            let result = match job.results.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(error) => Scan { error: Some(error.to_string()), ..Default::default() },
            };
            let request = job.request.clone();
            self.pending = None;
            self.accept(request, result);
        }
    }

    fn start(&mut self, ctx: &egui::Context, request: Request) {
        if self.pending.is_some() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let root = self.root.clone();
            let ctx = ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let task = request.clone();
            match std::thread::Builder::new().name("library-folders".into()).spawn(move || {
                let result = scan(&root, &task, &flag, SCAN_LIMIT);
                if tx.send(result).is_ok() {
                    ctx.request_repaint();
                }
            }) {
                Ok(_) => self.pending = Some(Pending { request, results: rx, cancel }),
                Err(error) => self.accept(request, Scan { error: Some(error.to_string()), ..Default::default() }),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            // The browser has no desktop library folder. A host without one returns an IO error.
            let result = scan(&self.root, &request, &AtomicBool::new(false), SCAN_LIMIT);
            self.accept(request, result);
            ctx.request_repaint();
        }
    }

    pub(super) fn search_pending(&self) -> bool {
        self.files.is_none()
    }

    pub(super) fn clear_search(&mut self) {
        self.last_query = None;
        self.limited_results = false;
    }

    /// Returns new matches when the query or index changes. The caller retains its sorted rows.
    pub(super) fn search(&mut self, ui: &mut egui::Ui, root: &Path, query: &str) -> Option<Vec<Entry>> {
        self.update(root);
        let age_ms = self.files.as_ref().map_or(super::RESCAN_MS, |s| (crate::now_ms() - s.read_at_ms).max(0.0));
        if age_ms >= super::RESCAN_MS {
            // Keep the last completed index usable until the worker publishes its replacement.
            self.start(ui.ctx(), Request::Files);
        } else {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64((super::RESCAN_MS - age_ms) / 1000.0));
        }
        let changed = self.last_query.as_deref() != Some(query);
        if changed {
            self.last_query = Some(query.to_owned());
        }
        let Some(scan) = &self.files else {
            status_line(ui, solidcraft_ui_text::tr_by_id("parts_library.workspace_loading"), StatusTone::Dim);
            return changed.then(Vec::new);
        };
        scan.notices(ui);
        let output = changed.then(|| {
            let (entries, partial) = matching(&scan.entries, query);
            self.limited_results = partial;
            entries
        });
        if self.limited_results && !scan.truncated {
            status_line(ui, solidcraft_ui_text::tr_by_id("parts_library.workspace_partial"), StatusTone::Warning);
        }
        output
    }

    pub(super) fn tree(&mut self, ui: &mut egui::Ui, root: &Path, current: &Path) -> Option<PathBuf> {
        self.update(root);
        self.clear_search();
        if current != self.current {
            self.current = current.to_owned();
            self.expanded.extend(current.ancestors().skip(1).take_while(|p| p.starts_with(root)).map(Path::to_owned));
        }

        // Keep the visible order as borrowed paths. Lay out only the rows inside the scroll area.
        let mut rows = Vec::new();
        let mut stack = vec![(root, 0)];
        let mut to_read = None;
        let mut notice = None;
        let now = crate::now_ms();
        while let Some((path, depth)) = stack.pop() {
            rows.push((path, depth));
            if !self.expanded.contains(path) {
                continue;
            }
            if let Some(scan) = self.folders.get(path) {
                stack.extend(scan.entries.iter().rev().map(|e| (e.path.as_path(), depth + 1)));
                if now - scan.read_at_ms >= super::RESCAN_MS {
                    to_read.get_or_insert(path);
                }
                if scan.error.is_some() || scan.truncated {
                    notice.get_or_insert(scan);
                }
            } else {
                // Give a newly opened branch priority over a refresh of existing rows.
                to_read = Some(path);
            }
        }
        let mut selected = None;
        let mut toggle = None;
        let row_height = solidcraft_theme::Tokens::get().control_height;
        let height = (ui.available_height() / 3.0).clamp(row_height, row_height * 8.0);
        egui::ScrollArea::vertical().id_salt("library_folder_tree").max_height(height).auto_shrink([false, true]).show_rows(
            ui,
            row_height,
            rows.len(),
            |ui, range| {
                for &(path, depth) in &rows[range] {
                    let label = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                    let handle = format!("library:folder:{}", path.strip_prefix(root).unwrap_or(path).display());
                    let known_empty = self.folders.get(path).is_some_and(|s| s.entries.is_empty() && s.error.is_none() && !s.truncated);
                    let row = Row {
                        label: &label,
                        name: true,
                        handle: Some(&handle),
                        icon: "folder",
                        selected: path == current,
                        fold: (!known_empty).then_some(self.expanded.contains(path)),
                        depth,
                        compact: true,
                        ..Default::default()
                    };
                    let response = tree_row(ui, ui.make_persistent_id(("library_folder", path)), &row);
                    if response.clicked {
                        selected = Some(path.to_owned());
                    }
                    if response.fold {
                        toggle = Some(path.to_owned());
                    }
                }
            },
        );
        if let Some(notice) = notice {
            notice.notices(ui);
        }
        if let Some(path) = to_read {
            if !self.folders.contains_key(path) {
                status_line(ui, solidcraft_ui_text::tr_by_id("parts_library.workspace_loading"), StatusTone::Dim);
            }
            self.start(ui.ctx(), Request::Folders(path.to_owned()));
        }
        if let Some(path) = toggle
            && !self.expanded.remove(&path)
        {
            self.expanded.insert(path);
        }
        selected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_paths_disambiguate_files_and_skip_hidden_and_unrelated_entries() {
        let h = crate::scenario::Harness::new();
        for folder in ["a", "b", ".private", "~backup"] {
            std::fs::create_dir(h.dir.join(folder)).unwrap();
            std::fs::write(h.dir.join(folder).join("Plate.sc"), b"").unwrap();
        }
        std::fs::write(h.dir.join("b").join("guide.txt"), b"").unwrap();
        std::fs::write(h.dir.join("b").join("roller.stp"), b"").unwrap();
        let flag = AtomicBool::new(false);
        let files = scan(&h.dir, &Request::Files, &flag, SCAN_LIMIT);
        let paths: Vec<_> = files.entries.iter().map(|e| e.path.strip_prefix(&h.dir).unwrap()).collect();
        assert_eq!(paths, [Path::new("a/Plate.sc"), Path::new("b/Plate.sc"), Path::new("b/roller.stp")]);
        let (hits, partial) = matching(&files.entries, "B/plat");
        assert!(!partial);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, h.dir.join("b/Plate.sc"));
        let folders = scan(&h.dir, &Request::Folders(h.dir.clone()), &flag, SCAN_LIMIT);
        assert_eq!(folders.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
        assert!(scan(&h.dir, &Request::Files, &flag, 1).truncated);
        assert!(scan(&h.dir.join("missing"), &Request::Files, &flag, SCAN_LIMIT).error.is_some());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_active_search_keeps_its_rows_until_a_refresh_finds_a_new_match() {
        let h = crate::scenario::Harness::new();
        let root = &h.dir;
        let frame = |workspace: &mut Workspace| {
            let mut result = None;
            h.ctx
                .run_ui(Default::default(), |ui| {
                    result.get_or_insert_with(|| workspace.search(ui, root, "plate"));
                })
                .textures_delta
                .clear();
            result.unwrap()
        };
        let mut workspace = Workspace::default();
        workspace.update(root);
        std::fs::write(root.join("Plate.sc"), b"").unwrap();
        workspace.accept(Request::Files, scan(root, &Request::Files, &AtomicBool::new(false), SCAN_LIMIT));
        assert_eq!(frame(&mut workspace).unwrap().len(), 1);

        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/Plate.sc"), b"").unwrap();
        crate::test_support::skip_wall_clock(super::super::RESCAN_MS + 1.0);
        assert!(frame(&mut workspace).is_none(), "keep the previous matches while the worker runs");
        assert!(!workspace.search_pending(), "the current search remains usable");
        let pending = workspace.pending.take().expect("a refresh started for the unchanged search");
        let refreshed = pending.results.recv().unwrap();
        workspace.accept(Request::Files, refreshed);
        let paths: Vec<_> = frame(&mut workspace).unwrap().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, [root.join("Plate.sc"), root.join("sub/Plate.sc")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_its_ancestor_cannot_grow_the_tree_or_repeat_search_hits() {
        let h = crate::scenario::Harness::new();
        let sub = h.dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("part.sc"), b"").unwrap();
        std::os::unix::fs::symlink(&h.dir, sub.join("again")).unwrap();
        let outside = h.dir.join("sibling");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("outside.sc"), b"").unwrap();
        std::os::unix::fs::symlink(&outside, sub.join("linked")).unwrap();
        let flag = AtomicBool::new(false);
        let folders = scan(&sub, &Request::Folders(sub.clone()), &flag, SCAN_LIMIT);
        assert!(folders.entries.is_empty());
        let files = scan(&sub, &Request::Files, &flag, SCAN_LIMIT);
        assert_eq!(files.entries.len(), 1);
        assert_eq!(files.entries[0].path, sub.join("part.sc"));
        let files = scan(&h.dir, &Request::Files, &flag, SCAN_LIMIT);
        assert_eq!(files.entries.len(), 2);
        assert!(!files.truncated);
    }
}
