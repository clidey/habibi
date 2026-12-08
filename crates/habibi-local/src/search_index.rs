//! Filename-only index of the user's working folders. No subprocesses,
//! content reads, periodic scans, or per-query disk I/O. Changes arrive from
//! filesystem notifications (FSEvents, inotify, ReadDirectoryChangesW) and an
//! explicit refresh. Ported from `src/server/services/local-search-index.ts`.
//!
//! On macOS this deliberately never stats or reads candidate files: `stat` on
//! Documents/Downloads is enough for TCC to show a protected-folder prompt.
//! Entries are classified from directory listings only.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

const IGNORED: &[&str] = &[
    "node_modules",
    "vendor",
    "dist",
    "build",
    "target",
    "coverage",
    "Library",
    "Caches",
    "DerivedData",
    "Pods",
    "__pycache__",
];

/// NFKD, combining marks removed, lowercased (`Café` matches `cafe`).
pub fn normalize(value: &str) -> String {
    value
        .nfkd()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect::<String>()
        .to_lowercase()
}

#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub roots: Vec<PathBuf>,
    pub max_entries: usize,
    pub max_directories: usize,
    pub max_depth: usize,
    pub watch: bool,
}

impl IndexOptions {
    /// Desktop, Documents, Downloads, Projects, Developer and Code under `home`.
    pub fn for_home(home: &Path) -> Self {
        let mut roots = Vec::new();
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Projects",
            "Developer",
            "Code",
        ] {
            if let Some(root) = habibi_platform::folders::named_folder(home, name) {
                let root = habibi_platform::fsutil::resolve(&root);
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
        Self {
            roots,
            max_entries: 30_000,
            max_directories: 4_000,
            max_depth: 8,
            watch: true,
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    lower: String,
    directory: String,
    folder: String,
    is_directory: bool,
    /// Insertion order (JS `Map` iteration order) for stable ranking.
    seq: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchHit {
    pub path: String,
    pub name: String,
    pub directory: String,
    pub folder: String,
    pub score: f64,
}

#[derive(Default)]
struct State {
    entries: HashMap<PathBuf, Entry>,
    seq: u64,
    truncated: bool,
    indexing: bool,
    unavailable_roots: Vec<String>,
    closed: bool,
}

#[derive(Default)]
struct Pending {
    directories: Vec<PathBuf>,
    reconcile: HashSet<PathBuf>,
    /// The notified children of each pending directory. A child that is a
    /// directory after the relist may have been swapped by a rename, which
    /// reports only its own path, so it is rescanned in depth.
    named: HashMap<PathBuf, HashSet<PathBuf>>,
    generation: u64,
}

struct Inner {
    home: PathBuf,
    options: IndexOptions,
    state: Mutex<State>,
    pending: Mutex<Pending>,
    initialized: tokio::sync::OnceCell<()>,
    work: tokio::sync::Mutex<()>,
    /// One watcher per root, keyed by the configured root path.
    watchers: Mutex<Vec<(PathBuf, notify::RecommendedWatcher)>>,
    runtime: Mutex<Option<tokio::runtime::Handle>>,
    /// Called with each directory a walk is about to list.
    #[cfg(test)]
    before_listing: Hook,
    /// Called once a rescan notification has flagged its root.
    #[cfg(test)]
    after_rescan_flag: Hook,
}

#[cfg(test)]
type Hook = Mutex<Option<Arc<dyn Fn(&Path) + Send + Sync>>>;

#[cfg(test)]
fn run_hook(hook: &Hook, path: &Path) {
    let hook = lock(hook).clone();
    if let Some(hook) = hook {
        hook(path);
    }
}

#[derive(Clone)]
pub struct LocalSearchIndex {
    inner: Arc<Inner>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn is_inside(file: &Path, directory: &Path) -> bool {
    file != directory && file.starts_with(directory)
}

impl Inner {
    fn root_of(&self, file: &Path) -> Option<&PathBuf> {
        self.options
            .roots
            .iter()
            .find(|root| file.starts_with(root))
    }

    fn allowed(&self, file: &Path) -> bool {
        let Some(root) = self.root_of(file) else {
            return false;
        };
        let Ok(relative) = file.strip_prefix(root) else {
            return false;
        };
        relative.components().all(|part| {
            let part = part.as_os_str().to_string_lossy();
            let lower = part.to_lowercase();
            !part.starts_with('.')
                && !IGNORED.contains(&part.as_ref())
                && !lower.ends_with(".app")
                && !lower.ends_with(".framework")
                && !lower.ends_with(".bundle")
        })
    }

    fn display_directory(&self, directory: &Path) -> String {
        if is_inside(directory, &self.home)
            && let Ok(relative) = directory.strip_prefix(&self.home)
        {
            return format!("~{}{}", std::path::MAIN_SEPARATOR, relative.display());
        }
        directory.to_string_lossy().into_owned()
    }

    /// Breadth-first listing of `start` (one level unless `recursive`) into
    /// the live index.
    fn walk(&self, start: &Path, recursive: bool) {
        self.walk_into(&self.state, start, recursive);
    }

    /// The same listing into `target`: the live index, or one being built
    /// aside to replace it.
    fn walk_into(&self, target: &Mutex<State>, start: &Path, recursive: bool) {
        let Some(root) = self.root_of(start).cloned() else {
            return;
        };
        if !self.allowed(start) {
            return;
        }
        // A watch filename is untrusted and can have become a symlink since notification.
        if !std::fs::symlink_metadata(start).is_ok_and(|metadata| metadata.is_dir()) {
            return;
        }
        let folder = crate::util::base_name(&root);
        let mut queue = vec![start.to_path_buf()];
        let mut directories = 0;
        let mut cursor = 0;
        while cursor < queue.len() {
            if lock(&self.state).closed {
                return;
            }
            let directory = queue[cursor].clone();
            cursor += 1;
            directories += 1;
            if directories > self.options.max_directories {
                lock(target).truncated = true;
                break;
            }
            #[cfg(test)]
            run_hook(&self.before_listing, &directory);
            let Ok(listing) = std::fs::read_dir(&directory) else {
                continue;
            };
            let shown = self.display_directory(&directory);
            for item in listing.flatten() {
                let file = item.path();
                let Ok(kind) = item.file_type() else { continue };
                if !self.allowed(&file) || kind.is_symlink() {
                    continue;
                }
                let mut state = lock(target);
                if state.closed {
                    return;
                }
                if state.entries.len() >= self.options.max_entries
                    && !state.entries.contains_key(&file)
                {
                    state.truncated = true;
                    break;
                }
                let name = item.file_name().to_string_lossy().into_owned();
                let seq = match state.entries.get(&file) {
                    Some(existing) => existing.seq,
                    None => {
                        state.seq += 1;
                        state.seq
                    }
                };
                state.entries.insert(
                    file.clone(),
                    Entry {
                        lower: normalize(&name),
                        name,
                        directory: shown.clone(),
                        folder: folder.clone(),
                        is_directory: kind.is_dir(),
                        seq,
                    },
                );
                drop(state);
                let depth = file
                    .strip_prefix(&root)
                    .map(|rel| rel.components().count())
                    .unwrap_or(usize::MAX);
                if recursive
                    && kind.is_dir()
                    && depth < self.options.max_depth
                    && queue.len() < self.options.max_directories
                {
                    queue.push(file);
                }
            }
        }
    }

    /// Replace everything indexed below `directory` with a fresh listing in
    /// depth. The listing is built aside and swapped in at the end, so a
    /// search during it reads the previous entries, never a half-built set.
    fn rewalk(&self, directory: &Path) {
        let fresh = Mutex::new(State::default());
        self.walk_into(&fresh, directory, true);
        let fresh = fresh.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut listed: Vec<(PathBuf, Entry)> = fresh.entries.into_iter().collect();
        listed.sort_by_key(|(_, entry)| entry.seq);

        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        // An entry that is still there keeps its place in the ranking order.
        let mut kept: HashMap<PathBuf, u64> = HashMap::new();
        state.entries.retain(|file, entry| {
            if is_inside(file, directory) {
                kept.insert(file.clone(), entry.seq);
                false
            } else {
                true
            }
        });
        if fresh.truncated {
            state.truncated = true;
        }
        for (file, mut entry) in listed {
            if state.entries.len() >= self.options.max_entries {
                state.truncated = true;
                break;
            }
            entry.seq = match kept.get(&file) {
                Some(seq) => *seq,
                None => {
                    state.seq += 1;
                    state.seq
                }
            };
            state.entries.insert(file, entry);
        }
    }

    fn update(&self) {
        let (changed, reconcile, mut named) = {
            let mut pending = lock(&self.pending);
            (
                std::mem::take(&mut pending.directories),
                std::mem::take(&mut pending.reconcile),
                std::mem::take(&mut pending.named),
            )
        };
        for directory in changed {
            if reconcile.contains(&directory) {
                self.rewalk(&directory);
                continue;
            }
            let previous: HashSet<PathBuf> = {
                let mut state = lock(&self.state);
                let previous = state
                    .entries
                    .iter()
                    .filter(|(file, entry)| {
                        entry.is_directory && file.parent() == Some(directory.as_path())
                    })
                    .map(|(file, _)| file.clone())
                    .collect();
                state
                    .entries
                    .retain(|file, _| file.parent() != Some(directory.as_path()));
                previous
            };
            self.walk(&directory, false);
            {
                let mut state = lock(&self.state);
                for removed in &previous {
                    // Gone, or replaced by a file: nothing below it remains.
                    if !state
                        .entries
                        .get(removed)
                        .is_some_and(|entry| entry.is_directory)
                    {
                        state.entries.retain(|file, _| !is_inside(file, removed));
                    }
                }
            }
            // A notified child that is still a directory may be another
            // directory renamed into place: drop and rewalk it in depth.
            let mut rewalked = HashSet::new();
            for child in named.remove(&directory).unwrap_or_default() {
                let is_directory = child.parent() == Some(directory.as_path())
                    && lock(&self.state)
                        .entries
                        .get(&child)
                        .is_some_and(|entry| entry.is_directory);
                if is_directory {
                    self.rewalk(&child);
                    rewalked.insert(child);
                }
            }
            // Other existing children remain indexed. Discover newly created directories.
            let created: Vec<PathBuf> = lock(&self.state)
                .entries
                .iter()
                .filter(|(file, entry)| {
                    entry.is_directory
                        && file.parent() == Some(directory.as_path())
                        && !previous.contains(*file)
                        && !rewalked.contains(*file)
                })
                .map(|(file, _)| file.clone())
                .collect();
            for directory in created {
                self.walk(&directory, true);
            }
        }
    }
}

impl LocalSearchIndex {
    pub fn new(home: &Path, options: IndexOptions) -> Self {
        let mut options = options;
        let mut seen = HashSet::new();
        options.roots = options
            .roots
            .iter()
            .map(|root| habibi_platform::fsutil::resolve(root))
            .filter(|root| seen.insert(root.clone()))
            .collect();
        Self {
            inner: Arc::new(Inner {
                home: home.to_path_buf(),
                options,
                state: Mutex::new(State::default()),
                pending: Mutex::new(Pending::default()),
                initialized: tokio::sync::OnceCell::new(),
                work: tokio::sync::Mutex::new(()),
                watchers: Mutex::new(Vec::new()),
                runtime: Mutex::new(None),
                #[cfg(test)]
                before_listing: Mutex::new(None),
                #[cfg(test)]
                after_rescan_flag: Mutex::new(None),
            }),
        }
    }

    /// Report a change in `root` from the filesystem watcher. `file` is
    /// `None` when coalesced notifications omitted the path: the root is then
    /// reconciled once instead of losing the change.
    pub fn notify(&self, root: &Path, file: Option<&Path>) {
        let inner = &self.inner;
        match file {
            None => {
                self.schedule(root.to_path_buf(), None, true);
            }
            Some(file) => {
                if inner.allowed(file) {
                    let (directory, named) = if file == root {
                        (root.to_path_buf(), None)
                    } else {
                        match file.parent() {
                            Some(parent) => (parent.to_path_buf(), Some(file.to_path_buf())),
                            None => (root.to_path_buf(), None),
                        }
                    };
                    self.schedule(directory, named, false);
                }
            }
        }
    }

    /// Queue `directory` for the next update; with `reconcile`, for a rescan
    /// in depth.
    fn schedule(&self, directory: PathBuf, named: Option<PathBuf>, reconcile: bool) {
        let inner = &self.inner;
        if lock(&inner.state).closed || !inner.allowed(&directory) {
            return;
        }
        let generation = {
            let mut pending = lock(&inner.pending);
            // Flagged and queued under this one lock: an update that takes
            // the queue in between would drop a flag whose directory is not
            // queued yet, leaving an ordinary one-level relist.
            if reconcile {
                pending.reconcile.insert(directory.clone());
                #[cfg(test)]
                run_hook(&inner.after_rescan_flag, &directory);
            }
            if let Some(named) = named {
                pending
                    .named
                    .entry(directory.clone())
                    .or_default()
                    .insert(named);
            }
            // Coalesce event bursts. An ordinary update only rescans the
            // directory's own entries (and newly created subdirectories), so
            // a pending parent does not cover a child unless the parent is
            // being reconciled (rescanned in depth). Windows reports a change
            // to a directory alongside a rename inside it, which queues the
            // grandparent; dropping the child then lost the renamed file.
            let covered = pending.directories.iter().any(|existing| {
                existing == &directory
                    || (pending.reconcile.contains(existing) && directory.starts_with(existing))
            });
            if covered {
                return;
            }
            if pending.reconcile.contains(&directory) {
                pending
                    .directories
                    .retain(|child| !is_inside(child, &directory));
            }
            if pending.directories.len() >= 64 {
                // Too many directories to track one by one: rescan the whole
                // root in depth instead of losing this change.
                let Some(root) = inner.root_of(&directory).cloned() else {
                    return;
                };
                pending.reconcile.insert(root.clone());
                pending
                    .directories
                    .retain(|queued| !queued.starts_with(&root));
                pending.directories.push(root);
            } else {
                pending.directories.push(directory);
            }
            pending.generation += 1;
            pending.generation
        };
        let Some(runtime) = lock(&inner.runtime).clone() else {
            return;
        };
        let index = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(Duration::from_millis(750)).await;
            if lock(&index.inner.pending).generation != generation {
                return;
            }
            let _work = index.inner.work.lock().await;
            let inner = index.inner.clone();
            let _ = tokio::task::spawn_blocking(move || inner.update()).await;
        });
    }

    /// Watch `root` unless it already has a watcher.
    fn start_watcher(&self, root: &Path) {
        use notify::{RecursiveMode, Watcher};
        // Held throughout so two callers cannot both watch the same root.
        let mut watchers = lock(&self.inner.watchers);
        if lock(&self.inner.state).closed || watchers.iter().any(|(watched, _)| watched == root) {
            return;
        }
        let index = self.clone();
        let configured = root.to_path_buf();
        let real_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
            let Ok(event) = event else { return };
            if event.need_rescan() || event.paths.is_empty() {
                index.notify(&configured, None);
                return;
            }
            for notified in &event.paths {
                // macOS can report canonical /private paths for roots reached
                // through /var aliases. Keep entries under the configured root.
                let file = match notified.strip_prefix(&real_root) {
                    Ok(relative) if relative.as_os_str().is_empty() => configured.clone(),
                    Ok(relative) => configured.join(relative),
                    Err(_) => notified.clone(),
                };
                index.notify(&configured, Some(&file));
            }
        });
        // Unsupported watch hosts can use explicit refresh. No polling fallback.
        if let Ok(mut watcher) = watcher
            && watcher.watch(root, RecursiveMode::Recursive).is_ok()
        {
            watchers.push((root.to_path_buf(), watcher));
        }
    }

    /// Build the index once; concurrent callers share the same build.
    pub async fn ready(&self) {
        let index = self.clone();
        self.inner
            .initialized
            .get_or_init(|| async move {
                *lock(&index.inner.runtime) = tokio::runtime::Handle::try_current().ok();
                // The watchers start before the walk, so an update can become
                // due while it runs. Walks only insert: an update that removed
                // an entry the walk had already read would see it put back.
                // Updates therefore wait for the first walk, as they do for a
                // refresh; their notifications stay queued meanwhile.
                let _work = index.inner.work.lock().await;
                lock(&index.inner.state).indexing = true;
                for root in index.inner.options.roots.clone() {
                    if lock(&index.inner.state).closed {
                        break;
                    }
                    let unavailable = |index: &LocalSearchIndex| {
                        lock(&index.inner.state)
                            .unavailable_roots
                            .push(crate::util::base_name(&root))
                    };
                    match std::fs::symlink_metadata(&root) {
                        Ok(metadata) if metadata.is_dir() => {}
                        Ok(_) => continue,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(_) => {
                            unavailable(&index);
                            continue;
                        }
                    }
                    if index.inner.options.watch {
                        index.start_watcher(&root);
                    }
                    if let Err(error) = std::fs::read_dir(&root) {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            unavailable(&index);
                        }
                        continue;
                    }
                    let inner = index.inner.clone();
                    let walked = root.clone();
                    let _ = tokio::task::spawn_blocking(move || inner.walk(&walked, true)).await;
                }
                lock(&index.inner.state).indexing = false;
            })
            .await;
    }

