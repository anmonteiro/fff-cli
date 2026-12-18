use std::cmp::min;
use std::fmt::Write as _;
use std::fs::{self, read_to_string};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use fff::file_picker::{FFFMode, FilePicker, FilePickerOptions, FuzzySearchOptions};
use fff::frecency::FrecencyTracker;
use fff::grep::{GrepMode, GrepSearchOptions, parse_grep_query};
use fff::query_tracker::QueryTracker;
use fff::shared::{SharedFilePicker, SharedFrecency, SharedQueryTracker};
use fff::{FuzzyQuery, LayerSnapshot, PaginationArgs, QueryParser, RescanReason, WatchOptions};
use git2::Status;
use neo_frizbee::{Config as FrizbeeConfig, MatchIndices, Scoring};
use sha1::{Digest, Sha1};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerMode {
    Files,
    History,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryDirection {
    Backward,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitKind {
    Clean,
    Modified,
    Added,
    Deleted,
    Renamed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Badge {
    pub icon: &'static str,
    pub score: i32,
}

#[derive(Debug, Clone)]
pub struct FileMatch {
    pub path: PathBuf,
    pub relative_path: String,
    pub file_name: String,
    pub git: GitKind,
    pub badge: Option<Badge>,
}

#[derive(Debug, Clone)]
pub struct FileSearchView {
    pub matches: Vec<FileMatch>,
    pub total_matched: usize,
    pub loaded: usize,
    pub root_display: String,
    pub indexing: bool,
}

#[derive(Debug, Clone)]
pub struct HistoryMatch {
    pub command: String,
    pub display: String,
    pub match_ranges: Vec<(usize, usize)>,
}

#[derive(Debug, Clone)]
pub struct HistorySearchView {
    pub matches: Vec<HistoryMatch>,
    pub total_matched: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrepCliMode {
    PlainText,
    Regex,
    Fuzzy,
}

#[derive(Debug, Clone)]
pub struct GrepCliOptions {
    pub base_path: PathBuf,
    pub query: String,
    pub mode: GrepCliMode,
    pub smart_case: bool,
    pub before_context: usize,
    pub after_context: usize,
    pub max_file_size: u64,
    pub max_matches_per_file: usize,
    pub page_limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepCliMatch {
    pub path: String,
    pub line_number: u64,
    pub col: usize,
    pub line_content: String,
    pub match_ranges: Vec<(usize, usize)>,
    pub context_before: Vec<String>,
    pub context_after: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct GrepCliResult {
    pub matches: Vec<GrepCliMatch>,
    pub total_files: usize,
    pub total_files_searched: usize,
    pub files_with_matches: usize,
}

pub fn runtime_dir() -> PathBuf {
    std::env::var_os("FFF_SHELL_WIDGET_RUNTIME_DIR")
        .or_else(|| std::env::var_os("FFF_CTRL_T_RUNTIME_DIR"))
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".local/share/fff-shell-widget")))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .map(|cache| cache.join("fff-shell-widget"))
        .unwrap_or_else(|| PathBuf::from(".cache/fff-shell-widget"))
}

pub fn dedupe_history_entries(entries: Vec<String>, direction: HistoryDirection) -> Vec<String> {
    let iter: Box<dyn Iterator<Item = String>> = match direction {
        HistoryDirection::Backward => Box::new(entries.into_iter().rev()),
        HistoryDirection::Forward => Box::new(entries.into_iter()),
    };

    let mut seen = std::collections::HashSet::new();
    let mut commands = Vec::new();
    for entry in iter {
        let trimmed = entry.trim().to_string();
        if trimmed.is_empty() || !seen.insert(trimmed.clone()) {
            continue;
        }
        commands.push(trimmed);
    }
    commands
}

pub fn parse_history_content(content: &str, direction: HistoryDirection) -> Vec<String> {
    let lines = content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.strip_prefix(": ")
                .and_then(|rest| rest.split_once(';').map(|(_, command)| command))
                .unwrap_or(line)
                .to_string()
        })
        .collect::<Vec<_>>();

    dedupe_history_entries(lines, direction)
}

pub fn read_history_fallback(histfile: Option<&Path>, direction: HistoryDirection) -> Vec<String> {
    let fallback = dirs::home_dir()
        .map(|home| home.join(".zsh_history"))
        .unwrap_or_else(|| PathBuf::from(".zsh_history"));
    let path = histfile.unwrap_or(&fallback);

    match read_to_string(path) {
        Ok(content) => parse_history_content(&content, direction),
        Err(_) => Vec::new(),
    }
}

pub fn fuzzy_match_indices(text: &str, query: &str) -> Vec<usize> {
    if query.is_empty() {
        return Vec::new();
    }

    let lower_text = text.to_lowercase();
    let lower_query = query.to_lowercase();
    let mut indices = Vec::new();
    let mut query_chars = lower_query.chars();
    let mut current = query_chars.next();

    for (idx, ch) in lower_text.chars().enumerate() {
        if current.is_some_and(|q| q == ch) {
            indices.push(idx);
            current = query_chars.next();
            if current.is_none() {
                return indices;
            }
        }
    }

    Vec::new()
}

pub fn truncate_path(dir: &str, base: &str, width: usize) -> (String, String) {
    if dir.len() + base.len() <= width {
        return (dir.to_string(), base.to_string());
    }

    if base.len() >= width {
        let clipped = truncate(base, width);
        return (String::new(), clipped);
    }

    let clipped_dir = truncate(dir, width - base.len());
    (clipped_dir, base.to_string())
}

pub fn truncate(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let char_count = text.chars().count();
    if char_count <= width {
        return text.to_string();
    }
    if width <= 3 {
        return text.chars().take(width).collect();
    }

    let clipped: String = text.chars().take(width - 3).collect();
    format!("{clipped}...")
}

pub fn sanitize_history_display(command: &str) -> String {
    command
        .replace("\r\n", " ↩ ")
        .replace('\n', " ↩ ")
        .trim()
        .to_string()
}

pub fn grep_cli_mode(fixed_strings: bool, fuzzy: bool) -> GrepCliMode {
    if fuzzy {
        GrepCliMode::Fuzzy
    } else if fixed_strings {
        GrepCliMode::PlainText
    } else {
        GrepCliMode::Regex
    }
}

pub fn format_grep_match(path: &str, line_number: u64, col: usize, line_content: &str) -> String {
    format!("{path}:{line_number}:{}:{line_content}", col + 1)
}

pub fn format_grep_context(path: &str, line_number: u64, line_content: &str) -> String {
    format!("{path}-{line_number}-{line_content}")
}

pub fn git_kind(status: Option<Status>) -> GitKind {
    match status {
        Some(s) if s.contains(Status::WT_DELETED) || s.contains(Status::INDEX_DELETED) => {
            GitKind::Deleted
        }
        Some(s) if s.contains(Status::WT_RENAMED) || s.contains(Status::INDEX_RENAMED) => {
            GitKind::Renamed
        }
        Some(s) if s.contains(Status::WT_NEW) || s.contains(Status::INDEX_NEW) => GitKind::Added,
        Some(s) if s.contains(Status::WT_MODIFIED) || s.contains(Status::INDEX_MODIFIED) => {
            GitKind::Modified
        }
        _ => GitKind::Clean,
    }
}

pub fn frecency_badge(total: i32, access: i32, modified: i32) -> Option<Badge> {
    if total <= 0 {
        return None;
    }

    let icon = if modified >= 6 {
        "🔥"
    } else if access >= 4 {
        "⭐"
    } else if total >= 3 {
        "✨"
    } else if total >= 1 {
        "•"
    } else {
        return None;
    };

    Some(Badge { icon, score: total })
}

pub fn ensure_selection_visible(selected: usize, scroll: usize, visible_count: usize) -> usize {
    if selected < scroll {
        selected
    } else if selected >= scroll + visible_count {
        selected.saturating_sub(visible_count.saturating_sub(1))
    } else {
        scroll
    }
}

pub struct FileSearchEngine {
    base_path: PathBuf,
    root_display: String,
    picker: SharedFilePicker,
    frecency: SharedFrecency,
    query_tracker: SharedQueryTracker,
    preview: Option<Box<FilePicker>>,
    snapshot_path: Option<PathBuf>,
    writer: Option<JoinHandle<()>>,
    changes: Option<Arc<AtomicBool>>,
    retried_ignores: usize,
    git_ready: bool,
}

impl FileSearchEngine {
    pub fn new(base_path: impl AsRef<Path>) -> Result<Self> {
        Self::open(
            base_path.as_ref(),
            &cache_dir(),
            &runtime_dir().join("data"),
        )
    }

    fn open(root: &Path, cache_dir: &Path, data_dir: &Path) -> Result<Self> {
        let base_path = fff::path_utils::canonicalize(root)
            .with_context(|| format!("failed to resolve {}", root.display()))?;
        anyhow::ensure!(base_path.is_dir(), "{} is not a directory", root.display());
        let base_path_str = base_path.display().to_string();
        let mut digest = String::with_capacity(40);
        for byte in Sha1::digest(base_path_str.as_bytes()) {
            write!(&mut digest, "{byte:02x}").expect("writing to String cannot fail");
        }
        let key = &digest[..12];
        let snapshot_path = cache_dir.join(format!("{digest}.fff"));

        let picker = SharedFilePicker::default();
        let frecency = SharedFrecency::default();
        let query_tracker = SharedQueryTracker::default();

        // A missing or unwritable cache must not prevent a live search.
        if fs::create_dir_all(cache_dir).is_ok()
            && let Ok(db) = FrecencyTracker::open(cache_dir.join(format!("{key}-frecency.mdb")))
        {
            frecency.init(db)?;
        }
        if fs::create_dir_all(data_dir).is_ok()
            && let Ok(db) = QueryTracker::open(data_dir.join(format!("{key}-history.mdb")))
        {
            query_tracker.init(db)?;
        }

        let options = |watch| FilePickerOptions {
            base_path: base_path_str.clone(),
            mode: FFFMode::Neovim,
            watch,
            ..Default::default()
        };
        // Start a real scan on every launch. The saved base is only a preview:
        // it has no watcher and may predate a checkout or ignore-rule change.
        FilePicker::new_with_shared_state(picker.clone(), frecency.clone(), options(true))?;
        let preview = if !picker.wait_for_scan(Duration::ZERO)
            && snapshot_path.symlink_metadata().is_ok_and(|m| m.is_file())
            && let Ok(snapshot) = LayerSnapshot::load(&snapshot_path)
            && !picker.wait_for_scan(Duration::ZERO)
        {
            let mut cached = FilePicker::new(options(false))?;
            cached
                .import_base(snapshot, frecency.read()?.as_ref())
                .ok()
                .map(|_| Box::new(cached))
        } else {
            None
        };

        Ok(Self {
            base_path,
            root_display: root.display().to_string(),
            picker,
            frecency,
            query_tracker,
            preview,
            snapshot_path: Some(snapshot_path),
            writer: None,
            changes: None,
            retried_ignores: 0,
            git_ready: true,
        })
    }

    pub fn root_display(&self) -> &str {
        &self.root_display
    }

    fn save_snapshot(&mut self, path: PathBuf) {
        let live = self.picker.clone();
        self.writer = thread::Builder::new()
            .spawn(move || {
                // Release the picker lock before the atomic write.
                let snapshot = live.read().ok().and_then(|guard| {
                    guard
                        .as_ref()
                        .filter(|p| !p.is_scan_active())?
                        .export_layer(0)
                });
                if let Some(snapshot) = snapshot {
                    let _ = snapshot.save(path);
                }
            })
            .ok();
    }

    fn throttled_ignores(&self) -> usize {
        self.picker
            .rescan_stats()
            .count_throttled(RescanReason::IgnoreFileChanged)
    }

    /// Check for changes without re-running the fuzzy search on every idle tick.
    pub fn poll(&mut self, view: &FileSearchView) -> Result<bool> {
        // FFF throttles consecutive watcher rescans. An incremental update of
        // the ignore file alone leaves the rest of the tree under the old rules.
        let throttled = self.throttled_ignores();
        let retry = throttled != self.retried_ignores;
        if retry {
            self.picker.trigger_full_rescan_async(&self.frecency)?;
            self.retried_ignores = throttled;
        }
        let indexing = !self.picker.wait_for_scan(Duration::ZERO);
        if !indexing && let Some(path) = self.snapshot_path.take() {
            self.preview = None;
            self.save_snapshot(path);
        }

        if self.changes.is_none() && self.picker.wait_for_watcher(Duration::ZERO) {
            let changes = Arc::new(AtomicBool::new(true));
            let flag = changes.clone();
            self.picker
                .watch("", WatchOptions::default(), move |_, _| {
                    flag.store(true, Ordering::Relaxed);
                })?;
            self.changes = Some(changes);
        }
        let changed = self
            .changes
            .as_ref()
            .is_some_and(|c| c.swap(false, Ordering::Relaxed));
        let git_ready = self.picker.wait_for_git_status(Duration::ZERO);
        let git_updated = git_ready && !self.git_ready;
        self.git_ready = git_ready;
        Ok(indexing != view.indexing || changed || git_updated || retry)
    }

    /// Accept only a live file, and learn from accepted selections alone.
    pub fn confirm(&self, item: &FileMatch, query: &str) -> Result<bool> {
        {
            let guard = self.picker.read()?;
            let live = guard.as_ref().context("file picker is not initialized")?;
            if live.is_scan_active()
                || self.throttled_ignores() != self.retried_ignores
                || live
                    .get_file_by_path(&item.path)
                    .is_none_or(|f| f.is_deleted())
                || !item.path.is_file()
            {
                return Ok(false);
            }
        }
        if let Some(db) = self.frecency.read()?.as_ref() {
            let _ = db.track_access(&item.path);
        }
        if !query.is_empty()
            && let Some(db) = self.query_tracker.write()?.as_mut()
        {
            let _ = db.track_query_completion(query, &self.base_path, &item.path);
        }
        Ok(true)
    }

    pub fn search(&self, query: &str) -> Result<FileSearchView> {
        let picker_guard = self.picker.read()?;
        let picker = picker_guard
            .as_ref()
            .context("file picker is not initialized")?;
        let indexing = picker.is_scan_active();
        let picker = if indexing {
            self.preview.as_deref().unwrap_or(picker)
        } else {
            picker
        };
        let tracker_guard = self.query_tracker.read()?;
        let query_tracker = tracker_guard.as_ref();
        let parser = QueryParser::default();
        let parsed = parser.parse(query);
        let result = picker.fuzzy_search(
            &parsed,
            query_tracker,
            FuzzySearchOptions {
                max_threads: 0,
                current_file: None,
                project_path: Some(&self.base_path),
                combo_boost_score_multiplier: 100,
                min_combo_count: if query.is_empty() { 1 } else { 0 },
                pagination: PaginationArgs {
                    offset: 0,
                    limit: 200,
                },
            },
        );

        let matches = result
            .items
            .into_iter()
            .map(|item| FileMatch {
                path: item.absolute_path(picker, &self.base_path),
                relative_path: item.relative_path(picker),
                file_name: item.file_name(picker),
                git: git_kind(item.git_status),
                badge: frecency_badge(
                    item.total_frecency_score(),
                    item.access_frecency_score.into(),
                    item.modification_frecency_score.into(),
                ),
            })
            .collect::<Vec<_>>();

        Ok(FileSearchView {
            loaded: matches.len(),
            matches,
            total_matched: result.total_matched,
            root_display: self.root_display.clone(),
            indexing,
        })
    }
}

impl Drop for FileSearchEngine {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

pub struct HistorySearchEngine {
    commands: Vec<String>,
    display_lines: Vec<String>,
}

impl HistorySearchEngine {
    pub fn new(commands: Vec<String>) -> Result<Self> {
        let display_lines = commands
            .iter()
            .map(|command| sanitize_history_display(command))
            .collect::<Vec<_>>();

        Ok(Self {
            commands,
            display_lines,
        })
    }

    pub fn search(&self, query: &str) -> Result<HistorySearchView> {
        if query.is_empty() {
            let matches = self
                .commands
                .iter()
                .zip(self.display_lines.iter())
                .map(|(command, display)| HistoryMatch {
                    command: command.clone(),
                    display: display.clone(),
                    match_ranges: Vec::new(),
                })
                .collect::<Vec<_>>();

            return Ok(HistorySearchView {
                total_matched: matches.len(),
                matches,
            });
        }

        let parser = QueryParser::default();
        let parsed = parser.parse(query);
        let matches = history_fuzzy_matches(&self.display_lines, query, &parsed.fuzzy_query)
            .into_iter()
            .take(5000)
            .map(|item| {
                let command = self.commands.get(item.index).cloned().unwrap_or_default();
                let display = self
                    .display_lines
                    .get(item.index)
                    .cloned()
                    .unwrap_or_default();
                let match_ranges = item
                    .indices
                    .into_iter()
                    .map(|idx| (idx, idx + 1))
                    .collect::<Vec<_>>();

                HistoryMatch {
                    command,
                    display,
                    match_ranges,
                }
            })
            .collect::<Vec<_>>();
        let total_matched = matches.len();

        Ok(HistorySearchView {
            total_matched,
            matches,
        })
    }
}

#[derive(Debug, Clone)]
struct HistoryFuzzyMatch {
    index: usize,
    score: u16,
    indices: Vec<usize>,
}

fn history_fuzzy_matches(
    display_lines: &[String],
    query: &str,
    fuzzy_query: &FuzzyQuery<'_>,
) -> Vec<HistoryFuzzyMatch> {
    let fuzzy_parts = match fuzzy_query {
        FuzzyQuery::Text(text) if text.len() >= 2 => vec![*text],
        FuzzyQuery::Parts(parts) => parts
            .iter()
            .copied()
            .filter(|part| part.len() >= 2)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };

    if fuzzy_parts.is_empty() {
        return (0..display_lines.len())
            .map(|index| HistoryFuzzyMatch {
                index,
                score: 0,
                indices: Vec::new(),
            })
            .collect();
    }

    let max_typos = (query.trim().len() as u16 / 4).clamp(2, 6);
    let has_uppercase = fuzzy_parts
        .iter()
        .any(|part| part.chars().any(|ch| ch.is_uppercase()));
    let haystacks = display_lines.iter().map(String::as_str).collect::<Vec<_>>();
    let mut config = history_fuzzy_config(max_typos, has_uppercase);
    config.sort = fuzzy_parts.len() == 1;

    let mut matches = neo_frizbee::match_list_indices(fuzzy_parts[0], &haystacks, &config)
        .into_iter()
        .map(history_match_from_frizbee)
        .collect::<Vec<_>>();

    if fuzzy_parts.len() > 1 {
        let total_parts = fuzzy_parts.len() as u32;
        for part in &fuzzy_parts[1..] {
            config.max_typos = Some(max_typos.min(part.len() as u16));
            let subset = matches
                .iter()
                .map(|item| haystacks[item.index])
                .collect::<Vec<_>>();
            let part_matches = neo_frizbee::match_list_indices(part, &subset, &config);
            if part_matches.is_empty() {
                return Vec::new();
            }

            matches = part_matches
                .into_iter()
                .map(|part_match| {
                    let previous = &matches[part_match.index as usize];
                    let sum = previous.score as u32 + part_match.score as u32;
                    HistoryFuzzyMatch {
                        index: previous.index,
                        score: (sum / total_parts).min(u16::MAX as u32) as u16,
                        indices: previous.indices.clone(),
                    }
                })
                .collect();
        }

        matches.sort_unstable_by(|a, b| b.score.cmp(&a.score).then_with(|| a.index.cmp(&b.index)));
    }

    matches
}

fn history_fuzzy_config(max_typos: u16, has_uppercase: bool) -> FrizbeeConfig {
    FrizbeeConfig {
        max_typos: Some(max_typos),
        sort: false,
        scoring: Scoring {
            capitalization_bonus: if has_uppercase { 8 } else { 0 },
            matching_case_bonus: if has_uppercase { 4 } else { 0 },
            ..Default::default()
        },
    }
}

fn history_match_from_frizbee(mut item: MatchIndices) -> HistoryFuzzyMatch {
    item.indices.sort_unstable();
    HistoryFuzzyMatch {
        index: item.index as usize,
        score: item.score,
        indices: item.indices,
    }
}

pub fn grep_cli_search(options: &GrepCliOptions) -> Result<GrepCliResult> {
    let canonical_path = fff::path_utils::canonicalize(&options.base_path).with_context(|| {
        format!(
            "failed to resolve search path {}",
            options.base_path.display()
        )
    })?;
    let metadata = std::fs::metadata(&canonical_path)
        .with_context(|| format!("failed to stat search path {}", canonical_path.display()))?;
    let base_path = if metadata.is_file() {
        canonical_path
            .parent()
            .context("search file has no parent directory")?
    } else {
        &canonical_path
    };

    let parsed = parse_grep_query(&options.query);
    let mode = match options.mode {
        GrepCliMode::PlainText => GrepMode::PlainText,
        GrepCliMode::Regex => GrepMode::Regex,
        GrepCliMode::Fuzzy => GrepMode::Fuzzy,
    };
    let mut picker = FilePicker::new(FilePickerOptions {
        base_path: base_path.display().to_string(),
        enable_mmap_cache: false,
        enable_content_indexing: false,
        mode: FFFMode::Ai,
        cache_budget: None,
        watch: false,
        follow_symlinks: false,
        ..Default::default()
    })?;
    // Apply the page limit to the requested file, never to its siblings.
    if metadata.is_file() {
        let file = picker
            .add_new_file(&canonical_path)
            .with_context(|| format!("failed to index {}", canonical_path.display()))?;
        // add_new_file also sniffs the contents for NULs. Use the same binary
        // classification as a directory walk so a named file keeps its matches.
        if file.is_binary() {
            let (walked, _) = fff::types::FileItem::new_from_walk(
                &canonical_path,
                base_path,
                None,
                Some(&metadata),
            );
            file.set_binary(walked.is_binary());
        }
    } else {
        picker.collect_files()?;
    }
    let result = picker.grep(
        &parsed,
        &GrepSearchOptions {
            max_file_size: options.max_file_size,
            max_matches_per_file: options.max_matches_per_file,
            smart_case: options.smart_case,
            page_limit: options.page_limit,
            mode,
            before_context: options.before_context,
            after_context: options.after_context,
            ..Default::default()
        },
    );

    let matches = result
        .matches
        .into_iter()
        .map(|item| {
            let path = result.files[item.file_index].relative_path(&picker);
            GrepCliMatch {
                path,
                line_number: item.line_number,
                col: item.col,
                line_content: item.line_content,
                match_ranges: item
                    .match_byte_offsets
                    .into_iter()
                    .map(|(start, end)| (start as usize, end as usize))
                    .collect(),
                context_before: item.context_before,
                context_after: item.context_after,
            }
        })
        .collect::<Vec<_>>();

    Ok(GrepCliResult {
        matches,
        total_files: result.total_files,
        total_files_searched: result.total_files_searched,
        files_with_matches: result.files_with_matches,
    })
}

pub fn load_history_commands(stdin_data: &[u8], direction: HistoryDirection) -> Vec<String> {
    if !stdin_data.is_empty() {
        return stdin_data
            .split(|byte| *byte == 0)
            .filter_map(|chunk| {
                if chunk.is_empty() {
                    None
                } else {
                    String::from_utf8(chunk.to_vec()).ok()
                }
            })
            .collect();
    }

    let histfile = std::env::var_os("HISTFILE").map(PathBuf::from);
    read_history_fallback(histfile.as_deref(), direction)
}

pub fn selected_label(selected_index: usize, total: usize) -> String {
    if total == 0 {
        "0/0".to_string()
    } else {
        format!("{}/{}", selected_index + 1, total)
    }
}

pub fn clamp_selected(selected: usize, len: usize) -> usize {
    if len == 0 { 0 } else { min(selected, len - 1) }
}

pub fn move_selection_up(selected: usize, len: usize, wrap: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if wrap {
        if selected == 0 { len - 1 } else { selected - 1 }
    } else {
        selected.saturating_sub(1)
    }
}

pub fn move_selection_down(selected: usize, len: usize, wrap: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if wrap {
        (selected + 1) % len
    } else {
        min(selected + 1, len - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_extended_history_and_dedupes_backward() {
        let input = ": 1:0;git status\n: 2:0;pwd\n: 3:0;git status\n";
        let commands = parse_history_content(input, HistoryDirection::Backward);
        assert_eq!(commands, vec!["git status", "pwd"]);
    }

    #[test]
    fn parses_extended_history_and_dedupes_forward() {
        let input = ": 1:0;git status\n: 2:0;pwd\n: 3:0;git status\n";
        let commands = parse_history_content(input, HistoryDirection::Forward);
        assert_eq!(commands, vec!["git status", "pwd"]);
    }

    #[test]
    fn fuzzy_indices_follow_subsequence_order() {
        let indices = fuzzy_match_indices("ci/filter.nix", "cfilt");
        assert_eq!(indices, vec![0, 3, 4, 5, 6]);
    }

    #[test]
    fn fuzzy_indices_fail_when_query_is_not_subsequence() {
        assert!(fuzzy_match_indices("abc", "az").is_empty());
    }

    #[test]
    fn frecency_badge_thresholds_match_prototype() {
        assert_eq!(frecency_badge(0, 0, 0), None);
        assert_eq!(frecency_badge(1, 0, 0).unwrap().icon, "•");
        assert_eq!(frecency_badge(3, 0, 0).unwrap().icon, "✨");
        assert_eq!(frecency_badge(3, 4, 0).unwrap().icon, "⭐");
        assert_eq!(frecency_badge(3, 4, 6).unwrap().icon, "🔥");
    }

    #[test]
    fn truncates_long_base_without_dir() {
        let (dir, base) = truncate_path("foo/", "very-long-file-name.rs", 8);
        assert_eq!(dir, "");
        assert_eq!(base, "very-...");
    }

    #[test]
    fn sanitizes_multiline_history_for_display() {
        assert_eq!(
            sanitize_history_display("printf 'a\\n'\necho done"),
            "printf 'a\\n' ↩ echo done"
        );
    }

    #[test]
    fn history_search_uses_fff_fuzzy_candidates() {
        let engine = HistorySearchEngine::new(vec![
            "git status".to_string(),
            "git checkout main".to_string(),
            "cargo test".to_string(),
        ])
        .unwrap();

        let view = engine.search("gc").unwrap();

        assert_eq!(view.total_matched, 3);
        assert_eq!(
            view.matches
                .iter()
                .map(|item| item.command.as_str())
                .collect::<Vec<_>>(),
            vec!["git checkout main", "cargo test", "git status"]
        );
        assert_eq!(view.matches[0].match_ranges, vec![(0, 1), (4, 5)]);
    }

    #[test]
    fn history_search_uses_fff_ranking() {
        let engine = HistorySearchEngine::new(vec![
            "git checkout main".to_string(),
            "git commit".to_string(),
            "git clone".to_string(),
        ])
        .unwrap();

        let view = engine.search("gc").unwrap();

        assert_eq!(
            view.matches
                .iter()
                .map(|item| item.command.as_str())
                .collect::<Vec<_>>(),
            vec!["git checkout main", "git commit", "git clone"]
        );
    }

    #[test]
    fn history_search_keeps_fff_typo_tolerance() {
        let engine = HistorySearchEngine::new(vec!["git status".to_string()]).unwrap();

        let view = engine.search("gz").unwrap();

        assert_eq!(view.total_matched, 1);
        assert_eq!(view.matches[0].command, "git status");
        assert!(!view.matches[0].match_ranges.is_empty());
    }

    #[test]
    fn history_search_handles_long_commands() {
        let long = format!("{} module token", "a".repeat(700));
        let engine = HistorySearchEngine::new(vec![long.clone()]).unwrap();

        let view = engine.search("mod").unwrap();

        assert_eq!(view.total_matched, 1);
        assert_eq!(view.matches[0].command, long);
    }

    #[test]
    fn selection_visibility_tracks_window() {
        assert_eq!(ensure_selection_visible(2, 0, 5), 0);
        assert_eq!(ensure_selection_visible(6, 0, 5), 2);
        assert_eq!(ensure_selection_visible(1, 3, 5), 1);
    }

    #[test]
    fn load_history_commands_prefers_stdin() {
        let data = b"git status\0pwd\0";
        let commands = load_history_commands(data, HistoryDirection::Backward);
        assert_eq!(commands, vec!["git status", "pwd"]);
    }

    #[test]
    fn fresh_scan_replaces_stale_and_corrupt_snapshots() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("project");
        fs::create_dir(&root)?;
        let open =
            || FileSearchEngine::open(&root, &tmp.path().join("cache"), &tmp.path().join("data"));
        let scan = |engine: &mut FileSearchEngine| -> Result<FileSearchView> {
            let first = engine.search("")?;
            assert!(engine.picker.wait_for_scan(Duration::from_secs(10)));
            let changed = engine.poll(&first)?;
            assert!(!first.indexing || changed);
            let view = engine.search("")?;
            assert!(!view.indexing);
            Ok(view)
        };

        fs::write(root.join("old.txt"), "old")?;
        fs::write(root.join("hidden.txt"), "hidden")?;
        let mut engine = open()?;
        let path = engine.snapshot_path.clone().unwrap();
        let old = scan(&mut engine)?;
        assert_eq!(old.total_matched, 2);
        drop(engine);
        assert_eq!(LayerSnapshot::load(&path)?.file_count(), 2);

        fs::rename(root.join("old.txt"), root.join("new.txt"))?;
        fs::write(root.join(".ignore"), "hidden.txt\n")?;
        let mut engine = open()?;
        let fresh = scan(&mut engine)?;
        for stale in &old.matches {
            assert!(!engine.confirm(stale, "stale")?);
            assert!(!fresh.matches.iter().any(|item| item.path == stale.path));
        }
        assert!(
            fresh
                .matches
                .iter()
                .any(|item| item.relative_path == "new.txt")
        );
        drop(engine);
        let saved = LayerSnapshot::load(&path)?;
        assert!(saved.relative_paths().any(|name| name == "new.txt"));
        assert!(!saved.relative_paths().any(|name| name == "hidden.txt"));

        fs::write(&path, "corrupt")?;
        let mut engine = open()?;
        assert!(engine.preview.is_none());
        scan(&mut engine)?;
        drop(engine);
        assert!(
            LayerSnapshot::load(path)?
                .relative_paths()
                .any(|name| name == "new.txt")
        );
        Ok(())
    }

    #[test]
    fn picker_refreshes_after_consecutive_ignore_changes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("project");
        fs::create_dir(&root)?;
        fs::write(root.join("entry.txt"), "file")?;
        let mut engine =
            FileSearchEngine::open(&root, &tmp.path().join("cache"), &tmp.path().join("data"))?;
        let timeout = Duration::from_secs(10);
        assert!(engine.picker.wait_for_scan(timeout));
        assert!(engine.picker.wait_for_watcher(timeout));
        let mut view = engine.search("entry")?;
        engine.poll(&view)?;
        assert_eq!(view.total_matched, 1);
        for (rule, expected) in [("entry.txt\n", 0), ("other.txt\n", 1)] {
            fs::write(root.join(".ignore"), rule)?;
            let deadline = std::time::Instant::now() + timeout;
            while view.indexing || view.total_matched != expected {
                assert!(std::time::Instant::now() < deadline, "stale rule: {rule}");
                thread::sleep(Duration::from_millis(20));
                if engine.poll(&view)? {
                    view = engine.search("entry")?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn only_confirmed_live_files_update_ranking() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("project");
        fs::create_dir(&root)?;
        fs::write(root.join("entry.txt"), "file")?;
        let engine =
            FileSearchEngine::open(&root, &tmp.path().join("cache"), &tmp.path().join("data"))?;
        assert!(engine.picker.wait_for_scan(Duration::from_secs(10)));
        let view = engine.search("entry")?;
        let item = &view.matches[0];
        assert!(engine.confirm(item, "entry")?);
        fs::remove_file(&item.path)?;
        assert!(!engine.confirm(item, "missing")?);
        let freq = engine.frecency.read()?;
        assert_eq!(freq.as_ref().unwrap().access_count(&item.path)?, 1);
        let tracker = engine.query_tracker.read()?;
        let last = tracker
            .as_ref()
            .unwrap()
            .get_historical_query(&engine.base_path, 0)?;
        assert_eq!(last.as_deref(), Some("entry"));
        Ok(())
    }

    #[test]
    fn grep_mode_prefers_fuzzy_over_fixed_strings() {
        assert_eq!(grep_cli_mode(false, false), GrepCliMode::Regex);
        assert_eq!(grep_cli_mode(true, false), GrepCliMode::PlainText);
        assert_eq!(grep_cli_mode(true, true), GrepCliMode::Fuzzy);
    }

    #[test]
    fn grep_single_file_applies_limits_only_to_the_requested_file() {
        let dir = tempfile::tempdir().unwrap();
        let names = ["a.txt", "b.txt", "c.txt"];
        for name in names {
            std::fs::write(
                dir.path().join(name),
                "before\nfirst needle\nafter\nsecond needle\n",
            )
            .unwrap();
        }
        for name in names {
            let result = grep_cli_search(&GrepCliOptions {
                base_path: dir.path().join(name),
                query: "needle".into(),
                mode: GrepCliMode::Regex,
                smart_case: true,
                before_context: 1,
                after_context: 1,
                max_file_size: 1024,
                max_matches_per_file: 1,
                page_limit: 1,
            })
            .unwrap();
            assert_eq!(result.total_files, 1);
            assert_eq!(result.total_files_searched, 1);
            assert_eq!(result.files_with_matches, 1);
            assert_eq!(result.matches.len(), 1);
            let item = &result.matches[0];
            assert_eq!(item.path, name);
            assert_eq!((item.line_number, item.col), (2, 6));
            assert_eq!(item.context_before, ["before"]);
            assert_eq!(item.context_after, ["after"]);
        }
    }

    #[test]
    fn grep_single_file_preserves_directory_binary_classification() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["records.txt", "image.png"] {
            let file = dir.path().join(name);
            fs::write(&file, b"one\0needle\0three")?;
            let mut options = GrepCliOptions {
                base_path: dir.path().into(),
                query: "needle".into(),
                mode: GrepCliMode::PlainText,
                smart_case: true,
                before_context: 0,
                after_context: 0,
                max_file_size: 1024,
                max_matches_per_file: 10,
                page_limit: 10,
            };
            let walked = grep_cli_search(&options)?;
            options.base_path = file.clone();
            assert_eq!(grep_cli_search(&options)?.matches, walked.matches);
            fs::remove_file(file)?;
        }
        Ok(())
    }

    #[test]
    fn formats_grep_output_like_rg() {
        assert_eq!(
            format_grep_match("src/main.rs", 42, 4, "let value = 1;"),
            "src/main.rs:42:5:let value = 1;"
        );
        assert_eq!(
            format_grep_context("src/main.rs", 41, "fn main() {"),
            "src/main.rs-41-fn main() {"
        );
    }
}