    pub async fn search(&self, query: &str, limit: usize) -> Vec<SearchHit> {
        self.ready().await;
        let needle = normalize(&crate::util::utf16_slice(query, 160))
            .trim()
            .to_string();
        let tokens: Vec<&str> = needle
            .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-'))
            .filter(|t| !t.is_empty())
            .take(8)
            .collect();
        let state = lock(&self.inner.state);
        if needle.chars().count() < 2 || tokens.is_empty() || state.closed {
            return Vec::new();
        }
        let count = limit.clamp(1, 50);
        let mut best: Vec<(f64, u64, &PathBuf, &Entry)> = Vec::new();
        for (path, entry) in &state.entries {
            if !tokens.iter().all(|token| entry.lower.contains(token)) {
                continue;
            }
            let stem = match entry.lower.rfind('.') {
                Some(index)
                    if !entry.lower[index + 1..].is_empty()
                        && !entry.lower[index + 1..].contains('.') =>
                {
                    &entry.lower[..index]
                }
                _ => entry.lower.as_str(),
            };
            let score = if entry.lower == needle || stem == needle {
                100.0
            } else if entry.lower.starts_with(&needle) {
                80.0
            } else {
                40.0 - crate::util::utf16_len(&entry.name) as f64 / 100.0
            };
            best.push((score, entry.seq, path, entry));
        }
        best.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        best.truncate(count);
        best.into_iter()
            .map(|(score, _, path, entry)| SearchHit {
                path: path.to_string_lossy().into_owned(),
                name: entry.name.clone(),
                directory: entry.directory.clone(),
                folder: entry.folder.clone(),
                score,
            })
            .collect()
    }

    /// `{ indexed, indexing, truncated, unavailableRoots, roots, watchers }`.
    pub fn status(&self) -> Value {
        // Watchers before state: `start_watcher` takes them in that order.
        let watchers = lock(&self.inner.watchers).len();
        let state = lock(&self.inner.state);
        json!({
            "indexed": state.entries.len(),
            "indexing": state.indexing,
            "truncated": state.truncated,
            "unavailableRoots": state.unavailable_roots,
            "roots": self.inner.options.roots.iter().map(|root| crate::util::base_name(root)).collect::<Vec<_>>(),
            "watchers": watchers,
        })
    }

    /// Rebuild from scratch (`/api/search/refresh`).
    pub async fn refresh(&self) {
        if !self.inner.initialized.initialized() {
            return self.ready().await;
        }
        self.ready().await;
        let _work = self.inner.work.lock().await;
        // A root missing at the first search has no watcher yet.
        if self.inner.options.watch {
            for root in &self.inner.options.roots {
                if std::fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir()) {
                    self.start_watcher(root);
                }
            }
        }
        let inner = self.inner.clone();
        let _ = tokio::task::spawn_blocking(move || {
            // Built aside and swapped in whole: a search during the rebuild
            // reads the previous index, never a half-built one.
            let fresh = Mutex::new(State::default());
            for root in &inner.options.roots {
                inner.walk_into(&fresh, root, true);
            }
            let fresh = fresh.into_inner().unwrap_or_else(|e| e.into_inner());
            let mut state = lock(&inner.state);
            if state.closed {
                return;
            }
            state.entries = fresh.entries;
            state.seq = fresh.seq;
            state.truncated = fresh.truncated;
        })
        .await;
    }

    pub fn close(&self) {
        let mut state = lock(&self.inner.state);
        state.closed = true;
        state.entries.clear();
        drop(state);
        let mut pending = lock(&self.inner.pending);
        pending.directories.clear();
        pending.reconcile.clear();
        pending.named.clear();
        pending.generation += 1;
        drop(pending);
        lock(&self.inner.watchers).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(root: &Path) -> IndexOptions {
        IndexOptions {
            roots: vec![root.to_path_buf()],
            max_entries: 30_000,
            max_directories: 4_000,
            max_depth: 8,
            watch: false,
        }
    }

    fn fixture(configure: impl FnOnce(&mut IndexOptions)) -> (tempfile::TempDir, LocalSearchIndex) {
        let root = tempfile::tempdir().unwrap();
        let mut options = options(root.path());
        configure(&mut options);
        let index = LocalSearchIndex::new(Path::new("/nonexistent-home"), options);
        (root, index)
    }

    async fn eventually(index: &LocalSearchIndex, query: &str, count: usize, seconds: u64) {
        let deadline = std::time::Instant::now() + Duration::from_secs(seconds);
        while std::time::Instant::now() < deadline {
            if index.search(query, 12).await.len() == count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(index.search(query, 12).await.len(), count, "{query}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn filename_indexing_is_recursive_unicode_aware_and_excludes_hidden_generated_symlink_trees()
     {
        let (root, index) = fixture(|_| {});
        for dir in ["notes", "node_modules", ".secrets", "Example.app"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
            std::fs::write(
                root.path().join(dir).join("Café design.md"),
                "content is not indexed",
            )
            .unwrap();
        }
        std::os::unix::fs::symlink(root.path().join("notes"), root.path().join("alias")).unwrap();
        let results = index.search("cafe design", 12).await;
        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].path,
            root.path()
                .join("notes")
                .join("Café design.md")
                .to_string_lossy()
        );
        assert!(index.search("content is not indexed", 12).await.is_empty());
        assert_eq!(index.status()["watchers"], 0);
        index.close();
    }

    #[tokio::test]
    async fn concurrent_cold_queries_share_one_index_and_ranked_results_retain_duplicate_filenames()
    {
        let (root, index) = fixture(|_| {});
        std::fs::create_dir(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("brief.md"), "").unwrap();
        std::fs::write(root.path().join("nested").join("brief.md"), "").unwrap();
        std::fs::write(root.path().join("brief-final.md"), "").unwrap();
        let (left, right) = tokio::join!(index.search("brief", 12), index.search("brief", 12));
        assert_eq!(left.len(), 3);
        assert_eq!(left[0].name, "brief.md");
        assert_eq!(left, right);
        assert_eq!(index.status()["indexed"], 4);
    }

    #[tokio::test]
    async fn entry_and_directory_budgets_are_enforced_with_explicit_truncation_and_refresh() {
        let (root, index) = fixture(|options| options.max_entries = 5);
        for i in 0..20 {
            std::fs::write(root.path().join(format!("file-{i}.txt")), "").unwrap();
        }
        index.ready().await;
        assert_eq!(index.status()["indexed"], 5);
        assert_eq!(index.status()["truncated"], true);
        let first = index.search("file", 12).await.remove(0);
        std::fs::remove_file(root.path().join(first.name)).unwrap();
        index.refresh().await;
        assert_eq!(index.status()["indexed"], 5);
        let prefix = root.path().to_string_lossy().into_owned();
        assert!(
            index
                .search("file", 12)
                .await
                .iter()
                .all(|item| item.path.starts_with(&prefix))
        );
    }

    #[tokio::test]
    async fn warm_queries_perform_no_filesystem_reads_and_preserve_deterministic_ranking() {
        let (root, index) = fixture(|_| {});
        std::fs::write(root.path().join("invoice.pdf"), "").unwrap();
        index.ready().await;
        std::fs::remove_file(root.path().join("invoice.pdf")).unwrap();
        // The disabled watcher deliberately leaves a snapshot. Searching never stats or rescans it.
        assert_eq!(index.search("invoice", 12).await[0].name, "invoice.pdf");
        index.refresh().await;
        assert!(index.search("invoice", 12).await.is_empty());
    }

    #[tokio::test]
    async fn coalesced_notifications_without_filenames_reconcile_added_and_removed_trees() {
        let (root, index) = fixture(|_| {});
        let directory = root.path().join("new-directory");
        std::fs::create_dir(&directory).unwrap();
        index.ready().await;
        std::fs::write(directory.join("coalesced.txt"), "").unwrap();
        index.notify(root.path(), None);
        eventually(&index, "coalesced", 1, 5).await;
        std::fs::remove_dir_all(&directory).unwrap();
        index.notify(root.path(), None);
        eventually(&index, "coalesced", 0, 5).await;
    }

    #[tokio::test]
    async fn targeted_notifications_add_rename_and_remove_files() {
        let (root, index) = fixture(|_| {});
        index.ready().await;
        let directory = root.path().join("new-directory");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("alpha.txt"), "").unwrap();
        index.notify(root.path(), Some(&directory));
        eventually(&index, "alpha", 1, 5).await;
        std::fs::rename(directory.join("alpha.txt"), directory.join("beta.txt")).unwrap();
        index.notify(root.path(), Some(&directory.join("beta.txt")));
        eventually(&index, "beta", 1, 5).await;
        assert!(index.search("alpha", 12).await.is_empty());
        std::fs::remove_dir_all(&directory).unwrap();
        index.notify(root.path(), Some(&directory));
        eventually(&index, "beta", 0, 5).await;
    }

    #[tokio::test]
    async fn a_parent_directory_event_does_not_swallow_a_rename_inside_a_child() {
        // The Windows event order for renaming new-directory/alpha.txt to
        // beta.txt: the old name, the directory itself (which queues its
        // parent), then the new name.
        let (root, index) = fixture(|_| {});
        let directory = root.path().join("new-directory");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("alpha.txt"), "").unwrap();
        index.ready().await;
        assert_eq!(index.search("alpha", 12).await.len(), 1);
        std::fs::rename(directory.join("alpha.txt"), directory.join("beta.txt")).unwrap();
        let root_path = habibi_platform::fsutil::resolve(root.path());
        let directory = root_path.join("new-directory");
        index.notify(&root_path, Some(&directory.join("alpha.txt")));
        index.notify(&root_path, Some(&directory));
        index.notify(&root_path, Some(&directory.join("beta.txt")));
        eventually(&index, "beta", 1, 10).await;
        eventually(&index, "alpha", 0, 10).await;
    }

    #[tokio::test]
    async fn a_burst_past_the_pending_limit_still_reaches_every_directory() {
        let (root, index) = fixture(|_| {});
        let root_path = habibi_platform::fsutil::resolve(root.path());
        for i in 0..70 {
            let directory = root_path.join(format!("folder-{i}"));
            std::fs::create_dir(&directory).unwrap();
            std::fs::write(directory.join("overflow.txt"), "").unwrap();
        }
        index.ready().await;
        assert_eq!(index.search("overflow", 50).await.len(), 50);
        for i in 0..70 {
            let file = root_path.join(format!("folder-{i}")).join("overflow.txt");
            std::fs::remove_file(&file).unwrap();
            index.notify(&root_path, Some(&file));
        }
        eventually(&index, "overflow", 0, 10).await;
    }

    #[tokio::test]
    async fn a_directory_swapped_by_rename_is_rescanned_in_depth() {
        let (root, index) = fixture(|_| {});
        let root_path = habibi_platform::fsutil::resolve(root.path());
        let directory = root_path.join("dir");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("alpha.txt"), "").unwrap();
        index.ready().await;
        assert_eq!(index.search("alpha", 12).await.len(), 1);
        std::fs::rename(&directory, root_path.join("old")).unwrap();
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("beta.txt"), "").unwrap();
        index.notify(&root_path, Some(&directory));
        eventually(&index, "beta", 1, 10).await;
        let alpha = index.search("alpha", 12).await;
        assert_eq!(alpha.len(), 1);
        assert_eq!(
            alpha[0].path,
            root_path.join("old").join("alpha.txt").to_string_lossy()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn refresh_watches_a_root_created_after_the_first_search_once() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("later");
        let (_root, index) = fixture(|options| {
            options.watch = true;
            options.roots.push(missing.clone());
        });
        index.ready().await;
        if index.status()["watchers"] == 0 {
            return; // recursive filesystem notifications unavailable
        }
        assert_eq!(index.status()["watchers"], 1);
        std::fs::create_dir(&missing).unwrap();
        std::fs::write(missing.join("gamma.txt"), "").unwrap();
        index.refresh().await;
        assert_eq!(index.search("gamma", 12).await.len(), 1);
        assert_eq!(index.status()["watchers"], 2);
        index.refresh().await;
        assert_eq!(index.status()["watchers"], 2);
        index.close();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn filesystem_notifications_update_the_index_without_a_periodic_scanner() {
        let (root, index) = fixture(|options| options.watch = true);
        index.ready().await;
        if index.status()["watchers"] == 0 {
            return; // recursive filesystem notifications unavailable
        }
        let directory = root.path().join("new-directory");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("alpha.txt"), "").unwrap();
        // FSEvents delivery is deferred on busy hosts. This is a test-only
        // deadline; the index still updates exclusively from notifications.
        eventually(&index, "alpha", 1, 20).await;
        std::fs::rename(directory.join("alpha.txt"), directory.join("beta.txt")).unwrap();
        eventually(&index, "beta", 1, 20).await;
        std::fs::remove_dir_all(&directory).unwrap();
        eventually(&index, "beta", 0, 20).await;
        index.close();
    }

    async fn names(index: &LocalSearchIndex, query: &str) -> Vec<String> {
        let mut names: Vec<String> = index
            .search(query, 12)
            .await
            .into_iter()
            .map(|hit| hit.name)
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn searches_during_a_refresh_see_the_previous_index_until_the_new_one_is_complete() {
        let (root, index) = fixture(|_| {});
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(root.path().join("report.md"), "").unwrap();
        std::fs::write(nested.join("report-old.md"), "").unwrap();
        index.ready().await;
        std::fs::remove_file(nested.join("report-old.md")).unwrap();
        std::fs::write(nested.join("report-new.md"), "").unwrap();

        // Hold the rebuild before it lists its first directory.
        let (entered, mut waiting) = tokio::sync::mpsc::unbounded_channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        *lock(&index.inner.before_listing) = Some(Arc::new(move |_| {
            let _ = entered.send(());
            let _ = lock(&held).recv();
        }));
        let refreshing = tokio::spawn({
            let index = index.clone();
            async move { index.refresh().await }
        });
        waiting.recv().await.unwrap();
        assert_eq!(
            names(&index, "report").await,
            ["report-old.md", "report.md"]
        );
        assert_eq!(index.status()["indexed"], 3);

        drop(release);
        refreshing.await.unwrap();
        assert_eq!(
            names(&index, "report").await,
            ["report-new.md", "report.md"]
        );
        assert_eq!(index.status()["indexed"], 3);
        assert_eq!(index.status()["truncated"], false);
    }

    #[tokio::test]
    async fn searches_during_a_rescan_see_the_previous_entries_until_it_is_complete() {
        let (root, index) = fixture(|_| {});
        let nested = root.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(root.path().join("report.md"), "").unwrap();
        std::fs::write(nested.join("report-old.md"), "").unwrap();
        index.ready().await;
        std::fs::remove_file(nested.join("report-old.md")).unwrap();
        std::fs::write(nested.join("report-new.md"), "").unwrap();
        let root_path = index.inner.options.roots[0].clone();
        index.notify(&root_path, None);

        // Hold the rescan before it lists its first directory.
        let (entered, mut waiting) = tokio::sync::mpsc::unbounded_channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        *lock(&index.inner.before_listing) = Some(Arc::new(move |_| {
            let _ = entered.send(());
            let _ = lock(&held).recv();
        }));
        let inner = index.inner.clone();
        let updating = tokio::task::spawn_blocking(move || inner.update());
        waiting.recv().await.unwrap();
        assert_eq!(
            names(&index, "report").await,
            ["report-old.md", "report.md"]
        );
        assert_eq!(index.status()["indexed"], 3);

        drop(release);
        updating.await.unwrap();
        assert_eq!(
            names(&index, "report").await,
            ["report-new.md", "report.md"]
        );
        assert_eq!(index.status()["indexed"], 3);
    }

    #[tokio::test]
    async fn updates_wait_for_the_first_walk() {
        let (root, index) = fixture(|_| {});
        std::fs::write(root.path().join("report.md"), "").unwrap();

        // While the first walk lists a directory, an update must not be able
        // to run beside it: it could remove an entry the walk then puts back.
        let free = Arc::new(Mutex::new(Vec::new()));
        let seen = free.clone();
        let inner = index.inner.clone();
        *lock(&index.inner.before_listing) = Some(Arc::new(move |_| {
            lock(&seen).push(inner.work.try_lock().is_ok());
        }));
        index.ready().await;
        *lock(&index.inner.before_listing) = None;
        assert_eq!(*lock(&free), [false]);
        // And it is released afterwards.
        assert!(index.inner.work.try_lock().is_ok());
    }

    #[tokio::test]
    async fn a_rescan_notification_is_not_lost_to_an_update_running_beside_it() {
        let (root, index) = fixture(|_| {});
        let deep = root.path().join("one").join("two");
        std::fs::create_dir_all(&deep).unwrap();
        index.ready().await;
        std::fs::write(deep.join("late.md"), "").unwrap();

        // An update that was already due takes the queue as soon as it can
        // after the notification has flagged the root.
        let updating = Arc::new(Mutex::new(None));
        let started = updating.clone();
        let inner = index.inner.clone();
        *lock(&index.inner.after_rescan_flag) = Some(Arc::new(move |_| {
            let inner = inner.clone();
            let (done, finished) = std::sync::mpsc::channel();
            *lock(&started) = Some(std::thread::spawn(move || {
                inner.update();
                let _ = done.send(());
            }));
            let _ = finished.recv_timeout(Duration::from_millis(300));
        }));
        let root_path = index.inner.options.roots[0].clone();
        index.notify(&root_path, None);
        *lock(&index.inner.after_rescan_flag) = None;
        let updating = lock(&updating).take().unwrap();
        updating.join().unwrap();

        // Whatever the notification left queued runs now.
        index.inner.update();
        assert_eq!(names(&index, "late").await, ["late.md"]);
    }
}
