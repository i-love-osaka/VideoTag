//! VideoTag desktop app (egui).
//!
//! Add library roots, scan and parse names, probe each file's
//! media streams in the background (the new names' tag segment
//! comes from the file itself), match works against one of three
//! catalogues — TMDB, TheTVDB or Bangumi, picked per run with
//! the toolbar's platform buttons — in a background thread, and
//! preview the new library layout.
//! Execution (phase 2) moves the checked, conflict-free files
//! to their previewed targets — in place, or under a configured
//! output folder — preferring pure renames so files living on a
//! network share never travel through this machine.

// On Windows, run as a GUI app: no console window behind the UI.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use videotag_core::{IdPlatform, NameLang, ParsedName, WorkTitle};
use videotag_sources::tvdb::TvdbCredentials;
use videotag_sources::{Candidate, Episode, MediaType, TmdbLanguage};

const VIDEO_EXTS: [&str; 12] = [
    "mkv", "mp4", "avi", "mov", "wmv", "flv", "ts", "m2ts", "rmvb", "webm", "mpg", "mpeg",
];
const SUB_EXTS: [&str; 6] = ["srt", "ass", "ssa", "vtt", "sub", "sup"];
/// Extensions scanned as potential companion files (NFO +
/// artwork). `companions_for` narrows them to one video's
/// same-stem set.
const COMPANION_EXTS: [&str; 4] = ["nfo", "jpg", "jpeg", "png"];
/// Videos smaller than this are marked as extras (trailers,
/// samples) in the list. They still start out checked, like every
/// other row.
const SMALL_LIMIT: u64 = 50 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Language (follows the system, like MusicTag)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    Zh,
    En,
}

fn t(lang: Lang, zh: &'static str, en: &'static str) -> &'static str {
    match lang {
        Lang::Zh => zh,
        Lang::En => en,
    }
}

/// The TMDB payload language follows the UI language: naming is
/// done from the same payloads, so a Chinese system names files
/// in Chinese and an English system names them in English.
fn tmdb_language(lang: Lang) -> TmdbLanguage {
    match lang {
        Lang::Zh => TmdbLanguage::ZhCn,
        Lang::En => TmdbLanguage::EnUs,
    }
}

/// The core naming language follows the UI language too (it picks
/// the episode-placeholder wording).
fn name_language(lang: Lang) -> NameLang {
    match lang {
        Lang::Zh => NameLang::Zh,
        Lang::En => NameLang::En,
    }
}

fn detect_lang() -> Lang {
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleLanguages"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = text.split('"').nth(1) {
                return if first.trim().to_lowercase().starts_with("zh") {
                    Lang::Zh
                } else {
                    Lang::En
                };
            }
        }
        if let Ok(out) = std::process::Command::new("defaults")
            .args(["read", "-g", "AppleLocale"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_lowercase();
            if !text.is_empty() {
                return if text.starts_with("zh") {
                    Lang::Zh
                } else {
                    Lang::En
                };
            }
        }
    }
    // Windows: ask the OS for the user's display language
    // (LANGID primary language 0x04 = Chinese).
    #[cfg(target_os = "windows")]
    {
        unsafe extern "system" {
            fn GetUserDefaultUILanguage() -> u16;
        }
        let langid = unsafe { GetUserDefaultUILanguage() };
        return if langid & 0x3FF == 0x04 {
            Lang::Zh
        } else {
            Lang::En
        };
    }
    for key in ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_lowercase();
            if !v.is_empty() {
                return if v.starts_with("zh") {
                    Lang::Zh
                } else {
                    Lang::En
                };
            }
        }
    }
    Lang::En
}

// ---------------------------------------------------------------------------
// Settings (JSON in the app data dir)
// ---------------------------------------------------------------------------

struct Settings {
    api_key: String,
    /// TheTVDB API v4 key; empty disables the TVDB match leg.
    tvdb_api_key: String,
    /// TheTVDB subscriber PIN (only some key types need one).
    tvdb_pin: String,
    /// Phase 2: remove directories left empty by a rename run.
    delete_empty_dirs: bool,
    /// Keep the parsed technical tags in the new file names.
    keep_tech_tags: bool,
    /// Generate/download companion files (Kodi NFO + poster /
    /// fanart from TMDB) alongside a rename. Default on.
    companion_files: bool,
    /// Re-matching replaces artwork that is already there
    /// (poster / fanart / logo) with the fresh TMDB download.
    /// Default off: existing images are never overwritten.
    overwrite_images: bool,
    /// Where executed files go: the previewed library layout is
    /// rebuilt under this root. None = rename in place, under
    /// each root the files were scanned from.
    output_dir: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            tvdb_api_key: String::new(),
            tvdb_pin: String::new(),
            delete_empty_dirs: true,
            keep_tech_tags: true,
            companion_files: true,
            overwrite_images: false,
            output_dir: None,
        }
    }
}

fn settings_file() -> Option<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else if cfg!(target_os = "windows") {
        std::env::var("APPDATA").ok().map(PathBuf::from)
    } else {
        std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(".local/share"))
    }?;
    Some(base.join("VideoTag").join("settings.json"))
}

fn load_settings() -> Settings {
    let mut out = Settings::default();
    let Some(file) = settings_file() else {
        return out;
    };
    let Ok(text) = std::fs::read_to_string(file) else {
        return out;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return out;
    };
    if let Some(k) = value.get("api_key").and_then(|v| v.as_str()) {
        out.api_key = k.to_string();
    }
    if let Some(k) = value.get("tvdb_api_key").and_then(|v| v.as_str()) {
        out.tvdb_api_key = k.to_string();
    }
    if let Some(k) = value.get("tvdb_pin").and_then(|v| v.as_str()) {
        out.tvdb_pin = k.to_string();
    }
    let flag = |name: &str, slot: &mut bool| {
        if let Some(b) = value.get(name).and_then(|v| v.as_bool()) {
            *slot = b;
        }
    };
    // Note: older settings files may still carry an
    // "episode_title" key (episode titles are a fixed part of the
    // file-name format now, no longer a setting); it is ignored.
    flag("delete_empty_dirs", &mut out.delete_empty_dirs);
    flag("keep_tech_tags", &mut out.keep_tech_tags);
    flag("companion_files", &mut out.companion_files);
    flag("overwrite_images", &mut out.overwrite_images);
    if let Some(p) = value.get("output_dir").and_then(|v| v.as_str()) {
        if !p.trim().is_empty() {
            out.output_dir = Some(PathBuf::from(p));
        }
    }
    // Credentials pasted from a chat or a web page often carry a
    // trailing newline or stray spaces — TheTVDB rejects such a
    // key outright ("apikey invalid"), after which EVERY TVDB
    // match fails. Normalize on load and
    // on store so a dirty saved key heals itself.
    out.api_key = out.api_key.trim().to_string();
    let tvdb_trimmed = out.tvdb_api_key.trim().to_string();
    let _ = std::mem::replace(&mut out.tvdb_api_key, tvdb_trimmed);
    out.tvdb_pin = out.tvdb_pin.trim().to_string();
    out
}

fn store_settings(settings: &Settings) {
    let Some(file) = settings_file() else { return };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let value = serde_json::json!({
        "api_key": settings.api_key.trim(),
        "tvdb_api_key": settings.tvdb_api_key.trim(),
        "tvdb_pin": settings.tvdb_pin.trim(),
        "delete_empty_dirs": settings.delete_empty_dirs,
        "keep_tech_tags": settings.keep_tech_tags,
        "companion_files": settings.companion_files,
        "overwrite_images": settings.overwrite_images,
        "output_dir": settings.output_dir.as_ref().map(|p| p.to_string_lossy().into_owned()),
    });
    let _ = std::fs::write(file, value.to_string());
}

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

/// How a work's title was extracted from its directory name.
#[derive(Clone, Copy, PartialEq)]
enum Method {
    Id,
    Book,
    Dash,
    Fallback,
}

impl Method {
    fn label(self, lang: Lang) -> &'static str {
        match self {
            Method::Id => "ID",
            Method::Book => "\u{300a}\u{300b}",
            Method::Dash => t(lang, "破折号", "Dash"),
            Method::Fallback => t(lang, "兜底", "Fallback"),
        }
    }
}

fn method_of(name: &str, parsed: &ParsedName) -> Method {
    if parsed.platform_id().is_some() {
        return Method::Id;
    }
    if let (Some(a), Some(b)) = (name.find('\u{300a}'), name.find('\u{300b}')) {
        let inner = &name[a + '\u{300a}'.len_utf8()..b];
        if b > a && !inner.trim().is_empty() {
            return Method::Book;
        }
    }
    if name.contains('\u{2014}') || name.contains('\u{ff0d}') || name.contains(" - ") {
        return Method::Dash;
    }
    Method::Fallback
}

/// One movie or show: the unit TMDB matching works on.
struct Work {
    /// Directory-name parse (title / year / TMDB id live here).
    parsed: ParsedName,
    method: Method,
    /// Structure says TV (any season/episode evidence in its files).
    is_tv: bool,
    /// The title cannot be searched (empty, purely numeric or one
    /// character) and there is no platform id to look up instead.
    /// Such works are never searched: searching "01" would find
    /// some unrelated movie and report it as a confident match.
    unrecognized: bool,
    searching: bool,
    failed: bool,
    /// Why the last match failed, in the UI language — the
    /// row's second line shows it next to the red "failed"
    /// status, so a failure is diagnosable (unknown id vs
    /// API error vs no search hits) instead of a bare word.
    fail_reason: Option<String>,
    /// The last search found several candidates but no
    /// confident winner: nothing is applied (no chosen pick,
    /// no detail, no rename preview) until the user settles
    /// it in the candidate picker (the row's "more" button).
    /// Rows render this state amber so it cannot be missed.
    needs_confirm: bool,
    /// Cached candidates from the last search (picker material).
    candidates: Vec<Candidate>,
    chosen: Option<usize>,
    /// Detail record of the chosen candidate (votes + en-US title).
    detail: Option<Candidate>,
    /// Which candidate id `episodes` belongs to.
    episodes_for: Option<u64>,
    episodes: HashMap<u32, Vec<Episode>>,
}

impl Work {
    fn new(parsed: ParsedName, method: Method, is_tv: bool) -> Self {
        let unrecognized =
            parsed.platform_id().is_none() && videotag_core::is_unsearchable_title(&parsed.title);
        Self {
            parsed,
            method,
            is_tv,
            unrecognized,
            searching: false,
            failed: false,
            fail_reason: None,
            needs_confirm: false,
            candidates: Vec::new(),
            chosen: None,
            detail: None,
            episodes_for: None,
            episodes: HashMap::new(),
        }
    }

    /// The candidate previews are built from: the enriched detail
    /// record when available, else the chosen search result.
    fn matched(&self) -> Option<&Candidate> {
        self.detail
            .as_ref()
            .or_else(|| self.chosen.and_then(|i| self.candidates.get(i)))
    }
}

struct Row {
    path: PathBuf,
    root: PathBuf,
    work: usize,
    name: String,
    parsed: ParsedName,
    /// Same-stem subtitle files that will follow this video's rename.
    subtitles: Vec<PathBuf>,
    /// Same-stem companion files found next to the video at scan
    /// time (`.nfo`, `-poster.jpg`, `-fanart.jpg`): they follow
    /// the rename like subtitles do.
    companions: Vec<PathBuf>,
    /// Human-readable companion plan for this row, computed at
    /// preview time (generate NFO / download poster / follow
    /// rename …) and shown on the row's second line.
    companion_note: String,
    /// Under the small-file limit: treated as an extra.
    small: bool,
    /// Tag values probed from the file's own streams; when
    /// present they take precedence over the tags parsed from
    /// the original file name.
    media_tags: Option<Vec<String>>,
    checked: bool,
    preview: Option<String>,
    conflict: bool,
    /// Which conflict, when `conflict` is set — drives the
    /// status-column reason and the hover explanation.
    conflict_kind: Option<ConflictKind>,
    /// The episode number is absent from TMDB's season listing.
    ep_missing: bool,
    /// Execution has landed this file at its preview target.
    /// Done rows keep no preview and are never re-executed.
    done: bool,
    /// Why this row's execution failed (or only partially
    /// succeeded); shown red in the status column.
    exec_error: Option<String>,
}

fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().starts_with('.'))
        .unwrap_or(false)
}

/// Directories that never hold renameable content: Blu-ray trees,
/// NAS system folders (Synology's @eaDir holds transcoded copies
/// of the real videos — pure duplicates), recycle/trash and OS
/// metadata folders, and trailer/sample extras folders, which are
/// not episodes of the work. Season directories such as
/// Specials are NOT junk and stay.
fn is_junk_dir(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    matches!(
        n.as_str(),
        "bdmv"
            | "@eadir"
            | ".@__thumb"
            | "#recycle"
            | "$recycle.bin"
            | "system volume information"
            | ".trashes"
            | ".spotlight-v100"
            | ".fseventsd"
            | ".appledouble"
            | ".appledb"
            | "sample"
            | "samples"
            | "trailer"
            | "trailers"
            | "extras"
            | "featurettes"
            | "预告片"
            | "花絮"
    )
}

/// Promotional sample clips: the file name carries "sample" as a
/// whole token (`Show.S01E01.sample.mkv`, `movie-sample.mkv`) —
/// never the episode itself.
fn is_sample_file(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    stem.split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok == "sample")
}

/// Recursively collect video and subtitle files under a work
/// directory. Hidden entries and BDMV (Blu-ray) trees are skipped.
fn collect_work_files(
    dir: &Path,
    videos: &mut Vec<PathBuf>,
    subs: &mut Vec<PathBuf>,
    comps: &mut Vec<PathBuf>,
) {
    collect_work_files_inner(dir, videos, subs, comps, 0);
}

/// Recursive walk behind `collect_work_files`, hardened for the
/// huge, messy trees a media library can be: directory symlinks
/// and junctions are never descended into (a junction cycle on
/// Windows used to recurse until the stack overflowed — the
/// "hangs, then crashes" bug), and depth is capped as a second
/// line of defence.
fn collect_work_files_inner(
    dir: &Path,
    videos: &mut Vec<PathBuf>,
    subs: &mut Vec<PathBuf>,
    comps: &mut Vec<PathBuf>,
    depth: usize,
) {
    const MAX_DEPTH: usize = 40;
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(PathBuf, bool)> = rd
        .flatten()
        .map(|e| {
            // `file_type` does not follow symlinks: a symlinked
            // directory reports as a symlink, not a directory.
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            (e.path(), is_dir)
        })
        .collect();
    entries.sort();
    for (path, is_dir) in entries {
        if is_hidden(&path) {
            continue;
        }
        if is_dir {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if is_junk_dir(&name) {
                continue;
            }
            if depth < MAX_DEPTH {
                collect_work_files_inner(&path, videos, subs, comps, depth + 1);
            }
        } else {
            match ext_of(&path).as_str() {
                e if VIDEO_EXTS.contains(&e) => {
                    if !is_sample_file(&path) {
                        videos.push(path);
                    }
                }
                e if SUB_EXTS.contains(&e) => subs.push(path),
                e if COMPANION_EXTS.contains(&e) => comps.push(path),
                _ => {}
            }
        }
    }
}

/// Subtitles belonging to one video: same directory, file stem equal
/// to the video's stem or the stem plus a language suffix
/// (`ep01.chs.srt` belongs to `ep01.mkv`).
fn subtitles_for(video: &Path, subs: &[PathBuf]) -> Vec<PathBuf> {
    let stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem.is_empty() {
        return Vec::new();
    }
    let dir = video.parent();
    subs.iter()
        .filter(|s| {
            if s.parent() != dir {
                return false;
            }
            let s_stem = s
                .file_stem()
                .map(|x| x.to_string_lossy().into_owned())
                .unwrap_or_default();
            s_stem == stem
                || s_stem
                    .strip_prefix(&stem)
                    .map(|rest| rest.starts_with('.'))
                    .unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// Which kind of companion a file is, from its name alone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CompanionKind {
    Nfo,
    Poster,
    Fanart,
    Logo,
}

fn companion_kind(path: &Path) -> Option<CompanionKind> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.ends_with(".nfo") {
        Some(CompanionKind::Nfo)
    } else if name.contains("-poster.") {
        Some(CompanionKind::Poster)
    } else if name.contains("-fanart.") {
        Some(CompanionKind::Fanart)
    } else if name.contains("-logo.") {
        Some(CompanionKind::Logo)
    } else {
        None
    }
}

/// Companion files belonging to one video: same directory, and
/// the file name is exactly the video's stem plus `.nfo`,
/// `-poster.<img>` or `-fanart.<img>` — compared
/// case-insensitively at scan time (the on-disk paths keep their
/// real case; targets are rebuilt from the NEW stem exactly).
fn companions_for(video: &Path, comps: &[PathBuf]) -> Vec<PathBuf> {
    let stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if stem.is_empty() {
        return Vec::new();
    }
    let dir = video.parent();
    comps
        .iter()
        .filter(|c| {
            if c.parent() != dir {
                return false;
            }
            let name = c
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            name == format!("{stem}.nfo")
                || name == format!("{stem}-poster.jpg")
                || name == format!("{stem}-poster.jpeg")
                || name == format!("{stem}-poster.png")
                || name == format!("{stem}-fanart.jpg")
                || name == format!("{stem}-fanart.jpeg")
                || name == format!("{stem}-fanart.png")
                || name == format!("{stem}-logo.png")
                || name == format!("{stem}-logo.jpg")
                || name == format!("{stem}-logo.jpeg")
        })
        .cloned()
        .collect()
}

/// Whether a row already has a companion of `kind`.
fn has_companion(row: &Row, kind: CompanionKind) -> bool {
    row.companions
        .iter()
        .any(|c| companion_kind(c) == Some(kind))
}

/// Roots that still own at least one row. When every row of a
/// root is removed, the root itself must be forgotten too — a
/// registered-but-empty root makes re-adding that directory hit
/// the duplicate check with nothing in the list.
fn roots_in_use(roots: &[PathBuf], rows: &[Row]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|root| rows.iter().any(|r| &r.root == *root))
        .cloned()
        .collect()
}

fn make_row(path: PathBuf, root: &Path, work: usize, subs: &[PathBuf], comps: &[PathBuf]) -> Row {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Parse from the path relative to the root so the work and
    // season directory names are the ancestors the parser expects.
    let rel = path.strip_prefix(root).unwrap_or(&path);
    let parsed = videotag_core::parse_file_path(&rel.to_string_lossy());
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let small = size > 0 && size < SMALL_LIMIT;
    let subtitles = subtitles_for(&path, subs);
    let companions = companions_for(&path, comps);
    Row {
        // Every row starts checked: a freshly opened directory
        // is fully selected. Small files
        // and extras keep their 附属 marking in the list; they are
        // just no longer excluded from the default selection.
        checked: true,
        path,
        root: root.to_path_buf(),
        work,
        name,
        parsed,
        subtitles,
        companions,
        companion_note: String::new(),
        small,
        media_tags: None,
        preview: None,
        conflict: false,
        conflict_kind: None,
        ep_missing: false,
        done: false,
        exec_error: None,
    }
}

/// Give a row its work's identity: the season falls back to the
/// work directory's own season, then to 1, and the row title
/// becomes the work's title.
fn adopt_work_identity(row: &mut Row, work: &ParsedName) {
    row.parsed.season = row.parsed.season.or(work.season).or(Some(1));
    if !work.title.is_empty() {
        row.parsed.title = work.title.clone();
    }
}

/// Stamp one row as episode `episode` of its work.
fn stamp_numbered_episode(row: &mut Row, episode: u32, work: &ParsedName) {
    row.parsed.episode = Some(episode);
    adopt_work_identity(row, work);
}

/// Numbered-episode grouping inside one work: rows that share a
/// parent directory and have purely numeric file names (two or
/// more of them, per [`videotag_core::detect_numbered_episodes`])
/// are consecutive episodes of the work's show, not separate
/// movies named "01", "02", ... Each gets stamped via
/// [`stamp_numbered_episode`]. Non-numeric rows in the same
/// directory keep their own handling. Returns true when a group
/// was found (the caller then treats the work as TV).
fn apply_numbered_groups(rows: &mut [Row], work: &ParsedName) -> bool {
    let mut by_dir: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        if let Some(parent) = row.path.parent() {
            by_dir.entry(parent.to_path_buf()).or_default().push(i);
        }
    }
    let mut grouped = false;
    for idxs in by_dir.values() {
        let names: Vec<&str> = idxs.iter().map(|&i| rows[i].name.as_str()).collect();
        let episodes = videotag_core::detect_numbered_episodes(&names);
        for (k, ep) in episodes.iter().enumerate() {
            let Some(n) = ep else { continue };
            let row = &mut rows[idxs[k]];
            if row.parsed.episode.is_some() && row.parsed.episode != Some(*n) {
                continue; // a richer pattern already claimed this file
            }
            // The core path parse may already have set this same
            // episode number; stamping again is harmless and still
            // supplies the season and work title.
            stamp_numbered_episode(row, *n, work);
            grouped = true;
        }
    }
    grouped
}

/// Scan one library root: each first-level subdirectory is a work,
/// each loose video file in the root is a work of its own. Loose
/// files whose names are purely numeric (two or more) are one
/// show instead: the root itself is the show's folder then, and
/// its name provides the title.
fn scan_root(root: &Path) -> (Vec<Work>, Vec<Row>) {
    let mut works: Vec<Work> = Vec::new();
    let mut rows: Vec<Row> = Vec::new();
    let Ok(rd) = std::fs::read_dir(root) else {
        return (works, rows);
    };
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    entries.sort();
    // Root-level subtitles, for loose video files.
    let root_subs: Vec<PathBuf> = entries
        .iter()
        .filter(|p| !p.is_dir() && SUB_EXTS.contains(&ext_of(p).as_str()))
        .cloned()
        .collect();
    // Root-level companion files, for loose video files.
    let root_comps: Vec<PathBuf> = entries
        .iter()
        .filter(|p| !p.is_dir() && COMPANION_EXTS.contains(&ext_of(p).as_str()))
        .cloned()
        .collect();
    // Numbered-episode detection over the loose video files, in
    // entry order (the loop below consumes it with the same filter,
    // hidden entries excluded on both sides so indices line up).
    // When the user adds a show's folder directly, these files are
    // its episodes and the root's own name is the show's name.
    let loose_names: Vec<String> = entries
        .iter()
        .filter(|p| {
            !p.is_dir()
                && !is_hidden(p)
                && !is_sample_file(p)
                && VIDEO_EXTS.contains(&ext_of(p).as_str())
        })
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        })
        .collect();
    let loose_refs: Vec<&str> = loose_names.iter().map(|n| n.as_str()).collect();
    let loose_eps = videotag_core::detect_numbered_episodes(&loose_refs);
    let loose_has_group = loose_eps.iter().any(|e| e.is_some());
    // File-name parses of the same loose files, same order. Files
    // that carry an episode number but no usable title of their
    // own ("E01.mkv", "第1集.mkv") are episode candidates: two or
    // more of them in one root are episodes of the show the root
    // folder is, just like the numbered files.
    let loose_parses: Vec<ParsedName> = loose_names
        .iter()
        .map(|n| videotag_core::parse_file_name(n))
        .collect();
    let is_ep_candidate = |p: &ParsedName| {
        p.episode.is_some()
            && p.platform_id().is_none()
            && videotag_core::is_unsearchable_title(&p.title)
    };
    let loose_ep_group = loose_parses.iter().filter(|p| is_ep_candidate(p)).count() >= 2;
    let mut loose_i = 0usize;
    // The shared work for a root-level episode group (numbered
    // and/or episode-named files), created lazily at its first
    // member file.
    let mut loose_group_work: Option<usize> = None;
    // The shared work for files found under season directories at
    // the top level (`红楼梦/Season 1/01.mkv` with 红楼梦 itself
    // added as the root): a season directory is not a work, its
    // files are episodes of the show the root folder is. Created
    // lazily at the first season directory that holds videos.
    let mut root_season_work: Option<usize> = None;
    for entry in &entries {
        if is_hidden(entry) {
            continue;
        }
        if entry.is_dir() {
            let dir_name = entry
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if is_junk_dir(&dir_name) {
                continue;
            }
            if let Some(season_no) = videotag_core::parse_season_directory_name(&dir_name) {
                // A season directory at the top level is not a
                // work of its own: the user added the show's
                // folder itself, so its files merge into the root
                // work (identity from the root folder's name, the
                // same rule as root-level episode groups), each
                // carrying this directory's season number. Several
                // season directories all merge into that one work.
                let (mut videos, mut subs, mut comps) = (Vec::new(), Vec::new(), Vec::new());
                collect_work_files(entry, &mut videos, &mut subs, &mut comps);
                if videos.is_empty() {
                    continue;
                }
                videos.sort();
                let idx = match root_season_work {
                    Some(idx) => idx,
                    None => {
                        let root_name = root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let parsed = videotag_core::parse_directory_name(&root_name);
                        let method = method_of(&root_name, &parsed);
                        let idx = works.len();
                        works.push(Work::new(parsed, method, true));
                        root_season_work = Some(idx);
                        idx
                    }
                };
                let work_parsed = works[idx].parsed.clone();
                let mut season_rows: Vec<Row> = videos
                    .into_iter()
                    .map(|video| make_row(video, root, idx, &subs, &comps))
                    .collect();
                // Stamp the directory's season before grouping,
                // so numbered-episode stamping and identity
                // adoption keep it instead of defaulting to 1.
                // Rows without episode evidence keep their own
                // parse (a stray movie file in a season folder
                // stays a movie row).
                for row in &mut season_rows {
                    if row.parsed.season.is_none()
                        && (row.parsed.episode.is_some()
                            || videotag_core::numeric_episode(&row.name).is_some())
                    {
                        row.parsed.season = Some(season_no);
                    }
                }
                apply_numbered_groups(&mut season_rows, &work_parsed);
                for row in &mut season_rows {
                    if row.parsed.episode.is_none() {
                        // The ≥2 grouping rule may not fire for a
                        // season that holds a single numeric file,
                        // but inside a season directory a numeric
                        // name is unambiguous: that season's
                        // episode n.
                        if let Some(n) = videotag_core::numeric_episode(&row.name) {
                            stamp_numbered_episode(row, n, &work_parsed);
                        }
                    }
                    if row.parsed.episode.is_some() {
                        adopt_work_identity(row, &work_parsed);
                    }
                }
                rows.extend(season_rows);
                continue;
            }
            let (mut videos, mut subs, mut comps) = (Vec::new(), Vec::new(), Vec::new());
            collect_work_files(entry, &mut videos, &mut subs, &mut comps);
            if videos.is_empty() {
                continue;
            }
            videos.sort();
            let parsed = videotag_core::parse_directory_name(&dir_name);
            let method = method_of(&dir_name, &parsed);
            let idx = works.len();
            let mut is_tv = parsed.season.is_some();
            let mut work_rows: Vec<Row> = Vec::new();
            for video in videos {
                let row = make_row(video, root, idx, &subs, &comps);
                is_tv |= row.parsed.season.is_some() || row.parsed.episode.is_some();
                work_rows.push(row);
            }
            // 01.mkv, 02.mkv, ... inside this folder are episodes
            // of the show, not movies named "01", "02", ...
            if apply_numbered_groups(&mut work_rows, &parsed) {
                is_tv = true;
            }
            rows.extend(work_rows);
            works.push(Work::new(parsed, method, is_tv));
        } else if VIDEO_EXTS.contains(&ext_of(entry).as_str()) && !is_sample_file(entry) {
            // The is_sample_file term must mirror the loose_names
            // filter above, so loose_i stays aligned.
            let file_parsed = loose_parses[loose_i].clone();
            let numeric_ep = loose_eps[loose_i];
            let ep_candidate = loose_ep_group && is_ep_candidate(&file_parsed);
            loose_i += 1;
            if (loose_has_group && numeric_ep.is_some()) || ep_candidate {
                // One episode of the show the root folder is.
                let idx = match loose_group_work {
                    Some(idx) => idx,
                    None => {
                        let root_name = root
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let parsed = videotag_core::parse_directory_name(&root_name);
                        let method = method_of(&root_name, &parsed);
                        let idx = works.len();
                        works.push(Work::new(parsed, method, true));
                        loose_group_work = Some(idx);
                        idx
                    }
                };
                let mut row = make_row(entry.clone(), root, idx, &root_subs, &root_comps);
                let work_parsed = works[idx].parsed.clone();
                match numeric_ep {
                    Some(n) => stamp_numbered_episode(&mut row, n, &work_parsed),
                    None => adopt_work_identity(&mut row, &work_parsed),
                }
                rows.push(row);
                continue;
            }
            // A work of its own. When its own name says nothing
            // (just "E01.mkv") and the root folder names a specific
            // work — a platform id in the name, or a title set off
            // by 《》 or a dash — the file inherits the root's
            // identity instead of staying unrecognized.
            let file_name = entry
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut parsed = file_parsed;
            let mut method = method_of(&file_name, &parsed);
            if parsed.platform_id().is_none() && videotag_core::is_unsearchable_title(&parsed.title)
            {
                let root_name = root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let dir = videotag_core::parse_directory_name(&root_name);
                let root_method = method_of(&root_name, &dir);
                if dir.platform_id().is_some() || matches!(root_method, Method::Book | Method::Dash)
                {
                    if parsed.year.is_none() {
                        parsed.year = dir.year;
                    }
                    if parsed.season.is_none() {
                        parsed.season = dir.season;
                    }
                    parsed.tmdb_id = dir.tmdb_id;
                    parsed.tvdb_id = dir.tvdb_id;
                    parsed.bgm_id = dir.bgm_id;
                    if !videotag_core::is_unsearchable_title(&dir.title) {
                        parsed.title = dir.title;
                    }
                    method = root_method;
                }
            }
            // Platform ids always inherit: a root folder tagged
            // [TMDB-…] / [TVDB-…] / [BGM-…] IS that work, even
            // when the file's own name parses cleanly — matching
            // must go by the id, not by a title search.
            {
                let root_name = root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let root_parsed = videotag_core::parse_directory_name(&root_name);
                if parsed.tmdb_id.is_none() {
                    parsed.tmdb_id = root_parsed.tmdb_id;
                }
                if parsed.tvdb_id.is_none() {
                    parsed.tvdb_id = root_parsed.tvdb_id;
                }
                if parsed.bgm_id.is_none() {
                    parsed.bgm_id = root_parsed.bgm_id;
                }
            }
            let idx = works.len();
            let is_tv = parsed.season.is_some() || parsed.episode.is_some();
            let mut row = make_row(entry.clone(), root, idx, &root_subs, &root_comps);
            // The row was parsed from its root-relative path, which
            // cannot see the root folder's name: adopt the season
            // the work parse found (default 1) for episode files,
            // so their previews take the TV layout.
            if row.parsed.episode.is_some() && row.parsed.season.is_none() && is_tv {
                row.parsed.season = parsed.season.or(Some(1));
            }
            rows.push(row);
            works.push(Work::new(parsed, method, is_tv));
        }
    }
    (works, rows)
}

// ---------------------------------------------------------------------------
// Online matching (background thread, MusicTag pattern)
// ---------------------------------------------------------------------------

/// Everything the background matcher needs from the settings:
/// the configured platform credentials (TVDB is `None` until a
/// key is set — its toolbar button stays greyed meanwhile) and
/// the payload language.
#[derive(Clone)]
struct SourceConfig {
    tmdb_key: String,
    tvdb: Option<TvdbCredentials>,
    lang: TmdbLanguage,
}

impl SourceConfig {
    fn from_settings(settings: &Settings, lang: Lang) -> Self {
        let tvdb_key = settings.tvdb_api_key.trim();
        Self {
            tmdb_key: settings.api_key.trim().to_string(),
            tvdb: if tvdb_key.is_empty() {
                None
            } else {
                Some(TvdbCredentials {
                    api_key: tvdb_key.to_string(),
                    pin: settings.tvdb_pin.trim().to_string(),
                })
            },
            lang: tmdb_language(lang),
        }
    }

    /// Whether `platform` can be queried at all right now:
    /// Bangumi is keyless, the other two need their key.
    fn platform_ready(&self, platform: IdPlatform) -> bool {
        match platform {
            IdPlatform::Tmdb => !self.tmdb_key.is_empty(),
            IdPlatform::Tvdb => self.tvdb.is_some(),
            IdPlatform::Bangumi => true,
        }
    }
}

/// Short display name of a catalogue, for picker tags and
/// status lines.
/// The `<uniqueid type="…">` key for a provider, as media
/// centers spell it.
fn provider_key(platform: IdPlatform) -> &'static str {
    match platform {
        IdPlatform::Tmdb => "tmdb",
        IdPlatform::Tvdb => "tvdb",
        IdPlatform::Bangumi => "bangumi",
    }
}

fn platform_label(platform: IdPlatform) -> &'static str {
    match platform {
        IdPlatform::Tmdb => "TMDB",
        IdPlatform::Tvdb => "TVDB",
        IdPlatform::Bangumi => "Bangumi",
    }
}

struct WorkJob {
    work: usize,
    title: String,
    year: Option<i32>,
    /// The work's id on the platform this run matches with
    /// (pinned by the directory name's tag or by the manual-ID
    /// dialog): look it up directly instead of searching.
    pinned_id: Option<u64>,
    is_tv: bool,
    seasons: Vec<u32>,
}

enum MatchEvent {
    WorkSearching {
        work: usize,
    },
    WorkProgress {
        work: usize,
        phase: PhaseMsg,
    },
    /// The candidate is picked and its detail fetched. Sent
    /// for progress only: the UI does not apply it (the list
    /// stays untouched behind the progress modal); the complete
    /// result arrives with `WorkDone`. The payload is carried
    /// for the matcher's own reporting symmetry and is
    /// deliberately unread on the UI side.
    #[allow(dead_code)]
    WorkFound {
        work: usize,
        candidates: Vec<Candidate>,
        chosen: usize,
        detail: Option<Candidate>,
    },
    /// One chunk of episode lists for a work, as it arrived
    /// (a season from TMDB, a page from TVDB, the whole list
    /// from Bangumi). Progress only, like `WorkFound`: the UI
    /// drops these; `WorkDone` carries the assembled set.
    #[allow(dead_code)]
    WorkEpisodes {
        work: usize,
        episodes: Vec<(u32, Vec<Episode>)>,
    },
    WorkDone {
        work: usize,
        candidates: Vec<Candidate>,
        chosen: usize,
        detail: Option<Candidate>,
        episodes: Vec<(u32, Vec<Episode>)>,
        uncertain: bool,
    },
    WorkFailed {
        work: usize,
        reason: String,
    },
    Finished {
        matched: usize,
        failed: usize,
    },
}

/// Progress phases of one work's match, reported by the matcher
/// so the status line can show what is happening inside a
/// (possibly long) single-work match — a batch of one big show
/// otherwise sits at "0/1" for its whole duration.
enum PhaseMsg {
    /// Title search started.
    Searching,
    /// A candidate was picked; its detail record and episode
    /// lists are being fetched. Carries the display title.
    Found(String),
    /// Episode lists: seasons fetched so far / total wanted.
    /// TMDB reports per season; TVDB and Bangumi fetch in one
    /// call and report 0/1 then 1/1 around it.
    Episodes(usize, usize),
}

/// One work's finished match, stashed while the batch runs.
/// The list is not touched during matching at all (the modal
/// design): results collect in `pending_results` and are
/// written into the works only after the batch finishes, by
/// the apply pass (`ApplyState`).
enum PendingResult {
    Done {
        work: usize,
        candidates: Vec<Candidate>,
        chosen: usize,
        detail: Option<Candidate>,
        episodes: Vec<(u32, Vec<Episode>)>,
        uncertain: bool,
    },
    Failed {
        work: usize,
        reason: String,
    },
}

/// The post-match apply pass: writes the stashed results into
/// the list work by work, row by row, sliced across frames
/// under a small time budget, so even a huge library fills in
/// without one long frame. `final_status` (the batch summary)
/// is shown when the pass completes.
struct ApplyState {
    queue: VecDeque<PendingResult>,
    current: Option<ApplyWork>,
    final_status: String,
    works_total: usize,
    works_done: usize,
}

/// One work mid-application: its result is already written
/// into the `Work`; its rows' previews are rebuilt in slices,
/// then the conflict recount/reflag passes run in slices too
/// (the same three passes `refresh_work_previews` runs whole).
struct ApplyWork {
    work: usize,
    row_ids: Vec<usize>,
    affected: HashSet<PathBuf>,
    recount: HashMap<String, usize>,
    phase: ApplyPhase,
    /// Rebuild: index into `row_ids`. Recount/Reflag: index
    /// into the app's row list.
    cursor: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyPhase {
    Rebuild,
    Recount,
    Reflag,
}

/// Result of fetching one picked candidate's detail + episodes
/// after the user changes a selection in the picker.
struct EnrichDone {
    work: usize,
    cand_id: u64,
    detail: Option<Candidate>,
    episodes: Vec<(u32, Vec<Episode>)>,
}

fn throttle() {
    std::thread::sleep(Duration::from_millis(100));
}

fn fetch_episodes(
    key: &str,
    cand: &Candidate,
    seasons: &[u32],
    lang: TmdbLanguage,
    report: &dyn Fn(PhaseMsg),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Vec<(u32, Vec<Episode>)> {
    let mut out = Vec::new();
    if cand.media_type != MediaType::Tv {
        return out;
    }
    for (i, season) in seasons.iter().enumerate() {
        if let Ok(eps) = videotag_sources::get_episodes(key, cand.id, *season, lang) {
            sink(vec![(*season, eps.clone())]);
            out.push((*season, eps));
        }
        throttle();
        report(PhaseMsg::Episodes(i + 1, seasons.len()));
    }
    out
}

/// Episode lists for a matched candidate, from its own platform:
/// TMDB is fetched per season; TVDB returns the whole listing in
/// one go and keeps the wanted seasons; Bangumi's list belongs
/// to a single season of the show — the work's only season when
/// it has exactly one, else season 1 (a Bangumi subject usually
/// IS one season).
fn fetch_episodes_for(
    cfg: &SourceConfig,
    cand: &Candidate,
    seasons: &[u32],
    report: &dyn Fn(PhaseMsg),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Vec<(u32, Vec<Episode>)> {
    match cand.source {
        IdPlatform::Tmdb => fetch_episodes(&cfg.tmdb_key, cand, seasons, cfg.lang, report, sink),
        IdPlatform::Tvdb => {
            let Some(creds) = &cfg.tvdb else {
                return Vec::new();
            };
            if cand.media_type != MediaType::Tv {
                return Vec::new();
            }
            report(PhaseMsg::Episodes(0, 1));
            let all = videotag_sources::tvdb::get_episodes_streaming(
                creds,
                cand.id,
                cfg.lang,
                &mut |chunk| sink(chunk),
            )
            .unwrap_or_default();
            throttle();
            report(PhaseMsg::Episodes(1, 1));
            all.into_iter()
                .filter(|(season, _)| seasons.contains(season))
                .collect()
        }
        IdPlatform::Bangumi => {
            report(PhaseMsg::Episodes(0, 1));
            let eps = videotag_sources::bangumi::get_episodes(cand.id).unwrap_or_default();
            throttle();
            report(PhaseMsg::Episodes(1, 1));
            if eps.is_empty() {
                return Vec::new();
            }
            let target = if seasons.len() == 1 { seasons[0] } else { 1 };
            if seasons.is_empty() || seasons.contains(&target) {
                sink(vec![(target, eps.clone())]);
                vec![(target, eps)]
            } else {
                Vec::new()
            }
        }
    }
}

/// The detail record for one candidate id on its own platform
/// (best effort — `None` when the fetch fails).
fn fetch_detail(cfg: &SourceConfig, cand: &Candidate) -> Option<Candidate> {
    match cand.source {
        IdPlatform::Tmdb => match cand.media_type {
            MediaType::Tv => videotag_sources::get_tv(&cfg.tmdb_key, cand.id, cfg.lang)
                .ok()
                .flatten(),
            MediaType::Movie => videotag_sources::get_movie(&cfg.tmdb_key, cand.id, cfg.lang)
                .ok()
                .flatten(),
        },
        IdPlatform::Tvdb => {
            let creds = cfg.tvdb.as_ref()?;
            match cand.media_type {
                MediaType::Tv => videotag_sources::tvdb::get_tv(creds, cand.id, cfg.lang)
                    .ok()
                    .flatten(),
                MediaType::Movie => videotag_sources::tvdb::get_movie(creds, cand.id, cfg.lang)
                    .ok()
                    .flatten(),
            }
        }
        IdPlatform::Bangumi => videotag_sources::bangumi::get_subject(cand.id, cfg.lang)
            .ok()
            .flatten(),
    }
}

/// Direct id lookup on ONE platform: the structure's type first,
/// the other type on a miss (an id alone does not say whether
/// its work is a series or a movie). Bangumi subjects are looked
/// up as-is.
fn lookup_id(
    cfg: &SourceConfig,
    platform: IdPlatform,
    id: u64,
    is_tv: bool,
) -> Result<Option<Candidate>, String> {
    match platform {
        IdPlatform::Bangumi => {
            let found =
                videotag_sources::bangumi::get_subject(id, cfg.lang).map_err(|e| e.to_string());
            throttle();
            found
        }
        IdPlatform::Tmdb | IdPlatform::Tvdb => {
            let get = |mt: MediaType| -> Result<Option<Candidate>, String> {
                let found = match (platform, mt) {
                    (IdPlatform::Tmdb, MediaType::Tv) => {
                        videotag_sources::get_tv(&cfg.tmdb_key, id, cfg.lang)
                    }
                    (IdPlatform::Tmdb, MediaType::Movie) => {
                        videotag_sources::get_movie(&cfg.tmdb_key, id, cfg.lang)
                    }
                    (IdPlatform::Tvdb, MediaType::Tv) => match &cfg.tvdb {
                        Some(c) => videotag_sources::tvdb::get_tv(c, id, cfg.lang),
                        None => Ok(None),
                    },
                    (IdPlatform::Tvdb, MediaType::Movie) => match &cfg.tvdb {
                        Some(c) => videotag_sources::tvdb::get_movie(c, id, cfg.lang),
                        None => Ok(None),
                    },
                    (IdPlatform::Bangumi, _) => unreachable!(),
                };
                throttle();
                found.map_err(|e| e.to_string())
            };
            let (first, second) = if is_tv {
                (MediaType::Tv, MediaType::Movie)
            } else {
                (MediaType::Movie, MediaType::Tv)
            };
            match get(first)? {
                Some(c) => Ok(Some(c)),
                None => get(second),
            }
        }
    }
}

type MatchOutcome = (
    Vec<Candidate>,
    usize,
    Option<Candidate>,
    Vec<(u32, Vec<Episode>)>,
    // Several candidates and no confident winner: the UI
    // flags the work as to-confirm instead of applying.
    bool,
);

/// Title search on TMDB only. Starts narrow (the structure's
/// type, the parsed year, page 1) and widens while no
/// confident winner is in hand: drop the year filter, then
/// take page 2 — a year typo or a crowded name space must not
/// hide the real work (the 《战狼》 case). The other type is
/// the last resort, as before. Candidates merge deduplicated
/// by (id, media type); the confidence judgement runs over
/// the merged set in `finish_search`.
fn tmdb_search_match(
    cfg: &SourceConfig,
    job: &WorkJob,
    report: &dyn Fn(PhaseMsg),
    found: &dyn Fn(&[Candidate], usize, &Option<Candidate>),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Option<MatchOutcome> {
    let key = &cfg.tmdb_key;
    let lang = cfg.lang;
    let search_paged = |tv: bool, year: Option<i32>, page: u32| -> Vec<Candidate> {
        let r = if tv {
            videotag_sources::search_tv_paged(key, &job.title, year, page, lang)
        } else {
            videotag_sources::search_movie_paged(key, &job.title, year, page, lang)
        };
        throttle();
        r.unwrap_or_default()
    };
    let confident = |c: &[Candidate]| -> bool {
        videotag_sources::pick_best(c, &job.title, job.year)
            .map(|i| videotag_sources::pick_is_confident(c, i, &job.title, job.year))
            .unwrap_or(false)
    };
    fn merge(into: &mut Vec<Candidate>, more: Vec<Candidate>) {
        for c in more {
            if !into
                .iter()
                .any(|x| x.id == c.id && x.media_type == c.media_type)
            {
                into.push(c);
            }
        }
    }
    let mut cands = search_paged(job.is_tv, job.year, 1);
    if !confident(&cands) && job.year.is_some() {
        let more = search_paged(job.is_tv, None, 1);
        merge(&mut cands, more);
    }
    if !confident(&cands) {
        let more = search_paged(job.is_tv, None, 2);
        merge(&mut cands, more);
    }
    if cands.is_empty() {
        cands = search_paged(!job.is_tv, job.year, 1);
        if cands.is_empty() {
            cands = search_paged(!job.is_tv, None, 1);
        }
    }
    finish_search(cfg, cands, job, report, found, sink)
}

/// Title search on TheTVDB only, same type-fallback shape.
fn tvdb_search_match(
    cfg: &SourceConfig,
    job: &WorkJob,
    report: &dyn Fn(PhaseMsg),
    found: &dyn Fn(&[Candidate], usize, &Option<Candidate>),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Option<MatchOutcome> {
    let creds = cfg.tvdb.as_ref()?;
    let primary = if job.is_tv {
        videotag_sources::tvdb::search_tv(creds, &job.title, job.year, cfg.lang)
    } else {
        videotag_sources::tvdb::search_movie(creds, &job.title, job.year, cfg.lang)
    };
    throttle();
    let mut cands = primary.unwrap_or_default();
    if cands.is_empty() {
        let other = if job.is_tv {
            videotag_sources::tvdb::search_movie(creds, &job.title, job.year, cfg.lang)
        } else {
            videotag_sources::tvdb::search_tv(creds, &job.title, job.year, cfg.lang)
        };
        throttle();
        cands = other.unwrap_or_default();
    }
    finish_search(cfg, cands, job, report, found, sink)
}

/// Title search on Bangumi only. Subjects are series-shaped, so
/// movies search here too — the user picked the platform, the
/// pick counts (the [2, 6] subject filter includes animated and
/// live-action films).
fn bangumi_search_match(
    cfg: &SourceConfig,
    job: &WorkJob,
    report: &dyn Fn(PhaseMsg),
    found: &dyn Fn(&[Candidate], usize, &Option<Candidate>),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Option<MatchOutcome> {
    let cands =
        videotag_sources::bangumi::search_subjects(&job.title, cfg.lang).unwrap_or_default();
    throttle();
    finish_search(cfg, cands, job, report, found, sink)
}

/// Shared tail of a title search on any platform: pick the best
/// candidate, enrich it with its detail record (the folder
/// format needs votes and the English/original title, which only
/// the detail carries on TMDB/TVDB), and fetch its episodes.
fn finish_search(
    cfg: &SourceConfig,
    cands: Vec<Candidate>,
    job: &WorkJob,
    report: &dyn Fn(PhaseMsg),
    found: &dyn Fn(&[Candidate], usize, &Option<Candidate>),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Option<MatchOutcome> {
    if cands.is_empty() {
        return None;
    }
    let chosen = videotag_sources::pick_best(&cands, &job.title, job.year)?;
    let uncertain = cands.len() > 1
        && !videotag_sources::pick_is_confident(&cands, chosen, &job.title, job.year);
    let pick = cands[chosen].clone();
    report(PhaseMsg::Found(pick.title.clone()));
    let detail = fetch_detail(cfg, &pick);
    throttle();
    // The pick is final from here: hand it to the UI now so the
    // work shows as matched while the episode lists stream in.
    found(&cands, chosen, &detail);
    let canonical = detail.clone().unwrap_or_else(|| pick.clone());
    let episodes = fetch_episodes_for(cfg, &canonical, &job.seasons, report, sink);
    Some((cands, chosen, detail, episodes, uncertain))
}

/// Match one work on ONE user-chosen platform (there is no
/// cross-platform fallback anywhere): by the work's id on that
/// platform when it carries one, else by title search there.
fn match_one(
    cfg: &SourceConfig,
    platform: IdPlatform,
    job: &WorkJob,
    lang: Lang,
    report: &dyn Fn(PhaseMsg),
    found: &dyn Fn(&[Candidate], usize, &Option<Candidate>),
    sink: &dyn Fn(Vec<(u32, Vec<Episode>)>),
) -> Result<MatchOutcome, String> {
    report(PhaseMsg::Searching);
    let label = platform_label(platform);
    if let Some(id) = job.pinned_id {
        let cand = match lookup_id(cfg, platform, id, job.is_tv) {
            Ok(Some(c)) => c,
            Ok(None) => {
                return Err(match lang {
                    Lang::Zh => format!("{label} 上查不到 ID {id}"),
                    Lang::En => format!("ID {id} not found on {label}"),
                });
            }
            Err(e) => {
                return Err(match lang {
                    Lang::Zh => format!("{label} 接口出错：{e}"),
                    Lang::En => format!("{label} error: {e}"),
                });
            }
        };
        report(PhaseMsg::Found(cand.title.clone()));
        found(&[cand.clone()], 0, &Some(cand.clone()));
        let episodes = fetch_episodes_for(cfg, &cand, &job.seasons, report, sink);
        // An id lookup is exact by construction: never uncertain.
        return Ok((vec![cand.clone()], 0, Some(cand), episodes, false));
    }
    if job.title.trim().is_empty() {
        return Err(t(lang, "没有可搜索的标题", "No searchable title").to_string());
    }
    let outcome = match platform {
        IdPlatform::Tmdb => tmdb_search_match(cfg, job, report, found, sink),
        IdPlatform::Tvdb => tvdb_search_match(cfg, job, report, found, sink),
        IdPlatform::Bangumi => bangumi_search_match(cfg, job, report, found, sink),
    };
    outcome.ok_or_else(|| match lang {
        Lang::Zh => format!("在 {label} 上按标题没搜到"),
        Lang::En => format!("No title match on {label}"),
    })
}

// ---------------------------------------------------------------------------
// Media probing (background, `ffmpeg -i`)
// ---------------------------------------------------------------------------

enum ProbeEvent {
    Done { path: PathBuf, tags: Vec<String> },
}

/// One library root finished its background scan (see
/// `maybe_start_scan`): the works and rows `scan_root` built for
/// it, ready to be merged by `apply_scanned_root`.
enum ScanEvent {
    Done {
        root: PathBuf,
        works: Vec<Work>,
        rows: Vec<Row>,
    },
}

/// The ffmpeg used for probing: the copy bundled in the app's
/// Resources first (packaged builds ship one), then plain
/// `ffmpeg` from PATH. When neither exists, spawns simply fail
/// and every row keeps its name-parsed tags.
fn ffmpeg_path() -> PathBuf {
    let name = if cfg!(target_os = "windows") {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            // .app layout: Contents/MacOS/<exe> with
            // Contents/Resources/ffmpeg next door.
            let bundled = dir.join("..").join("Resources").join(name);
            if bundled.is_file() {
                return bundled;
            }
            let sibling = dir.join("Resources").join(name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(name)
}

/// Probe one file: run `ffmpeg -i` and parse the stream facts
/// out of its stderr. Any failure yields no tags (the caller
/// falls back to the name-parsed ones).
fn probe_one(ffmpeg: &Path, file: &Path) -> Vec<String> {
    let mut cmd = std::process::Command::new(ffmpeg);
    cmd.arg("-i").arg(file);
    // Windows: probing runs once per file — no console window per probe.
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let Ok(out) = cmd.output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stderr);
    videotag_core::parse_ffmpeg_info(&text).tags()
}

// ---------------------------------------------------------------------------
// Execution (background thread; moves files to their previews)
// ---------------------------------------------------------------------------

/// The absolute target of one preview path: under the configured
/// output folder when one is set, else under the root the row
/// was scanned from (rename in place).
fn target_for_preview(root: &Path, preview: &str, settings: &Settings) -> PathBuf {
    match &settings.output_dir {
        Some(base) => base.join(preview),
        None => root.join(preview),
    }
}

/// The absolute path a row's video will occupy after execution.
fn row_target(row: &Row, settings: &Settings) -> Option<PathBuf> {
    row.preview
        .as_deref()
        .map(|p| target_for_preview(&row.root, p, settings))
}

/// Why a row's target conflicts. The two kinds paint the file
/// name the same red but need opposite remedies, so the status
/// column names the kind and a hover tooltip explains it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ConflictKind {
    /// Another row aims at the same target path.
    Duplicate,
    /// A file already sits at the target that is not the
    /// row's own source.
    TargetExists,
}

/// Conflict kinds for parallel (source, target) pairs: a target
/// conflicts when another row aims at the same path (compared
/// case-insensitively, like the filesystems this runs on), or
/// when a file already sits there that is not the row's own
/// source. Execution never overwrites anything. A duplicate
/// target outranks an existing file when both apply.
/// The batch form of the conflict rules (production code
/// judges rows incrementally via `kind_for`); kept for tests.
#[cfg(test)]
fn conflicting_kinds(
    sources: &[PathBuf],
    targets: &[PathBuf],
    exists_cache: &mut HashMap<PathBuf, bool>,
) -> Vec<Option<ConflictKind>> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for target in targets {
        *counts
            .entry(target.to_string_lossy().to_lowercase())
            .or_default() += 1;
    }
    sources
        .iter()
        .zip(targets.iter())
        .map(|(src, target)| {
            let key = target.to_string_lossy().to_lowercase();
            if counts.get(&key).copied().unwrap_or(0) > 1 {
                Some(ConflictKind::Duplicate)
            } else if target != src
                && *exists_cache
                    .entry(target.clone())
                    .or_insert_with(|| target.exists())
            {
                // Existence is cached across refreshes: statting
                // every target on every refresh (thousands of
                // NAS/SMB stats per frame during matching) froze
                // the UI. Only never-seen targets are statted.
                Some(ConflictKind::TargetExists)
            } else {
                None
            }
        })
        .collect()
}

/// The counts-map key for a target path (conflict counting is
/// case-insensitive, matching `conflicting_kinds`).
fn target_key(target: &Path) -> String {
    target.to_string_lossy().to_lowercase()
}

/// One row's conflict kind, judged against the app-wide target
/// counts and the existence cache (the incremental counterpart
/// of `conflicting_kinds`, which judges a whole batch at once).
fn kind_for(
    counts: &HashMap<String, usize>,
    exists_cache: &mut HashMap<PathBuf, bool>,
    src: &Path,
    target: &Path,
) -> Option<ConflictKind> {
    if counts.get(&target_key(target)).copied().unwrap_or(0) > 1 {
        Some(ConflictKind::Duplicate)
    } else if target != src
        && *exists_cache
            .entry(target.to_path_buf())
            .or_insert_with(|| target.exists())
    {
        Some(ConflictKind::TargetExists)
    } else {
        None
    }
}

/// Whether a row's episode is missing from the matched work's
/// episode listing for its season (the catalogue has no such
/// episode). Mirrors the rule `refresh_previews` always used.
fn episode_missing(row: &Row, work: &Work) -> bool {
    if row.done {
        return false;
    }
    let (Some(cand), Some(season), Some(episode)) =
        (work.matched(), row.parsed.season, row.parsed.episode)
    else {
        return false;
    };
    if cand.media_type != MediaType::Tv || work.episodes_for != Some(cand.id) {
        return false;
    }
    match work.episodes.get(&season) {
        Some(eps) => {
            let last = row.parsed.episode_end.unwrap_or(episode);
            !eps.iter().any(|e| e.number >= episode && e.number <= last)
        }
        None => false,
    }
}

/// Find an existing show-level file (`tvshow.nfo`, `poster.jpg`,
/// `fanart.jpg`) for a TV row's video: in the video's own folder
/// (season folder) or its parent (the show folder).
/// Case-insensitive on the file name.
fn find_show_level_file(video: &Path, file_name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(parent) = video.parent() {
        dirs.push(parent.to_path_buf());
        if let Some(grand) = parent.parent() {
            dirs.push(grand.to_path_buf());
        }
    }
    for dir in dirs {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                if name == file_name {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

fn find_tvshow_nfo(video: &Path) -> Option<PathBuf> {
    find_show_level_file(video, videotag_core::TVSHOW_NFO_NAME)
}

/// The TMDB episode overview for one row, from the work's
/// fetched episode listing.
fn episode_overview_of(work: &Work, season: u32, episode: u32) -> Option<String> {
    work.episodes
        .get(&season)
        .and_then(|eps| eps.iter().find(|e| e.number == episode))
        .map(|e| e.overview.clone())
        .filter(|s| !s.trim().is_empty())
}

/// The core NFO record for a matched candidate.
fn nfo_work_of(cand: &Candidate) -> videotag_core::NfoWork {
    videotag_core::NfoWork {
        title: cand.title.clone(),
        original_title: cand.original_title.clone(),
        year: cand.year,
        overview: cand.overview.clone(),
        genres: cand.genres.clone(),
        directors: cand.directors.clone(),
        cast: cand.cast.clone(),
        vote_average: cand.vote_average,
        vote_count: cand.vote_count,
        provider_id: cand.id,
        provider: provider_key(cand.source).to_string(),
    }
}

/// The companion plan shown on a row before execution: what
/// already exists and will follow the rename, and what will be
/// generated/downloaded for the matched work (setting on).
fn companion_note(row: &Row, work: &Work, settings: &Settings, lang: Lang) -> String {
    if row.done {
        return String::new();
    }
    let mut bits: Vec<String> = Vec::new();
    let is_tv_row = row.parsed.season.is_some() && row.parsed.episode.is_some();
    // For TV rows only the per-episode NFO follows; show-level
    // artwork is handled once per work (below), never per episode.
    let follow_count = if is_tv_row {
        row.companions
            .iter()
            .filter(|c| companion_kind(c) == Some(CompanionKind::Nfo))
            .count()
    } else {
        row.companions.len()
    };
    if follow_count > 0 {
        bits.push(format!(
            "{} \u{00d7}{} {}",
            t(lang, "\u{914d}\u{5957}", "Companions"),
            follow_count,
            t(lang, "\u{8ddf}\u{968f}\u{6539}\u{540d}", "follow")
        ));
    }
    if settings.companion_files {
        if let Some(cand) = work.matched() {
            if matches!(
                cand.source,
                IdPlatform::Tmdb | IdPlatform::Tvdb | IdPlatform::Bangumi
            ) {
                if !has_companion(row, CompanionKind::Nfo) {
                    bits.push(t(lang, "\u{751f}\u{6210} NFO", "Generate NFO").to_string());
                }
                if cand.media_type == MediaType::Tv {
                    // Show level, once per work, in the work root.
                    if find_tvshow_nfo(&row.path).is_none() {
                        bits.push(t(lang, "\u{751f}\u{6210} tvshow.nfo\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Generate tvshow.nfo (show level)").to_string());
                    }
                    if find_show_level_file(&row.path, videotag_core::SHOW_POSTER_NAME).is_none()
                        && videotag_sources::poster_url(&cand.poster_path).is_some()
                    {
                        bits.push(t(lang, "\u{4e0b}\u{8f7d}\u{5267}\u{96c6}\u{6d77}\u{62a5}\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Download show poster (show level)").to_string());
                    } else if find_show_level_file(&row.path, videotag_core::SHOW_POSTER_NAME)
                        .is_some()
                        && settings.overwrite_images
                        && videotag_sources::poster_url(&cand.poster_path).is_some()
                    {
                        bits.push(t(lang, "\u{8986}\u{76d6}\u{5267}\u{96c6}\u{6d77}\u{62a5}\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Overwrite show poster (show level)").to_string());
                    }
                    if find_show_level_file(&row.path, videotag_core::SHOW_FANART_NAME).is_none()
                        && videotag_sources::backdrop_url(&cand.backdrop_path).is_some()
                    {
                        bits.push(t(lang, "\u{4e0b}\u{8f7d}\u{5267}\u{96c6}\u{80cc}\u{666f}\u{56fe}\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Download show fanart (show level)").to_string());
                    } else if find_show_level_file(&row.path, videotag_core::SHOW_FANART_NAME)
                        .is_some()
                        && settings.overwrite_images
                        && videotag_sources::backdrop_url(&cand.backdrop_path).is_some()
                    {
                        bits.push(t(lang, "\u{8986}\u{76d6}\u{5267}\u{96c6}\u{80cc}\u{666f}\u{56fe}\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Overwrite show fanart (show level)").to_string());
                    }
                    if find_show_level_file(&row.path, videotag_core::SHOW_LOGO_NAME).is_none()
                        && videotag_sources::logo_url(&cand.logo_path).is_some()
                    {
                        bits.push(t(lang, "\u{4e0b}\u{8f7d}\u{5267}\u{96c6} logo\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Download show logo (show level)").to_string());
                    } else if find_show_level_file(&row.path, videotag_core::SHOW_LOGO_NAME)
                        .is_some()
                        && settings.overwrite_images
                        && videotag_sources::logo_url(&cand.logo_path).is_some()
                    {
                        bits.push(t(lang, "\u{8986}\u{76d6}\u{5267}\u{96c6} logo\u{ff08}\u{4f5c}\u{54c1}\u{7ea7}\u{ff09}", "Overwrite show logo (show level)").to_string());
                    }
                } else {
                    if !has_companion(row, CompanionKind::Poster)
                        && videotag_sources::poster_url(&cand.poster_path).is_some()
                    {
                        bits.push(
                            t(lang, "\u{4e0b}\u{8f7d}\u{6d77}\u{62a5}", "Download poster")
                                .to_string(),
                        );
                    } else if has_companion(row, CompanionKind::Poster)
                        && settings.overwrite_images
                        && videotag_sources::poster_url(&cand.poster_path).is_some()
                    {
                        bits.push(
                            t(lang, "\u{8986}\u{76d6}\u{6d77}\u{62a5}", "Overwrite poster")
                                .to_string(),
                        );
                    }
                    if !has_companion(row, CompanionKind::Fanart)
                        && videotag_sources::backdrop_url(&cand.backdrop_path).is_some()
                    {
                        bits.push(
                            t(
                                lang,
                                "\u{4e0b}\u{8f7d}\u{80cc}\u{666f}\u{56fe}",
                                "Download fanart",
                            )
                            .to_string(),
                        );
                    } else if has_companion(row, CompanionKind::Fanart)
                        && settings.overwrite_images
                        && videotag_sources::backdrop_url(&cand.backdrop_path).is_some()
                    {
                        bits.push(
                            t(
                                lang,
                                "\u{8986}\u{76d6}\u{80cc}\u{666f}\u{56fe}",
                                "Overwrite fanart",
                            )
                            .to_string(),
                        );
                    }
                    if !has_companion(row, CompanionKind::Logo)
                        && videotag_sources::logo_url(&cand.logo_path).is_some()
                    {
                        bits.push(t(lang, "\u{4e0b}\u{8f7d} logo", "Download logo").to_string());
                    } else if has_companion(row, CompanionKind::Logo)
                        && settings.overwrite_images
                        && videotag_sources::logo_url(&cand.logo_path).is_some()
                    {
                        bits.push(t(lang, "\u{8986}\u{76d6} logo", "Overwrite logo").to_string());
                    }
                }
            }
        }
    }
    bits.join(" \u{00b7} ")
}

/// Where one companion file lands: next to the renamed video,
/// carrying the video's NEW stem plus whatever suffix the
/// companion had after the old stem (`.nfo`, `-poster.jpg`,
/// `-fanart.jpg` — sliced from the real file name, so its case
/// pattern survives; the stem itself is the new one exactly).
fn companion_target(comp: &Path, video_src: &Path, video_dst: &Path) -> PathBuf {
    let dst_dir = video_dst
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let stem_of = |p: &Path| {
        p.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let src_stem = stem_of(video_src);
    let comp_name = comp
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let suffix = if comp_name.len() >= src_stem.len()
        && comp_name[..src_stem.len()].eq_ignore_ascii_case(&src_stem)
    {
        comp_name[src_stem.len()..].to_string()
    } else if let Some(ext) = comp.extension() {
        format!(".{}", ext.to_string_lossy())
    } else {
        String::new()
    };
    dst_dir.join(format!("{}{suffix}", stem_of(video_dst)))
}

/// Where one of a row's subtitles lands: next to the renamed
/// video, carrying the video's new stem plus whatever language
/// suffix the subtitle had (`ep01.chs.srt` → `<new>.chs.srt`).
fn subtitle_target(sub: &Path, video_src: &Path, video_dst: &Path) -> PathBuf {
    let dst_dir = video_dst
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let stem_of = |p: &Path| {
        p.file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let src_stem = stem_of(video_src);
    let sub_stem = stem_of(sub);
    let suffix = if sub_stem == src_stem {
        ""
    } else {
        sub_stem.strip_prefix(&src_stem).unwrap_or("")
    };
    let mut name = format!("{}{suffix}", stem_of(video_dst));
    if let Some(ext) = sub.extension() {
        name.push('.');
        name.push_str(&ext.to_string_lossy());
    }
    dst_dir.join(name)
}

/// Directories a moved file leaves behind, deepest first,
/// stopping below `root` (the root the user added is never a
/// candidate). Only truly empty ones can actually be removed —
/// `remove_dir` enforces that at cleanup time.
fn emptied_dir_candidates(file: &Path, root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        out.push(dir.to_path_buf());
        cur = dir.parent();
    }
    out
}

/// Did a copy actually land? Both lengths known and equal.
/// (Pure, so the rule is unit-testable without a NAS.)
fn copy_landed(src_len: Option<u64>, dst_len: Option<u64>) -> bool {
    matches!((src_len, dst_len), (Some(a), Some(b)) if a == b)
}

#[cfg(target_os = "macos")]
fn file_len(p: &Path) -> Option<u64> {
    std::fs::metadata(p).map(|m| m.len()).ok()
}

/// Byte-only streamed copy: no metadata, no attributes —
/// nothing for a network filesystem to refuse at the end.
/// The last-resort fallback when the system copy path fails.
fn streamed_copy(src: &Path, dst: &Path) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut from = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let mut to = std::fs::File::create(dst).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    loop {
        let n = from.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).map_err(|e| e.to_string())?;
    }
    to.flush().map_err(|e| e.to_string())?;
    Ok(())
}

/// Copy one file across volumes. On macOS this first goes
/// through the system `cp`: its copyfile engine can use a NAS
/// server's copy offload, so the bytes may never cross this
/// machine either. But `cp -p` exits 1 on network volumes when
/// its final step — restoring timestamps/attributes the share
/// won't accept — fails, even though every byte already landed.
/// So a failed cp
/// whose target matches the source length counts as copied;
/// anything else falls back to the streamed copy, and the
/// error keeps cp's own words for the next diagnosis.
#[cfg(target_os = "macos")]
fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    match std::process::Command::new("/bin/cp")
        .arg("-p")
        .arg(src)
        .arg(dst)
        .output()
    {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            if copy_landed(file_len(src), file_len(dst)) {
                return Ok(());
            }
            let stderr = String::from_utf8_lossy(&o.stderr);
            let stderr = stderr.trim();
            let _ = std::fs::remove_file(dst);
            streamed_copy(src, dst).map_err(|e| {
                if stderr.is_empty() {
                    e
                } else {
                    format!("{stderr} / {e}")
                }
            })
        }
        Err(e) => streamed_copy(src, dst).map_err(|f| format!("cp: {e} / {f}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn copy_file(src: &Path, dst: &Path) -> Result<(), String> {
    streamed_copy(src, dst)
}

/// Move a file, preferring a pure rename: on one volume — and a
/// network share counts as one volume when source and target
/// live on the same share — that is a server-side rename and no
/// bytes travel at all. Only when the rename fails (another
/// volume, EXDEV, ...) does the copy ladder run; the copy is
/// size-checked against the source before the source is
/// removed, and a failed copy removes the partial target and
/// leaves the source untouched.
fn move_file(src: &Path, dst: &Path, lang: Lang) -> Result<(), String> {
    if src == dst {
        return Ok(());
    }
    // Right before moving, look again: a rename would silently
    // replace an existing target on Unix, and one may have
    // appeared since the preview's conflict check ran.
    if dst.exists() {
        return Err(t(lang, "目标已存在", "Target already exists").to_string());
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    let colon = t(lang, "：", ": ");
    if let Err(e) = copy_file(src, dst) {
        let _ = std::fs::remove_file(dst);
        return Err(format!("{}{colon}{e}", t(lang, "拷贝失败", "Copy failed")));
    }
    let src_len = std::fs::metadata(src).map(|m| m.len()).unwrap_or(0);
    let dst_len = std::fs::metadata(dst).map(|m| m.len()).unwrap_or(u64::MAX);
    if src_len != dst_len {
        let _ = std::fs::remove_file(dst);
        return Err(t(
            lang,
            "拷贝不完整（大小不一致）",
            "Copy incomplete (size mismatch)",
        )
        .to_string());
    }
    if let Err(e) = std::fs::remove_file(src) {
        return Err(format!(
            "{}{colon}{e}",
            t(lang, "删源文件失败", "Could not remove the source")
        ));
    }
    Ok(())
}

/// Open a URL in the user's default browser (Help menu's
/// homepage link).
fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

/// Whether Windows is in dark mode for apps (AppsUseLightTheme = 0).
#[cfg(target_os = "windows")]
fn windows_system_dark() -> bool {
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: isize,
            sub_key: *const u16,
            value: *const u16,
            flags: u32,
            pdw_type: *mut u32,
            pv_data: *mut std::ffi::c_void,
            pcb_data: *mut u32,
        ) -> i32;
    }
    let sub_key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let value_name: Vec<u16> = "AppsUseLightTheme"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut data: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            -2147483647, // HKEY_CURRENT_USER
            sub_key.as_ptr(),
            value_name.as_ptr(),
            0x0000_0018, // RRF_RT_REG_DWORD
            std::ptr::null_mut(),
            &mut data as *mut u32 as *mut std::ffi::c_void,
            &mut size,
        )
    };
    status == 0 && data == 0
}

/// Opt the process into the Windows app mode matching the system
/// theme (uxtheme's SetPreferredAppMode, ordinal 135), so the
/// native menu bar and popup menus render dark under Windows dark
/// mode instead of staying light. Must run before any menu exists.
#[cfg(target_os = "windows")]
fn windows_apply_app_mode() {
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(file_name: *const u16) -> isize;
        fn GetProcAddress(module: isize, proc_name: *const u8) -> usize;
    }
    unsafe {
        let name: Vec<u16> = "uxtheme.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let module = LoadLibraryW(name.as_ptr());
        if module == 0 {
            return;
        }
        // Ordinal 135: SetPreferredAppMode(0=Default, 1=AllowDark).
        let addr = GetProcAddress(module, 135usize as *const u8);
        if addr != 0 {
            let set_mode: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(addr);
            let _ = set_mode(if windows_system_dark() { 1 } else { 0 });
        }
        // Ordinal 136: FlushMenuThemes().
        let addr = GetProcAddress(module, 136usize as *const u8);
        if addr != 0 {
            let flush: unsafe extern "system" fn() = std::mem::transmute(addr);
            flush();
        }
    }
}

/// Match the title bar to the app mode: dark under Windows dark
/// mode, light otherwise (DWMWA_USE_IMMERSIVE_DARK_MODE).
#[cfg(target_os = "windows")]
fn windows_set_dark_titlebar(hwnd: isize) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attr: u32,
            value: *const std::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    let value: i32 = if windows_system_dark() { 1 } else { 0 };
    unsafe {
        // Attribute 20 on current Windows, 19 on older builds.
        if DwmSetWindowAttribute(hwnd, 20, &value as *const i32 as *const std::ffi::c_void, 4) != 0
        {
            let _ =
                DwmSetWindowAttribute(hwnd, 19, &value as *const i32 as *const std::ffi::c_void, 4);
        }
    }
}

/// The native window handle, for attaching the system menu on Windows.
#[cfg(target_os = "windows")]
fn window_hwnd(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
        _ => None,
    }
}

/// Human-readable byte count for the progress modal
/// (“7.9 GB / 15.2 GB”).
fn fmt_bytes(n: u64) -> String {
    const GB: u64 = 1 << 30;
    const MB: u64 = 1 << 20;
    if n >= GB {
        format!("{:.1} GB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.0} MB", n as f64 / MB as f64)
    } else {
        format!("{n} B")
    }
}

/// One row's execution plan, captured before the run starts.
struct ExecJob {
    src: PathBuf,
    video_dst: PathBuf,
    subs: Vec<(PathBuf, PathBuf)>,
    /// Existing companion files following the rename, as
    /// (source, target) pairs like `subs`.
    comps: Vec<(PathBuf, PathBuf)>,
    /// NFO to generate at the target: (path, XML content).
    /// Pre-built in `start_execute`, where the matched candidate
    /// and episode data are at hand.
    nfo_write: Option<(PathBuf, String)>,
    /// Artwork to download at the target: (TMDB image URL,
    /// path, stale copies to remove once the download lands,
    /// overwrite flag). The stale list + flag exist for the
    /// re-match overwrite setting: the old image may carry a
    /// different extension, so it cannot just be written over.
    poster_download: Option<(String, PathBuf, Vec<PathBuf>, bool)>,
    fanart_download: Option<(String, PathBuf, Vec<PathBuf>, bool)>,
    logo_download: Option<(String, PathBuf, Vec<PathBuf>, bool)>,
    /// An existing `tvshow.nfo` following to the target work
    /// folder (only the first row of a TV work carries it).
    tvshow_follow: Option<(PathBuf, PathBuf)>,
    /// A `tvshow.nfo` to generate in the target work folder
    /// (only the first TMDB-matched row of a TV work carries it).
    tvshow_write: Option<(PathBuf, String)>,
    /// Existing show-level `poster.jpg` / `fanart.jpg` following
    /// to the target work folder (first row of a TV work only).
    show_poster_follow: Option<(PathBuf, PathBuf)>,
    show_fanart_follow: Option<(PathBuf, PathBuf)>,
    show_logo_follow: Option<(PathBuf, PathBuf)>,
    /// Show-level artwork to download into the target work
    /// folder as `poster.jpg` / `fanart.jpg`: (URL, path).
    /// First row of a TMDB-matched TV work only — one download
    /// per work, never per episode.
    show_poster_download: Option<(String, PathBuf, Vec<PathBuf>, bool)>,
    show_fanart_download: Option<(String, PathBuf, Vec<PathBuf>, bool)>,
    show_logo_download: Option<(String, PathBuf, Vec<PathBuf>, bool)>,
    /// Directories to try removing once every move is done
    /// (the delete-empty-dirs setting gates this; empty when
    /// the setting is off).
    cleanup_dirs: Vec<PathBuf>,
}

enum ExecOutcome {
    /// Video and subtitles all landed.
    Done,
    /// The video landed but a subtitle did not; the row still
    /// advances to its new path, with the message attached.
    Partial(String),
    /// The video did not move; nothing of this row was touched.
    Failed(String),
}

struct ExecResult {
    src: PathBuf,
    video_dst: PathBuf,
    subs_dst: Vec<PathBuf>,
    comps_dst: Vec<PathBuf>,
    outcome: ExecOutcome,
}

enum ExecEvent {
    /// A row's move is starting — carries its new file name so
    /// the progress modal can say what is being saved right now
    /// (cross-volume moves can take a while per file), plus the
    /// video's byte size for the per-file progress bar.
    RowStarted {
        name: String,
        bytes: u64,
    },
    /// Bytes landed so far for the file currently being copied
    /// (a watcher thread stats the growing target; rename-fast
    /// rows never produce these).
    FileProgress {
        done: u64,
    },
    RowFinished(ExecResult),
    Finished {
        done: usize,
        failed: usize,
        /// Source folders the moves left empty and the cleanup
        /// actually removed — reported so the user can see the
        /// sweep happened without opening Library Cleanup.
        cleaned: usize,
    },
}

/// Move one row's video and its subtitles to their targets,
/// then its companion files: existing ones follow the rename,
/// missing NFO/artwork is generated/downloaded. Companion
/// failures never fail the video move — they turn the row
/// Partial, like a failed subtitle.
fn execute_one(job: &ExecJob, lang: Lang) -> ExecResult {
    let result = |outcome: ExecOutcome| ExecResult {
        src: job.src.clone(),
        video_dst: job.video_dst.clone(),
        subs_dst: job.subs.iter().map(|(_, d)| d.clone()).collect(),
        comps_dst: job.comps.iter().map(|(_, d)| d.clone()).collect(),
        outcome,
    };
    if let Some(parent) = job.video_dst.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            return result(ExecOutcome::Failed(format!(
                "{}{}{e}",
                t(lang, "建目录失败", "Cannot create folder"),
                t(lang, "：", ": ")
            )));
        }
    }
    if let Err(e) = move_file(&job.src, &job.video_dst, lang) {
        return result(ExecOutcome::Failed(e));
    }
    let mut errors: Vec<String> = Vec::new();
    for (s, d) in &job.subs {
        if let Err(e) = move_file(s, d, lang) {
            errors.push(e);
        }
    }
    for (s, d) in &job.comps {
        if let Err(e) = move_file(s, d, lang) {
            errors.push(format!(
                "{}{}{e}",
                t(lang, "配套文件改名失败", "Companion rename failed"),
                t(lang, "：", ": ")
            ));
        }
    }
    for follow in [
        &job.tvshow_follow,
        &job.show_poster_follow,
        &job.show_fanart_follow,
        &job.show_logo_follow,
    ] {
        if let Some((s, d)) = follow {
            if s != d && !d.exists() {
                if let Err(e) = move_file(s, d, lang) {
                    errors.push(e);
                }
            }
        }
    }
    // Generation/downloads skip anything already at the target:
    // never overwrite an existing NFO or image.
    let write_nfo = |dst: &Path, content: &str, errors: &mut Vec<String>| {
        if dst.exists() {
            return;
        }
        if let Some(parent) = dst.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::fs::write(dst, content) {
            errors.push(format!(
                "{}{}{e}",
                t(lang, "写 NFO 失败", "Cannot write NFO"),
                t(lang, "：", ": ")
            ));
        }
    };
    if let Some((dst, content)) = &job.nfo_write {
        write_nfo(dst, content, &mut errors);
    }
    if let Some((dst, content)) = &job.tvshow_write {
        write_nfo(dst, content, &mut errors);
    }
    for download in [
        &job.poster_download,
        &job.fanart_download,
        &job.logo_download,
        &job.show_poster_download,
        &job.show_fanart_download,
        &job.show_logo_download,
    ] {
        if let Some((url, dst, stale, overwrite)) = download {
            if dst.exists() && !overwrite {
                continue;
            }
            if let Some(parent) = dst.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match videotag_sources::http::download_to_file(url, dst) {
                Ok(()) => {
                    // The fresh image landed: drop the stale
                    // copies it replaced (an old -poster.png
                    // next to the new -poster.jpg, say). Removal
                    // is best-effort — a leftover old file is
                    // untidy, not a failure.
                    for old in stale {
                        if old != dst {
                            let _ = std::fs::remove_file(old);
                        }
                    }
                }
                Err(e) => errors.push(format!(
                    "{}{}{e}",
                    t(lang, "下载图片失败", "Artwork download failed"),
                    t(lang, "：", ": ")
                )),
            }
        }
    }
    if errors.is_empty() {
        result(ExecOutcome::Done)
    } else {
        result(ExecOutcome::Partial(errors.join("；")))
    }
}

// ---------------------------------------------------------------------------
// Library cleanup
//
// Three tidy-up scans over the added roots. Everything is
// preview-first (a checklist the user confirms), and execution
// goes through the system Trash / Recycle Bin — never a hard
// delete — because the app deliberately has no undo history:
//  1. duplicate works: several work folders carrying the same
//     TMDB id (their names may differ) — keep the folder with
//     the largest total video bytes, trash the smaller ones;
//  2. duplicate videos inside one directory: same episode
//     (season + episode, numbered file names included), or
//     several non-episode videos in one folder — keep the
//     largest file, trash the rest;
//  3. empty directories: a whole subtree without a single
//     video file — whatever small files it carries go with it.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum CleanupKind {
    DupWork,
    ExtraVideo,
    EmptyDir,
}

struct CleanupItem {
    kind: CleanupKind,
    /// The file or directory that goes to the trash.
    path: PathBuf,
    /// Companion files that go with it (extra videos only):
    /// the same-stem .nfo / -poster / -fanart / -logo, so a
    /// trashed video never leaves orphaned companions behind.
    /// Their bytes are included in `bytes`.
    extras: Vec<PathBuf>,
    is_dir: bool,
    /// Reclaimable bytes (the file's size, or the directory's
    /// recursive total).
    bytes: u64,
    /// What stays instead (kept folder/file name + its size),
    /// for the two duplicate kinds; empty for empty dirs.
    kept: String,
    checked: bool,
}

/// One work folder as the duplicate-work scan sees it.
struct DupWorkInfo {
    dir: PathBuf,
    tmdb_id: u64,
    videos: Vec<PathBuf>,
}

/// (has any video file, total bytes of all files) for a whole
/// subtree. Iterative (a junction cycle cannot overflow the
/// stack), never follows symlinked directories, skips hidden
/// and junk directories entirely.
fn subtree_stats(root: &Path) -> (bool, u64) {
    let mut has_video = false;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if is_hidden(&path) {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_junk_dir(&name) {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() {
                if VIDEO_EXTS.contains(&ext_of(&path).as_str()) {
                    has_video = true;
                }
                bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    (has_video, bytes)
}

/// Direct child directories of `dir` worth descending into.
fn child_dirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.path())
        .filter(|p| !is_hidden(p))
        .filter(|p| {
            !is_junk_dir(
                &p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            )
        })
        .collect();
    out.sort();
    out
}

/// Empty-dir scan under one root: the TOPMOST directories whose
/// whole subtree holds no video. A directory with videos
/// anywhere below it is descended into instead, so a video-less
/// subfolder of a real work is still found. The root itself is
/// never an item.
fn scan_empty_dirs(root: &Path, out: &mut Vec<CleanupItem>) {
    let mut stack = child_dirs(root);
    while let Some(dir) = stack.pop() {
        let (has_video, bytes) = subtree_stats(&dir);
        if !has_video {
            out.push(CleanupItem {
                kind: CleanupKind::EmptyDir,
                path: dir,
                extras: Vec::new(),
                is_dir: true,
                bytes,
                kept: String::new(),
                checked: true,
            });
        } else {
            stack.extend(child_dirs(&dir));
        }
    }
}

/// Extra-video scan: every directory under the root (the root
/// included) groups its direct video files — episode files by
/// (season, episode), numbered names resolved through the
/// core detector, everything else as one "plain" group — and
/// any group over one file yields its smaller members.
fn scan_extra_videos(root: &Path, out: &mut Vec<CleanupItem>) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        stack.extend(child_dirs(&dir));
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let files: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.path())
            .filter(|p| !is_hidden(p))
            .collect();
        let mut videos: Vec<PathBuf> = files
            .iter()
            .filter(|p| VIDEO_EXTS.contains(&ext_of(p).as_str()))
            .cloned()
            .collect();
        videos.sort();
        if videos.len() < 2 {
            continue;
        }
        let names: Vec<String> = videos
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect();
        let name_refs: Vec<&str> = names.iter().map(|n| n.as_str()).collect();
        let numbered = videotag_core::detect_numbered_episodes(&name_refs);
        let dir_season = dir
            .file_name()
            .and_then(|n| videotag_core::parse_season_directory_name(&n.to_string_lossy()));
        // Group key: (0, season, episode) for episode files,
        // (1, 0, 0) for plain files in the same folder.
        let mut groups: Vec<((u8, u32, u32), Vec<(PathBuf, u64)>)> = Vec::new();
        for (i, video) in videos.iter().enumerate() {
            let parsed = videotag_core::parse_file_name(&names[i]);
            let episode = parsed.episode.or(numbered[i]);
            let key = match episode {
                Some(ep) => (0u8, parsed.season.or(dir_season).unwrap_or(0), ep),
                None => (1u8, 0, 0),
            };
            let size = std::fs::metadata(video).map(|m| m.len()).unwrap_or(0);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, members)) => members.push((video.clone(), size)),
                None => groups.push((key, vec![(video.clone(), size)])),
            }
        }
        // Companions already claimed by an extra video of this
        // folder (two extras can share a stem; the files go
        // with the first one that claims them).
        let mut claimed: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        for (_, mut members) in groups {
            if members.len() < 2 {
                continue;
            }
            members.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let (kept_path, kept_size) = members[0].clone();
            let kept_name = kept_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let kept_stem = kept_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            for (path, size) in members.into_iter().skip(1) {
                // The video's same-stem companions go with it —
                // unless the KEPT video shares the stem (two
                // encodes of one name): those companions belong
                // to the survivor too and must stay.
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let extras: Vec<PathBuf> = if stem == kept_stem {
                    Vec::new()
                } else {
                    companions_for(&path, &files)
                        .into_iter()
                        .filter(|c| claimed.insert(c.clone()))
                        .collect()
                };
                let extra_bytes: u64 = extras
                    .iter()
                    .map(|c| std::fs::metadata(c).map(|m| m.len()).unwrap_or(0))
                    .sum();
                out.push(CleanupItem {
                    kind: CleanupKind::ExtraVideo,
                    path,
                    extras,
                    is_dir: false,
                    bytes: size + extra_bytes,
                    kept: format!("{kept_name} ({})", fmt_bytes(kept_size)),
                    checked: true,
                });
            }
        }
    }
}

/// Duplicate-work scan: group work folders by TMDB id; in each
/// group of two or more, keep the folder with the largest
/// total video bytes and yield the rest (bytes = the folder's
/// full recursive total, everything in it is reclaimed).
fn scan_dup_works(works: &[DupWorkInfo]) -> Vec<CleanupItem> {
    let mut by_id: Vec<(u64, Vec<&DupWorkInfo>)> = Vec::new();
    for work in works {
        match by_id.iter_mut().find(|(id, _)| *id == work.tmdb_id) {
            Some((_, group)) => group.push(work),
            None => by_id.push((work.tmdb_id, vec![work])),
        }
    }
    let mut out = Vec::new();
    for (tmdb_id, group) in by_id {
        if group.len() < 2 {
            continue;
        }
        let mut sized: Vec<(&DupWorkInfo, u64)> = group
            .iter()
            .map(|w| {
                let total: u64 = w
                    .videos
                    .iter()
                    .map(|v| std::fs::metadata(v).map(|m| m.len()).unwrap_or(0))
                    .sum();
                (*w, total)
            })
            .collect();
        sized.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.dir.cmp(&b.0.dir)));
        let (kept_work, kept_total) = sized[0];
        let kept_name = kept_work
            .dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for (work, _) in sized.into_iter().skip(1) {
            let (_, dir_bytes) = subtree_stats(&work.dir);
            out.push(CleanupItem {
                kind: CleanupKind::DupWork,
                path: work.dir.clone(),
                extras: Vec::new(),
                is_dir: true,
                bytes: dir_bytes,
                kept: format!(
                    "TMDB-{tmdb_id:08} · {kept_name} ({})",
                    fmt_bytes(kept_total)
                ),
                checked: true,
            });
        }
    }
    out
}

/// Cleanup window state: the current checklist plus the
/// background scan channel.
struct CleanupState {
    /// This session's cleanup paths. Deliberately NOT a
    /// setting: the window must open brand-new and empty every
    /// time (the user's rule), so paths die with the window.
    paths: Vec<PathBuf>,
    items: Vec<CleanupItem>,
    rx: Option<Receiver<Vec<CleanupItem>>>,
    scanned: bool,
    confirm: bool,
    status: String,
}

impl Default for CleanupState {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            items: Vec::new(),
            rx: None,
            scanned: false,
            confirm: false,
            status: String::new(),
        }
    }
}

/// Every video file under a directory (iterative, no symlink
/// following, hidden/junk directories skipped).
fn collect_videos(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                if !is_hidden(&path)
                    && !is_junk_dir(&entry.file_name().to_string_lossy().into_owned())
                {
                    stack.push(path);
                }
            } else if ft.is_file() && VIDEO_EXTS.contains(&ext_of(&path).as_str()) {
                out.push(path);
            }
        }
    }
    out.sort();
    out
}

/// The duplicate-work snapshot for a set of cleanup paths,
/// derived from the file system alone: each first-level
/// subdirectory is a work folder, its TMDB id comes from its
/// directory name. The main list is NOT consulted — importing
/// filters video-less folders out, so cleanup keeps its own
/// paths and its own view of them.
fn dup_works_from_paths(paths: &[PathBuf]) -> Vec<DupWorkInfo> {
    let mut out = Vec::new();
    for root in paths {
        for dir in child_dirs(root) {
            let name = dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let parsed = videotag_core::parse_directory_name(&name);
            if let Some(tmdb_id) = parsed.tmdb_id {
                let videos = collect_videos(&dir);
                if !videos.is_empty() {
                    out.push(DupWorkInfo {
                        dir,
                        tmdb_id,
                        videos,
                    });
                }
            }
        }
    }
    out
}

/// All three scans. Duplicate-work folders win over the
/// extra-video scan: a video inside a folder already slated
/// for trashing is not listed twice.
fn scan_cleanup(roots: &[PathBuf], dup_works: &[DupWorkInfo]) -> Vec<CleanupItem> {
    let dup_items = scan_dup_works(dup_works);
    let dup_dirs: Vec<PathBuf> = dup_items.iter().map(|i| i.path.clone()).collect();
    let mut items = dup_items;
    for root in roots {
        let mut extras = Vec::new();
        scan_extra_videos(root, &mut extras);
        items.extend(
            extras
                .into_iter()
                .filter(|i| !dup_dirs.iter().any(|d| i.path.starts_with(d))),
        );
    }
    for root in roots {
        scan_empty_dirs(root, &mut items);
    }
    items
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Standalone offline NFO editor
//
// Pick a video first; the editor works on that video's
// same-stem .nfo (parsing it when one exists, starting from the
// Kodi template otherwise). No network, no API — its main users
// are home videos and concerts no database knows. Artwork comes
// from a local image the user picks, or from the built-in
// preset sets embedded below.
// ---------------------------------------------------------------------------

/// A form label on an 18px line, its ink vertically centered
/// on that line (the stock `ui.label` centers by line box, and
/// CJK ink rides high in the box — the family's recurring
/// complaint). Left-aligned ink, like the list rows.
fn editor_label(ui: &mut egui::Ui, label: &str) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), egui::Sense::hover());
    let font = egui::FontId::proportional(13.5);
    paint_text_ink_left(
        ui.painter(),
        label,
        font,
        ui.visuals().text_color(),
        rect.left(),
        rect.center().y,
    );
}

/// A fixed-height hairline divider (9px slot, line through
/// its middle). The stock `ui.separator()` greedily eats all
/// remaining vertical space in a top-down layout, which warps
/// fixed header/footer blocks — never use it in this window.
fn hairline(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 9.0), egui::Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color),
    );
}

/// An inline label sharing a horizontal row with painted
/// controls (segment buttons, fields): a fixed-height slot the
/// row's own height, ink centered on the row's center line so
/// it sits level with the controls' ink.
fn editor_inline_label(ui: &mut egui::Ui, label: &str, width: f32, height: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let font = egui::FontId::proportional(13.5);
    paint_text_ink_left(
        ui.painter(),
        label,
        font,
        ui.visuals().text_color(),
        rect.left(),
        rect.center().y,
    );
}

/// One labelled text field in the editor form. The single-line
/// fields take the app's measured ink correction
/// (`field_margin_top`, the same one the Preferences fields
/// use) as their TextEdit top margin, so typed text sits
/// ink-centered in the box instead of riding high.
fn editor_field(ui: &mut egui::Ui, label: &str, text: &mut String, rows: usize, margin_top: i8) {
    editor_label(ui, label);
    ui.add_space(4.0);
    let margin = egui::Margin {
        left: 4,
        top: margin_top,
        right: 4,
        bottom: 2,
    };
    if rows > 1 {
        ui.add_sized(
            [ui.available_width(), rows as f32 * 18.0 + 12.0],
            egui::TextEdit::multiline(text).margin(margin),
        );
    } else {
        ui.add_sized(
            [ui.available_width(), 26.0],
            egui::TextEdit::singleline(text).margin(margin),
        );
    }
    ui.add_space(8.0);
}

/// One built-in artwork type: three poster (2:3) + fanart
/// (16:9) sets, embedded in the binary. Picking the type in
/// the editor deals one of the three sets at random. The
/// neutral set is only compiled in when its files were
/// present at build time (see build.rs).
struct PresetSet {
    id: &'static str,
    label_zh: &'static str,
    label_en: &'static str,
    posters: [&'static [u8]; 3],
    fanarts: [&'static [u8]; 3],
}

const PRESET_SETS: &[PresetSet] = &[
    PresetSet {
        id: "concert",
        label_zh: "演唱会",
        label_en: "Concert",
        posters: [
            include_bytes!("../assets/presets/concert-poster.jpg"),
            include_bytes!("../assets/presets/concert-poster-2.jpg"),
            include_bytes!("../assets/presets/concert-poster-3.jpg"),
        ],
        fanarts: [
            include_bytes!("../assets/presets/concert-fanart.jpg"),
            include_bytes!("../assets/presets/concert-fanart-2.jpg"),
            include_bytes!("../assets/presets/concert-fanart-3.jpg"),
        ],
    },
    PresetSet {
        id: "home",
        label_zh: "家庭视频",
        label_en: "Home video",
        posters: [
            include_bytes!("../assets/presets/home-poster.jpg"),
            include_bytes!("../assets/presets/home-poster-2.jpg"),
            include_bytes!("../assets/presets/home-poster-3.jpg"),
        ],
        fanarts: [
            include_bytes!("../assets/presets/home-fanart.jpg"),
            include_bytes!("../assets/presets/home-fanart-2.jpg"),
            include_bytes!("../assets/presets/home-fanart-3.jpg"),
        ],
    },
    PresetSet {
        id: "neutral",
        label_zh: "中性通用",
        label_en: "Neutral",
        posters: [
            include_bytes!("../assets/presets/neutral-poster.jpg"),
            include_bytes!("../assets/presets/neutral-poster-2.jpg"),
            include_bytes!("../assets/presets/neutral-poster-3.jpg"),
        ],
        fanarts: [
            include_bytes!("../assets/presets/neutral-fanart.jpg"),
            include_bytes!("../assets/presets/neutral-fanart-2.jpg"),
            include_bytes!("../assets/presets/neutral-fanart-3.jpg"),
        ],
    },
    PresetSet {
        id: "geo",
        label_zh: "淡雅几何",
        label_en: "Soft geometry",
        posters: [
            include_bytes!("../assets/presets/geo-poster.jpg"),
            include_bytes!("../assets/presets/geo-poster-2.jpg"),
            include_bytes!("../assets/presets/geo-poster-3.jpg"),
        ],
        fanarts: [
            include_bytes!("../assets/presets/geo-fanart.jpg"),
            include_bytes!("../assets/presets/geo-fanart-2.jpg"),
            include_bytes!("../assets/presets/geo-fanart-3.jpg"),
        ],
    },
];

/// External preset artwork (the Windows packaging puts the
/// preset images in a resource directory next to the exe:
/// `resources/presets/<id>-poster.jpg` / `-fanart.jpg`, or a
/// plain `presets/` folder). When such a file exists it wins
/// over the embedded copy, so the Windows build can ship —
/// and users can replace — the images as plain files.
fn external_preset_bytes(id: &str, fanart: bool, variant: usize) -> Option<Vec<u8>> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let kind = if fanart { "fanart" } else { "poster" };
    // Variant 0 keeps the original file name, so resource
    // folders shipped before variants existed still win;
    // variants 1 and 2 are `<id>-<kind>-2.jpg` / `-3.jpg`.
    let file = if variant == 0 {
        format!("{id}-{kind}.jpg")
    } else {
        format!("{id}-{kind}-{}.jpg", variant + 1)
    };
    for sub in ["resources/presets", "presets"] {
        let path = dir.join(sub).join(&file);
        if let Ok(bytes) = std::fs::read(&path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

/// Roll which of a preset type's three sets the editor
/// hands out: every click on a preset button deals one at
/// random (clock-seeded; no rand dependency for one roll).
fn roll_preset_variant() -> usize {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    (nanos % 3) as usize
}

/// Where an editor artwork image comes from.
#[derive(Clone, PartialEq)]
enum ArtworkSource {
    /// A local file the user picked (copied on save).
    File(PathBuf),
    /// A built-in preset: the type's `PresetSet::id` and the
    /// dealt variant index, 0..3 (written on save).
    Preset(&'static str, usize),
}

#[derive(Default)]
struct NfoEditorState {
    /// Directory holding the video (and its NFO).
    base_dir: Option<PathBuf>,
    /// The video's exact file stem — NFO/artwork targets are
    /// built from it verbatim (case-sensitive rule).
    stem: String,
    /// Display name of the opened video / NFO.
    source_name: String,
    /// 0 = movie, 1 = episodedetails, 2 = tvshow.
    kind: usize,
    title: String,
    original_title: String,
    year: String,
    /// Release date, YYYY-MM-DD — prominent for concerts and
    /// home videos, which are identified by their date.
    premiered: String,
    plot: String,
    /// Comma-separated in the form; split on save.
    genres: String,
    directors: String,
    /// One actor per line, `Name - Role`.
    actors: String,
    rating: String,
    /// 0 = tmdb, 1 = imdb, 2 = tvdb, 3 = bangumi.
    uid_type: usize,
    uid_value: String,
    show_title: String,
    season: String,
    episode: String,
    aired: String,
    poster: Option<ArtworkSource>,
    fanart: Option<ArtworkSource>,
    /// A title-treatment logo from a local file (presets carry
    /// no logos). Saved as `<stem>-logo.<ext>`, or `logo.<ext>`
    /// for a tvshow document.
    logo: Option<ArtworkSource>,
    status: String,
    /// Set when a save was clicked while targets exist: the
    /// next save click confirms the overwrite.
    confirm_overwrite: bool,
    /// In-flight by-ID fetch (the editor's one online feature):
    /// the receiving end of the lookup thread.
    fetch_rx: Option<Receiver<std::result::Result<EditorFetched, String>>>,
}

/// What a finished by-ID fetch hands back: the record plus
/// any artwork downloaded for it. The images land in temp
/// files and are treated like user-picked files — copied
/// next to the video on save, under the usual names.
struct EditorFetched {
    cand: Candidate,
    poster: Option<PathBuf>,
    fanart: Option<PathBuf>,
    logo: Option<PathBuf>,
}

/// The image extension a URL points at (query stripped);
/// `fallback` when the URL carries none we recognise.
fn url_image_ext(url: &str, fallback: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    match path.rsplit('.').next().map(|e| e.to_lowercase()).as_deref() {
        Some(e @ ("jpg" | "jpeg" | "png" | "webp")) => e.to_string(),
        _ => fallback.to_string(),
    }
}

const UID_TYPES: [&str; 4] = ["tmdb", "imdb", "tvdb", "bangumi"];

/// Split a comma/newline/semicolon separated form field.
fn split_list_field(text: &str) -> Vec<String> {
    text.split([',', '，', ';', '；', '\n'])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse the actors field: one `Name - Role` per line (a bare
/// name is an actor with no role).
fn parse_actors_field(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|line| match line.split_once(" - ") {
            Some((name, role)) => (name.trim().to_string(), role.trim().to_string()),
            None => (line.to_string(), String::new()),
        })
        .collect()
}

fn actors_field_text(cast: &[(String, String)]) -> String {
    cast.iter()
        .map(|(name, role)| {
            if role.is_empty() {
                name.clone()
            } else {
                format!("{name} - {role}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The artwork target file NAME for an editor save. The
/// extension follows the SOURCE image's real format (jpg stays
/// .jpg, jpeg stays .jpeg, png stays .png) — bytes are copied
/// verbatim, never re-encoded or mislabeled. Preset images are
/// JPEG, so presets land as .jpg.
fn artwork_target_name(is_tvshow: bool, fanart: bool, stem: &str, src_ext: &str) -> String {
    let ext = match src_ext.to_lowercase().as_str() {
        "jpeg" => "jpeg",
        "png" => "png",
        _ => "jpg",
    };
    match (is_tvshow, fanart) {
        (true, false) => format!("poster.{ext}"),
        (true, true) => format!("fanart.{ext}"),
        (false, false) => format!("{stem}-poster.{ext}"),
        (false, true) => format!("{stem}-fanart.{ext}"),
    }
}

/// Fill the form from a parsed NFO document.
fn editor_apply_doc(state: &mut NfoEditorState, doc: &videotag_core::NfoDoc) {
    state.kind = match doc.kind {
        videotag_core::NfoKind::Movie => 0,
        videotag_core::NfoKind::Episode => 1,
        videotag_core::NfoKind::TvShow => 2,
    };
    state.title = doc.title.clone();
    state.original_title = doc.original_title.clone();
    state.year = doc.year.map(|y| y.to_string()).unwrap_or_default();
    state.premiered = doc.premiered.clone().unwrap_or_default();
    state.plot = doc.plot.clone();
    state.genres = doc.genres.join(", ");
    state.directors = doc.directors.join(", ");
    state.actors = actors_field_text(&doc.cast);
    state.rating = doc.rating.map(|r| format!("{r:.1}")).unwrap_or_default();
    state.uid_type = UID_TYPES
        .iter()
        .position(|t| *t == doc.uniqueid_type)
        .unwrap_or(0);
    state.uid_value = doc.uniqueid.clone();
    state.show_title = doc.show_title.clone();
    state.season = doc.season.map(|n| n.to_string()).unwrap_or_default();
    state.episode = doc.episode.map(|n| n.to_string()).unwrap_or_default();
    state.aired = doc.aired.clone().unwrap_or_default();
}

/// Fill the editor form from a catalogue record fetched by
/// ID. An episode document keeps its episode fields — the
/// record describes the whole show, so only the show title
/// (and the shared rating) land. Movie/show documents take
/// the full record, and the kind follows the record's type.
fn editor_apply_candidate(state: &mut NfoEditorState, cand: &Candidate) {
    state.uid_type = match cand.source {
        IdPlatform::Tmdb => 0,
        IdPlatform::Tvdb => 2,
        IdPlatform::Bangumi => 3,
    };
    state.uid_value = cand.id.to_string();
    if cand.vote_count > 0 {
        state.rating = format!("{:.1}", cand.vote_average);
    }
    if state.kind == 1 {
        state.show_title = cand.title.clone();
        return;
    }
    state.kind = if cand.media_type == MediaType::Tv {
        2
    } else {
        0
    };
    state.title = cand.title.clone();
    state.original_title = cand.original_title.clone();
    state.year = cand.year.map(|y| y.to_string()).unwrap_or_default();
    state.plot = cand.overview.clone();
    state.genres = cand.genres.join(", ");
    state.directors = cand.directors.join(", ");
    state.actors = actors_field_text(&cand.cast);
}

/// Load the editor for one picked file: a video (primary flow)
/// or an .nfo directly (secondary). A same-stem .nfo that
/// exists is parsed into the form; otherwise the form starts
/// from the template with the title pre-filled by the filename
/// parser.
fn nfo_editor_load(path: &Path) -> NfoEditorState {
    let mut state = NfoEditorState::default();
    state.base_dir = path.parent().map(|p| p.to_path_buf());
    state.source_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_nfo = ext_of(path) == "nfo";
    state.stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let nfo_path = if is_nfo {
        path.to_path_buf()
    } else {
        path.with_extension("nfo")
    };
    if let Ok(text) = std::fs::read_to_string(&nfo_path) {
        if let Some(doc) = videotag_core::parse_nfo(&text) {
            editor_apply_doc(&mut state, &doc);
            return state;
        }
    }
    if !is_nfo {
        // Template start: pre-fill from the filename parser.
        let parsed = videotag_core::parse_file_path(&path.to_string_lossy());
        state.title = parsed.title.clone();
        state.year = parsed.year.map(|y| y.to_string()).unwrap_or_default();
        if let (Some(season), Some(episode)) = (parsed.season, parsed.episode) {
            state.kind = 1;
            state.show_title = parsed.title.clone();
            state.title = String::new();
            state.season = season.to_string();
            state.episode = episode.to_string();
        }
    }
    state
}

/// The NFO path an editor save writes: `tvshow.nfo` for the
/// tvshow type, else `<exact stem>.nfo` next to the video.
fn nfo_editor_target(state: &NfoEditorState) -> Option<PathBuf> {
    let dir = state.base_dir.as_ref()?;
    if state.kind == 2 {
        Some(dir.join(videotag_core::TVSHOW_NFO_NAME))
    } else if state.stem.is_empty() {
        None
    } else {
        Some(dir.join(videotag_core::companion_nfo_name(&state.stem)))
    }
}

/// The document the current form describes.
fn nfo_editor_doc(state: &NfoEditorState) -> videotag_core::NfoDoc {
    let kind = match state.kind {
        1 => videotag_core::NfoKind::Episode,
        2 => videotag_core::NfoKind::TvShow,
        _ => videotag_core::NfoKind::Movie,
    };
    videotag_core::NfoDoc {
        kind,
        title: state.title.trim().to_string(),
        original_title: state.original_title.trim().to_string(),
        year: state.year.trim().parse().ok(),
        premiered: Some(state.premiered.trim().to_string()).filter(|s| !s.is_empty()),
        plot: state.plot.trim().to_string(),
        genres: split_list_field(&state.genres),
        directors: split_list_field(&state.directors),
        cast: parse_actors_field(&state.actors),
        rating: state.rating.trim().parse().ok(),
        votes: None,
        uniqueid_type: UID_TYPES[state.uid_type.min(3)].to_string(),
        uniqueid: state.uid_value.trim().to_string(),
        show_title: state.show_title.trim().to_string(),
        season: state.season.trim().parse().ok(),
        episode: state.episode.trim().parse().ok(),
        aired: Some(state.aired.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| Some(state.premiered.trim().to_string()).filter(|s| !s.is_empty())),
    }
}

/// The artwork target path for one chosen source, if any.
fn nfo_editor_artwork_target(state: &NfoEditorState, fanart: bool) -> Option<(PathBuf, Vec<u8>)> {
    let dir = state.base_dir.as_ref()?;
    let source = if fanart { &state.fanart } else { &state.poster };
    let source = source.as_ref()?;
    let (ext, bytes) = match source {
        ArtworkSource::File(path) => {
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().into_owned())
                .unwrap_or_else(|| "jpg".to_string());
            (ext, std::fs::read(path).ok()?)
        }
        ArtworkSource::Preset(id, variant) => {
            let wanted: &str = id;
            let set = PRESET_SETS.iter().find(|s| s.id == wanted)?;
            let variant = (*variant).min(2);
            let bytes = external_preset_bytes(wanted, fanart, variant).unwrap_or_else(|| {
                if fanart {
                    set.fanarts[variant]
                } else {
                    set.posters[variant]
                }
                .to_vec()
            });
            ("jpg".to_string(), bytes)
        }
    };
    let name = artwork_target_name(state.kind == 2, fanart, &state.stem, &ext);
    Some((dir.join(name), bytes))
}

/// The logo target path for the chosen logo file, if any.
/// Bytes copy verbatim; the extension follows the source.
fn nfo_editor_logo_target(state: &NfoEditorState) -> Option<(PathBuf, Vec<u8>)> {
    let dir = state.base_dir.as_ref()?;
    let ArtworkSource::File(path) = state.logo.as_ref()? else {
        return None;
    };
    let ext = match path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .as_deref()
    {
        Some("png") => "png",
        Some("jpeg") => "jpeg",
        _ => "jpg",
    };
    let name = if state.kind == 2 {
        format!("logo.{ext}")
    } else {
        format!("{}-logo.{ext}", state.stem)
    };
    let bytes = std::fs::read(path).ok()?;
    Some((dir.join(name), bytes))
}

/// Save the editor: write the NFO (UTF-8, XML declaration via
/// the core builder) and any chosen artwork, next to the video
/// under the exact naming rules. Returns the written paths.
fn nfo_editor_save(state: &NfoEditorState) -> Result<Vec<PathBuf>, String> {
    let target = nfo_editor_target(state).ok_or("no target")?;
    let doc = nfo_editor_doc(state);
    std::fs::write(&target, videotag_core::build_nfo(&doc)).map_err(|e| e.to_string())?;
    let mut written = vec![target];
    for fanart in [false, true] {
        if let Some((path, bytes)) = nfo_editor_artwork_target(state, fanart) {
            std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
            written.push(path);
        }
    }
    if let Some((path, bytes)) = nfo_editor_logo_target(state) {
        std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
        written.push(path);
    }
    Ok(written)
}

/// Whether a save would overwrite anything (drives the
/// confirm-before-overwrite step).
fn nfo_editor_would_overwrite(state: &NfoEditorState) -> bool {
    if let Some(target) = nfo_editor_target(state) {
        if target.exists() {
            return true;
        }
    }
    for fanart in [false, true] {
        if let Some((path, _)) = nfo_editor_artwork_target(state, fanart) {
            if path.exists() {
                return true;
            }
        }
    }
    if let Some((path, _)) = nfo_editor_logo_target(state) {
        if path.exists() {
            return true;
        }
    }
    false
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn pick_editor_file(image: bool) -> Option<PathBuf> {
    let dialog = rfd::FileDialog::new();
    if image {
        dialog
            .add_filter("Image", &["jpg", "jpeg", "png"])
            .pick_file()
    } else {
        dialog
            .add_filter(
                "Video / NFO",
                &[
                    "mkv", "mp4", "avi", "mov", "wmv", "ts", "m2ts", "webm", "nfo",
                ],
            )
            .pick_file()
    }
}

struct PickerUi {
    work: usize,
    /// Buffer for the manual platform-ID row at the picker's foot.
    id_input: String,
    /// Platform the picker's ID row will query (the small button
    /// next to the input cycles it).
    id_platform: IdPlatform,
}

struct VideoTagApp {
    lang: Lang,
    show_about: bool,
    show_settings: bool,
    /// Standalone offline NFO editor window + its form state.
    show_nfo_editor: bool,
    nfo_editor: NfoEditorState,
    /// Library cleanup window + its scan state.
    show_cleanup: bool,
    cleanup: CleanupState,
    wants_quit: bool,
    #[cfg(target_os = "macos")]
    native_menu: Option<NativeMenu>,
    #[cfg(target_os = "windows")]
    titlebar_done: bool,
    settings: Settings,
    roots: Vec<PathBuf>,
    works: Vec<Work>,
    rows: Vec<Row>,
    selected: Option<usize>,
    status: String,
    conflict_count: usize,
    picker: Option<PickerUi>,
    /// Manual platform-ID dialog (toolbar): visibility + input buffer.
    show_id_dialog: bool,
    id_input: String,
    /// Platform the ID dialog will query; re-synced from
    /// `last_platform` every time the dialog opens.
    id_platform: IdPlatform,
    /// The platform of the most recent match action (a toolbar
    /// platform button or an applied manual ID). The ID dialogs
    /// default to it. Session state only, not persisted.
    last_platform: IdPlatform,
    /// Save-destination dialog (opened by the 保存修改 toolbar
    /// button): pick an export folder, reuse the last one, or
    /// rename in place — then execution starts (the destination
    /// no longer lives in Settings; `settings.output_dir` just
    /// remembers the last export dir).
    show_save_dialog: bool,
    batch_rx: Option<Receiver<MatchEvent>>,
    batch_running: bool,
    batch_cancel: Arc<AtomicBool>,
    batch_progress: (usize, usize),
    /// File-level batch counts (the status line reports files,
    /// not works: one work can hold hundreds of episodes, and a
    /// "matched 1" for a whole season read as a bug).
    /// `batch_work_rows` maps each job's work to its row count.
    batch_work_rows: HashMap<usize, usize>,
    batch_files_total: usize,
    batch_files_done: usize,
    batch_files_failed: usize,
    /// Works skipped by the current/last batch because their
    /// titles cannot be searched (reported separately, never as
    /// failures).
    batch_unrecognized: usize,
    /// Match results stashed by the running batch, applied
    /// afterwards by the apply pass (see `PendingResult`).
    pending_results: Vec<PendingResult>,
    /// The post-match apply pass, while it runs.
    apply: Option<ApplyState>,
    /// Current phase line for the match progress modal (what
    /// the matcher is doing inside the current work).
    match_phase: String,
    enrich_rx: Option<Receiver<EnrichDone>>,
    probe_rx: Option<Receiver<ProbeEvent>>,
    /// Files waiting for a media-probe slot (one batch runs at a
    /// time; see `maybe_start_probe`).
    probe_pending: Vec<PathBuf>,
    /// Path → row index for probe results, rebuilt only when
    /// the row set changes (`row_index_dirty`): a fresh build
    /// per poll on a big library was its own freeze source.
    row_index: HashMap<PathBuf, usize>,
    row_index_dirty: bool,
    scan_rx: Option<Receiver<ScanEvent>>,
    /// Roots waiting for their background scan (one runs at a
    /// time; see `maybe_start_scan`). Scanning used to run on
    /// the UI thread, which froze the window on big libraries.
    scan_pending: Vec<PathBuf>,
    /// The root the running scan is working on (duplicate check
    /// and status line).
    scan_current: Option<PathBuf>,
    /// Set by `clear_list` so a scan that finishes afterwards
    /// drops its results instead of repopulating the list.
    scan_cancel: Arc<AtomicBool>,
    /// Filesystem existence results for preview targets, cached
    /// across preview refreshes (see `conflicting_kinds`).
    target_exists_cache: HashMap<PathBuf, bool>,
    /// How many rows aim at each preview target (lowercased
    /// path key): the duplicate-conflict counts, rebuilt by
    /// `refresh_previews` and kept in sync by
    /// `refresh_work_previews`.
    target_counts: HashMap<String, usize>,
    exec_rx: Option<Receiver<ExecEvent>>,
    exec_running: bool,
    exec_progress: (usize, usize),
    /// New file name of the row currently being moved (for the
    /// progress modal), plus running success/failure counts.
    exec_current: String,
    exec_ok: usize,
    exec_failed: usize,
    /// Byte progress of the file currently being copied
    /// (landed bytes / total bytes), for the modal's second bar.
    exec_file_done: u64,
    exec_file_total: u64,
    /// Extra top margin for text fields, calibrated once from the
    /// loaded fonts (same fix as MusicTag: some fonts place their
    /// ink above the line-box center).
    field_margin_top: i8,
    skew_measured: bool,
}

impl Default for VideoTagApp {
    fn default() -> Self {
        let lang = detect_lang();
        Self {
            lang,
            show_about: false,
            show_settings: false,
            show_nfo_editor: false,
            show_cleanup: false,
            cleanup: CleanupState::default(),
            nfo_editor: NfoEditorState::default(),
            wants_quit: false,
            #[cfg(target_os = "macos")]
            native_menu: None,
            #[cfg(target_os = "windows")]
            titlebar_done: false,
            settings: load_settings(),
            roots: Vec::new(),
            works: Vec::new(),
            rows: Vec::new(),
            selected: None,
            status: t(
                lang,
                "添加装有电影或电视剧的目录开始。",
                "Add a folder of movies or shows to start.",
            )
            .to_string(),
            conflict_count: 0,
            picker: None,
            show_id_dialog: false,
            id_input: String::new(),
            id_platform: IdPlatform::Tmdb,
            last_platform: IdPlatform::Tmdb,
            show_save_dialog: false,
            batch_rx: None,
            batch_running: false,
            batch_cancel: Arc::new(AtomicBool::new(false)),
            batch_progress: (0, 0),
            batch_work_rows: HashMap::new(),
            batch_files_total: 0,
            batch_files_done: 0,
            batch_files_failed: 0,
            batch_unrecognized: 0,
            pending_results: Vec::new(),
            apply: None,
            match_phase: String::new(),
            enrich_rx: None,
            probe_rx: None,
            probe_pending: Vec::new(),
            row_index: HashMap::new(),
            row_index_dirty: true,
            scan_rx: None,
            scan_pending: Vec::new(),
            scan_current: None,
            scan_cancel: Arc::new(AtomicBool::new(false)),
            target_exists_cache: HashMap::new(),
            target_counts: HashMap::new(),
            exec_rx: None,
            exec_running: false,
            exec_progress: (0, 0),
            exec_current: String::new(),
            exec_ok: 0,
            exec_failed: 0,
            exec_file_done: 0,
            exec_file_total: 0,
            field_margin_top: 2,
            skew_measured: false,
        }
    }
}

impl VideoTagApp {
    /// Queue a library root for scanning. The scan itself runs
    /// on a background thread (`maybe_start_scan` / `poll_scan`)
    /// — it used to run inline here, and walking + parsing a
    /// large library on the UI thread froze the window (Windows
    /// flagged it "not responding", and a junction cycle in the
    /// tree could overflow the stack and crash outright).
    fn add_root(&mut self, root: PathBuf) {
        if self.roots.contains(&root)
            || self.scan_pending.contains(&root)
            || self.scan_current.as_ref() == Some(&root)
        {
            self.status = t(
                self.lang,
                "这个目录已经添加过了。",
                "That folder is already added.",
            )
            .to_string();
            return;
        }
        self.scan_pending.push(root);
        self.maybe_start_scan();
    }

    /// Start scanning the next queued root, if none is running.
    fn maybe_start_scan(&mut self) {
        if self.scan_rx.is_some() || self.scan_pending.is_empty() {
            return;
        }
        let root = self.scan_pending.remove(0);
        self.scan_cancel.store(false, Ordering::Relaxed);
        let cancel = self.scan_cancel.clone();
        let (tx, rx) = channel();
        self.scan_rx = Some(rx);
        self.status = format!(
            "{} {}…",
            t(self.lang, "正在扫描", "Scanning"),
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| root.to_string_lossy().into_owned())
        );
        self.scan_current = Some(root.clone());
        std::thread::spawn(move || {
            let (works, rows) = scan_root(&root);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(ScanEvent::Done { root, works, rows });
            }
        });
    }

    /// Collect a finished background scan, merge it into the
    /// list, and kick off the next queued root.
    fn poll_scan(&mut self, ctx: &egui::Context) {
        let mut event: Option<ScanEvent> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.scan_rx {
            match rx.try_recv() {
                Ok(ev) => event = Some(ev),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    disconnected = true;
                }
            }
        }
        if disconnected {
            self.scan_rx = None;
            self.scan_current = None;
        }
        if let Some(ScanEvent::Done { root, works, rows }) = event {
            self.scan_rx = None;
            self.scan_current = None;
            self.apply_scanned_root(root, works, rows);
        }
        if self.scan_rx.is_none() {
            self.maybe_start_scan();
        }
        if self.scan_rx.is_some() {
            ctx.request_repaint();
        }
    }

    /// Merge one root's scan results into the list (the part of
    /// the old `add_root` that ran after `scan_root` returned).
    fn apply_scanned_root(&mut self, root: PathBuf, new_works: Vec<Work>, mut new_rows: Vec<Row>) {
        if new_rows.is_empty() {
            self.status = t(
                self.lang,
                "这个目录里没找到视频文件。",
                "No video files found in that folder.",
            )
            .to_string();
            return;
        }
        let count = new_rows.len();
        let base = self.works.len();
        for row in new_rows.iter_mut() {
            row.work += base;
        }
        // Probe the new files' streams in the background so their
        // previews can carry real format tags even when the file
        // name says nothing (`01.mkv`). EVERY row is probed —
        // probing only reads headers, and small files are exactly
        // the ones whose names carry no tech tokens; skipping
        // them left whole packs of small episodes with no audio/
        // video info at all.
        let probe_paths: Vec<PathBuf> = new_rows.iter().map(|r| r.path.clone()).collect();
        self.roots.push(root);
        self.works.extend(new_works);
        self.rows.extend(new_rows);
        self.row_index_dirty = true;
        // The count that matters is the list's total: roots are
        // applied one scan at a time (a multi-folder drop is
        // several roots), and reporting only the LAST root's
        // files made the status read "1 file" for a full list
        // whenever each folder held a single movie.
        let total = self.rows.len();
        self.status = if total > count {
            format!(
                "{} {count} {}，{} {total} {}",
                t(self.lang, "已添加", "Added"),
                t(self.lang, "个文件", "file(s)"),
                t(self.lang, "列表共", "list total"),
                t(self.lang, "个文件。", "file(s).")
            )
        } else {
            format!(
                "{} {count} {}",
                t(self.lang, "已添加", "Added"),
                t(self.lang, "个文件。", "files.")
            )
        };
        self.refresh_previews();
        self.enqueue_probe(probe_paths);
    }

    /// Queue files for media probing and kick off a batch when
    /// none is running.
    fn enqueue_probe(&mut self, paths: Vec<PathBuf>) {
        self.probe_pending.extend(paths);
        self.maybe_start_probe();
    }

    /// Start one probe batch over the pending files: at most
    /// three `ffmpeg -i` runs at a time, results arriving over a
    /// channel like the matcher's.
    fn maybe_start_probe(&mut self) {
        if self.probe_rx.is_some() || self.probe_pending.is_empty() {
            return;
        }
        let paths = std::mem::take(&mut self.probe_pending);
        let (tx, rx) = channel();
        self.probe_rx = Some(rx);
        let ffmpeg = ffmpeg_path();
        std::thread::spawn(move || {
            let queue = Arc::new(Mutex::new(VecDeque::from(paths)));
            let mut workers = Vec::new();
            for _ in 0..3 {
                let queue = queue.clone();
                let tx = tx.clone();
                let ffmpeg = ffmpeg.clone();
                workers.push(std::thread::spawn(move || loop {
                    let next = queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some(path) = next else { break };
                    let tags = probe_one(&ffmpeg, &path);
                    if tx.send(ProbeEvent::Done { path, tags }).is_err() {
                        break;
                    }
                }));
            }
            for w in workers {
                let _ = w.join();
            }
        });
    }

    fn poll_probe(&mut self, ctx: &egui::Context) {
        let mut events: Vec<ProbeEvent> = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.probe_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.probe_rx = None;
        }
        let mut touched: HashSet<usize> = HashSet::new();
        if !events.is_empty() {
            // Path → row index, rebuilt only when the row set
            // changed: a fresh build per poll on a big library
            // was its own freeze source.
            if self.row_index_dirty {
                self.row_index = self
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (r.path.clone(), i))
                    .collect();
                self.row_index_dirty = false;
            }
            for ev in events {
                let ProbeEvent::Done { path, tags } = ev;
                if tags.is_empty() {
                    continue; // probe failed / no ffmpeg: keep the fallback
                }
                if let Some(&i) = self.row_index.get(&path) {
                    let row = &mut self.rows[i];
                    if row.media_tags.as_deref() != Some(tags.as_slice()) {
                        row.media_tags = Some(tags);
                        touched.insert(row.work);
                    }
                }
            }
        }
        // Refresh only the works whose files actually gained
        // tags: a full preview rebuild per poll is what made
        // the window feel frozen while probes streamed in.
        if touched.len() > 8 {
            self.refresh_previews();
        } else {
            for w in touched {
                self.refresh_work_previews(w);
            }
        }
        if self.probe_rx.is_none() {
            self.maybe_start_probe();
        }
        if self.probe_rx.is_some() {
            ctx.request_repaint();
        }
    }

    /// Adding a directory starts from a clean list: one batch
    /// at a time — old rows must not linger into the next
    /// folder's work. View-only: no file is touched.
    /// In-flight probe results for vanished paths are ignored by
    /// `poll_probe`, so clearing mid-probe is safe.
    fn clear_list(&mut self) {
        self.rows.clear();
        self.works.clear();
        self.roots.clear();
        self.selected = None;
        self.picker = None;
        self.probe_pending.clear();
        // A scan still running for the cleared list drops its
        // results (cancel flag), and queued roots never start.
        self.scan_pending.clear();
        self.scan_cancel.store(true, Ordering::Relaxed);
        self.scan_rx = None;
        self.scan_current = None;
        self.target_exists_cache.clear();
        self.row_index_dirty = true;
        self.conflict_count = 0;
        self.batch_unrecognized = 0;
    }

    fn pick_root_dialog(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                self.clear_list();
                self.add_root(dir);
            }
        }
    }

    fn any_checked(&self) -> bool {
        self.rows.iter().any(|r| r.checked)
    }

    /// A background batch (matching or executing) is running:
    /// actions that would move, remove or re-match rows wait.
    fn busy(&self) -> bool {
        self.batch_running
            || self.apply.is_some()
            || self.exec_running
            || self.scan_rx.is_some()
            || !self.scan_pending.is_empty()
    }

    /// Execute the checked, previewed, conflict-free rows: move
    /// each video (and its subtitles) to its absolute target —
    /// under the output folder when one is set, else in place.
    /// Jobs are captured up front and run on a background thread;
    /// see `move_file` for how a move stays server-side whenever
    /// the files allow it.
    fn start_execute(&mut self) {
        if self.busy() {
            return;
        }
        // Emptied-source-folder cleanup follows the setting in
        // both modes: in-place renames and moves to an output
        // folder alike leave the old folders behind otherwise,
        // and the user had to sweep them with Library Cleanup
        // after every run.
        let cleanup = self.settings.delete_empty_dirs;
        let mut jobs: Vec<ExecJob> = Vec::new();
        // TV works get their tvshow.nfo handled once, by the
        // first executed row of the work.
        let mut tvshow_handled: HashSet<usize> = HashSet::new();
        for row in &self.rows {
            if !(row.checked && row.preview.is_some() && !row.conflict) {
                continue;
            }
            let Some(video_dst) = row_target(row, &self.settings) else {
                continue;
            };
            let subs = row
                .subtitles
                .iter()
                .map(|s| (s.clone(), subtitle_target(s, &row.path, &video_dst)))
                .collect();
            // TV episode rows: only the per-episode NFO follows
            // (show artwork lives at show level, handled once
            // per work below — never as per-episode -poster /
            // -fanart copies).
            let row_is_episode = row.parsed.episode.is_some();
            let mut comps: Vec<(PathBuf, PathBuf)> = row
                .companions
                .iter()
                .filter(|c| !row_is_episode || companion_kind(c) == Some(CompanionKind::Nfo))
                .map(|c| (c.clone(), companion_target(c, &row.path, &video_dst)))
                .collect();
            // Companion generation/downloads: TMDB-matched works
            // only, and only what is actually missing — an
            // existing companion following the rename, or a file
            // already at the target, is never overwritten.
            let work = &self.works[row.work];
            let cand = work.matched();
            // Companion generation covers TMDB, TVDB and
            // Bangumi matches alike — each source fills the
            // fields it has (Bangumi: poster, no backdrop or
            // logo), and the builders write only what exists.
            let gen_cand = cand.filter(|c| {
                self.settings.companion_files
                    && matches!(
                        c.source,
                        IdPlatform::Tmdb | IdPlatform::Tvdb | IdPlatform::Bangumi
                    )
            });
            let dst_stem = video_dst
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let dst_dir = video_dst
                .parent()
                .map(|p| p.to_path_buf())
                .unwrap_or_default();
            let mut nfo_write = None;
            let mut poster_download = None;
            let mut fanart_download = None;
            let mut logo_download = None;
            let mut tvshow_follow = None;
            let mut tvshow_write = None;
            let mut show_poster_follow = None;
            let mut show_fanart_follow = None;
            let mut show_logo_follow = None;
            let mut show_poster_download = None;
            let mut show_fanart_download = None;
            let mut show_logo_download = None;
            if let Some(cand) = gen_cand {
                if !has_companion(row, CompanionKind::Nfo) {
                    let nfo_dst = dst_dir.join(videotag_core::companion_nfo_name(&dst_stem));
                    if !nfo_dst.exists() {
                        let content = match (row.parsed.season, row.parsed.episode) {
                            (Some(season), Some(episode)) if cand.media_type == MediaType::Tv => {
                                let (ep_title, ep_air) = episode_info_of(work, season, episode);
                                let overview = episode_overview_of(work, season, episode)
                                    .unwrap_or_else(|| cand.overview.clone());
                                videotag_core::build_episode_nfo(&videotag_core::NfoEpisode {
                                    title: ep_title.unwrap_or_else(|| format!("第 {episode} 集")),
                                    show_title: cand.title.clone(),
                                    season,
                                    episode,
                                    overview,
                                    air_date: ep_air,
                                    vote_average: cand.vote_average,
                                    vote_count: cand.vote_count,
                                    provider_show_id: cand.id,
                                    provider: provider_key(cand.source).to_string(),
                                })
                            }
                            _ => videotag_core::build_movie_nfo(&nfo_work_of(cand)),
                        };
                        nfo_write = Some((nfo_dst, content));
                    }
                }
                // Per-video-stem artwork is a MOVIE layout.
                // TV works get show-level poster.jpg / fanart.jpg
                // once per work instead (see the tvshow block).
                if cand.media_type != MediaType::Tv {
                    for (kind, url_of, path_of, name_of, slot) in [
                        (
                            CompanionKind::Poster,
                            videotag_sources::poster_url as fn(&str) -> Option<String>,
                            (|c: &Candidate| &c.poster_path) as fn(&Candidate) -> &String,
                            videotag_core::companion_poster_name as fn(&str) -> String,
                            &mut poster_download,
                        ),
                        (
                            CompanionKind::Fanart,
                            videotag_sources::backdrop_url as fn(&str) -> Option<String>,
                            (|c: &Candidate| &c.backdrop_path) as fn(&Candidate) -> &String,
                            videotag_core::companion_fanart_name as fn(&str) -> String,
                            &mut fanart_download,
                        ),
                        (
                            CompanionKind::Logo,
                            videotag_sources::logo_url as fn(&str) -> Option<String>,
                            (|c: &Candidate| &c.logo_path) as fn(&Candidate) -> &String,
                            videotag_core::companion_logo_name as fn(&str) -> String,
                            &mut logo_download,
                        ),
                    ] {
                        let dst = dst_dir.join(name_of(&dst_stem));
                        let Some(url) = url_of(path_of(cand)) else {
                            continue;
                        };
                        let existing: Vec<PathBuf> = row
                            .companions
                            .iter()
                            .filter(|c| companion_kind(c) == Some(kind))
                            .cloned()
                            .collect();
                        if existing.is_empty() && !dst.exists() {
                            *slot = Some((url, dst, Vec::new(), false));
                        } else if self.settings.overwrite_images {
                            // Re-match overwrite: the old image of
                            // this kind does not follow the rename;
                            // the fresh download replaces it (its
                            // source path becomes a stale copy to
                            // remove once the download lands — it
                            // may carry a different extension).
                            comps.retain(|(src, _)| companion_kind(src) != Some(kind));
                            let stale: Vec<PathBuf> =
                                existing.into_iter().filter(|p| *p != dst).collect();
                            *slot = Some((url, dst, stale, true));
                        }
                    }
                }
            }
            // tvshow.nfo: once per TV work, into the target work
            // folder (the Season folder's parent). An existing
            // one follows; a missing one is generated for a
            // matched work when the setting is on.
            if cand.map(|c| c.media_type) == Some(MediaType::Tv) && tvshow_handled.insert(row.work)
            {
                if let Some(work_dir) = video_dst.parent().and_then(|p| p.parent()) {
                    let tvshow_dst = work_dir.join(videotag_core::TVSHOW_NFO_NAME);
                    if let Some(src) = find_tvshow_nfo(&row.path) {
                        tvshow_follow = Some((src, tvshow_dst));
                    } else if let Some(cand) = gen_cand {
                        if !tvshow_dst.exists() {
                            tvshow_write = Some((
                                tvshow_dst,
                                videotag_core::build_tvshow_nfo(&nfo_work_of(cand)),
                            ));
                        }
                    }
                    // Show-level artwork, once per work: an
                    // existing poster.jpg / fanart.jpg in the
                    // source work root follows; a missing one is
                    // downloaded from TMDB (TMDB matches only).
                    for (name, url_of, path_of, follow_slot, dl_slot) in [
                        (
                            videotag_core::SHOW_POSTER_NAME,
                            videotag_sources::poster_url as fn(&str) -> Option<String>,
                            (|c: &Candidate| &c.poster_path) as fn(&Candidate) -> &String,
                            &mut show_poster_follow,
                            &mut show_poster_download,
                        ),
                        (
                            videotag_core::SHOW_FANART_NAME,
                            videotag_sources::backdrop_url as fn(&str) -> Option<String>,
                            (|c: &Candidate| &c.backdrop_path) as fn(&Candidate) -> &String,
                            &mut show_fanart_follow,
                            &mut show_fanart_download,
                        ),
                        (
                            videotag_core::SHOW_LOGO_NAME,
                            videotag_sources::logo_url as fn(&str) -> Option<String>,
                            (|c: &Candidate| &c.logo_path) as fn(&Candidate) -> &String,
                            &mut show_logo_follow,
                            &mut show_logo_download,
                        ),
                    ] {
                        let dst = work_dir.join(name);
                        if let Some(src) = find_show_level_file(&row.path, name) {
                            // Overwrite setting + a TMDB image:
                            // download fresh instead of following
                            // (the old file is stale once it lands,
                            // unless it IS the target).
                            let fresh = if self.settings.overwrite_images {
                                gen_cand.and_then(|cand| url_of(path_of(cand)))
                            } else {
                                None
                            };
                            if let Some(url) = fresh {
                                let stale = if src != dst {
                                    vec![src.clone()]
                                } else {
                                    Vec::new()
                                };
                                *dl_slot = Some((url, dst, stale, true));
                            } else {
                                *follow_slot = Some((src, dst));
                            }
                        } else if let Some(cand) = gen_cand {
                            if !dst.exists() {
                                if let Some(url) = url_of(path_of(cand)) {
                                    *dl_slot = Some((url, dst, Vec::new(), false));
                                }
                            }
                        }
                    }
                }
            }
            let cleanup_dirs = if cleanup {
                emptied_dir_candidates(&row.path, &row.root)
            } else {
                Vec::new()
            };
            jobs.push(ExecJob {
                src: row.path.clone(),
                video_dst,
                subs,
                comps,
                nfo_write,
                poster_download,
                fanart_download,
                logo_download,
                tvshow_follow,
                tvshow_write,
                show_poster_follow,
                show_fanart_follow,
                show_logo_follow,
                show_poster_download,
                show_fanart_download,
                show_logo_download,
                cleanup_dirs,
            });
        }
        if jobs.is_empty() {
            self.status = t(
                self.lang,
                "没有可执行的文件：先匹配出无冲突的预览并勾选。",
                "Nothing to execute: rows need a conflict-free preview and a check mark.",
            )
            .to_string();
            return;
        }
        let total = jobs.len();
        let (tx, rx) = channel();
        self.exec_rx = Some(rx);
        self.exec_running = true;
        self.exec_progress = (0, total);
        self.exec_current = String::new();
        self.exec_ok = 0;
        self.exec_failed = 0;
        self.exec_file_done = 0;
        self.exec_file_total = 0;
        let lang = self.lang;
        // Byte-progress watcher: while a row's copy runs, this
        // thread stats the growing target file a few times a
        // second and reports landed bytes. Counting rows alone
        // made a multi-GB file look frozen for minutes — the
        // bytes are the truth.
        let watch: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let watch_active = Arc::new(AtomicBool::new(true));
        let watch2 = Arc::clone(&watch);
        let watch_active2 = Arc::clone(&watch_active);
        let tx_watch = tx.clone();
        std::thread::spawn(move || {
            let mut last = u64::MAX;
            while watch_active2.load(Ordering::Relaxed) {
                std::thread::sleep(std::time::Duration::from_millis(400));
                let dst = watch2.lock().unwrap().clone();
                if let Some(dst) = dst {
                    let done = std::fs::metadata(&dst).map(|m| m.len()).unwrap_or(0);
                    if done != last {
                        last = done;
                        if tx_watch.send(ExecEvent::FileProgress { done }).is_err() {
                            return;
                        }
                    }
                }
            }
        });
        std::thread::spawn(move || {
            let (mut done, mut failed) = (0usize, 0usize);
            let mut cleanup_all: Vec<PathBuf> = Vec::new();
            for job in &jobs {
                let name = job
                    .video_dst
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let bytes = std::fs::metadata(&job.src).map(|m| m.len()).unwrap_or(0);
                *watch.lock().unwrap() = Some(job.video_dst.clone());
                if tx.send(ExecEvent::RowStarted { name, bytes }).is_err() {
                    watch_active.store(false, Ordering::Relaxed);
                    return;
                }
                let result = execute_one(job, lang);
                *watch.lock().unwrap() = None;
                match result.outcome {
                    ExecOutcome::Done => done += 1,
                    _ => failed += 1,
                }
                cleanup_all.extend(job.cleanup_dirs.iter().cloned());
                if tx.send(ExecEvent::RowFinished(result)).is_err() {
                    watch_active.store(false, Ordering::Relaxed);
                    return;
                }
            }
            watch_active.store(false, Ordering::Relaxed);
            // Directories the moves left empty: deepest first.
            // `remove_dir` only succeeds on truly empty folders,
            // so anything still holding files is left alone.
            cleanup_all.sort();
            cleanup_all.dedup();
            cleanup_all.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
            let mut cleaned = 0usize;
            for dir in cleanup_all {
                if std::fs::remove_dir(dir).is_ok() {
                    cleaned += 1;
                }
            }
            let _ = tx.send(ExecEvent::Finished {
                done,
                failed,
                cleaned,
            });
        });
        self.status = t(self.lang, "开始执行…", "Executing…").to_string();
    }

    fn poll_execute(&mut self, ctx: &egui::Context) {
        let mut events: Vec<ExecEvent> = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.exec_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.exec_rx = None;
            self.exec_running = false;
            self.exec_current = String::new();
        }
        let output_dir = self.settings.output_dir.clone();
        for ev in events {
            match ev {
                ExecEvent::RowStarted { name, bytes } => {
                    self.exec_current = name;
                    self.exec_file_total = bytes;
                    self.exec_file_done = 0;
                }
                ExecEvent::FileProgress { done } => {
                    // Monotonic: a stat racing a rename can
                    // briefly read a stale smaller size.
                    if done > self.exec_file_done {
                        self.exec_file_done = if self.exec_file_total > 0 {
                            done.min(self.exec_file_total)
                        } else {
                            done
                        };
                    }
                }
                ExecEvent::RowFinished(result) => {
                    self.exec_progress.0 += 1;
                    self.exec_file_done = self.exec_file_total;
                    match &result.outcome {
                        ExecOutcome::Done => self.exec_ok += 1,
                        _ => self.exec_failed += 1,
                    }
                    if let Some(row) = self.rows.iter_mut().find(|r| r.path == result.src) {
                        match &result.outcome {
                            ExecOutcome::Failed(msg) => {
                                row.exec_error = Some(msg.clone());
                            }
                            outcome => {
                                row.path = result.video_dst.clone();
                                row.name = result
                                    .video_dst
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default();
                                row.subtitles = result.subs_dst.clone();
                                row.companions = result.comps_dst.clone();
                                row.preview = None;
                                row.conflict = false;
                                row.conflict_kind = None;
                                row.done = true;
                                row.checked = false;
                                if let Some(base) = &output_dir {
                                    row.root = base.clone();
                                }
                                row.exec_error = match outcome {
                                    ExecOutcome::Partial(msg) => Some(msg.clone()),
                                    _ => None,
                                };
                            }
                        }
                    }
                    self.status = format!(
                        "{} {}/{}",
                        t(self.lang, "执行中…", "Executing…"),
                        self.exec_progress.0,
                        self.exec_progress.1
                    );
                }
                ExecEvent::Finished {
                    done,
                    failed,
                    cleaned,
                } => {
                    self.exec_running = false;
                    self.exec_rx = None;
                    self.exec_current = String::new();
                    self.status = format!(
                        "{} {}，{} {}",
                        t(self.lang, "执行完成：成功", "Done: succeeded"),
                        done,
                        t(self.lang, "失败", "failed"),
                        failed
                    );
                    if cleaned > 0 {
                        self.status.push_str(&format!(
                            "{} {} {}",
                            t(self.lang, "，顺带删除空目录", ", removed"),
                            cleaned,
                            t(self.lang, "个", " empty folder(s)")
                        ));
                    }
                    // A successful save empties the list: rows
                    // that fully landed
                    // leave. Failed rows stay untouched, and so
                    // do partial rows (video landed, a subtitle
                    // did not) — their error still needs eyes.
                    let before = self.rows.len();
                    self.rows.retain(|r| !(r.done && r.exec_error.is_none()));
                    if self.rows.len() != before {
                        self.prune_after_row_removal();
                    }
                    self.refresh_previews();
                }
            }
        }
        if self.exec_running {
            ctx.request_repaint();
        }
    }

    /// Modal progress window shown while a save executes.
    /// Cross-volume saves can be slow, and the status-bar
    /// counter alone left the app
    /// looking hung. The Modal's backdrop blocks input to the
    /// rest of the UI until the run finishes; the window shows
    /// the progress bar, the counts so far, and the file being
    /// moved right now. It closes itself when execution ends.
    fn exec_progress_modal(&self, ctx: &egui::Context) {
        let lang = self.lang;
        let (done, total) = self.exec_progress;
        let frac = if total > 0 {
            done as f32 / total as f32
        } else {
            0.0
        };
        egui::Modal::new(egui::Id::new("exec_progress")).show(ctx, |ui| {
            ui.set_width(520.0);
            // Generous inner margin: with the bare default frame
            // the content sat right against the modal's edges
            // and felt cramped — same breathing-room fix as
            // the settings window.
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(20, 18))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(t(lang, "正在保存…", "Saving…"));
                    });
                    ui.add_space(14.0);
                    progress_bar_ink(ui, frac, &format!("{done} / {total}"));
                    ui.add_space(12.0);
                    if self.exec_current.is_empty() {
                        ui.label(" ");
                    } else {
                        ui.add(egui::Label::new(self.exec_current.as_str()).truncate());
                    }
                    if self.exec_file_total > 0 {
                        ui.add_space(10.0);
                        let file_frac = self.exec_file_done as f32 / self.exec_file_total as f32;
                        progress_bar_ink(
                            ui,
                            file_frac,
                            &format!(
                                "{} / {}",
                                fmt_bytes(self.exec_file_done),
                                fmt_bytes(self.exec_file_total)
                            ),
                        );
                    }
                    ui.add_space(10.0);
                    ui.label(format!(
                        "{} {} · {} {}",
                        t(lang, "成功", "Succeeded"),
                        self.exec_ok,
                        t(lang, "失败", "failed"),
                        self.exec_failed
                    ));
                });
        });
    }

    /// Modal progress window shown while a match batch runs
    /// (the v0.1.7 design, replacing the live waterfall): the
    /// list behind it is not touched at all until the batch
    /// finishes, so during matching the UI thread does nothing
    /// but spin this dialog — no per-result preview refreshes,
    /// no filesystem stats — and the app stays responsive on
    /// big libraries and slow shares. When the batch ends the
    /// modal closes and the apply pass fills the list in (see
    /// `ApplyState`). The Stop button cancels the batch;
    /// results already in are still applied.
    fn match_progress_modal(&self, ctx: &egui::Context) {
        let lang = self.lang;
        let files_done = self.batch_files_done + self.batch_files_failed;
        let files_total = self.batch_files_total;
        let frac = if files_total > 0 {
            files_done as f32 / files_total as f32
        } else {
            0.0
        };
        let cancel = self.batch_cancel.clone();
        egui::Modal::new(egui::Id::new("match_progress")).show(ctx, |ui| {
            ui.set_width(520.0);
            egui::Frame::new()
                .inner_margin(egui::Margin::symmetric(20, 18))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!(
                            "{} {}…",
                            t(lang, "正在在线匹配", "Matching online"),
                            platform_label(self.last_platform)
                        ));
                    });
                    ui.add_space(14.0);
                    progress_bar_ink(
                        ui,
                        frac,
                        &format!("{} {files_done} / {files_total}", t(lang, "文件", "Files")),
                    );
                    ui.add_space(12.0);
                    if self.match_phase.is_empty() {
                        ui.label(" ");
                    } else {
                        ui.add(egui::Label::new(self.match_phase.as_str()).truncate());
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{} {} · {} {}",
                            t(lang, "成功", "Matched"),
                            self.batch_files_done,
                            t(lang, "失败", "failed"),
                            self.batch_files_failed
                        ));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(t(lang, "停止", "Stop")).clicked() {
                                cancel.store(true, Ordering::Relaxed);
                            }
                        });
                    });
                });
        });
    }

    /// Shared tidy-up after rows leave the list (manual removal,
    /// the post-save clear): drop the picker and selection, remap
    /// work indices to the surviving works, and forget roots
    /// whose rows are all gone — a root that stays registered
    /// with an empty list makes re-adding that directory bounce
    /// off the duplicate check.
    fn prune_after_row_removal(&mut self) {
        self.picker = None;
        self.selected = None;
        // Remap work indices to the surviving works, in row order.
        let mut remap: HashMap<usize, usize> = HashMap::new();
        for row in self.rows.iter() {
            let next = remap.len();
            remap.entry(row.work).or_insert(next);
        }
        let mut order: Vec<(usize, usize)> = remap.iter().map(|(old, new)| (*new, *old)).collect();
        order.sort();
        let mut old: Vec<Option<Work>> = self.works.drain(..).map(Some).collect();
        self.works = order
            .into_iter()
            .map(|(_, old_idx)| old[old_idx].take().expect("work present"))
            .collect();
        for row in self.rows.iter_mut() {
            row.work = remap[&row.work];
        }
        self.roots = roots_in_use(&self.roots, &self.rows);
    }

    /// Remove all checked rows; works left without rows go away too.
    fn remove_checked(&mut self) {
        let before = self.rows.len();
        self.rows.retain(|r| !r.checked);
        self.row_index_dirty = true;
        let removed = before - self.rows.len();
        if removed == 0 {
            return;
        }
        self.prune_after_row_removal();
        self.status = format!("{} {removed}", t(self.lang, "已移除", "Removed"));
        self.refresh_previews();
    }

    fn seasons_of(&self, work: usize) -> Vec<u32> {
        let mut seasons: Vec<u32> = self
            .rows
            .iter()
            .filter(|r| r.work == work)
            .filter_map(|r| r.parsed.season)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        seasons.sort_unstable();
        seasons
    }

    /// Batch-match every checked work on ONE platform — the one
    /// whose toolbar button was clicked. A work carrying that
    /// platform's id is looked up directly; anything else is
    /// title-searched on that platform only. There is no
    /// cross-platform fallback.
    fn start_match(&mut self, platform: IdPlatform) {
        if self.busy() {
            return;
        }
        self.last_platform = platform;
        self.batch_unrecognized = 0;
        // TMDB without a key keeps the old guidance behavior;
        // the TVDB button is greyed out without a key, so this
        // is only a belt-and-braces guard for it.
        if platform == IdPlatform::Tmdb && self.settings.api_key.trim().is_empty() {
            self.show_settings = true;
            self.status = t(
                self.lang,
                "先在设置里填 TMDB API Key 才能在线匹配。",
                "Add your TMDB API key in Settings to match online.",
            )
            .to_string();
            return;
        }
        if platform == IdPlatform::Tvdb && self.settings.tvdb_api_key.trim().is_empty() {
            return;
        }
        let mut jobs: Vec<WorkJob> = Vec::new();
        let mut unrecognized = 0usize;
        // One pass to find the works with checked rows (the
        // per-work row scan this replaces was O(works × rows)).
        let checked_works: HashSet<usize> = self
            .rows
            .iter()
            .filter(|r| r.checked)
            .map(|r| r.work)
            .collect();
        for (idx, work) in self.works.iter().enumerate() {
            if !checked_works.contains(&idx) {
                continue;
            }
            let pinned_id = work.parsed.id_for(platform);
            // Never search a meaningless title: the catalogue
            // would happily return some unrelated movie for "01"
            // and the batch would report it as a success. A work
            // pinned with THIS platform's id needs no title.
            if pinned_id.is_none() && videotag_core::is_unsearchable_title(&work.parsed.title) {
                unrecognized += 1;
                continue;
            }
            jobs.push(WorkJob {
                work: idx,
                title: work.parsed.title.clone(),
                year: work.parsed.year.map(|y| y as i32),
                pinned_id,
                is_tv: work.is_tv,
                seasons: {
                    let mut seasons = self.seasons_of(idx);
                    // Episode files without a season marker
                    // (`第01集`, `- 01`) belong to season 1 —
                    // fetch that list so their titles resolve
                    // during the match already.
                    if seasons.is_empty()
                        && self
                            .rows
                            .iter()
                            .any(|r| r.work == idx && r.parsed.episode.is_some())
                    {
                        seasons.push(1);
                    }
                    seasons
                },
            });
        }
        self.batch_unrecognized = unrecognized;
        for job in &jobs {
            if let Some(w) = self.works.get_mut(job.work) {
                w.needs_confirm = false;
            }
        }
        if jobs.is_empty() {
            self.status = if unrecognized > 0 {
                match self.lang {
                    Lang::Zh => {
                        format!("无法识别 {unrecognized} 个作品（标题无意义），已跳过。")
                    }
                    Lang::En => {
                        format!("{unrecognized} unrecognized work(s): meaningless titles, skipped.")
                    }
                }
            } else {
                t(self.lang, "没有勾选任何文件。", "Nothing is checked.").to_string()
            };
            return;
        }
        self.run_match_jobs(jobs, platform);
    }

    /// Send a prepared set of jobs to the background matcher
    /// (shared by the batch matcher and manual-ID matching).
    fn run_match_jobs(&mut self, jobs: Vec<WorkJob>, platform: IdPlatform) {
        let total = jobs.len();
        for job in &jobs {
            if let Some(w) = self.works.get_mut(job.work) {
                w.searching = true;
                w.failed = false;
                w.fail_reason = None;
            }
        }
        // File-level accounting for the batch (see the field
        // docs): rows per job work, counted in one pass.
        self.batch_work_rows.clear();
        for row in &self.rows {
            *self.batch_work_rows.entry(row.work).or_default() += 1;
        }
        self.batch_files_total = jobs
            .iter()
            .map(|j| self.batch_work_rows.get(&j.work).copied().unwrap_or(0))
            .sum();
        self.batch_files_done = 0;
        self.batch_files_failed = 0;
        let (tx, rx) = channel();
        self.batch_rx = Some(rx);
        self.batch_running = true;
        self.pending_results.clear();
        self.match_phase = String::new();
        self.batch_progress = (0, total);
        self.batch_cancel.store(false, Ordering::Relaxed);
        let cancel = self.batch_cancel.clone();
        let cfg = SourceConfig::from_settings(&self.settings, self.lang);
        let lang = self.lang;
        std::thread::spawn(move || {
            let (mut matched, mut failed) = (0, 0);
            for job in &jobs {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let _ = tx.send(MatchEvent::WorkSearching { work: job.work });
                // Live phases from inside this work's match, so
                // the status line keeps moving while a single
                // big show is fetched.
                let report = |phase: PhaseMsg| {
                    let _ = tx.send(MatchEvent::WorkProgress {
                        work: job.work,
                        phase,
                    });
                };
                // The pick and the episode chunks are reported
                // as they land, but only as progress: the UI
                // keeps the list untouched behind the modal and
                // applies each work's complete result from
                // WorkDone after the batch (see ApplyState).
                let found = |cands: &[Candidate], chosen: usize, detail: &Option<Candidate>| {
                    let _ = tx.send(MatchEvent::WorkFound {
                        work: job.work,
                        candidates: cands.to_vec(),
                        chosen,
                        detail: detail.clone(),
                    });
                };
                let sink = |chunk: Vec<(u32, Vec<Episode>)>| {
                    let chunk: Vec<(u32, Vec<Episode>)> = chunk
                        .into_iter()
                        .filter(|(season, _)| job.seasons.contains(season))
                        .collect();
                    if !chunk.is_empty() {
                        let _ = tx.send(MatchEvent::WorkEpisodes {
                            work: job.work,
                            episodes: chunk,
                        });
                    }
                };
                match match_one(&cfg, platform, job, lang, &report, &found, &sink) {
                    Ok((candidates, chosen, detail, episodes, uncertain)) => {
                        matched += 1;
                        let _ = tx.send(MatchEvent::WorkDone {
                            work: job.work,
                            candidates,
                            chosen,
                            detail,
                            episodes,
                            uncertain,
                        });
                    }
                    Err(reason) => {
                        failed += 1;
                        let _ = tx.send(MatchEvent::WorkFailed {
                            work: job.work,
                            reason,
                        });
                    }
                }
            }
            let _ = tx.send(MatchEvent::Finished { matched, failed });
        });
        self.status = t(self.lang, "开始在线匹配…", "Matching online…").to_string();
    }

    /// Manual platform-ID match: pin `id` for `platform` on each
    /// target work and run it through that platform's ID-lookup
    /// path. The ID is written into the work's parse (the other
    /// platforms' ids are cleared — the work now belongs to this
    /// catalogue), so later matches on the same platform look it
    /// up directly too; an unsearchable title stops being
    /// unrecognized. Any previous match is replaced wholesale
    /// (like a picker re-pick): stale candidates, detail and
    /// episode lists go.
    fn start_id_match(&mut self, id: u64, platform: IdPlatform, target_works: Vec<usize>) {
        if self.busy() {
            return;
        }
        self.last_platform = platform;
        let cfg = SourceConfig::from_settings(&self.settings, self.lang);
        if !cfg.platform_ready(platform) {
            self.show_settings = true;
            self.status = match platform {
                IdPlatform::Tmdb => t(
                    self.lang,
                    "先在设置里填 TMDB API Key 才能在线匹配。",
                    "Add your TMDB API key in Settings to match online.",
                ),
                IdPlatform::Tvdb => t(
                    self.lang,
                    "先在设置里填 TheTVDB API Key 才能用 TVDB 匹配。",
                    "Add your TheTVDB API key in Settings to match with TVDB.",
                ),
                IdPlatform::Bangumi => unreachable!("Bangumi needs no key"),
            }
            .to_string();
            return;
        }
        let mut targets: Vec<usize> = Vec::new();
        for idx in target_works {
            if idx < self.works.len() && !targets.contains(&idx) {
                targets.push(idx);
            }
        }
        if targets.is_empty() {
            return;
        }
        let mut jobs: Vec<WorkJob> = Vec::new();
        for idx in targets {
            let seasons = self.seasons_of(idx);
            let Some(work) = self.works.get_mut(idx) else {
                continue;
            };
            work.parsed.tmdb_id = None;
            work.parsed.tvdb_id = None;
            work.parsed.bgm_id = None;
            match platform {
                IdPlatform::Tmdb => work.parsed.tmdb_id = Some(id),
                IdPlatform::Tvdb => work.parsed.tvdb_id = Some(id),
                IdPlatform::Bangumi => work.parsed.bgm_id = Some(id),
            }
            work.method = Method::Id;
            work.unrecognized = false;
            work.candidates.clear();
            work.chosen = None;
            work.detail = None;
            work.episodes.clear();
            work.episodes_for = None;
            work.failed = false;
            jobs.push(WorkJob {
                work: idx,
                title: work.parsed.title.clone(),
                year: work.parsed.year.map(|y| y as i32),
                pinned_id: Some(id),
                is_tv: work.is_tv,
                seasons,
            });
        }
        self.batch_unrecognized = 0;
        self.refresh_previews();
        self.run_match_jobs(jobs, platform);
        self.status = match self.lang {
            Lang::Zh => format!("按 {} ID {id} 匹配中…", platform_label(platform)),
            Lang::En => format!("Matching {} ID {id}…", platform_label(platform)),
        };
    }

    fn poll_match(&mut self, ctx: &egui::Context) {
        let mut events: Vec<MatchEvent> = Vec::new();
        if let Some(rx) = &self.batch_rx {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        for ev in events {
            match ev {
                MatchEvent::WorkSearching { work } => {
                    if let Some(w) = self.works.get_mut(work) {
                        w.searching = true;
                    }
                }
                MatchEvent::WorkProgress { work, phase } => {
                    let phase_text = match &phase {
                        PhaseMsg::Searching => format!(
                            "{}《{}》",
                            t(self.lang, "正在搜索", "Searching"),
                            self.works
                                .get(work)
                                .map(|w| w.parsed.title.clone())
                                .unwrap_or_default()
                        ),
                        PhaseMsg::Found(title) => format!(
                            "{}《{}》{}",
                            t(self.lang, "已找到", "Found"),
                            title,
                            t(
                                self.lang,
                                "，正在获取详情与剧集",
                                ", fetching details and episodes"
                            )
                        ),
                        PhaseMsg::Episodes(done, total) => {
                            if *total <= 1 {
                                t(
                                    self.lang,
                                    "正在获取全部剧集",
                                    "Fetching the full episode list",
                                )
                                .to_string()
                            } else {
                                format!(
                                    "{} {}/{} {}",
                                    t(self.lang, "正在获取剧集", "Fetching episodes"),
                                    done,
                                    total,
                                    t(self.lang, "季", "seasons")
                                )
                            }
                        }
                    };
                    self.match_phase = phase_text;
                    self.status = format!(
                        "{} {}/{} · {}",
                        t(self.lang, "在线匹配中…", "Matching…"),
                        self.batch_files_done + self.batch_files_failed,
                        self.batch_files_total,
                        self.match_phase
                    );
                }
                MatchEvent::WorkFound { .. } | MatchEvent::WorkEpisodes { .. } => {
                    // Progress only, deliberately not applied:
                    // while the batch runs, the list stays
                    // untouched behind the progress modal (the
                    // per-result preview refreshes of the old
                    // waterfall design were the freeze — every
                    // chunk rebuilt previews and statted targets
                    // on the UI thread). The complete result
                    // arrives with WorkDone and is stashed for
                    // the post-match apply pass.
                }
                MatchEvent::WorkDone {
                    work,
                    candidates,
                    chosen,
                    detail,
                    episodes,
                    uncertain,
                } => {
                    self.batch_progress.0 += 1;
                    self.batch_files_done += self.batch_work_rows.get(&work).copied().unwrap_or(0);
                    // Stash only — no work mutation, no preview
                    // refresh. The apply pass writes it into the
                    // list after the batch finishes.
                    self.pending_results.push(PendingResult::Done {
                        work,
                        candidates,
                        chosen,
                        detail,
                        episodes,
                        uncertain,
                    });
                }
                MatchEvent::WorkFailed { work, reason } => {
                    self.batch_progress.0 += 1;
                    self.batch_files_failed +=
                        self.batch_work_rows.get(&work).copied().unwrap_or(0);
                    self.pending_results
                        .push(PendingResult::Failed { work, reason });
                }
                MatchEvent::Finished { matched, failed } => {
                    self.batch_running = false;
                    self.batch_rx = None;
                    for w in self.works.iter_mut() {
                        w.searching = false;
                    }
                    // To-confirm works are not successes: the
                    // batch found candidates but no confident
                    // winner, and their files stay untouched
                    // until the user picks one.
                    let (mut unc_works, mut unc_files) = (0usize, 0usize);
                    for r in &self.pending_results {
                        if let PendingResult::Done {
                            work,
                            uncertain: true,
                            ..
                        } = r
                        {
                            unc_works += 1;
                            unc_files += self.batch_work_rows.get(work).copied().unwrap_or(0);
                        }
                    }
                    let mut status = match self.lang {
                        Lang::Zh => format!(
                            "匹配完成：成功 {} 个文件（{} 个作品），失败 {} 个文件（{} 个作品）",
                            self.batch_files_done - unc_files,
                            matched - unc_works,
                            self.batch_files_failed,
                            failed
                        ),
                        Lang::En => format!(
                            "Done: matched {} files ({} works), failed {} files ({} works)",
                            self.batch_files_done - unc_files,
                            matched - unc_works,
                            self.batch_files_failed,
                            failed
                        ),
                    };
                    if unc_works > 0 {
                        status.push_str(&match self.lang {
                            Lang::Zh => format!("，待确认 {unc_works} 个作品"),
                            Lang::En => format!(", {unc_works} work(s) to confirm"),
                        });
                    }
                    if self.batch_unrecognized > 0 {
                        status.push_str(&match self.lang {
                            Lang::Zh => format!("，无法识别 {}", self.batch_unrecognized),
                            Lang::En => {
                                format!(", {} unrecognized", self.batch_unrecognized)
                            }
                        });
                    }
                    // The batch is over: the progress modal
                    // closes (batch_running is false) and the
                    // apply pass writes the stashed results
                    // into the list slice by slice; it shows
                    // this summary when it completes.
                    let queue: VecDeque<PendingResult> = self.pending_results.drain(..).collect();
                    let works_total = queue.len();
                    self.apply = Some(ApplyState {
                        queue,
                        current: None,
                        final_status: status,
                        works_total,
                        works_done: 0,
                    });
                }
            }
        }
        if self.batch_running {
            ctx.request_repaint();
        }
    }

    /// Drive the post-match apply pass (see `ApplyState`):
    /// each frame works under a small time budget, then asks
    /// for a repaint, so the list fills in work by work, row
    /// by row, and no single frame does a whole library's
    /// worth of preview building and target stats.
    fn poll_apply(&mut self, ctx: &egui::Context) {
        let Some(mut state) = self.apply.take() else {
            return;
        };
        let start = Instant::now();
        let budget = Duration::from_millis(8);
        let mut drained = false;
        'frame: loop {
            // Start the next stashed result when none is
            // mid-application.
            if state.current.is_none() {
                match state.queue.pop_front() {
                    None => {
                        drained = true;
                        break 'frame;
                    }
                    Some(PendingResult::Failed { work, reason }) => {
                        if let Some(w) = self.works.get_mut(work) {
                            w.searching = false;
                            w.failed = true;
                            w.fail_reason = Some(reason);
                        }
                        state.works_done += 1;
                        if start.elapsed() >= budget {
                            break 'frame;
                        }
                        continue 'frame;
                    }
                    Some(PendingResult::Done {
                        work,
                        candidates,
                        chosen,
                        detail,
                        episodes,
                        uncertain,
                    }) => {
                        if let Some(w) = self.works.get_mut(work) {
                            let prev_source = w.matched().map(|c| c.source);
                            w.searching = false;
                            w.failed = false;
                            w.fail_reason = None;
                            w.candidates = candidates;
                            if uncertain {
                                // Candidates only: no pick, no
                                // detail, no episodes — nothing
                                // a rename could be built from.
                                // The user settles it in the
                                // picker (choose_candidate
                                // clears the flag).
                                w.needs_confirm = true;
                                w.chosen = None;
                                w.detail = None;
                                w.episodes.clear();
                                w.episodes_for = None;
                            } else {
                                w.needs_confirm = false;
                                w.chosen = Some(chosen);
                                w.detail = detail;
                                // A re-match on a different platform
                                // must not inherit the old platform's
                                // episode lists (ids collide across
                                // catalogues).
                                if prev_source.is_some()
                                    && prev_source != w.matched().map(|c| c.source)
                                {
                                    w.episodes.clear();
                                }
                                let canon = w.matched().map(|c| c.id);
                                w.episodes_for = canon;
                                for (season, eps) in episodes {
                                    w.episodes.insert(season, eps);
                                }
                            }
                        }
                        self.stamp_default_season(work);
                        let row_ids: Vec<usize> = self
                            .rows
                            .iter()
                            .enumerate()
                            .filter(|(_, r)| r.work == work)
                            .map(|(i, _)| i)
                            .collect();
                        state.current = Some(ApplyWork {
                            work,
                            row_ids,
                            affected: HashSet::new(),
                            recount: HashMap::new(),
                            phase: ApplyPhase::Rebuild,
                            cursor: 0,
                        });
                    }
                }
            }
            // Advance the current work until its three passes
            // complete or the frame's budget runs out.
            loop {
                let Some(cur) = state.current.as_mut() else {
                    break;
                };
                let work_complete = match cur.phase {
                    ApplyPhase::Rebuild => {
                        if cur.cursor < cur.row_ids.len() {
                            let i = cur.row_ids[cur.cursor];
                            cur.cursor += 1;
                            self.rebuild_row_preview(i, &mut cur.affected);
                            false
                        } else if cur.affected.is_empty() {
                            // No targets at all: the recount and
                            // reflag passes would find nothing
                            // (refresh_work_previews returns early
                            // the same way).
                            true
                        } else {
                            cur.phase = ApplyPhase::Recount;
                            cur.cursor = 0;
                            false
                        }
                    }
                    ApplyPhase::Recount => {
                        if cur.cursor < self.rows.len() {
                            let i = cur.cursor;
                            cur.cursor += 1;
                            self.recount_row(i, &cur.affected, &mut cur.recount);
                            false
                        } else {
                            self.sync_target_counts(&cur.affected, &cur.recount);
                            cur.phase = ApplyPhase::Reflag;
                            cur.cursor = 0;
                            false
                        }
                    }
                    ApplyPhase::Reflag => {
                        if cur.cursor < self.rows.len() {
                            let i = cur.cursor;
                            let work = cur.work;
                            cur.cursor += 1;
                            self.reflag_row(i, work, &cur.affected);
                            false
                        } else {
                            true
                        }
                    }
                };
                if work_complete {
                    state.current = None;
                    state.works_done += 1;
                    break;
                }
                if start.elapsed() >= budget {
                    break 'frame;
                }
            }
            if start.elapsed() >= budget {
                break 'frame;
            }
        }
        if drained {
            // One full refresh settles any cross-work duplicate
            // flags the per-work passes could not see (same as
            // the old end-of-batch refresh; the existence cache
            // is warm by now, so it is a single light pass).
            self.refresh_previews();
            self.status = state.final_status;
        } else {
            self.status = match self.lang {
                Lang::Zh => format!(
                    "正在更新列表… {}/{} 个作品",
                    state.works_done, state.works_total
                ),
                Lang::En => format!(
                    "Updating the list… {}/{} works",
                    state.works_done, state.works_total
                ),
            };
            self.apply = Some(state);
            ctx.request_repaint();
        }
    }

    /// After a picker change: fetch the newly chosen candidate's
    /// detail record and episode lists in the background.
    fn start_enrich(&mut self, work_idx: usize) {
        let Some(work) = self.works.get(work_idx) else {
            return;
        };
        let Some(cand) = work.chosen.and_then(|i| work.candidates.get(i)).cloned() else {
            return;
        };
        let detail_fresh = work.detail.as_ref().map(|d| d.id) == Some(cand.id);
        let episodes_fresh = work.episodes_for == Some(cand.id);
        if detail_fresh && (cand.media_type != MediaType::Tv || episodes_fresh) {
            return;
        }
        let seasons = self.seasons_of(work_idx);
        let cfg = SourceConfig::from_settings(&self.settings, self.lang);
        if !cfg.platform_ready(cand.source) {
            return;
        }
        let (tx, rx) = channel();
        self.enrich_rx = Some(rx);
        std::thread::spawn(move || {
            let detail = fetch_detail(&cfg, &cand);
            throttle();
            let canonical = detail.clone().unwrap_or_else(|| cand.clone());
            let episodes = fetch_episodes_for(&cfg, &canonical, &seasons, &|_| {}, &|_| {});
            let _ = tx.send(EnrichDone {
                work: work_idx,
                cand_id: cand.id,
                detail,
                episodes,
            });
        });
    }

    fn poll_enrich(&mut self, ctx: &egui::Context) {
        let mut done: Vec<EnrichDone> = Vec::new();
        if let Some(rx) = &self.enrich_rx {
            while let Ok(ev) = rx.try_recv() {
                done.push(ev);
            }
        }
        if done.is_empty() {
            if self.enrich_rx.is_some() {
                ctx.request_repaint();
            }
            return;
        }
        self.enrich_rx = None;
        for ev in done {
            let still_chosen = self
                .works
                .get(ev.work)
                .and_then(|w| w.chosen)
                .and_then(|i| self.works[ev.work].candidates.get(i))
                .map(|c| c.id)
                == Some(ev.cand_id);
            if !still_chosen {
                continue;
            }
            if let Some(w) = self.works.get_mut(ev.work) {
                if ev.detail.is_some() {
                    w.detail = ev.detail;
                }
                w.episodes_for = Some(ev.cand_id);
                for (season, eps) in ev.episodes {
                    w.episodes.insert(season, eps);
                }
            }
            self.refresh_work_previews(ev.work);
        }
    }

    /// Stamp season 1 onto this work's rows that carry an
    /// episode number but no season, when the work's pick is a
    /// series. Season-less episode names (`第01集`, `- 01` —
    /// the anime norm) would otherwise fall into the movie
    /// branch of preview building and land flat in the work
    /// folder with no Season folder and no episode NFO.
    /// Mirrors the scan-time default in `adopt_work_identity`.
    fn stamp_default_season(&mut self, work_idx: usize) {
        let is_tv = self
            .works
            .get(work_idx)
            .and_then(|w| w.matched())
            .map(|c| c.media_type == MediaType::Tv)
            .unwrap_or(false);
        if !is_tv {
            return;
        }
        for row in self.rows.iter_mut().filter(|r| r.work == work_idx) {
            if row.parsed.episode.is_some() && row.parsed.season.is_none() {
                row.parsed.season = Some(1);
            }
        }
    }

    fn choose_candidate(&mut self, work_idx: usize, cand_idx: usize) {
        let Some(w) = self.works.get_mut(work_idx) else {
            return;
        };
        if w.chosen == Some(cand_idx) {
            return;
        }
        w.chosen = Some(cand_idx);
        w.failed = false;
        w.needs_confirm = false;
        let new_id = w.candidates.get(cand_idx).map(|c| c.id);
        // Drop detail/episodes that belong to the previous pick.
        if w.detail.as_ref().map(|d| d.id) != new_id {
            w.detail = None;
        }
        if w.episodes_for != new_id {
            w.episodes.clear();
            w.episodes_for = None;
        }
        self.stamp_default_season(work_idx);
        self.start_enrich(work_idx);
        self.refresh_work_previews(work_idx);
    }
}

// ---------------------------------------------------------------------------
// Preview building + conflict detection
// ---------------------------------------------------------------------------

/// The TMDB title and air date of one episode, from the episode
/// listing fetched for the work's matched candidate. Either part
/// may be missing (episode not in the listing, title not
/// translated, no air date); the file-name builder substitutes
/// the `第 N 集` placeholder for a missing title.
fn episode_info_of(work: &Work, season: u32, episode: u32) -> (Option<String>, Option<String>) {
    let Some(ep) = work
        .episodes
        .get(&season)
        .and_then(|eps| eps.iter().find(|e| e.number == episode))
    else {
        return (None, None);
    };
    let title = Some(ep.title.clone()).filter(|s| !s.trim().is_empty());
    let date = ep.air_date.clone().filter(|s| !s.trim().is_empty());
    (title, date)
}

/// Whether a string contains any CJK ideograph — the test for
/// "this zh-CN title really is Chinese" (TMDB falls back to the
/// original language when a work has no Chinese translation, and
/// such a title must not head a file name on a Chinese system).
fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| ('\u{3400}'..='\u{9fff}').contains(&c))
}

/// The show title heading an episode file name, in the naming
/// language:
/// - Chinese: the zh-CN title when it actually contains Chinese;
///   when TMDB had no Chinese name and `title` fell back to a
///   foreign one, the chain continues original → English → title.
/// - English: the (en-US) title first, then the original title.
/// The folder name is unaffected — it always pairs the localized
/// title with the English one in 《》.
fn tv_file_show_title(cand: &Candidate, lang: Lang) -> &str {
    match lang {
        Lang::Zh => {
            if contains_cjk(&cand.title) {
                return &cand.title;
            }
            for s in [&cand.original_title, &cand.english_title, &cand.title] {
                if !s.trim().is_empty() {
                    return s;
                }
            }
            &cand.title
        }
        Lang::En => {
            if !cand.title.trim().is_empty() {
                return &cand.title;
            }
            if !cand.original_title.trim().is_empty() {
                return &cand.original_title;
            }
            &cand.title
        }
    }
}

/// The row's target path relative to its root, in the library
/// layout. Only matched works get a preview; executed rows are
/// already at their target and keep none.
fn build_preview(row: &Row, work: &Work, settings: &Settings, lang: Lang) -> Option<String> {
    if row.done {
        return None;
    }
    let cand = work.matched()?;
    let wt = WorkTitle {
        title: cand.title.clone(),
        english_title: cand.english_title.clone(),
        year: cand.year.and_then(|y| u16::try_from(y).ok()),
        tmdb_id: Some(cand.id),
        id_platform: cand.source,
        vote_average: cand.vote_average,
        vote_count: cand.vote_count,
    };
    // The tag segment comes from the file itself when probing
    // produced values; until then (or when probing failed) the
    // tags parsed from the original file name are the fallback.
    let tags: &[String] = if settings.keep_tech_tags {
        row.media_tags.as_deref().unwrap_or(&row.parsed.tech_tags)
    } else {
        &[]
    };
    let ext = ext_of(&row.path);
    match (row.parsed.season, row.parsed.episode) {
        (Some(season), Some(episode)) => {
            // While this work's episode lists are still
            // streaming in, a season that has not arrived yet
            // yields no preview: the builder would fill a
            // placeholder title, and the row should keep
            // showing "matching…" until its real name lands.
            if work.searching
                && work.episodes_for == Some(cand.id)
                && !work.episodes.contains_key(&season)
            {
                return None;
            }
            // The episode title (and its air date) is a fixed
            // part of the file-name format: whatever TMDB's
            // episode listing holds for this episode goes in,
            // the builder substitutes the placeholder when the
            // listing has nothing.
            let (ep_title, ep_air_date) = episode_info_of(work, season, episode);
            // The folder keeps the localized/English pairing,
            // while the file name's show title follows the
            // naming-language chain above — so the path is
            // assembled here instead of via build_tv_library_path.
            let mut file_wt = wt.clone();
            file_wt.title = tv_file_show_title(cand, lang).to_string();
            Some(format!(
                "{}/Season {season:02}/{}",
                videotag_core::build_work_folder_name(&wt),
                videotag_core::build_tv_file_name(
                    &file_wt,
                    season,
                    episode,
                    row.parsed.episode_end,
                    ep_title.as_deref(),
                    ep_air_date.as_deref(),
                    tags,
                    &ext,
                    name_language(lang),
                )
            ))
        }
        (Some(_), None) => None,
        _ => Some(videotag_core::build_movie_library_path(
            &wt,
            row.parsed.part.as_deref(),
            tags,
            &ext,
        )),
    }
}

impl VideoTagApp {
    /// Recompute every row's preview, episode-missing flag and
    /// conflict flag. Called whenever matches, selections, rows or
    /// settings change — not per frame (it stats the filesystem).
    fn refresh_previews(&mut self) {
        for i in 0..self.rows.len() {
            let preview = build_preview(
                &self.rows[i],
                &self.works[self.rows[i].work],
                &self.settings,
                self.lang,
            );
            self.rows[i].preview = preview;
            let note = companion_note(
                &self.rows[i],
                &self.works[self.rows[i].work],
                &self.settings,
                self.lang,
            );
            self.rows[i].companion_note = note;
        }
        // Conflicts are judged on the absolute targets: with an
        // output folder set, rows from different roots can aim
        // at the very same file. The counts are rebuilt
        // wholesale here; `refresh_work_previews` keeps them in
        // sync incrementally between full refreshes.
        self.target_counts.clear();
        for row in &self.rows {
            if let Some(target) = row_target(row, &self.settings) {
                *self.target_counts.entry(target_key(&target)).or_default() += 1;
            }
        }
        let mut conflict_count = 0;
        for i in 0..self.rows.len() {
            let kind = match row_target(&self.rows[i], &self.settings) {
                Some(target) => kind_for(
                    &self.target_counts,
                    &mut self.target_exists_cache,
                    &self.rows[i].path,
                    &target,
                ),
                None => None,
            };
            self.rows[i].conflict = kind.is_some();
            self.rows[i].conflict_kind = kind;
            if kind.is_some() {
                conflict_count += 1;
            }
            self.rows[i].ep_missing =
                episode_missing(&self.rows[i], &self.works[self.rows[i].work]);
        }
        self.conflict_count = conflict_count;
    }

    /// Pass 1 of a scoped refresh, for one row: rebuild its
    /// preview, collecting the old and new targets into
    /// `affected`.
    fn rebuild_row_preview(&mut self, i: usize, affected: &mut HashSet<PathBuf>) {
        let work_idx = self.rows[i].work;
        if let Some(old) = row_target(&self.rows[i], &self.settings) {
            affected.insert(old);
        }
        let preview = build_preview(
            &self.rows[i],
            &self.works[work_idx],
            &self.settings,
            self.lang,
        );
        self.rows[i].preview = preview;
        let note = companion_note(
            &self.rows[i],
            &self.works[work_idx],
            &self.settings,
            self.lang,
        );
        self.rows[i].companion_note = note;
        if let Some(new_target) = row_target(&self.rows[i], &self.settings) {
            affected.insert(new_target);
        }
    }

    /// Pass 2 of a scoped refresh, for one row: count it
    /// towards its target when that target is affected.
    fn recount_row(
        &self,
        i: usize,
        affected: &HashSet<PathBuf>,
        recount: &mut HashMap<String, usize>,
    ) {
        if let Some(target) = row_target(&self.rows[i], &self.settings) {
            if affected.contains(&target) {
                *recount.entry(target_key(&target)).or_default() += 1;
            }
        }
    }

    /// Pass 2 of a scoped refresh, the sync: fold the
    /// recounted tallies into the app-wide target counts.
    fn sync_target_counts(
        &mut self,
        affected: &HashSet<PathBuf>,
        recount: &HashMap<String, usize>,
    ) {
        for target in affected {
            let key = target_key(target);
            match recount.get(&key) {
                Some(&n) => {
                    self.target_counts.insert(key, n);
                }
                None => {
                    self.target_counts.remove(&key);
                }
            }
        }
    }

    /// Pass 3 of a scoped refresh, for one row: re-judge its
    /// conflict flag (and, for the refreshed work's own rows,
    /// the episode-missing flag).
    fn reflag_row(&mut self, i: usize, work_idx: usize, affected: &HashSet<PathBuf>) {
        let target = row_target(&self.rows[i], &self.settings);
        let mine = self.rows[i].work == work_idx;
        let hit = target
            .as_ref()
            .map(|t| affected.contains(t))
            .unwrap_or(false);
        if !mine && !hit {
            return;
        }
        let was = self.rows[i].conflict;
        let kind = match &target {
            Some(t) => kind_for(
                &self.target_counts,
                &mut self.target_exists_cache,
                &self.rows[i].path,
                t,
            ),
            None => None,
        };
        self.rows[i].conflict = kind.is_some();
        self.rows[i].conflict_kind = kind;
        match (was, kind.is_some()) {
            (false, true) => self.conflict_count += 1,
            (true, false) => self.conflict_count -= 1,
            _ => {}
        }
        if mine {
            self.rows[i].ep_missing = episode_missing(&self.rows[i], &self.works[work_idx]);
        }
    }

    /// Scoped preview refresh for ONE work — the interactive
    /// path (picker changes, enrich results), so the work's
    /// rows show their new names and status immediately. The
    /// batch matcher no longer calls this per result (that was
    /// the freeze); its apply pass runs the same three passes
    /// sliced across frames (see `poll_apply`). Only the
    /// work's rows are rebuilt, plus the conflict flags of any
    /// row aiming at an affected target.
    fn refresh_work_previews(&mut self, work_idx: usize) {
        let mut affected: HashSet<PathBuf> = HashSet::new();
        for i in 0..self.rows.len() {
            if self.rows[i].work == work_idx {
                self.rebuild_row_preview(i, &mut affected);
            }
        }
        if affected.is_empty() {
            return;
        }
        // Recount the affected targets in one pass and sync the
        // app-wide counts.
        let mut recount: HashMap<String, usize> = HashMap::new();
        for i in 0..self.rows.len() {
            self.recount_row(i, &affected, &mut recount);
        }
        self.sync_target_counts(&affected, &recount);
        // Re-flag the work's rows and any row aiming at an
        // affected target.
        for i in 0..self.rows.len() {
            self.reflag_row(i, work_idx, &affected);
        }
    }
}

// ---------------------------------------------------------------------------
// Native menu (macOS)
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
struct NativeMenu {
    // Read on Windows only (macOS attaches at build time).
    #[allow(dead_code)]
    attached: bool,
    _menu: muda::Menu,
    about: muda::MenuItem,
    settings_m: muda::MenuItem,
    settings_file: muda::MenuItem,
    quit_app: muda::MenuItem,
    quit_file: muda::MenuItem,
    add_dir: muda::MenuItem,
    save_m: muda::MenuItem,
    select_all_m: muda::MenuItem,
    invert_m: muda::MenuItem,
    remove_m: muda::MenuItem,
    set_id_m: muda::MenuItem,
    match_tmdb_m: muda::MenuItem,
    match_tvdb_m: muda::MenuItem,
    match_bangumi_m: muda::MenuItem,
    homepage: muda::MenuItem,
    github: muda::MenuItem,
}

/// The primary shortcut modifier: Command on macOS, Control on Windows.
#[cfg(target_os = "macos")]
const PRIMARY_MOD: muda::accelerator::Modifiers = muda::accelerator::Modifiers::META;

#[cfg(target_os = "macos")]
fn build_native_menu(lang: Lang) -> Option<NativeMenu> {
    use muda::{Menu, MenuItem, PredefinedMenuItem, Submenu};
    let accel = |code: muda::accelerator::Code| {
        Some(muda::accelerator::Accelerator::new(Some(PRIMARY_MOD), code))
    };
    let menu = Menu::new();
    let app_menu = Submenu::new("VideoTag", true);
    let about = MenuItem::new(t(lang, "关于 VideoTag", "About VideoTag"), true, None);
    let settings_m = MenuItem::new(t(lang, "系统偏好", "Preferences"), true, None);
    let quit_app = MenuItem::new(
        t(lang, "退出 VideoTag", "Quit VideoTag"),
        true,
        accel(muda::accelerator::Code::KeyQ),
    );
    app_menu.append(&settings_m).ok()?;
    app_menu.append(&PredefinedMenuItem::separator()).ok()?;
    app_menu.append(&quit_app).ok()?;
    // Windows has no app-name menu; the File menu carries
    // Preferences and Quit there instead.
    #[cfg(target_os = "macos")]
    menu.append(&app_menu).ok()?;

    // Twins for the Windows File menu (an item lives in one menu).
    let settings_file = MenuItem::new(t(lang, "系统偏好", "Preferences"), true, None);
    let quit_file = MenuItem::new(
        t(lang, "退出 VideoTag", "Quit VideoTag"),
        true,
        accel(muda::accelerator::Code::KeyQ),
    );
    let file_menu = Submenu::new(t(lang, "文件", "File"), true);
    let add_dir = MenuItem::new(
        t(lang, "添加目录…", "Add Folder…"),
        true,
        accel(muda::accelerator::Code::KeyO),
    );
    let save_m = MenuItem::new(
        t(lang, "保存修改", "Save Changes"),
        true,
        accel(muda::accelerator::Code::KeyS),
    );
    file_menu.append(&add_dir).ok()?;
    file_menu.append(&PredefinedMenuItem::separator()).ok()?;
    file_menu.append(&save_m).ok()?;
    #[cfg(target_os = "windows")]
    {
        file_menu.append(&PredefinedMenuItem::separator()).ok()?;
        file_menu.append(&settings_file).ok()?;
        file_menu.append(&PredefinedMenuItem::separator()).ok()?;
        file_menu.append(&quit_file).ok()?;
    }
    menu.append(&file_menu).ok()?;

    // The Edit menu mirrors the toolbar one-to-one: selection
    // group, Set ID, then one
    // match item per platform — the toolbar has three distinct
    // platform commands, so the menu names all three instead of
    // hiding the remembered platform behind a generic label.
    let edit_menu = Submenu::new(t(lang, "编辑", "Edit"), true);
    // No ⌘A accelerator on Select All: a native menu key equivalent
    // would win over the text fields in the settings / ID dialogs,
    // where ⌘A must keep meaning "select the text".
    let select_all_m = MenuItem::new(t(lang, "全选", "Select All"), true, None);
    let invert_m = MenuItem::new(t(lang, "反选", "Invert Selection"), true, None);
    let remove_m = MenuItem::new(t(lang, "移除", "Remove"), true, None);
    let set_id_m = MenuItem::new(t(lang, "指定 ID…", "Set ID…"), true, None);
    let match_tmdb_m = MenuItem::new(t(lang, "用 TMDB 匹配", "Match with TMDB"), true, None);
    let match_tvdb_m = MenuItem::new(t(lang, "用 TVDB 匹配", "Match with TVDB"), true, None);
    let match_bangumi_m =
        MenuItem::new(t(lang, "用 Bangumi 匹配", "Match with Bangumi"), true, None);
    edit_menu.append(&select_all_m).ok()?;
    edit_menu.append(&invert_m).ok()?;
    edit_menu.append(&remove_m).ok()?;
    edit_menu.append(&PredefinedMenuItem::separator()).ok()?;
    edit_menu.append(&set_id_m).ok()?;
    edit_menu.append(&PredefinedMenuItem::separator()).ok()?;
    edit_menu.append(&match_tmdb_m).ok()?;
    edit_menu.append(&match_tvdb_m).ok()?;
    edit_menu.append(&match_bangumi_m).ok()?;
    menu.append(&edit_menu).ok()?;

    // Help menu: About moved here from the app menu, plus links
    // to the author's homepage and the GitHub repo.
    let help_menu = Submenu::new(t(lang, "帮助", "Help"), true);
    let homepage = MenuItem::new(t(lang, "作者主页", "Author's Homepage"), true, None);
    let github = MenuItem::new(t(lang, "在GitHub上查看", "View on GitHub"), true, None);
    help_menu.append(&about).ok()?;
    help_menu.append(&PredefinedMenuItem::separator()).ok()?;
    help_menu.append(&homepage).ok()?;
    help_menu.append(&github).ok()?;
    menu.append(&help_menu).ok()?;
    #[cfg(target_os = "macos")]
    menu.init_for_nsapp();
    Some(NativeMenu {
        attached: cfg!(target_os = "macos"),
        _menu: menu,
        about,
        settings_m,
        settings_file,
        quit_app,
        quit_file,
        add_dir,
        save_m,
        select_all_m,
        invert_m,
        remove_m,
        set_id_m,
        match_tmdb_m,
        match_tvdb_m,
        match_bangumi_m,
        homepage,
        github,
    })
}

impl VideoTagApp {
    #[cfg(target_os = "macos")]
    fn native_menu_update(&mut self, _hwnd: Option<isize>) {
        if self.native_menu.is_none() {
            self.native_menu = build_native_menu(self.lang);
        }
        // Windows: attach the menu to the app window (once).
        #[cfg(target_os = "windows")]
        if let (Some(menu), Some(hwnd)) = (&mut self.native_menu, _hwnd) {
            if !menu.attached {
                windows_set_dark_titlebar(hwnd);
                menu.attached = unsafe { menu._menu.init_for_hwnd(hwnd) }.is_ok();
            }
        }
        let ids = {
            let Some(menu) = &self.native_menu else {
                return;
            };
            (
                menu.about.id().clone(),
                menu.settings_m.id().clone(),
                menu.quit_app.id().clone(),
                menu.add_dir.id().clone(),
                menu.save_m.id().clone(),
                menu.select_all_m.id().clone(),
                menu.invert_m.id().clone(),
                menu.remove_m.id().clone(),
                menu.set_id_m.id().clone(),
                menu.match_tmdb_m.id().clone(),
                menu.match_tvdb_m.id().clone(),
                menu.match_bangumi_m.id().clone(),
                menu.homepage.id().clone(),
                menu.github.id().clone(),
                menu.settings_file.id().clone(),
                menu.quit_file.id().clone(),
            )
        };
        let (
            about_id,
            settings_id,
            quit_id,
            add_id,
            save_id,
            select_all_id,
            invert_id,
            remove_id,
            set_id_id,
            tmdb_id,
            tvdb_id,
            bangumi_id,
            homepage_id,
            github_id,
            settings_file_id,
            quit_file_id,
        ) = ids;
        while let Ok(event) = muda::MenuEvent::receiver().try_recv() {
            let id = event.id();
            if id == &about_id {
                self.show_about = true;
            } else if id == &settings_id || id == &settings_file_id {
                self.show_settings = true;
            } else if id == &quit_id || id == &quit_file_id {
                self.wants_quit = true;
            } else if id == &add_id {
                if !self.busy() {
                    self.pick_root_dialog();
                }
            } else if id == &save_id {
                // Same gate as the toolbar's 保存修改 button.
                if !self.busy() && self.rows.iter().any(|r| r.checked && r.preview.is_some()) {
                    self.show_save_dialog = true;
                }
            } else if id == &select_all_id {
                if !self.rows.is_empty() && !self.busy() {
                    for row in &mut self.rows {
                        row.checked = true;
                    }
                }
            } else if id == &invert_id {
                if !self.rows.is_empty() && !self.busy() {
                    for row in &mut self.rows {
                        row.checked = !row.checked;
                    }
                }
            } else if id == &remove_id {
                if self.any_checked() && !self.busy() {
                    self.remove_checked();
                }
            } else if id == &set_id_id {
                if !self.rows.is_empty() && self.any_checked() && !self.busy() {
                    self.id_input.clear();
                    self.id_platform = self.last_platform;
                    self.show_id_dialog = true;
                }
            } else if id == &tmdb_id {
                if !self.busy() {
                    self.start_match(IdPlatform::Tmdb);
                }
            } else if id == &tvdb_id {
                if !self.busy() {
                    self.start_match(IdPlatform::Tvdb);
                }
            } else if id == &bangumi_id {
                if !self.busy() {
                    self.start_match(IdPlatform::Bangumi);
                }
            } else if id == &homepage_id {
                open_url("https://mrben.net");
            } else if id == &github_id {
                open_url("https://github.com/i-love-osaka/VideoTag");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// UI helpers (house style, shared with MusicTag/SmartReName)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum TbIcon {
    AddFolder,
    SelectAll,
    Invert,
    Remove,
    Match,
    SetId,
    Execute,
    Stop,
    Settings,
    Nfo,
    Cleanup,
}

fn draw_tb_icon(painter: &egui::Painter, c: egui::Pos2, icon: TbIcon, stroke: egui::Stroke) {
    // Same hand as SmartReName/PureMap: every mark is the same
    // 1.8px stroke in the same single color — no fills, no accents.
    let line = |a: egui::Pos2, b: egui::Pos2| painter.line_segment([a, b], stroke);
    let p = |dx: f32, dy: f32| egui::pos2(c.x + dx, c.y + dy);
    match icon {
        TbIcon::AddFolder => {
            painter.rect_stroke(
                egui::Rect::from_min_max(p(-9.0, -8.0), p(-2.0, -3.5)),
                1.5,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.rect_stroke(
                egui::Rect::from_center_size(p(0.0, 2.5), egui::vec2(19.0, 13.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            line(p(1.5, 2.5), p(7.5, 2.5));
            line(p(4.5, -0.5), p(4.5, 5.5));
        }
        TbIcon::SelectAll | TbIcon::Invert => {
            painter.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(17.0, 17.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            if matches!(icon, TbIcon::SelectAll) {
                painter.add(egui::Shape::line(
                    vec![p(-5.0, 0.5), p(-1.5, 4.5), p(5.5, -4.5)],
                    stroke,
                ));
            } else {
                painter.rect_filled(
                    egui::Rect::from_min_max(p(0.0, -6.5), p(6.5, 6.5)),
                    0.0,
                    stroke.color,
                );
            }
        }
        TbIcon::Remove => {
            painter.rect_stroke(
                egui::Rect::from_center_size(p(0.0, 2.0), egui::vec2(12.0, 14.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            line(p(-8.0, -7.0), p(8.0, -7.0));
            line(p(-3.0, -10.0), p(3.0, -10.0));
            line(p(-3.0, -2.0), p(-3.0, 7.0));
            line(p(3.0, -2.0), p(3.0, 7.0));
        }
        TbIcon::Match => {
            // Scope reticle: a ring with the cross running through it.
            painter.circle_stroke(c, 6.5, stroke);
            line(p(0.0, -10.5), p(0.0, 10.5));
            line(p(-10.5, 0.0), p(10.5, 0.0));
        }
        TbIcon::SetId => {
            // Hash sign: two slightly slanted uprights crossed
            // by two level bars.
            line(p(-3.0, -9.5), p(-5.5, 9.5));
            line(p(5.5, -9.5), p(3.0, 9.5));
            line(p(-9.5, -3.2), p(9.5, -3.2));
            line(p(-9.5, 3.2), p(9.5, 3.2));
        }
        TbIcon::Execute => {
            // A plain check mark: the "do it" sign.
            painter.add(egui::Shape::line(
                vec![p(-7.5, 0.5), p(-2.5, 5.5), p(7.5, -5.5)],
                stroke,
            ));
        }
        TbIcon::Stop => {
            painter.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(12.0, 12.0)),
                1.5,
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.rect_filled(
                egui::Rect::from_center_size(c, egui::vec2(6.0, 6.0)),
                0.0,
                stroke.color,
            );
        }
        TbIcon::Nfo => {
            painter.rect_stroke(
                egui::Rect::from_min_max(p(-7.0, -9.0), p(7.0, 9.0)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            line(p(-3.5, -4.0), p(3.5, -4.0));
            line(p(-3.5, 0.0), p(3.5, 0.0));
            line(p(-3.5, 4.0), p(1.5, 4.0));
        }
        TbIcon::Cleanup => {
            // Broom: a diagonal handle with a fan of bristles.
            line(p(8.0, -9.0), p(-1.5, 0.5));
            line(p(-1.5, 0.5), p(-4.5, 1.5));
            line(p(-4.5, 1.5), p(-8.5, 9.0));
            line(p(-8.5, 9.0), p(-3.0, 9.0));
            line(p(-3.0, 9.0), p(-1.0, 2.5));
            line(p(-1.0, 2.5), p(1.5, 2.0));
            line(p(1.5, 2.0), p(4.5, 9.0));
            line(p(4.5, 9.0), p(-0.5, 9.0));
        }
        TbIcon::Settings => {
            // Gear: a toothed outline (8 teeth) with a center hole.
            let teeth = 8;
            let r_out = 10.0_f32;
            let r_root = 7.0_f32;
            let mut pts: Vec<egui::Pos2> = Vec::new();
            for k in 0..teeth {
                let a = (k as f32) * std::f32::consts::TAU / teeth as f32;
                let deg = std::f32::consts::PI / 180.0;
                let at = |ang: f32, r: f32| {
                    let (sn, cs) = (a + ang * deg).sin_cos();
                    p(cs * r, sn * r)
                };
                pts.push(at(-17.0, r_root));
                pts.push(at(-10.0, r_out));
                pts.push(at(10.0, r_out));
                pts.push(at(17.0, r_root));
            }
            pts.push(pts[0]);
            painter.add(egui::Shape::line(pts, stroke));
            painter.circle_stroke(c, 2.6, stroke);
        }
    }
}

fn toolbar_button(ui: &mut egui::Ui, icon: TbIcon, label: &str, enabled: bool) -> bool {
    // 58x62, hover fill over the whole cell, one 1.8px stroke,
    // colors only from the text-color family.
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(58.0, 62.0), sense);
    let painter = ui.painter();
    if enabled && response.hovered() {
        painter.rect_filled(rect, 8.0, ui.visuals().widgets.hovered.bg_fill);
    }
    let color = if !enabled {
        ui.visuals().weak_text_color()
    } else if response.hovered() {
        ui.visuals().strong_text_color()
    } else {
        ui.visuals().text_color()
    };
    draw_tb_icon(
        &painter,
        egui::pos2(rect.center().x, rect.top() + 21.0),
        icon,
        egui::Stroke::new(1.8_f32, color),
    );
    painter.text(
        egui::pos2(rect.center().x, rect.bottom() - 9.0),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(11.0),
        if enabled {
            ui.visuals().text_color()
        } else {
            ui.visuals().weak_text_color()
        },
    );
    enabled && response.clicked()
}

/// Vertical hairline between toolbar groups.
fn toolbar_separator(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(9.0, 44.0), egui::Sense::hover());
    let color = ui.visuals().widgets.noninteractive.bg_stroke.color;
    ui.painter().line_segment(
        [
            egui::pos2(rect.center().x, rect.top()),
            egui::pos2(rect.center().x, rect.bottom()),
        ],
        egui::Stroke::new(1.0_f32, color),
    );
}

fn paint_checkbox(
    painter: &egui::Painter,
    rect: egui::Rect,
    checked: bool,
    hovered: bool,
    visuals: &egui::Visuals,
) {
    let fill = if checked {
        egui::Color32::from_rgb(64, 120, 235)
    } else if hovered {
        visuals.widgets.hovered.bg_fill
    } else {
        visuals.widgets.inactive.bg_fill
    };
    painter.rect(
        rect,
        4.0,
        fill,
        egui::Stroke::new(1.0_f32, visuals.widgets.inactive.bg_stroke.color),
        egui::StrokeKind::Inside,
    );
    if checked {
        let c = rect.center();
        let st = egui::Stroke::new(2.0_f32, egui::Color32::WHITE);
        painter.line_segment(
            [
                egui::pos2(c.x - 5.0, c.y + 0.5),
                egui::pos2(c.x - 1.5, c.y + 4.0),
            ],
            st,
        );
        painter.line_segment(
            [
                egui::pos2(c.x - 1.5, c.y + 4.0),
                egui::pos2(c.x + 5.5, c.y - 3.5),
            ],
            st,
        );
    }
}

/// Paint text so its *ink* (the galley's mesh bounds), not its line
/// box, is centered at `center`.
fn paint_text_ink_centered(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    center: egui::Pos2,
) {
    let galley = painter.layout_no_wrap(text.to_string(), font, color);
    let pos = center - galley.mesh_bounds.center().to_vec2();
    painter.galley(pos, galley, color);
}

/// Same, with the ink's right edge at `right`, ink vertically
/// centered at `center_y`.
fn paint_text_ink_right(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    right: f32,
    center_y: f32,
) {
    let galley = painter.layout_no_wrap(text.to_string(), font, color);
    let mb = galley.mesh_bounds;
    painter.galley(
        egui::pos2(right - mb.max.x, center_y - mb.center().y),
        galley,
        color,
    );
}

/// Same, with the ink's left edge at `left`.
fn paint_text_ink_left(
    painter: &egui::Painter,
    text: &str,
    font: egui::FontId,
    color: egui::Color32,
    left: f32,
    center_y: f32,
) {
    let galley = painter.layout_no_wrap(text.to_string(), font, color);
    let mb = galley.mesh_bounds;
    painter.galley(
        egui::pos2(left - mb.min.x, center_y - mb.center().y),
        galley,
        color,
    );
}

/// A progress bar with its text painted ink-centered: the
/// stock egui bar centers its label by line box, so with
/// PingFang the text rides a few pixels high inside the bar.
/// The label is painted twice —
/// once in the plain text color over the track, once in white
/// clipped to the filled part — like the stock bar's two-tone
/// label, but ink-centered both times.
fn progress_bar_ink(ui: &mut egui::Ui, frac: f32, text: &str) {
    let height = 20.0;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let painter = ui.painter();
    let visuals = ui.visuals();
    let radius = height / 2.0;
    painter.rect_filled(rect, radius, visuals.extreme_bg_color);
    let frac = frac.clamp(0.0, 1.0);
    let mut fill_rect = rect;
    fill_rect.set_width(rect.width() * frac);
    if frac > 0.0 {
        painter.rect_filled(fill_rect, radius, visuals.selection.bg_fill);
    }
    let font = egui::FontId::proportional(12.0);
    let center = rect.center();
    let galley = painter.layout_no_wrap(text.to_string(), font.clone(), visuals.text_color());
    let pos = center - galley.mesh_bounds.center().to_vec2();
    painter.galley(pos, galley, visuals.text_color());
    if fill_rect.width() > 1.0 {
        let clipped = painter.with_clip_rect(fill_rect);
        let galley = clipped.layout_no_wrap(text.to_string(), font, egui::Color32::WHITE);
        let pos = center - galley.mesh_bounds.center().to_vec2();
        clipped.galley(pos, galley, egui::Color32::WHITE);
    }
}

/// A settings checkbox row, hand-painted like the list rows:
/// the stock egui checkbox centers its label by line box, and
/// PingFang's ink sits above the line-box center, so the label
/// always looked a few pixels high next to the box. Here
/// the box is centered on the
/// row and the label is painted ink-centered on the same line.
/// Clicking anywhere on the row toggles. Returns true when the
/// value changed.
fn settings_checkbox(ui: &mut egui::Ui, value: &mut bool, label: &str) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::click());
    let mut changed = false;
    if response.clicked() {
        *value = !*value;
        changed = true;
    }
    let painter = ui.painter();
    let cb_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 9.0, rect.center().y),
        egui::vec2(18.0, 18.0),
    );
    paint_checkbox(painter, cb_rect, *value, response.hovered(), ui.visuals());
    let font = ui
        .style()
        .text_styles
        .get(&egui::TextStyle::Body)
        .cloned()
        .unwrap_or_else(|| egui::FontId::proportional(14.0));
    paint_text_ink_left(
        painter,
        label,
        font,
        ui.visuals().text_color(),
        rect.left() + 27.0,
        rect.center().y,
    );
    changed
}

/// One segment of a platform choice (TMDB / TVDB / Bangumi) in
/// the ID dialogs: the selected segment wears the selection
/// colors, the others look like plain painted buttons.
fn segment_button(ui: &mut egui::Ui, label: &str, selected: bool, size: egui::Vec2) -> bool {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter();
    let visuals = ui.visuals();
    let (fill, stroke_color, text_color) = if selected {
        (
            visuals.selection.bg_fill,
            visuals.selection.stroke.color,
            egui::Color32::WHITE,
        )
    } else if response.hovered() {
        (
            visuals.widgets.hovered.bg_fill,
            visuals.widgets.inactive.bg_stroke.color,
            if visuals.dark_mode {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_rgb(30, 30, 30)
            },
        )
    } else {
        (
            visuals.widgets.inactive.bg_fill,
            visuals.widgets.inactive.bg_stroke.color,
            if visuals.dark_mode {
                egui::Color32::WHITE
            } else {
                egui::Color32::from_rgb(30, 30, 30)
            },
        )
    };
    painter.rect(
        rect,
        6.0,
        fill,
        egui::Stroke::new(1.0_f32, stroke_color),
        egui::StrokeKind::Inside,
    );
    let font = egui::FontId::proportional(13.0);
    let galley = painter.layout_no_wrap(label.to_string(), font, text_color);
    let pos = rect.center() - galley.mesh_bounds.center().to_vec2();
    painter.galley(pos, galley, text_color);
    response.clicked()
}

fn painted_button(
    ui: &mut egui::Ui,
    label: &str,
    font_size: f32,
    size: egui::Vec2,
    enabled: bool,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = *ui.style().interact(&response);
    let painter = ui.painter();
    let fill = if !enabled {
        ui.visuals().widgets.inactive.bg_fill
    } else if response.is_pointer_button_down_on() {
        visuals.bg_fill
    } else if response.hovered() {
        ui.visuals().widgets.hovered.bg_fill
    } else {
        ui.visuals().widgets.inactive.bg_fill
    };
    painter.rect(
        rect,
        6.0,
        fill,
        egui::Stroke::new(1.0_f32, ui.visuals().widgets.inactive.bg_stroke.color),
        egui::StrokeKind::Inside,
    );
    let color = if enabled {
        if ui.visuals().dark_mode {
            egui::Color32::WHITE
        } else {
            egui::Color32::from_rgb(30, 30, 30)
        }
    } else {
        ui.visuals().weak_text_color()
    };
    let font = egui::FontId::proportional(font_size);
    let galley = painter.layout_no_wrap(label.to_string(), font, color);
    let pos = rect.center() - galley.mesh_bounds.center().to_vec2();
    painter.galley(pos, galley, color);
    enabled && response.clicked()
}

// ---------------------------------------------------------------------------
// Main UI
// ---------------------------------------------------------------------------

fn ep_code(parsed: &ParsedName) -> Option<String> {
    let (season, episode) = (parsed.season?, parsed.episode?);
    let mut code = format!("S{season:02}E{episode:02}");
    if let Some(end) = parsed.episode_end {
        code.push_str(&format!("-E{end:02}"));
    }
    Some(code)
}

/// The file-name portion of a preview path (after the last '/')
/// — what a matched row shows as its main title.
fn preview_file_name(preview: &str) -> &str {
    preview.rsplit('/').next().unwrap_or(preview)
}

/// The directory portion of a preview path (before the last
/// '/'): the work folder / season folder the file will live in.
fn preview_dir(preview: &str) -> &str {
    preview.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("")
}

/// A matched row's second line: just where the file will go.
/// With an output folder set, that is the absolute target
/// directory; in-place mode shows the target's directory part
/// relative to the row's root, as before.
fn save_to_line(preview: &str, settings: &Settings, lang: Lang) -> String {
    let dir = match &settings.output_dir {
        Some(base) => base.join(preview_dir(preview)).display().to_string(),
        None => preview_dir(preview).to_string(),
    };
    format!("{}{}", t(lang, "保存至：", "Save to: "), dir)
}

/// Forgiving parse of a user-typed platform id. People paste all
/// sorts of shapes — the bare number, "TMDB-48455",
/// "[TVDB-00001234]", a whole library folder name carrying the
/// bracket, a platform page URL. Rules: when the text mentions
/// the platform's anchor ("tmdb" / "tvdb" / "bgm", case aside),
/// the first digit run after it wins; else a lone digit run
/// anywhere is the id. Zero, no digits, or several competing
/// runs with no anchor are rejected.
fn parse_platform_id_input(text: &str, platform: IdPlatform) -> Option<u64> {
    let anchor = match platform {
        IdPlatform::Tmdb => "tmdb",
        IdPlatform::Tvdb => "tvdb",
        IdPlatform::Bangumi => "bgm",
    };
    let lower = text.to_lowercase();
    let digit_runs: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .collect();
    let digits: &str = if let Some(pos) = lower.find(anchor) {
        let after = &lower[pos + anchor.len()..];
        after
            .split(|c: char| !c.is_ascii_digit())
            .find(|s| !s.is_empty())?
    } else if digit_runs.len() == 1 {
        digit_runs[0]
    } else {
        return None;
    };
    let id: u64 = digits.parse().ok()?;
    if id == 0 {
        None
    } else {
        Some(id)
    }
}

/// The TMDB-only spelling, kept for the original input tests.
#[cfg(test)]
fn parse_tmdb_id_input(text: &str) -> Option<u64> {
    parse_platform_id_input(text, IdPlatform::Tmdb)
}

/// One row in a drop-down menu: full width, label ink-left at a fixed
/// inset (every row in every menu shares it, so labels line up),
/// optional accelerator ink-right, hover highlight, optional check.
#[cfg(not(target_os = "macos"))]
fn menu_row(
    ui: &mut egui::Ui,
    label: &str,
    accel: Option<&str>,
    checked: bool,
    enabled: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 30.0),
        if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        },
    );
    let p = ui.painter();
    if enabled && resp.hovered() {
        p.rect_filled(rect, egui::CornerRadius::same(4), menu_hover_color(ui));
    }
    let font = egui::FontId::proportional(13.5);
    let color = if enabled {
        ui.visuals().text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    if checked {
        paint_text_ink_left(
            p,
            "\u{2713}",
            font.clone(),
            color,
            rect.left() + 4.0,
            rect.center().y,
        );
    }
    paint_text_ink_left(
        p,
        label,
        font.clone(),
        color,
        rect.left() + 17.0,
        rect.center().y,
    );
    if let Some(a) = accel {
        let accel_color = if enabled && resp.hovered() {
            ui.visuals().text_color().gamma_multiply(0.8)
        } else {
            ui.visuals().weak_text_color()
        };
        paint_text_ink_right(
            p,
            a,
            font,
            accel_color,
            rect.right() - 10.0,
            rect.center().y,
        );
    }
    enabled && resp.clicked()
}

/// The one hover color for menu bar items and drop-down rows
/// alike, so both levels of menu highlight identically.
#[cfg(not(target_os = "macos"))]
fn menu_hover_color(ui: &egui::Ui) -> egui::Color32 {
    // An opaque step from the menu's own background, so the
    // highlight reads the same on every screen (an alpha wash
    // photographed pale and washed the row text out).
    let bg = ui.visuals().window_fill;
    if ui.visuals().dark_mode {
        egui::Color32::from_rgb(
            bg.r().saturating_add(32),
            bg.g().saturating_add(32),
            bg.b().saturating_add(34),
        )
    } else {
        egui::Color32::from_rgb(
            bg.r().saturating_sub(16),
            bg.g().saturating_sub(16),
            bg.b().saturating_sub(16),
        )
    }
}

/// Separator line color (themed hairline).
#[cfg(not(target_os = "macos"))]
fn menu_sep_color(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::from_white_alpha(36)
    } else {
        egui::Color32::from_black_alpha(28)
    }
}

/// Width that fits a menu's rows: the widest label + accelerator,
/// plus the fixed insets the rows paint with.
#[cfg(not(target_os = "macos"))]
fn menu_width(ui: &egui::Ui, items: &[(&str, Option<&str>)]) -> f32 {
    let font = egui::FontId::proportional(13.5);
    let mut widest = 0.0f32;
    for (label, accel) in items {
        let mut w = ui
            .fonts(|f| f.layout_no_wrap((*label).to_string(), font.clone(), egui::Color32::WHITE))
            .size()
            .x;
        if let Some(a) = accel {
            w += 28.0
                + ui.fonts(|f| {
                    f.layout_no_wrap((*a).to_string(), font.clone(), egui::Color32::WHITE)
                })
                .size()
                .x;
        }
        widest = widest.max(w);
    }
    17.0 + widest + 12.0
}

/// A menu separator spanning the popup width.
#[cfg(not(target_os = "macos"))]
fn menu_sep(ui: &mut egui::Ui) {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 9.0), egui::Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        egui::Stroke::new(1.0_f32, menu_sep_color(ui)),
    );
}

/// Flat styling for the menu bar: transparent until hovered/open,
/// like a Windows system menu.
#[cfg(not(target_os = "macos"))]
fn style_menu_bar(ui: &mut egui::Ui) {
    let hover = menu_hover_color(ui);
    let style = ui.style_mut();
    style.spacing.button_padding = egui::vec2(9.0, 3.0);
    style.spacing.item_spacing.x = 4.0;
    style.visuals.widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
    style.visuals.widgets.inactive.bg_fill = egui::Color32::TRANSPARENT;
    style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(4);
    style.visuals.widgets.hovered.weak_bg_fill = hover;
    style.visuals.widgets.hovered.bg_fill = hover;
    style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(4);
    style.visuals.widgets.open.weak_bg_fill = hover;
    style.visuals.widgets.open.bg_fill = hover;
    style.visuals.widgets.open.corner_radius = egui::CornerRadius::same(4);
    style.visuals.widgets.active.weak_bg_fill = hover;
    style.visuals.widgets.active.bg_fill = hover;
    style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(4);
}

impl VideoTagApp {
    /// Set the Windows title-bar mode once the window exists.
    #[cfg(target_os = "windows")]
    fn apply_titlebar_once(&mut self, frame: &eframe::Frame) {
        if !self.titlebar_done {
            if let Some(hwnd) = window_hwnd(frame) {
                windows_set_dark_titlebar(hwnd);
                self.titlebar_done = true;
            }
        }
    }

    /// In-window menu bar for Windows/Linux, in the Windows system
    /// style (see CleanTag for why it is drawn, not native).
    /// macOS keeps the native menu.
    #[cfg(not(target_os = "macos"))]
    fn menu_bar(&mut self, ctx: &egui::Context) {
        if ctx.memory(|m| m.focused()).is_none() {
            let (open, save, quit) = ctx.input(|i| {
                (
                    i.modifiers.ctrl && i.key_pressed(egui::Key::O),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::S),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Q),
                )
            });
            if open && !self.busy() {
                self.pick_root_dialog();
            }
            if save && !self.busy() && self.rows.iter().any(|r| r.checked && r.preview.is_some()) {
                self.show_save_dialog = true;
            }
            if quit {
                self.wants_quit = true;
            }
        }
        let lang = self.lang;
        egui::TopBottomPanel::top("menubar")
            .frame(
                egui::Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(4, 4)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    style_menu_bar(ui);
                    ui.menu_button(t(lang, "文件", "File"), |ui| {
                        let w = menu_width(
                            ui,
                            &[
                                (t(lang, "添加目录…", "Add Folder…"), Some("Ctrl+O")),
                                (t(lang, "保存修改", "Save Changes"), Some("Ctrl+S")),
                                (t(lang, "系统偏好", "Preferences"), None),
                                (t(lang, "退出 VideoTag", "Quit VideoTag"), Some("Ctrl+Q")),
                            ],
                        );
                        ui.set_min_width(w);
                        ui.set_max_width(w);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        if menu_row(
                            ui,
                            t(lang, "添加目录…", "Add Folder…"),
                            Some("Ctrl+O"),
                            false,
                            !self.busy(),
                        ) {
                            self.pick_root_dialog();
                            ui.close_menu();
                        }
                        menu_sep(ui);
                        if menu_row(
                            ui,
                            t(lang, "保存修改", "Save Changes"),
                            Some("Ctrl+S"),
                            false,
                            !self.busy()
                                && self.rows.iter().any(|r| r.checked && r.preview.is_some()),
                        ) {
                            self.show_save_dialog = true;
                            ui.close_menu();
                        }
                        menu_sep(ui);
                        if menu_row(ui, t(lang, "系统偏好", "Preferences"), None, false, true) {
                            self.show_settings = true;
                            ui.close_menu();
                        }
                        menu_sep(ui);
                        if menu_row(
                            ui,
                            t(lang, "退出 VideoTag", "Quit VideoTag"),
                            Some("Ctrl+Q"),
                            false,
                            true,
                        ) {
                            self.wants_quit = true;
                            ui.close_menu();
                        }
                    });
                    ui.menu_button(t(lang, "编辑", "Edit"), |ui| {
                        let w = menu_width(
                            ui,
                            &[
                                (t(lang, "全选", "Select All"), None),
                                (t(lang, "反选", "Invert Selection"), None),
                                (t(lang, "移除", "Remove"), None),
                                (t(lang, "指定 ID…", "Set ID…"), None),
                                (t(lang, "用 TMDB 匹配", "Match with TMDB"), None),
                                (t(lang, "用 TVDB 匹配", "Match with TVDB"), None),
                                (t(lang, "用 Bangumi 匹配", "Match with Bangumi"), None),
                            ],
                        );
                        ui.set_min_width(w);
                        ui.set_max_width(w);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let has_rows = !self.rows.is_empty();
                        let can_edit = has_rows && !self.busy();
                        if menu_row(ui, t(lang, "全选", "Select All"), None, false, can_edit) {
                            for row in &mut self.rows {
                                row.checked = true;
                            }
                            ui.close_menu();
                        }
                        if menu_row(
                            ui,
                            t(lang, "反选", "Invert Selection"),
                            None,
                            false,
                            can_edit,
                        ) {
                            for row in &mut self.rows {
                                row.checked = !row.checked;
                            }
                            ui.close_menu();
                        }
                        if menu_row(
                            ui,
                            t(lang, "移除", "Remove"),
                            None,
                            false,
                            self.any_checked() && !self.busy(),
                        ) {
                            self.remove_checked();
                            ui.close_menu();
                        }
                        menu_sep(ui);
                        if menu_row(
                            ui,
                            t(lang, "指定 ID…", "Set ID…"),
                            None,
                            false,
                            has_rows && self.any_checked() && !self.busy(),
                        ) {
                            self.id_input.clear();
                            self.id_platform = self.last_platform;
                            self.show_id_dialog = true;
                            ui.close_menu();
                        }
                        menu_sep(ui);
                        if menu_row(
                            ui,
                            t(lang, "用 TMDB 匹配", "Match with TMDB"),
                            None,
                            false,
                            !self.busy(),
                        ) {
                            self.start_match(IdPlatform::Tmdb);
                            ui.close_menu();
                        }
                        if menu_row(
                            ui,
                            t(lang, "用 TVDB 匹配", "Match with TVDB"),
                            None,
                            false,
                            !self.busy(),
                        ) {
                            self.start_match(IdPlatform::Tvdb);
                            ui.close_menu();
                        }
                        if menu_row(
                            ui,
                            t(lang, "用 Bangumi 匹配", "Match with Bangumi"),
                            None,
                            false,
                            !self.busy(),
                        ) {
                            self.start_match(IdPlatform::Bangumi);
                            ui.close_menu();
                        }
                    });
                    ui.menu_button(t(lang, "帮助", "Help"), |ui| {
                        let w = menu_width(
                            ui,
                            &[
                                (t(lang, "关于 VideoTag", "About VideoTag"), None),
                                (t(lang, "作者主页", "Author's Homepage"), None),
                                (t(lang, "在GitHub上查看", "View on GitHub"), None),
                            ],
                        );
                        ui.set_min_width(w);
                        ui.set_max_width(w);
                        ui.spacing_mut().item_spacing.y = 0.0;
                        if menu_row(
                            ui,
                            t(lang, "关于 VideoTag", "About VideoTag"),
                            None,
                            false,
                            true,
                        ) {
                            self.show_about = true;
                            ui.close_menu();
                        }
                        menu_sep(ui);
                        if menu_row(
                            ui,
                            t(lang, "作者主页", "Author's Homepage"),
                            None,
                            false,
                            true,
                        ) {
                            open_url("https://mrben.net");
                            ui.close_menu();
                        }
                        if menu_row(
                            ui,
                            t(lang, "在GitHub上查看", "View on GitHub"),
                            None,
                            false,
                            true,
                        ) {
                            open_url("https://github.com/i-love-osaka/VideoTag");
                            ui.close_menu();
                        }
                    });
                });
            });
    }
}

impl eframe::App for VideoTagApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.skew_measured {
            self.skew_measured = true;
            let galley = ctx.fonts(|f| {
                f.layout_no_wrap(
                    "标题".to_string(),
                    egui::FontId::proportional(13.5),
                    egui::Color32::WHITE,
                )
            });
            // Single-line fields are 26px tall and the stock
            // TextEdit pins the galley to the top of its margin
            // box (Align2::LEFT_TOP), so the top margin alone
            // decides where the ink sits: ink centre = margin_top
            // + galley ink centre. For the ink to sit on the
            // field's centre line (13px) the margin must be
            // 13 - mesh centre. (The earlier `2 + skew` only
            // corrected the CJK skew, not the slack between the
            // ~18px galley and the 26px box, and left typed text
            // ~2px high — verified on screen 2026-12-04.)
            self.field_margin_top = (13.0 - galley.mesh_bounds.center().y)
                .round()
                .clamp(0.0, 12.0) as i8;
        }
        #[cfg(target_os = "macos")]
        self.native_menu_update(None);
        #[cfg(not(target_os = "macos"))]
        self.menu_bar(ctx);
        #[cfg(target_os = "windows")]
        self.apply_titlebar_once(_frame);
        if self.wants_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.show_about {
            show_about_window(ctx, &mut self.show_about, self.lang);
        }
        if self.show_settings {
            self.settings_window(ctx);
        }
        if self.show_nfo_editor {
            self.nfo_editor_window(ctx);
        }
        self.poll_cleanup();
        if self.show_cleanup {
            self.cleanup_window(ctx);
        }
        if self.show_save_dialog {
            self.save_dialog_window(ctx);
        }
        if self.show_id_dialog {
            self.id_dialog_window(ctx);
        }
        self.poll_match(ctx);
        self.poll_apply(ctx);
        self.poll_enrich(ctx);
        self.poll_probe(ctx);
        self.poll_scan(ctx);
        self.poll_execute(ctx);
        if self.picker.is_some() {
            self.picker_window(ctx);
        }
        if self.exec_running {
            self.exec_progress_modal(ctx);
        }
        if self.batch_running {
            self.match_progress_modal(ctx);
        }
        // Folders dropped onto the window become library roots —
        // and, like the Add Folder dialog, start from a clean list
        // (cleared once for the whole drop, not per folder).
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if !self.busy() {
            let dirs: Vec<PathBuf> = dropped.into_iter().filter(|p| p.is_dir()).collect();
            if !dirs.is_empty() {
                self.clear_list();
                for path in dirs {
                    self.add_root(path);
                }
            }
        }

        egui::TopBottomPanel::top("header")
            .exact_height(76.0)
            .frame(
                egui::Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin {
                        left: 12,
                        top: 0,
                        right: 12,
                        bottom: 0,
                    }),
            )
            .show(ctx, |ui| {
                let resp = ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), ui.available_height()),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        if toolbar_button(
                            ui,
                            TbIcon::AddFolder,
                            t(self.lang, "添加目录", "Add Folder"),
                            !self.busy(),
                        ) {
                            self.pick_root_dialog();
                        }
                        toolbar_separator(ui);
                        let has_rows = !self.rows.is_empty();
                        if toolbar_button(
                            ui,
                            TbIcon::SelectAll,
                            t(self.lang, "全选", "Select All"),
                            has_rows && !self.busy(),
                        ) {
                            for row in self.rows.iter_mut() {
                                row.checked = true;
                            }
                        }
                        if toolbar_button(
                            ui,
                            TbIcon::Invert,
                            t(self.lang, "反选", "Invert"),
                            has_rows && !self.busy(),
                        ) {
                            for row in self.rows.iter_mut() {
                                row.checked = !row.checked;
                            }
                        }
                        if toolbar_button(
                            ui,
                            TbIcon::Remove,
                            t(self.lang, "移除", "Remove"),
                            self.any_checked() && !self.busy(),
                        ) {
                            self.remove_checked();
                        }
                        toolbar_separator(ui);
                        // 指定 ID leads the match group: Set ID,
                        // then the three
                        // platform buttons, then 保存修改 — one
                        // group, no separators inside.
                        if toolbar_button(
                            ui,
                            TbIcon::SetId,
                            t(self.lang, "指定 ID", "Set ID"),
                            has_rows && self.any_checked() && !self.busy(),
                        ) {
                            self.id_input.clear();
                            self.id_platform = self.last_platform;
                            self.show_id_dialog = true;
                        }
                        // Manual platform buttons: click one and
                        // matching runs
                        // on that platform only — no automatic
                        // cross-platform chain. TVDB greys out
                        // without a key; TMDB without a key still
                        // clicks through to the settings guidance
                        // in start_match. While a batch runs, the
                        // layout must NOT change while it runs: the
                        // running platform's own button turns into
                        // 停止 in place, the other two just grey
                        // out.
                        {
                            let can_match = has_rows && self.any_checked() && !self.exec_running;
                            let has_tvdb = !self.settings.tvdb_api_key.trim().is_empty();
                            for (platform, name) in [
                                (IdPlatform::Tmdb, "TMDB"),
                                (IdPlatform::Tvdb, "TVDB"),
                                (IdPlatform::Bangumi, "Bangumi"),
                            ] {
                                if self.batch_running && platform == self.last_platform {
                                    if toolbar_button(
                                        ui,
                                        TbIcon::Stop,
                                        t(self.lang, "停止", "Stop"),
                                        true,
                                    ) {
                                        self.batch_cancel.store(true, Ordering::Relaxed);
                                    }
                                } else {
                                    let enabled = !self.batch_running
                                        && can_match
                                        && (platform != IdPlatform::Tvdb || has_tvdb);
                                    if toolbar_button(ui, TbIcon::Match, name, enabled) {
                                        self.start_match(platform);
                                    }
                                }
                            }
                        }
                        // 指定 ID / 平台匹配 / 保存修改 are ONE group:
                        // no separator before the apply button, and
                        // the apply button is labelled 保存修改 in
                        // both output modes. Clicking it
                        // opens the save-destination dialog; conflicts
                        // do not disable it — the dialog's choice of
                        // root re-decides them before executing.
                        let can_execute = !self.busy()
                            && self.rows.iter().any(|r| r.checked && r.preview.is_some());
                        if toolbar_button(
                            ui,
                            TbIcon::Execute,
                            t(self.lang, "保存修改", "Save Changes"),
                            can_execute,
                        ) {
                            self.show_save_dialog = true;
                        }
                        toolbar_separator(ui);
                        if toolbar_button(
                            ui,
                            TbIcon::Nfo,
                            t(self.lang, "NFO 编辑器", "NFO Editor"),
                            true,
                        ) {
                            // Every open starts brand-new and
                            // empty, like Library Cleanup: no
                            // video, no field carried over.
                            self.nfo_editor = NfoEditorState::default();
                            self.show_nfo_editor = true;
                        }
                        if toolbar_button(
                            ui,
                            TbIcon::Cleanup,
                            t(self.lang, "库清理", "Cleanup"),
                            !self.busy(),
                        ) {
                            // Every open starts from a clean slate:
                            // no paths, no checklist, nothing
                            // carried over from last time.
                            self.cleanup = CleanupState::default();
                            self.show_cleanup = true;
                        }
                        if toolbar_button(
                            ui,
                            TbIcon::Settings,
                            t(self.lang, "系统偏好", "Preferences"),
                            true,
                        ) {
                            self.show_settings = true;
                        }
                    },
                );
                // Single flat separator line (no fake shadow).
                let r = resp.response.rect;
                let line_color = ui.visuals().widgets.noninteractive.bg_stroke.color;
                ui.painter().line_segment(
                    [
                        egui::pos2(r.left(), r.bottom() - 0.5),
                        egui::pos2(r.right(), r.bottom() - 0.5),
                    ],
                    egui::Stroke::new(1.0_f32, line_color),
                );
            });

        egui::TopBottomPanel::bottom("footer")
            .frame(
                egui::Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin {
                        left: 12,
                        top: 0,
                        right: 12,
                        bottom: 0,
                    }),
            )
            .show(ctx, |ui| {
                let resp = ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 44.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.add(egui::Label::new(&self.status).truncate());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if self.conflict_count > 0 {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} {} {}",
                                        t(self.lang, "重命名冲突", "Rename conflicts"),
                                        self.conflict_count,
                                        t(self.lang, "个", "")
                                    ))
                                    .color(egui::Color32::from_rgb(205, 95, 95)),
                                );
                            }
                        });
                    },
                );
                let r = resp.response.rect;
                let line_color = ui.visuals().widgets.noninteractive.bg_stroke.color;
                ui.painter().line_segment(
                    [
                        egui::pos2(r.left(), r.top() + 0.5),
                        egui::pos2(r.right(), r.top() + 0.5),
                    ],
                    egui::Stroke::new(1.0_f32, line_color),
                );
            });

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.rows.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(t(
                        self.lang,
                        "把装有电影或电视剧的目录添加进来（也可以直接把文件夹拖进窗口），然后点「在线匹配」。",
                        "Add a folder of movies or shows (or drop one onto the window), then hit Match.",
                    ));
                });
                return;
            }
            // List header: master checkbox + column titles.
            {
                let width = ui.available_width();
                let (hrect, _) =
                    ui.allocate_exact_size(egui::vec2(width, 26.0), egui::Sense::hover());
                let painter = ui.painter();
                let dim = egui::Color32::from_rgba_unmultiplied(150, 150, 150, 255);
                let font12 = egui::FontId::proportional(12.0);
                let all_checked =
                    !self.rows.is_empty() && self.rows.iter().all(|r| r.checked);
                let cb = egui::Rect::from_center_size(
                    egui::pos2(hrect.left() + 17.0, hrect.center().y),
                    egui::vec2(18.0, 18.0),
                );
                let cb_resp = ui.interact(cb, ui.id().with("master_cb"), egui::Sense::click());
                paint_checkbox(&painter, cb, all_checked, cb_resp.hovered(), ui.visuals());
                if cb_resp.clicked() && !self.busy() {
                    let target = !all_checked;
                    for row in self.rows.iter_mut() {
                        row.checked = target;
                    }
                }
                let mid = hrect.center().y;
                paint_text_ink_left(&painter, t(self.lang, "文件", "File"), font12.clone(), dim, hrect.left() + 34.0, mid);
                paint_text_ink_right(&painter, t(self.lang, "状态", "Status"), font12, dim, hrect.right() - 70.0, mid);
                painter.line_segment(
                    [
                        egui::pos2(hrect.left(), hrect.bottom() - 0.5),
                        egui::pos2(hrect.right(), hrect.bottom() - 0.5),
                    ],
                    egui::Stroke::new(
                        1.0_f32,
                        ui.visuals().widgets.noninteractive.bg_stroke.color,
                    ),
                );
            }
            let mut clicked: Option<usize> = None;
            let mut more_clicked: Option<usize> = None;
            let mut toggles: Vec<usize> = Vec::new();
            // Virtualized: only the visible rows are laid out.
            // Rendering every row every frame made libraries of
            // thousands of files crawl (and look frozen).
            egui::ScrollArea::vertical().show_rows(
                ui,
                46.0,
                self.rows.len(),
                |ui, row_range| {
                let dark = ui.visuals().dark_mode;
                let zebra = if dark {
                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, 6)
                } else {
                    egui::Color32::from_rgba_unmultiplied(0, 0, 0, 6)
                };
                let name_color = ui.visuals().text_color();
                let dim_color = egui::Color32::from_rgba_unmultiplied(150, 150, 150, 255);
                let weak_color = if dark {
                    egui::Color32::from_rgb(168, 172, 180)
                } else {
                    egui::Color32::from_rgb(92, 97, 108)
                };
                let sel_fill = if dark {
                    egui::Color32::from_rgba_unmultiplied(90, 140, 255, 60)
                } else {
                    egui::Color32::from_rgba_unmultiplied(60, 120, 255, 50)
                };
                let hover_fill = if dark {
                    egui::Color32::from_rgba_unmultiplied(120, 170, 255, 30)
                } else {
                    egui::Color32::from_rgba_unmultiplied(60, 120, 255, 28)
                };
                let font = egui::FontId::proportional(14.0);
                let font12 = egui::FontId::proportional(12.0);
                for i in row_range {
                    let row = &self.rows[i];
                    let work = &self.works[row.work];
                    let width = ui.available_width();
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(width, 46.0), egui::Sense::click());
                    let painter = ui.painter();
                    if Some(i) == self.selected {
                        painter.rect_filled(rect, 4.0, sel_fill);
                    } else if i % 2 == 1 {
                        painter.rect_filled(rect, 4.0, zebra);
                    }
                    if response.hovered() && Some(i) != self.selected {
                        painter.rect_filled(rect, 4.0, hover_fill);
                    }
                    if response.clicked() {
                        clicked = Some(i);
                    }
                    if row.conflict {
                        let hint = match row.conflict_kind {
                            Some(ConflictKind::TargetExists) => t(
                                self.lang,
                                "目标文件夹里已有同名文件，保存时会跳过这一行、不会覆盖。删掉目标里的那个文件（或换个保存目录）即可。",
                                "A file with this name already exists in the target folder. Saving skips this row and never overwrites. Delete that file (or pick another destination) to fix it.",
                            ),
                            _ => t(
                                self.lang,
                                "列表中有多行要保存成同一个文件，保存时会全部跳过。让它们的名字区分开（比如分出集数）即可。",
                                "Several rows would be saved as the same file. Saving skips them all. Give them distinct names (e.g. episode numbers) to fix it.",
                            ),
                        };
                        response.on_hover_text(hint);
                    }
                    let cb_rect = egui::Rect::from_center_size(
                        egui::pos2(rect.left() + 17.0, rect.center().y),
                        egui::vec2(18.0, 18.0),
                    );
                    let cb_resp =
                        ui.interact(cb_rect, ui.id().with(("cb", i)), egui::Sense::click());
                    paint_checkbox(&painter, cb_rect, row.checked, cb_resp.hovered(), ui.visuals());
                    if cb_resp.clicked() {
                        toggles.push(i);
                    }
                    let line1_y = rect.center().y - 10.0;
                    let line2_y = rect.center().y + 11.0;
                    // Status (line 1, right side).
                    let green = egui::Color32::from_rgb(80, 170, 90);
                    let red = egui::Color32::from_rgb(205, 95, 95);
                    let amber = egui::Color32::from_rgb(230, 170, 60);
                    let (status_text, status_color) = if let Some(err) = &row.exec_error {
                        (err.clone(), red)
                    } else if row.conflict {
                        // Name the reason, not just the red paint:
                        // the two kinds need opposite remedies
                        // (full explanation on hover, below).
                        match row.conflict_kind {
                            Some(ConflictKind::TargetExists) => (
                                t(self.lang, "目标已存在", "Target exists").to_string(),
                                red,
                            ),
                            _ => (
                                t(
                                    self.lang,
                                    "与列表中其他行同名",
                                    "Same target as another row",
                                )
                                .to_string(),
                                red,
                            ),
                        }
                    } else if row.done {
                        (t(self.lang, "已完成", "Done").to_string(), green)
                    } else if work.searching && (row.preview.is_none() || row.ep_missing) {
                        // Still waiting for this row's season to
                        // stream in (rows whose names already
                        // landed fall through to "matched" below).
                        (t(self.lang, "匹配中…", "Matching…").to_string(), dim_color)
                    } else if row.ep_missing {
                        (t(self.lang, "TMDB 无此集", "Not on TMDB").to_string(), amber)
                    } else if work.needs_confirm {
                        // Several candidates, no confident
                        // winner: amber, and the count invites
                        // the click on "more" that settles it.
                        (
                            format!(
                                "{} · {} {}",
                                t(self.lang, "待确认", "To confirm"),
                                work.candidates.len(),
                                t(self.lang, "个候选", "candidates")
                            ),
                            amber,
                        )
                    } else if let Some(cand) = work.matched() {
                        let year = cand
                            .year
                            .map(|y| format!(" ({y})"))
                            .unwrap_or_default();
                        (
                            format!("{} · {}{}", t(self.lang, "已匹配", "Matched"), cand.title, year),
                            green,
                        )
                    } else if work.unrecognized {
                        (t(self.lang, "无法识别", "Unrecognized").to_string(), amber)
                    } else if work.failed {
                        (t(self.lang, "匹配失败", "Failed").to_string(), red)
                    } else if self.batch_running && row.checked {
                        (t(self.lang, "等待中…", "Queued…").to_string(), dim_color)
                    } else {
                        (String::new(), dim_color)
                    };
                    if !status_text.is_empty() {
                        paint_text_ink_right(
                            &painter,
                            &status_text,
                            font12.clone(),
                            status_color,
                            rect.right() - 70.0,
                            rect.center().y,
                        );
                    }
                    // "More" button: opens this work's candidate picker.
                    // The status text and this button form one unit,
                    // centered across the row's two lines.
                    if !work.candidates.is_empty() {
                        let btn_rect = egui::Rect::from_center_size(
                            egui::pos2(rect.right() - 35.0, rect.center().y),
                            egui::vec2(54.0, 24.0),
                        );
                        let btn_resp =
                            ui.interact(btn_rect, ui.id().with(("more", i)), egui::Sense::click());
                        let btn_visuals = *ui.style().interact(&btn_resp);
                        let btn_fill = if !self.busy() && btn_resp.hovered() {
                            ui.visuals().widgets.hovered.bg_fill
                        } else {
                            ui.visuals().widgets.inactive.bg_fill
                        };
                        // A to-confirm work tints its button
                        // amber too: the button is the way out
                        // of that state, so it should catch
                        // the eye like the status text does.
                        let btn_stroke = if work.needs_confirm {
                            egui::Stroke::new(1.5, amber)
                        } else {
                            btn_visuals.bg_stroke
                        };
                        painter.rect(
                            btn_rect,
                            5.0,
                            btn_fill,
                            btn_stroke,
                            egui::StrokeKind::Inside,
                        );
                        let btn_color = if self.busy() {
                            dim_color
                        } else if dark {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(30, 30, 30)
                        };
                        paint_text_ink_centered(
                            &painter,
                            t(self.lang, "更多", "More"),
                            font12.clone(),
                            btn_color,
                            btn_rect.center(),
                        );
                        if btn_resp.clicked() && !self.busy() {
                            more_clicked = Some(i);
                        }
                    }
                    // Line 1: the new file name once the row has
                    // a preview (the original name until then).
                    // A rename conflict paints the new name red —
                    // the row's one conflict flag (the footer
                    // carries the batch count).
                    {
                        let (text, color) = match &row.preview {
                            Some(preview) => (
                                preview_file_name(preview).to_string(),
                                if row.conflict { red } else { name_color },
                            ),
                            None => (row.name.clone(), name_color),
                        };
                        let mut job = egui::text::LayoutJob::simple(
                            text,
                            font.clone(),
                            color,
                            (rect.width() - 34.0 - 290.0).max(80.0),
                        );
                        job.wrap.max_rows = 1;
                        job.wrap.overflow_character = Some('\u{2026}');
                        let galley = painter.layout_job(job);
                        let mb = galley.mesh_bounds;
                        painter.galley(
                            egui::pos2(rect.left() + 34.0 - mb.min.x, line1_y - mb.center().y),
                            galley,
                            color,
                        );
                    }
                    // Line 2: for a matched row, only where the
                    // file will go (its target directory); before
                    // matching, the parsed-info line.
                    {
                        if let Some(preview) = &row.preview {
                            let color = if dark {
                                egui::Color32::from_rgb(140, 180, 235)
                            } else {
                                egui::Color32::from_rgb(40, 90, 170)
                            };
                            let mut line2 = save_to_line(preview, &self.settings, self.lang);
                            if !row.companion_note.is_empty() {
                                line2.push_str(" · ");
                                line2.push_str(&row.companion_note);
                            }
                            let mut job = egui::text::LayoutJob::simple(
                                line2,
                                font12.clone(),
                                color,
                                (rect.width() - 34.0 - 10.0).max(80.0),
                            );
                            job.wrap.max_rows = 1;
                            job.wrap.overflow_character = Some('\u{2026}');
                            let galley = painter.layout_job(job);
                            let mb = galley.mesh_bounds;
                            painter.galley(
                                egui::pos2(rect.left() + 34.0 - mb.min.x, line2_y - mb.center().y),
                                galley,
                                color,
                            );
                        } else {
                            let mut bits: Vec<String> = Vec::new();
                            bits.push(if work.parsed.title.is_empty() {
                                "—".to_string()
                            } else {
                                work.parsed.title.clone()
                            });
                            match ep_code(&row.parsed) {
                                Some(code) => bits.push(code),
                                None => bits.push(t(self.lang, "电影", "Movie").to_string()),
                            }
                            bits.push(work.method.label(self.lang).to_string());
                            if row.small || row.parsed.is_extra {
                                bits.push(t(self.lang, "附属", "Extra").to_string());
                            }
                            if !row.subtitles.is_empty() {
                                bits.push(format!(
                                    "{} ×{}",
                                    t(self.lang, "字幕", "Subs"),
                                    row.subtitles.len()
                                ));
                            }
                            if !row.companions.is_empty() {
                                bits.push(format!(
                                    "{} ×{}",
                                    t(self.lang, "配套", "Companions"),
                                    row.companions.len()
                                ));
                            }
                            let mut job = egui::text::LayoutJob::default();
                            job.append(
                                &bits.join(" · "),
                                0.0,
                                egui::TextFormat {
                                    font_id: font12.clone(),
                                    color: weak_color,
                                    ..Default::default()
                                },
                            );
                            if work.failed {
                                if let Some(reason) = &work.fail_reason {
                                    job.append(
                                        &format!(" · {reason}"),
                                        0.0,
                                        egui::TextFormat {
                                            font_id: font12.clone(),
                                            color: egui::Color32::from_rgb(205, 95, 95),
                                            ..Default::default()
                                        },
                                    );
                                }
                            }
                            job.wrap.max_width = (rect.width() - 34.0 - 10.0).max(80.0);
                            job.wrap.max_rows = 1;
                            job.wrap.overflow_character = Some('\u{2026}');
                            let galley = painter.layout_job(job);
                            let mb = galley.mesh_bounds;
                            painter.galley(
                                egui::pos2(rect.left() + 34.0 - mb.min.x, line2_y - mb.center().y),
                                galley,
                                weak_color,
                            );
                        }
                    }
                }
            });
            for i in toggles {
                if !self.busy() {
                    if let Some(row) = self.rows.get_mut(i) {
                        row.checked = !row.checked;
                    }
                }
            }
            if let Some(index) = clicked {
                self.selected = Some(index);
            }
            if let Some(index) = more_clicked {
                self.selected = Some(index);
                if let Some(row) = self.rows.get(index) {
                    // The ID row starts on the platform the work
                    // already belongs to, else the last-used one.
                    let id_platform = self
                        .works
                        .get(row.work)
                        .and_then(|w| w.parsed.platform_id())
                        .map(|(p, _)| p)
                        .unwrap_or(self.last_platform);
                    self.picker = Some(PickerUi {
                        work: row.work,
                        id_input: String::new(),
                        id_platform,
                    });
                }
            }
        });
    }
}

impl VideoTagApp {
    /// Manual platform-ID dialog (toolbar): pin one ID, on one
    /// chosen platform, on every work the checked rows belong
    /// to and match by ID lookup. The platform choice starts at
    /// the last-used match platform.
    fn id_dialog_window(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let mut open = self.show_id_dialog;
        let mut apply = false;
        let mut cancel = false;
        let mut platform = self.id_platform;
        egui::Window::new(t(lang, "指定 ID", "Set ID"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .movable(false)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_size(egui::vec2(400.0, 252.0))
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} {} {}",
                    t(lang, "给所有勾选文件所属的作品指定", "Assign a"),
                    platform_label(platform),
                    t(
                        lang,
                        "ID，按 ID 重新匹配。",
                        "ID to every checked file's work and match by ID."
                    ),
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    for (p, label) in [
                        (IdPlatform::Tmdb, "TMDB"),
                        (IdPlatform::Tvdb, "TVDB"),
                        (IdPlatform::Bangumi, "Bangumi"),
                    ] {
                        if segment_button(ui, label, platform == p, egui::vec2(84.0, 28.0)) {
                            platform = p;
                        }
                    }
                });
                ui.add_space(8.0);
                let valid = parse_platform_id_input(&self.id_input, platform).is_some();
                let hint = match platform {
                    IdPlatform::Tmdb => "TMDB-48455",
                    IdPlatform::Tvdb => "TVDB-78801",
                    IdPlatform::Bangumi => "BGM-64131",
                };
                let resp = ui.add_sized(
                    [ui.available_width(), 26.0],
                    egui::TextEdit::singleline(&mut self.id_input)
                        .margin(egui::Margin {
                            left: 4,
                            top: self.field_margin_top,
                            right: 4,
                            bottom: 2,
                        })
                        .hint_text(hint),
                );
                if valid && resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    apply = true;
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if painted_button(
                            ui,
                            t(lang, "应用", "Apply"),
                            14.0,
                            egui::vec2(92.0, 32.0),
                            valid,
                        ) {
                            apply = true;
                        }
                        if painted_button(
                            ui,
                            t(lang, "取消", "Cancel"),
                            14.0,
                            egui::vec2(92.0, 32.0),
                            true,
                        ) {
                            cancel = true;
                        }
                    });
                });
            });
        self.id_platform = platform;
        self.show_id_dialog = open && !apply && !cancel;
        if cancel {
            self.id_input.clear();
        }
        if apply {
            if let Some(id) = parse_platform_id_input(&self.id_input, platform) {
                let mut works: Vec<usize> = Vec::new();
                for row in &self.rows {
                    if row.checked && !works.contains(&row.work) {
                        works.push(row.work);
                    }
                }
                self.id_input.clear();
                self.start_id_match(id, platform, works);
            }
        }
    }

    /// Save-destination dialog: the 保存修改 button opens this.
    /// The user picks where the checked files go — export folder,
    /// the last export folder again, or rename in place — and
    /// execution starts immediately on the choice (this
    /// replaces the Settings-based output dir).
    fn save_dialog_window(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let mut open = self.show_save_dialog;
        let count = self
            .rows
            .iter()
            .filter(|r| r.checked && r.preview.is_some())
            .count();
        let last_dir = self.settings.output_dir.clone();
        // None = still deciding; Some(choice) where choice is
        // Some(dir) to export there, None to rename in place.
        let mut action: Option<Option<PathBuf>> = None;
        let mut cancel = false;
        egui::Window::new(t(lang, "保存修改", "Save Changes"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .movable(false)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_size(egui::vec2(420.0, 280.0))
            .show(ctx, |ui| {
                ui.label(format!(
                    "{} {} {}",
                    t(lang, "将保存", "Save"),
                    count,
                    t(
                        lang,
                        "个已勾选文件，保存到哪里？",
                        "checked files — where to?"
                    )
                ));
                ui.add_space(10.0);
                let width = ui.available_width();
                if let Some(dir) = &last_dir {
                    ui.label(t(lang, "上次导出目录：", "Last export folder:"));
                    ui.add(egui::Label::new(dir.display().to_string()).truncate());
                    ui.add_space(6.0);
                    if painted_button(
                        ui,
                        t(lang, "保存到上次目录", "Save to the last folder"),
                        13.0,
                        egui::vec2(width, 30.0),
                        count > 0,
                    ) {
                        action = Some(Some(dir.clone()));
                    }
                    ui.add_space(8.0);
                }
                if painted_button(
                    ui,
                    t(lang, "选择导出目录…", "Choose export folder…"),
                    13.0,
                    egui::vec2(width, 30.0),
                    count > 0,
                ) {
                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                    {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            action = Some(Some(dir));
                        }
                    }
                }
                ui.add_space(8.0);
                if painted_button(
                    ui,
                    t(lang, "原地改名", "Rename in place"),
                    13.0,
                    egui::vec2(width, 30.0),
                    count > 0,
                ) {
                    action = Some(None);
                }
                ui.add_space(10.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if painted_button(
                        ui,
                        t(lang, "取消", "Cancel"),
                        13.0,
                        egui::vec2(84.0, 28.0),
                        true,
                    ) {
                        cancel = true;
                    }
                });
            });
        if cancel {
            open = false;
        }
        if let Some(choice) = action {
            // Root the previews at the chosen destination first so
            // targets and conflicts are re-decided for it, then go.
            if self.settings.output_dir != choice {
                self.settings.output_dir = choice;
                store_settings(&self.settings);
            }
            self.refresh_previews();
            open = false;
            self.start_execute();
        }
        self.show_save_dialog = open;
    }

    /// The standalone offline NFO editor window: pick a video
    /// first, edit its same-stem NFO's fields, optionally pick
    /// artwork (a local image or a built-in preset set), save
    /// next to the video. Overwriting asks for a second click.
    /// Kick off the cleanup scan on a background thread (the
    /// walks stat every file under the roots — not UI work).
    fn start_cleanup_scan(&mut self) {
        let roots = self.cleanup.paths.clone();
        let (tx, rx) = channel();
        self.cleanup.rx = Some(rx);
        self.cleanup.scanned = false;
        self.cleanup.confirm = false;
        // EVERYTHING walks inside the thread — including the
        // duplicate-work snapshot, which reads every video file
        // under the paths. Doing that part on the UI thread froze
        // the app for minutes on a big NAS tree before the
        // window even opened (2026-12-04 field report).
        std::thread::spawn(move || {
            let dups = dup_works_from_paths(&roots);
            let _ = tx.send(scan_cleanup(&roots, &dups));
        });
    }

    fn poll_cleanup(&mut self) {
        let mut event = None;
        let mut disconnected = false;
        if let Some(rx) = &self.cleanup.rx {
            match rx.try_recv() {
                Ok(items) => event = Some(items),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.cleanup.rx = None;
            self.cleanup.scanned = true;
        }
        if let Some(items) = event {
            self.cleanup.rx = None;
            if self.show_cleanup {
                self.cleanup.scanned = true;
                self.cleanup.items = items;
            } else {
                // The window was closed mid-scan: the list was
                // auto-cleared on close, so drop this result.
                self.cleanup.scanned = false;
            }
        }
    }

    /// Drop every row whose video was trashed (or lived under a
    /// trashed folder), then drop the works that lost all their
    /// rows and remap the survivors' indices. Match state of
    /// surviving works is untouched.
    fn prune_trashed(&mut self, trashed: &[PathBuf]) {
        if trashed.is_empty() {
            return;
        }
        let gone = |p: &Path| trashed.iter().any(|t| p == t || p.starts_with(t));
        self.rows.retain(|r| !gone(&r.path));
        let mut remap = vec![usize::MAX; self.works.len()];
        let mut works: Vec<Work> = Vec::new();
        for (i, work) in std::mem::take(&mut self.works).into_iter().enumerate() {
            if self.rows.iter().any(|r| r.work == i) {
                remap[i] = works.len();
                works.push(work);
            }
        }
        self.works = works;
        for row in &mut self.rows {
            row.work = remap[row.work];
        }
        self.roots = roots_in_use(&self.roots, &self.rows);
        self.selected = None;
        self.row_index_dirty = true;
        self.refresh_previews();
    }

    /// Send every checked cleanup item to the system Trash /
    /// Recycle Bin. Failed items stay on the list with the
    /// error in the status line; trashed rows leave the main
    /// list via `prune_trashed`.
    fn execute_cleanup(&mut self) {
        let lang = self.lang;
        let mut trashed: Vec<PathBuf> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let mut freed = 0u64;
        let chosen: Vec<usize> = self
            .cleanup
            .items
            .iter()
            .enumerate()
            .filter(|(_, i)| i.checked)
            .map(|(idx, _)| idx)
            .collect();
        for idx in &chosen {
            let item = &self.cleanup.items[*idx];
            // Companions first, then the video itself. A failed
            // companion is reported by name; the item still
            // counts as trashed when the video lands.
            for extra in &item.extras {
                if let Err(e) = trash::delete(extra) {
                    failed.push(format!(
                        "{} ({e})",
                        extra
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ));
                }
            }
            match trash::delete(&item.path) {
                Ok(()) => {
                    trashed.push(item.path.clone());
                    freed += item.bytes;
                }
                Err(e) => failed.push(format!(
                    "{} ({e})",
                    item.path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )),
            }
        }
        let done = trashed.len();
        self.cleanup
            .items
            .retain(|i| !trashed.iter().any(|t| *t == i.path));
        self.cleanup.confirm = false;
        self.prune_trashed(&trashed);
        self.cleanup.status = if failed.is_empty() {
            format!(
                "{} {} {}，{} {}",
                t(lang, "已移到废纸篓", "Trashed"),
                done,
                t(lang, "项", "item(s)"),
                t(lang, "腾出", "reclaimed"),
                fmt_bytes(freed)
            )
        } else {
            format!(
                "{} {} {}；{}：{}",
                t(lang, "已移到废纸篓", "Trashed"),
                done,
                t(lang, "项", "item(s)"),
                t(lang, "失败", "failed"),
                failed.join("、")
            )
        };
    }

    fn cleanup_window(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let mut open = self.show_cleanup;
        let mut rescan = false;
        let mut execute = false;
        let mut close_clicked = false;
        let mut add_path: Option<PathBuf> = None;
        let mut remove_path: Option<PathBuf> = None;
        // Same layout discipline as the NFO editor: scrollbar
        // 5px from the window's right edge, content padded 17px
        // inside it, fixed header and footer.
        let side_pad = egui::Margin {
            left: 0,
            right: 17,
            top: 0,
            bottom: 0,
        };
        egui::Window::new(t(lang, "库清理", "Library Cleanup"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .movable(false)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .frame(
                egui::Frame::window(&ctx.style()).inner_margin(egui::Margin {
                    left: 22,
                    right: 5,
                    top: 16,
                    bottom: 20,
                }),
            )
            .fixed_size(egui::vec2(660.0, 580.0))
            .show(ctx, |ui| {
                egui::Frame::NONE.inner_margin(side_pad).show(ui, |ui| {
                    // Cleanup has its OWN paths, independent of
                    // the main list: importing filters out
                    // video-less folders, so a tree that needs
                    // cleaning most may not be addable there.
                    let paths = self.cleanup.paths.clone();
                    for path in &paths {
                        ui.horizontal(|ui| {
                            if painted_button(
                                ui,
                                t(lang, "移除", "Remove"),
                                12.0,
                                egui::vec2(56.0, 24.0),
                                true,
                            ) {
                                remove_path = Some(path.clone());
                            }
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(ui.available_width(), 24.0),
                                egui::Sense::hover(),
                            );
                            paint_text_ink_left(
                                ui.painter(),
                                &path.to_string_lossy(),
                                egui::FontId::proportional(13.0),
                                ui.visuals().text_color(),
                                rect.left(),
                                rect.center().y,
                            );
                        });
                        ui.add_space(3.0);
                    }
                    // One shared row: the help line on the left
                    // (ink-centered against the button), Add
                    // Folder on the right. Adding a path rescans
                    // automatically, so there is no Rescan button.
                    ui.horizontal(|ui| {
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(360.0, 28.0), egui::Sense::hover());
                        paint_text_ink_left(
                            ui.painter(),
                            t(
                                lang,
                                "帮助清理：重复作品、多余视频、空目录。",
                                "Helps clean up: duplicate works, extra videos, empty folders.",
                            ),
                            egui::FontId::proportional(13.0),
                            ui.visuals().text_color(),
                            rect.left(),
                            rect.center().y,
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if painted_button(
                                ui,
                                t(lang, "添加目录…", "Add Folder…"),
                                13.0,
                                egui::vec2(110.0, 28.0),
                                true,
                            ) {
                                #[cfg(any(target_os = "macos", target_os = "windows"))]
                                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                    add_path = Some(dir);
                                }
                            }
                        });
                    });
                    ui.add_space(10.0);
                    hairline(ui);
                    ui.add_space(10.0);
                });
                let scroll_h = (ui.available_height() - 78.0).max(200.0);
                egui::ScrollArea::vertical()
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE.inner_margin(side_pad).show(ui, |ui| {
                            if self.cleanup.rx.is_some() {
                                ui.label(t(lang, "正在扫描…", "Scanning…"));
                            } else if !self.cleanup.scanned {
                                if !self.cleanup.paths.is_empty() {
                                    ui.label(t(lang, "正在准备扫描…", "Preparing the scan…"));
                                }
                            } else if self.cleanup.items.is_empty() {
                                ui.label(t(
                                    lang,
                                    "没有发现要清理的东西，库很整齐。",
                                    "Nothing to clean — the library is tidy.",
                                ));
                            }
                            for (kind, heading) in [
                                (
                                    CleanupKind::DupWork,
                                    t(
                                        lang,
                                        "重复作品（同 TMDB ID，留大的）",
                                        "Duplicate works (same TMDB id, largest kept)",
                                    ),
                                ),
                                (
                                    CleanupKind::ExtraVideo,
                                    t(
                                        lang,
                                        "多余视频（同目录同集 / 同片多份，留大的）",
                                        "Extra videos (same episode / same movie, largest kept)",
                                    ),
                                ),
                                (
                                    CleanupKind::EmptyDir,
                                    t(
                                        lang,
                                        "空目录（没有视频）",
                                        "Empty folders (no video inside)",
                                    ),
                                ),
                            ] {
                                let mut any = false;
                                for item in self.cleanup.items.iter_mut().filter(|i| i.kind == kind)
                                {
                                    if !any {
                                        ui.add_space(6.0);
                                        editor_label(ui, heading);
                                        ui.add_space(4.0);
                                        any = true;
                                    }
                                    ui.horizontal(|ui| {
                                        ui.checkbox(&mut item.checked, "");
                                        ui.vertical(|ui| {
                                            let name = if item.is_dir {
                                                item.path
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().into_owned())
                                                    .unwrap_or_default()
                                            } else {
                                                item.path
                                                    .file_name()
                                                    .map(|n| n.to_string_lossy().into_owned())
                                                    .unwrap_or_default()
                                            };
                                            ui.label(name);
                                            let mut detail = item
                                                .path
                                                .parent()
                                                .map(|p| p.to_string_lossy().into_owned())
                                                .unwrap_or_default();
                                            detail
                                                .push_str(&format!(" · {}", fmt_bytes(item.bytes)));
                                            if !item.kept.is_empty() {
                                                detail.push_str(&format!(
                                                    " · {} {}",
                                                    t(lang, "保留", "kept"),
                                                    item.kept
                                                ));
                                            }
                                            if !item.extras.is_empty() {
                                                let names: Vec<String> = item
                                                    .extras
                                                    .iter()
                                                    .map(|c| {
                                                        c.file_name()
                                                            .map(|n| {
                                                                n.to_string_lossy().into_owned()
                                                            })
                                                            .unwrap_or_default()
                                                    })
                                                    .collect();
                                                detail.push_str(&format!(
                                                    " · {}：{}",
                                                    t(lang, "配套一起删", "companions go too"),
                                                    names.join("、")
                                                ));
                                            }
                                            ui.label(
                                                egui::RichText::new(detail)
                                                    .size(12.0)
                                                    .color(ui.visuals().weak_text_color()),
                                            );
                                        });
                                    });
                                    ui.add_space(4.0);
                                }
                            }
                            ui.add_space(4.0);
                        });
                    });
                egui::Frame::NONE.inner_margin(side_pad).show(ui, |ui| {
                    ui.add_space(6.0);
                    let checked_count = self.cleanup.items.iter().filter(|i| i.checked).count();
                    let checked_bytes: u64 = self
                        .cleanup
                        .items
                        .iter()
                        .filter(|i| i.checked)
                        .map(|i| i.bytes)
                        .sum();
                    if !self.cleanup.status.is_empty() {
                        ui.label(self.cleanup.status.clone());
                    } else if checked_count > 0 {
                        ui.label(format!(
                            "{} {} {}，{} {}",
                            t(lang, "已勾选", "Checked"),
                            checked_count,
                            t(lang, "项", "item(s)"),
                            t(lang, "可腾出", "reclaimable"),
                            fmt_bytes(checked_bytes)
                        ));
                    } else {
                        ui.label(" ");
                    }
                    hairline(ui);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let exec_label = if self.cleanup.confirm {
                            t(lang, "确认移到废纸篓", "Confirm Trash")
                        } else {
                            t(lang, "移到废纸篓", "Move to Trash")
                        };
                        if painted_button(
                            ui,
                            exec_label,
                            14.0,
                            egui::vec2(150.0, 32.0),
                            checked_count > 0,
                        ) {
                            if self.cleanup.confirm {
                                execute = true;
                            } else {
                                self.cleanup.confirm = true;
                            }
                        }
                        if painted_button(
                            ui,
                            t(lang, "关闭", "Close"),
                            14.0,
                            egui::vec2(92.0, 32.0),
                            true,
                        ) {
                            close_clicked = true;
                        }
                        if self.cleanup.confirm {
                            ui.label(t(
                                lang,
                                "再点一次确认（进废纸篓，可恢复）。",
                                "Click again to confirm (recoverable from Trash).",
                            ));
                        }
                    });
                });
            });
        if let Some(dir) = add_path {
            if !self.cleanup.paths.contains(&dir) {
                self.cleanup.paths.push(dir);
                rescan = true;
            }
        }
        if let Some(dir) = remove_path {
            self.cleanup.paths.retain(|p| *p != dir);
            self.cleanup.items.retain(|i| !i.path.starts_with(&dir));
            self.cleanup.confirm = false;
        }
        if rescan {
            self.start_cleanup_scan();
        }
        if execute {
            self.execute_cleanup();
        }
        if close_clicked {
            open = false;
        }
        if !open {
            // Auto-clear on close (the user's call: no separate
            // Clear button) — paths included. The window opens
            // brand-new and empty every time.
            self.cleanup.paths.clear();
            self.cleanup.items.clear();
            self.cleanup.scanned = false;
            self.cleanup.confirm = false;
            self.cleanup.status.clear();
        }
        self.show_cleanup = open;
    }

    fn nfo_editor_window(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let mut open = self.show_nfo_editor;
        let mut close_clicked = false;
        let margin_top = self.field_margin_top;
        let ed = &mut self.nfo_editor;
        // A finished by-ID fetch lands here: fill the form
        // from the fetched record, or report why it failed.
        let fetch_result = ed.fetch_rx.as_ref().map(|rx| rx.try_recv());
        match fetch_result {
            Some(Ok(Ok(fetched))) => {
                ed.fetch_rx = None;
                let cand = &fetched.cand;
                let title = cand.title.clone();
                let year = cand.year;
                let had_artwork = !cand.poster_path.is_empty() || !cand.backdrop_path.is_empty();
                editor_apply_candidate(ed, cand);
                let mut images: Vec<&str> = Vec::new();
                if let Some(path) = &fetched.poster {
                    ed.poster = Some(ArtworkSource::File(path.clone()));
                    images.push(t(lang, "海报", "poster"));
                }
                if let Some(path) = &fetched.fanart {
                    ed.fanart = Some(ArtworkSource::File(path.clone()));
                    images.push(t(lang, "背景", "fanart"));
                }
                if let Some(path) = &fetched.logo {
                    ed.logo = Some(ArtworkSource::File(path.clone()));
                    images.push("logo");
                }
                ed.confirm_overwrite = false;
                ed.status = match year {
                    Some(y) => format!("{}: {} ({y})", t(lang, "已拉取", "Fetched"), title),
                    None => format!("{}: {}", t(lang, "已拉取", "Fetched"), title),
                };
                if !images.is_empty() {
                    ed.status += &format!(
                        "{}: {}",
                        t(lang, "；图片已下载", "; images downloaded"),
                        images.join(", ")
                    );
                } else if had_artwork {
                    ed.status += t(lang, "；图片没能下载下来", "; images failed to download");
                }
            }
            Some(Ok(Err(msg))) => {
                ed.fetch_rx = None;
                ed.status = msg;
            }
            Some(Err(std::sync::mpsc::TryRecvError::Empty)) => {
                ctx.request_repaint();
            }
            Some(Err(std::sync::mpsc::TryRecvError::Disconnected)) => {
                ed.fetch_rx = None;
            }
            None => {}
        }
        // Layout (2026-12-04 revision): the window frame's right
        // margin is only 5px so the scroll area's vertical
        // scrollbar sits 5px from the window's right edge; the
        // header, the form and the footer each carry a 17px
        // right inner margin of their own, which keeps text and
        // controls at the usual 22px inset and clear of the bar.
        // Header and footer are fixed; only the form scrolls.
        let side_pad = egui::Margin {
            left: 0,
            right: 17,
            top: 0,
            bottom: 0,
        };
        egui::Window::new(t(lang, "NFO 编辑器", "NFO Editor"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .movable(false)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .frame(
                egui::Frame::window(&ctx.style()).inner_margin(egui::Margin {
                    left: 22,
                    right: 5,
                    top: 16,
                    bottom: 20,
                }),
            )
            .fixed_size(egui::vec2(580.0, 680.0))
            .show(ctx, |ui| {
                // Fixed header: open buttons + the current file.
                egui::Frame::NONE.inner_margin(side_pad).show(ui, |ui| {
                    // Open a video (primary) or an .nfo (secondary).
                    ui.horizontal(|ui| {
                        if painted_button(
                            ui,
                            t(lang, "选择视频…", "Open Video…"),
                            13.0,
                            egui::vec2(110.0, 28.0),
                            true,
                        ) {
                            #[cfg(any(target_os = "macos", target_os = "windows"))]
                            if let Some(path) = pick_editor_file(false) {
                                *ed = nfo_editor_load(&path);
                            }
                        }
                        if painted_button(
                            ui,
                            t(lang, "打开 .nfo…", "Open .nfo…"),
                            13.0,
                            egui::vec2(110.0, 28.0),
                            true,
                        ) {
                            #[cfg(any(target_os = "macos", target_os = "windows"))]
                            if let Some(path) = pick_editor_file(false) {
                                *ed = nfo_editor_load(&path);
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.label(if ed.source_name.is_empty() {
                        t(
                            lang,
                            "尚未选择视频：先选一个视频文件，再编辑它的 .nfo。",
                            "No video yet: pick a video file first, then edit its .nfo.",
                        )
                        .to_string()
                    } else {
                        ed.source_name.clone()
                    });
                    ui.add_space(10.0);
                    hairline(ui);
                    ui.add_space(10.0);
                });
                // Scrolling form. The footer below it is fixed:
                // status line + hairline + buttons ≈ 78px.
                let scroll_h = (ui.available_height() - 78.0).max(200.0);
                egui::ScrollArea::vertical()
                    .max_height(scroll_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::NONE.inner_margin(side_pad).show(ui, |ui| {
                            // Type (root tag).
                            editor_label(ui, t(lang, "类型", "Type"));
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                for (idx, label) in
                                    [(0usize, "movie"), (1, "episodedetails"), (2, "tvshow")]
                                {
                                    if segment_button(
                                        ui,
                                        label,
                                        ed.kind == idx,
                                        egui::vec2(130.0, 26.0),
                                    ) {
                                        ed.kind = idx;
                                        ed.confirm_overwrite = false;
                                    }
                                }
                            });
                            ui.add_space(10.0);
                            editor_field(
                                ui,
                                t(lang, "标题", "Title"),
                                &mut ed.title,
                                1,
                                margin_top,
                            );
                            editor_field(
                                ui,
                                t(lang, "原标题", "Original title"),
                                &mut ed.original_title,
                                1,
                                margin_top,
                            );
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(150.0);
                                    editor_field(
                                        ui,
                                        t(lang, "年份", "Year"),
                                        &mut ed.year,
                                        1,
                                        margin_top,
                                    );
                                });
                                ui.vertical(|ui| {
                                    ui.set_width(200.0);
                                    editor_field(
                                        ui,
                                        t(
                                            lang,
                                            "日期（YYYY-MM-DD）",
                                            "Date premiered (YYYY-MM-DD)",
                                        ),
                                        &mut ed.premiered,
                                        1,
                                        margin_top,
                                    );
                                });
                                ui.vertical(|ui| {
                                    editor_field(
                                        ui,
                                        t(lang, "评分", "Rating"),
                                        &mut ed.rating,
                                        1,
                                        margin_top,
                                    );
                                });
                            });
                            editor_field(
                                ui,
                                t(lang, "简介", "Plot / description"),
                                &mut ed.plot,
                                4,
                                margin_top,
                            );
                            editor_field(
                                ui,
                                t(lang, "类型（逗号分隔）", "Genres (comma-separated)"),
                                &mut ed.genres,
                                1,
                                margin_top,
                            );
                            editor_field(
                                ui,
                                t(
                                    lang,
                                    "导演（逗号分隔）",
                                    "Directors (comma-separated)",
                                ),
                                &mut ed.directors,
                                1,
                                margin_top,
                            );
                            editor_field(
                                ui,
                                t(
                                    lang,
                                    "演员（每行一位：演员 - 角色）",
                                    "Actors (one per line: Name - Role)",
                                ),
                                &mut ed.actors,
                                3,
                                margin_top,
                            );
                            if ed.kind == 1 {
                                editor_field(
                                    ui,
                                    t(lang, "剧名", "Show title"),
                                    &mut ed.show_title,
                                    1,
                                    margin_top,
                                );
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(120.0);
                                        editor_field(
                                            ui,
                                            t(lang, "季", "Season"),
                                            &mut ed.season,
                                            1,
                                            margin_top,
                                        );
                                    });
                                    ui.vertical(|ui| {
                                        ui.set_width(120.0);
                                        editor_field(
                                            ui,
                                            t(lang, "集", "Episode"),
                                            &mut ed.episode,
                                            1,
                                            margin_top,
                                        );
                                    });
                                    ui.vertical(|ui| {
                                        editor_field(
                                            ui,
                                            t(lang, "播出日期", "Aired date"),
                                            &mut ed.aired,
                                            1,
                                            margin_top,
                                        );
                                    });
                                });
                            }
                            // uniqueid: provider + value, both optional.
                            editor_label(
                                ui,
                                t(
                                    lang,
                                    "唯一 ID（可留空）",
                                    "Unique ID (may be empty)",
                                ),
                            );
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                for (idx, label) in
                                    [(0usize, "tmdb"), (1, "imdb"), (2, "tvdb"), (3, "bangumi")]
                                {
                                    if segment_button(
                                        ui,
                                        label,
                                        ed.uid_type == idx,
                                        egui::vec2(76.0, 26.0),
                                    ) {
                                        ed.uid_type = idx;
                                    }
                                }
                                ui.add_sized(
                                    [ui.available_width(), 26.0],
                                    egui::TextEdit::singleline(&mut ed.uid_value).margin(
                                        egui::Margin {
                                            left: 4,
                                            top: margin_top,
                                            right: 4,
                                            bottom: 2,
                                        },
                                    ),
                                );
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let fetching = ed.fetch_rx.is_some();
                                let id_ok = ed.uid_value.trim().parse::<u64>().is_ok();
                                let fetch_label = if fetching {
                                    t(lang, "拉取中…", "Fetching…")
                                } else {
                                    t(lang, "按 ID 拉取", "Fetch by ID")
                                };
                                if painted_button(
                                    ui,
                                    fetch_label,
                                    13.0,
                                    egui::vec2(110.0, 28.0),
                                    id_ok && !fetching,
                                ) {
                                    if ed.uid_type == 1 {
                                        ed.status = t(
                                            lang,
                                            "IMDb 没有可用的公开接口，无法按 ID 拉取；ID 本身仍会写进 NFO。",
                                            "IMDb has no usable public API to fetch from; the ID itself is still written to the NFO.",
                                        )
                                        .to_string();
                                    } else {
                                        let platform = match ed.uid_type {
                                            2 => IdPlatform::Tvdb,
                                            3 => IdPlatform::Bangumi,
                                            _ => IdPlatform::Tmdb,
                                        };
                                        let cfg = SourceConfig::from_settings(
                                            &self.settings,
                                            self.lang,
                                        );
                                        if !cfg.platform_ready(platform) {
                                            ed.status = t(
                                                lang,
                                                "这个平台还没配置好（见系统偏好），暂时拉不了。",
                                                "This platform is not set up yet (see Preferences).",
                                            )
                                            .to_string();
                                        } else if let Ok(id) =
                                            ed.uid_value.trim().parse::<u64>()
                                        {
                                            let (tx, rx) = channel();
                                            ed.fetch_rx = Some(rx);
                                            let is_tv = ed.kind != 0;
                                            let label = platform_label(platform);
                                            std::thread::spawn(move || {
                                                let result = match lookup_id(
                                                    &cfg, platform, id, is_tv,
                                                ) {
                                                    Ok(Some(cand)) => {
                                                        let mut fetched = EditorFetched {
                                                            cand,
                                                            poster: None,
                                                            fanart: None,
                                                            logo: None,
                                                        };
                                                        let dir = std::env::temp_dir()
                                                            .join("videotag-editor-fetch");
                                                        let _ =
                                                            std::fs::create_dir_all(&dir);
                                                        let mut grab = |url: Option<String>,
                                                                        name: &str,
                                                                        fallback: &str|
                                                         -> Option<PathBuf> {
                                                            let url = url?;
                                                            let dst = dir.join(format!(
                                                                "{name}.{}",
                                                                url_image_ext(&url, fallback)
                                                            ));
                                                            videotag_sources::http::download_to_file(
                                                                &url, &dst,
                                                            )
                                                            .ok()
                                                            .map(|_| dst)
                                                        };
                                                        fetched.poster = grab(
                                                            videotag_sources::poster_url(
                                                                &fetched.cand.poster_path,
                                                            ),
                                                            "poster",
                                                            "jpg",
                                                        );
                                                        fetched.fanart = grab(
                                                            videotag_sources::backdrop_url(
                                                                &fetched.cand.backdrop_path,
                                                            ),
                                                            "fanart",
                                                            "jpg",
                                                        );
                                                        fetched.logo = grab(
                                                            videotag_sources::logo_url(
                                                                &fetched.cand.logo_path,
                                                            ),
                                                            "logo",
                                                            "png",
                                                        );
                                                        Ok(fetched)
                                                    }
                                                    Ok(None) => Err(if lang == Lang::Zh {
                                                        format!(
                                                            "在 {label} 上查不到 ID {id}"
                                                        )
                                                    } else {
                                                        format!(
                                                            "ID {id} not found on {label}"
                                                        )
                                                    }),
                                                    Err(e) => Err(e),
                                                };
                                                let _ = tx.send(result);
                                            });
                                        }
                                    }
                                }
                                ui.add_space(4.0);
                                editor_inline_label(
                                    ui,
                                    t(
                                        lang,
                                        "按上面的类型＋ID 从网上拉取资料和图片，填进表单。",
                                        "Fetch this ID's record and images online, and fill the form.",
                                    ),
                                    300.0,
                                    28.0,
                                );
                            });
                            ui.add_space(12.0);
                            hairline(ui);
                            ui.add_space(10.0);
                            // Artwork: own image or a built-in preset set.
                            editor_label(ui, t(lang, "封面图片（可选）", "Artwork (optional)"));
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if painted_button(
                                    ui,
                                    t(lang, "选海报图…", "Pick Poster…"),
                                    13.0,
                                    egui::vec2(110.0, 28.0),
                                    true,
                                ) {
                                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                                    if let Some(path) = pick_editor_file(true) {
                                        ed.poster = Some(ArtworkSource::File(path));
                                        ed.confirm_overwrite = false;
                                    }
                                }
                                if painted_button(
                                    ui,
                                    t(lang, "选背景图…", "Pick Fanart…"),
                                    13.0,
                                    egui::vec2(110.0, 28.0),
                                    true,
                                ) {
                                    #[cfg(any(target_os = "macos", target_os = "windows"))]
                                    if let Some(path) = pick_editor_file(true) {
                                        ed.fanart = Some(ArtworkSource::File(path));
                                        ed.confirm_overwrite = false;
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                editor_inline_label(
                                    ui,
                                    t(lang, "内置图集：", "Preset sets:"),
                                    84.0,
                                    26.0,
                                );
                                for set in PRESET_SETS {
                                    let label = if lang == Lang::Zh {
                                        set.label_zh
                                    } else {
                                        set.label_en
                                    };
                                    let selected = matches!(
                                        &ed.poster,
                                        Some(ArtworkSource::Preset(id, _)) if *id == set.id
                                    );
                                    if segment_button(ui, label, selected, egui::vec2(96.0, 26.0)) {
                                        // Every pick deals one of
                                        // the type's three sets at
                                        // random.
                                        let variant = roll_preset_variant();
                                        ed.poster =
                                            Some(ArtworkSource::Preset(set.id, variant));
                                        ed.fanart =
                                            Some(ArtworkSource::Preset(set.id, variant));
                                        ed.confirm_overwrite = false;
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            let describe = |src: &Option<ArtworkSource>| -> String {
                                match src {
                                    Some(ArtworkSource::File(p)) => p
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default(),
                                    Some(ArtworkSource::Preset(id, variant)) => PRESET_SETS
                                        .iter()
                                        .find(|s| s.id == *id)
                                        .map(|s| {
                                            let label = if lang == Lang::Zh {
                                                s.label_zh
                                            } else {
                                                s.label_en
                                            };
                                            if lang == Lang::Zh {
                                                format!("{}（第{}套）", label, variant + 1)
                                            } else {
                                                format!("{} (set {})", label, variant + 1)
                                            }
                                        })
                                        .unwrap_or_default(),
                                    None => t(lang, "（未选）", "(none)").to_string(),
                                }
                            };
                            ui.label(format!(
                                "{}: {} · {}: {}",
                                t(lang, "海报", "Poster"),
                                describe(&ed.poster),
                                t(lang, "背景", "Fanart"),
                                describe(&ed.fanart)
                            ));
                            ui.add_space(4.0);
                        });
                    });
                // Fixed footer: status, a fixed-height hairline
                // (a stock separator would eat the remaining
                // vertical space here), then the buttons — always
                // visible, never scrolled away.
                egui::Frame::NONE.inner_margin(side_pad).show(ui, |ui| {
                    ui.add_space(6.0);
                    if !ed.status.is_empty() {
                        ui.label(ed.status.clone());
                    } else {
                        ui.label(" ");
                    }
                    hairline(ui);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let can_save = ed.base_dir.is_some();
                        let save_label = if ed.confirm_overwrite {
                            t(lang, "确认覆盖保存", "Confirm Overwrite")
                        } else {
                            t(lang, "保存", "Save")
                        };
                        if painted_button(ui, save_label, 14.0, egui::vec2(120.0, 32.0), can_save) {
                            if nfo_editor_would_overwrite(ed) && !ed.confirm_overwrite {
                                ed.confirm_overwrite = true;
                                ed.status = t(
                                    lang,
                                    "目标文件已存在，再点一次「确认覆盖保存」才会覆盖。",
                                    "Target exists — click Confirm Overwrite to replace it.",
                                )
                                .to_string();
                            } else {
                                match nfo_editor_save(ed) {
                                    Ok(written) => {
                                        let msg = format!(
                                            "{} {} {}",
                                            t(lang, "已保存", "Saved"),
                                            written.len(),
                                            t(lang, "个文件", "file(s)")
                                        );
                                        // Saved means done: the form
                                        // clears back to a brand-new
                                        // empty editor (the user's
                                        // rule), keeping only the
                                        // confirmation as its status.
                                        *ed = NfoEditorState::default();
                                        ed.status = msg;
                                    }
                                    Err(e) => {
                                        ed.status = format!(
                                            "{}{}{e}",
                                            t(lang, "保存失败", "Save failed"),
                                            t(lang, "：", ": ")
                                        );
                                    }
                                }
                            }
                        }
                        if painted_button(
                            ui,
                            t(lang, "关闭", "Close"),
                            14.0,
                            egui::vec2(92.0, 32.0),
                            true,
                        ) {
                            close_clicked = true;
                        }
                    });
                });
            });
        if close_clicked {
            open = false;
        }
        if !open {
            // Auto-clear on close, matching the open rule:
            // nothing of this session survives in the editor.
            self.nfo_editor = NfoEditorState::default();
        }
        self.show_nfo_editor = open;
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let mut open = self.show_settings;
        let mut changed = false;
        egui::Window::new(t(lang, "系统偏好", "Preferences"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .movable(false)
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            // Generous inner margins: the default window margin
            // (8) left the content hugging the edges and the
            // window felt packed.
            .frame(
                egui::Frame::window(&ctx.style()).inner_margin(egui::Margin {
                    left: 22,
                    right: 22,
                    top: 16,
                    bottom: 20,
                }),
            )
            .fixed_size(egui::vec2(500.0, 585.0))
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(t(lang, "TMDB API Key（v3）", "TMDB API Key (v3)"));
                ui.add_space(6.0);
                let resp = ui.add_sized(
                    [ui.available_width(), 26.0],
                    egui::TextEdit::singleline(&mut self.settings.api_key)
                        .password(true)
                        .margin(egui::Margin {
                            left: 4,
                            top: self.field_margin_top,
                            right: 4,
                            bottom: 2,
                        })
                        .hint_text("6009…"),
                );
                if resp.changed() {
                    changed = true;
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(t(
                        lang,
                        "没有 Key？在 TMDB 网站免费申请：",
                        "No key yet? Get one free on TMDB:",
                    ));
                    ui.hyperlink_to(
                        "themoviedb.org/settings/api",
                        "https://www.themoviedb.org/settings/api",
                    );
                });
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(16.0);
                ui.label(t(lang, "TheTVDB API Key（v4）", "TheTVDB API Key (v4)"));
                ui.add_space(6.0);
                let resp = ui.add_sized(
                    [ui.available_width(), 26.0],
                    egui::TextEdit::singleline(&mut self.settings.tvdb_api_key)
                        .password(true)
                        .margin(egui::Margin {
                            left: 4,
                            top: self.field_margin_top,
                            right: 4,
                            bottom: 2,
                        })
                        .hint_text("…"),
                );
                if resp.changed() {
                    changed = true;
                }
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(16.0);
                ui.label(t(
                    lang,
                    "TheTVDB PIN（订阅型 Key 才需要，可空）",
                    "TheTVDB PIN (subscriber keys only, may be empty)",
                ));
                ui.add_space(6.0);
                let resp = ui.add_sized(
                    [ui.available_width(), 26.0],
                    egui::TextEdit::singleline(&mut self.settings.tvdb_pin)
                        .password(true)
                        .margin(egui::Margin {
                            left: 4,
                            top: self.field_margin_top,
                            right: 4,
                            bottom: 2,
                        })
                        .hint_text("…"),
                );
                if resp.changed() {
                    changed = true;
                }
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(16.0);
                if settings_checkbox(
                    ui,
                    &mut self.settings.keep_tech_tags,
                    t(
                        lang,
                        "保留画质标记（2160p、HEVC 等）",
                        "Keep quality tags (2160p, HEVC, …)",
                    ),
                ) {
                    changed = true;
                }
                ui.add_space(8.0);
                if settings_checkbox(
                    ui,
                    &mut self.settings.delete_empty_dirs,
                    t(
                        lang,
                        "执行后删除变空的旧目录",
                        "Remove folders left empty after renaming",
                    ),
                ) {
                    changed = true;
                }
                ui.add_space(8.0);
                if settings_checkbox(
                    ui,
                    &mut self.settings.companion_files,
                    t(
                        lang,
                        "补齐配套文件（NFO＋海报/背景图/logo，仅 TMDB 匹配）",
                        "Companion files (NFO + poster/fanart/logo, TMDB matches only)",
                    ),
                ) {
                    changed = true;
                }
                ui.add_space(8.0);
                if settings_checkbox(
                    ui,
                    &mut self.settings.overwrite_images,
                    t(
                        lang,
                        "重新匹配时覆盖已有图片（海报/背景图/logo）",
                        "Overwrite existing artwork on re-match (poster/fanart/logo)",
                    ),
                ) {
                    changed = true;
                }
                // The save destination used to live here; it moved
                // onto the 保存修改 button's dialog.
                // settings.output_dir now only
                // remembers the last export folder for that dialog.
            });
        self.show_settings = open;
        if changed {
            store_settings(&self.settings);
            self.refresh_previews();
        }
    }

    /// Candidate picker for one matched work: shows the cached
    /// candidates; clicking one re-points the work (and every row's
    /// preview) at it.
    fn picker_window(&mut self, ctx: &egui::Context) {
        let lang = self.lang;
        let Some(picker) = &self.picker else { return };
        let work_idx = picker.work;
        let Some(work) = self.works.get(work_idx) else {
            self.picker = None;
            return;
        };
        let candidates = work.candidates.clone();
        // The work's files as they exist on disk (parent folder
        // name + file name): the reference the user judges the
        // candidates against — a folder name often carries the
        // year or the original title the candidate list lacks.
        let file_refs: Vec<(String, String)> = self
            .rows
            .iter()
            .filter(|r| r.work == work_idx)
            .map(|r| {
                let dir = r
                    .path
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (dir, r.name.clone())
            })
            .collect();
        let chosen = work.chosen;
        let searching = work.searching;
        let batch_running = self.batch_running;
        let field_margin_top = self.field_margin_top;
        let mut id_buf = picker.id_input.clone();
        let mut id_platform = picker.id_platform;
        let work_title = if work.parsed.title.is_empty() {
            t(lang, "选择匹配结果", "Choose a match").to_string()
        } else {
            work.parsed.title.clone()
        };
        let mut close = false;
        let mut pick: Option<usize> = None;
        let mut apply_id = false;
        egui::Window::new(format!(
            "{} · {}",
            t(lang, "匹配结果", "Matches"),
            work_title
        ))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .movable(false)
        .default_size(egui::vec2(680.0, 480.0))
        .resizable(true)
        .collapsible(false)
        .show(ctx, |ui| {
            ui.label(t(
                lang,
                "点一行换用那个结果，这个作品的所有文件预览会跟着变。",
                "Click a row to use it — every file of this work follows.",
            ));
            ui.add_space(6.0);
            if !file_refs.is_empty() {
                let weak = ui.visuals().weak_text_color();
                ui.label(
                    egui::RichText::new(t(
                        lang,
                        "现有文件（供参考）：",
                        "On disk (for reference):",
                    ))
                    .size(12.0)
                    .color(weak),
                );
                let shared_dir = file_refs
                    .windows(2)
                    .all(|w| w[0].0 == w[1].0)
                    .then(|| file_refs[0].0.clone());
                if let Some(dir) = &shared_dir {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{}：{dir}", t(lang, "目录", "Folder")))
                                .size(12.0)
                                .color(weak),
                        )
                        .truncate(),
                    );
                }
                let total = file_refs.len();
                for (dir, name) in file_refs.iter().take(6) {
                    let text = if shared_dir.is_some() {
                        format!("{}：{name}", t(lang, "文件", "File"))
                    } else {
                        format!("{dir} / {name}")
                    };
                    ui.add(
                        egui::Label::new(egui::RichText::new(text).size(12.0).color(weak))
                            .truncate(),
                    );
                }
                if total > 6 {
                    ui.label(
                        egui::RichText::new(match lang {
                            Lang::Zh => format!("…… 共 {total} 个文件"),
                            Lang::En => format!("…… {total} files in total"),
                        })
                        .size(12.0)
                        .color(weak),
                    );
                }
                ui.add_space(6.0);
            }
            if candidates.is_empty() {
                ui.label(if searching {
                    t(lang, "匹配中…", "Matching…")
                } else {
                    t(lang, "暂无候选结果。", "No candidates yet.")
                });
                ui.add_space(6.0);
            }
            let dark = ui.visuals().dark_mode;
            let zebra = if dark {
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, 6)
            } else {
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 6)
            };
            let sel_fill = if dark {
                egui::Color32::from_rgba_unmultiplied(90, 140, 255, 60)
            } else {
                egui::Color32::from_rgba_unmultiplied(60, 120, 255, 50)
            };
            let hover_fill = if dark {
                egui::Color32::from_rgba_unmultiplied(120, 170, 255, 30)
            } else {
                egui::Color32::from_rgba_unmultiplied(60, 120, 255, 28)
            };
            let name_color = ui.visuals().text_color();
            let weak_color = if dark {
                egui::Color32::from_rgb(168, 172, 180)
            } else {
                egui::Color32::from_rgb(92, 97, 108)
            };
            let font1 = egui::FontId::proportional(14.0);
            let font2 = egui::FontId::proportional(12.0);
            egui::ScrollArea::vertical()
                .max_height(300.0)
                .id_salt("picker_list")
                .show(ui, |ui| {
                    for (i, cand) in candidates.iter().enumerate() {
                        let width = ui.available_width();
                        let (rect, response) =
                            ui.allocate_exact_size(egui::vec2(width, 46.0), egui::Sense::click());
                        let painter = ui.painter();
                        if chosen == Some(i) {
                            painter.rect_filled(rect, 4.0, sel_fill);
                        } else if i % 2 == 1 {
                            painter.rect_filled(rect, 4.0, zebra);
                        }
                        if response.hovered() && chosen != Some(i) {
                            painter.rect_filled(rect, 4.0, hover_fill);
                        }
                        if response.clicked() {
                            pick = Some(i);
                        }
                        let text_left = rect.left() + 10.0;
                        let year = cand.year.map(|y| format!(" ({y})")).unwrap_or_default();
                        let mut job = egui::text::LayoutJob::simple(
                            format!("{}{year}", cand.title),
                            font1.clone(),
                            name_color,
                            rect.width() - 20.0,
                        );
                        job.wrap.max_rows = 1;
                        job.wrap.overflow_character = Some('\u{2026}');
                        let galley = painter.layout_job(job);
                        let mb1 = galley.mesh_bounds;
                        painter.galley(
                            egui::pos2(
                                text_left - mb1.min.x,
                                rect.center().y - 10.0 - mb1.center().y,
                            ),
                            galley,
                            name_color,
                        );
                        let mut bits: Vec<String> = Vec::new();
                        // Source tag first: which catalogue this
                        // candidate came from — with its id, in
                        // the same zero-padded tag form the
                        // folder names carry, so the user can
                        // verify a pick against the catalogue.
                        bits.push(platform_label(cand.source).to_string());
                        bits.push(format!(
                            "{}-{:08}",
                            match cand.source {
                                IdPlatform::Tmdb => "TMDB",
                                IdPlatform::Tvdb => "TVDB",
                                IdPlatform::Bangumi => "BGM",
                            },
                            cand.id
                        ));
                        if !cand.original_title.is_empty() && cand.original_title != cand.title {
                            bits.push(cand.original_title.clone());
                        }
                        bits.push(match cand.media_type {
                            MediaType::Tv => t(lang, "电视剧", "TV").to_string(),
                            MediaType::Movie => t(lang, "电影", "Movie").to_string(),
                        });
                        if cand.vote_count > 0 {
                            bits.push(format!("★ {:.1}", cand.vote_average));
                        }
                        if chosen == Some(i) {
                            bits.push(t(lang, "当前选择", "Selected").to_string());
                        }
                        paint_text_ink_left(
                            &painter,
                            &bits.join(" · "),
                            font2.clone(),
                            weak_color,
                            text_left,
                            rect.center().y + 11.0,
                        );
                    }
                });
            ui.add_space(8.0);
            // Manual platform-ID row: force this one work onto an
            // ID lookup on the chosen platform, independent of the
            // candidate list above. The small button cycles the
            // platform (TMDB → TVDB → BGM → TMDB).
            ui.horizontal(|ui| {
                ui.label(t(lang, "ID：", "ID:"));
                if painted_button(ui, id_platform.tag(), 13.0, egui::vec2(64.0, 26.0), true) {
                    id_platform = match id_platform {
                        IdPlatform::Tmdb => IdPlatform::Tvdb,
                        IdPlatform::Tvdb => IdPlatform::Bangumi,
                        IdPlatform::Bangumi => IdPlatform::Tmdb,
                    };
                }
                let valid = parse_platform_id_input(&id_buf, id_platform).is_some();
                let hint = match id_platform {
                    IdPlatform::Tmdb => "TMDB-48455",
                    IdPlatform::Tvdb => "TVDB-78801",
                    IdPlatform::Bangumi => "BGM-64131",
                };
                ui.add_sized(
                    [170.0, 26.0],
                    egui::TextEdit::singleline(&mut id_buf)
                        .margin(egui::Margin {
                            left: 4,
                            top: field_margin_top,
                            right: 4,
                            bottom: 2,
                        })
                        .hint_text(hint),
                );
                if painted_button(
                    ui,
                    t(lang, "用此 ID", "Use this ID"),
                    13.0,
                    egui::vec2(96.0, 26.0),
                    valid && !batch_running,
                ) {
                    apply_id = true;
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if painted_button(
                        ui,
                        t(lang, "关闭", "Close"),
                        14.0,
                        egui::vec2(92.0, 32.0),
                        true,
                    ) {
                        close = true;
                    }
                });
            });
        });
        let applied_id = if apply_id {
            parse_platform_id_input(&id_buf, id_platform)
        } else {
            None
        };
        if let Some(p) = &mut self.picker {
            p.id_input = if applied_id.is_some() {
                String::new()
            } else {
                id_buf
            };
            p.id_platform = id_platform;
        }
        if close {
            self.picker = None;
        }
        if let Some(i) = pick {
            self.choose_candidate(work_idx, i);
        }
        if let Some(id) = applied_id {
            self.start_id_match(id, id_platform, vec![work_idx]);
        }
    }
}

fn setup_fonts(ctx: &egui::Context) {
    let candidates = [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "C:\\Windows\\Fonts\\msyh.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("cjk".to_owned(), egui::FontData::from_owned(bytes).into());
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                if let Some(list) = fonts.families.get_mut(&family) {
                    list.push("cjk".to_owned());
                }
            }
            ctx.set_fonts(fonts);
            return;
        }
    }
}

fn main() -> eframe::Result<()> {
    // Windows: opt into the system app mode before any menu is
    // created, so the native menu renders in the system theme.
    #[cfg(target_os = "windows")]
    windows_apply_app_mode();

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).ok();
    // Windows shows the app name and version in the title bar;
    // macOS keeps the title empty (traffic lights only).
    let title = if cfg!(target_os = "windows") {
        format!("VideoTag {}", env!("CARGO_PKG_VERSION"))
    } else {
        String::new()
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1280.0, 840.0])
            .with_min_inner_size([1024.0, 700.0])
            .with_icon(icon.unwrap_or_default()),
        ..Default::default()
    };
    eframe::run_native(
        "VideoTag",
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(VideoTagApp::default()))
        }),
    )
}

/// The About window, in the house style shared with the other apps.
fn show_about_window(ctx: &egui::Context, show_about: &mut bool, lang: Lang) {
    let mut open = *show_about;
    let mut close_requested = false;
    egui::Window::new(t(lang, "关于 VideoTag", "About VideoTag"))
        .id(egui::Id::new("about_window"))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .title_bar(false)
        .fixed_size(egui::Vec2::new(520.0, 520.0))
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.allocate_ui_with_layout(
                egui::Vec2::new(ui.available_width(), 40.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(
                        egui::RichText::new(t(lang, "关于 VideoTag", "About VideoTag")).size(14.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (button_rect, response) =
                            ui.allocate_exact_size(egui::Vec2::splat(30.0), egui::Sense::click());
                        if response.hovered() {
                            ui.painter().rect_filled(
                                button_rect,
                                4.0,
                                ui.visuals().widgets.hovered.bg_fill,
                            );
                        }
                        let center = button_rect.center();
                        let half = 5.0;
                        let stroke = egui::Stroke::new(1.5_f32, ui.visuals().text_color());
                        ui.painter().line_segment(
                            [
                                center + egui::Vec2::splat(-half),
                                center + egui::Vec2::splat(half),
                            ],
                            stroke,
                        );
                        ui.painter().line_segment(
                            [
                                center + egui::Vec2::new(-half, half),
                                center + egui::Vec2::new(half, -half),
                            ],
                            stroke,
                        );
                        if response.clicked() {
                            close_requested = true;
                        }
                    });
                },
            );
            ui.separator();
            let body_size = ui.available_size();
            ui.allocate_ui_with_layout(
                body_size,
                egui::Layout::top_down(egui::Align::Center).with_main_align(egui::Align::Center),
                |ui| {
                    ui.add_space(10.0);
                    about_icon(ui);
                    ui.add_space(20.0);
                    ui.label(egui::RichText::new("VideoTag").size(22.0));
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(match lang {
                            Lang::Zh => format!("版本 {}", env!("CARGO_PKG_VERSION")),
                            Lang::En => format!("Version {}", env!("CARGO_PKG_VERSION")),
                        })
                        .size(16.0),
                    );
                    ui.add_space(12.0);
                    // The blurb is broken into two lines by hand:
                    // left to auto-wrap it shed an orphan “件。”
                    // onto a line of its own.
                    ui.label(
                        egui::RichText::new(t(
                            lang,
                            "从 TMDB、TheTVDB、Bangumi 匹配电影与剧集信息，",
                            "Match movies and shows on TMDB, TheTVDB and Bangumi,",
                        ))
                        .size(13.5)
                        .weak(),
                    );
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(t(
                            lang,
                            "按统一结构重命名文件。",
                            "and rename them into a tidy library layout.",
                        ))
                        .size(13.5)
                        .weak(),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(
                            "TMDB · TheTVDB · Bangumi · MKV · MP4 · AVI · MOV · TS · RMVB",
                        )
                        .size(12.5)
                        .weak(),
                    );
                    ui.add_space(24.0);
                    ui.label(egui::RichText::new("By Mr.Ben").size(16.0));
                    ui.add_space(2.0);
                    ui.hyperlink_to(
                        egui::RichText::new("https://mrben.net").size(16.0),
                        "https://mrben.net",
                    );
                    ui.add_space(10.0);
                },
            );
        });
    if close_requested {
        open = false;
    }
    *show_about = open;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway library tree under the system temp dir.
    fn cleanup_fixture(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("videotag-cleanup-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn put(root: &Path, rel: &str, bytes: usize) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn cleanup_finds_empty_dirs_extras_and_dup_works() {
        let root = cleanup_fixture("scan");
        // A movie folder with two copies: the smaller is extra.
        put(&root, "Movie A/Movie A.mkv", 300);
        put(&root, "Movie A/Movie A-720p.mkv", 100);
        // The KEPT movie's companions: the extra copy (a
        // different stem) must not claim them.
        put(&root, "Movie A/Movie A.nfo", 10);
        put(&root, "Movie A/Movie A-poster.jpg", 10);
        // A season folder: S01E01 twice (keep larger), E02 once,
        // plus numbered files that are all distinct episodes.
        put(&root, "Show/Season 01/Show S01E01.mkv", 500);
        put(&root, "Show/Season 01/Show S01E01-alt.mkv", 200);
        // The extra episode's own companions ride along.
        put(&root, "Show/Season 01/Show S01E01-alt.nfo", 10);
        put(&root, "Show/Season 01/Show S01E01-alt-poster.jpg", 20);
        put(&root, "Show/Season 01/Show S01E02.mkv", 400);
        put(&root, "Nums/Season 01/01.mkv", 100);
        put(&root, "Nums/Season 01/02.mkv", 100);
        // Empty of video: a notes folder, and a video-less
        // subfolder inside a real work.
        put(&root, "Notes/readme.txt", 10);
        put(&root, "Movie A/Subs/notes.txt", 10);
        // Two work folders sharing one TMDB id: keep the bigger.
        put(&root, "Big [TMDB-00000042]/Big.mkv", 900);
        put(&root, "Small [TMDB-00000042]/Small.mkv", 150);
        let dups = vec![
            DupWorkInfo {
                dir: root.join("Big [TMDB-00000042]"),
                tmdb_id: 42,
                videos: vec![root.join("Big [TMDB-00000042]/Big.mkv")],
            },
            DupWorkInfo {
                dir: root.join("Small [TMDB-00000042]"),
                tmdb_id: 42,
                videos: vec![root.join("Small [TMDB-00000042]/Small.mkv")],
            },
        ];
        // The path-derived snapshot finds the same two folders
        // (this is what the cleanup window actually feeds in).
        let from_paths = dup_works_from_paths(std::slice::from_ref(&root));
        assert_eq!(from_paths.len(), 2);
        assert!(from_paths.iter().all(|w| w.tmdb_id == 42));
        let items = scan_cleanup(std::slice::from_ref(&root), &dups);
        let names: Vec<String> = items
            .iter()
            .map(|i| {
                format!(
                    "{:?}:{}",
                    i.kind as u8,
                    i.path.file_name().unwrap().to_string_lossy()
                )
            })
            .collect();
        // Kind discriminants: DupWork=0, ExtraVideo=1, EmptyDir=2.
        assert!(
            names.contains(&"0:Small [TMDB-00000042]".to_string()),
            "{names:?}"
        );
        assert!(
            names.contains(&"1:Movie A-720p.mkv".to_string()),
            "{names:?}"
        );
        assert!(
            names.contains(&"1:Show S01E01-alt.mkv".to_string()),
            "{names:?}"
        );
        assert!(names.contains(&"2:Notes".to_string()), "{names:?}");
        assert!(names.contains(&"2:Subs".to_string()), "{names:?}");
        // Nothing else: distinct episodes and kept files stay.
        assert_eq!(items.len(), 5, "{names:?}");
        // The extra episode carries its two companions (and
        // their bytes); the extra movie carries none — the
        // same-folder .nfo / poster belong to the kept stem.
        let alt = items
            .iter()
            .find(|i| i.path.ends_with("Show S01E01-alt.mkv"))
            .unwrap();
        assert_eq!(alt.extras.len(), 2, "{:?}", alt.extras);
        assert_eq!(alt.bytes, 230);
        let extra_movie = items
            .iter()
            .find(|i| i.path.ends_with("Movie A-720p.mkv"))
            .unwrap();
        assert!(extra_movie.extras.is_empty(), "{:?}", extra_movie.extras);
        assert_eq!(extra_movie.bytes, 100);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn loose_file_inherits_the_root_folders_tmdb_id() {
        let base = cleanup_fixture("inherit");
        let root = base.join("[6.6] [2010] [TMDB-00012155]《爱丽丝梦游仙境》(Alice in Wonderland)");
        put(
            &root,
            "Alice in Wonderland-2010-1080p-x264-8bit-AAC 2ch 2.0.mp4",
            10,
        );
        let (works, rows) = scan_root(&root);
        assert_eq!(rows.len(), 1);
        assert_eq!(works.len(), 1);
        assert_eq!(works[0].parsed.tmdb_id, Some(12155));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn added_status_reports_the_list_total_not_the_last_root() {
        let base = cleanup_fixture("status");
        let root_a = base.join("A");
        let root_b = base.join("B");
        put(&root_a, "M1/M1.mkv", 10);
        put(&root_a, "M2/M2.mkv", 10);
        put(&root_b, "M3/M3.mkv", 10);
        let mut app = VideoTagApp::default();
        let (works, rows) = scan_root(&root_a);
        assert_eq!(rows.len(), 2);
        app.apply_scanned_root(root_a.clone(), works, rows);
        assert!(app.status.contains("2"), "{}", app.status);
        let (works, rows) = scan_root(&root_b);
        assert_eq!(rows.len(), 1);
        app.apply_scanned_root(root_b.clone(), works, rows);
        assert_eq!(app.rows.len(), 3);
        assert!(app.status.contains("3"), "{}", app.status);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn scoped_refresh_previews_only_the_finished_work() {
        let root = PathBuf::from("/nas/lib");
        let mut app = VideoTagApp::default();
        for w in 0..2usize {
            let parsed = videotag_core::parse_directory_name(&format!("Show {w}"));
            let work = Work::new(parsed, Method::Id, true);
            app.works.push(work);
            for e in 1..=3usize {
                let file = format!("Show {w} - S01E{e:02}.mkv");
                app.rows.push(Row {
                    path: root.join(format!("Show {w}")).join(&file),
                    root: root.clone(),
                    work: w,
                    name: file.clone(),
                    parsed: videotag_core::parse_file_name(&file),
                    subtitles: Vec::new(),
                    companions: Vec::new(),
                    companion_note: String::new(),
                    small: false,
                    media_tags: None,
                    checked: true,
                    preview: None,
                    conflict: false,
                    conflict_kind: None,
                    ep_missing: false,
                    done: false,
                    exec_error: None,
                });
            }
        }
        app.refresh_previews();
        assert!(app.rows.iter().all(|r| r.preview.is_none()));
        // "Match" work 0 only, the way poll_match now applies a
        // result: its rows gain previews, work 1's stay empty.
        app.works[0].candidates = vec![videotag_sources::Candidate {
            id: 4242,
            source: IdPlatform::Tmdb,
            media_type: MediaType::Tv,
            title: "剧名零".to_string(),
            original_title: "Show 0".to_string(),
            year: Some(2020),
            overview: String::new(),
            popularity: 1.0,
            vote_average: 8.5,
            vote_count: 100,
            english_title: "Show 0".to_string(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            logo_path: String::new(),
            genres: Vec::new(),
            directors: Vec::new(),
            cast: Vec::new(),
        }];
        app.works[0].chosen = Some(0);
        app.refresh_work_previews(0);
        assert!(app
            .rows
            .iter()
            .filter(|r| r.work == 0)
            .all(|r| r.preview.is_some()));
        assert!(app
            .rows
            .iter()
            .filter(|r| r.work == 1)
            .all(|r| r.preview.is_none()));
    }

    #[test]
    fn seasonless_episode_rows_default_to_season_one_for_tv_picks() {
        // Anime-style names: an episode number with no season
        // marker anywhere (`第03集`). Before the pick lands the
        // row parses with season None; a TV pick must stamp
        // season 1 so the preview gains its Season 01 folder
        // instead of the flat movie layout.
        let root = PathBuf::from("/nas/lib");
        let mut app = VideoTagApp::default();
        let parsed = videotag_core::parse_directory_name("某番");
        app.works.push(Work::new(parsed, Method::Id, true));
        let file = "某番 第03集.mkv".to_string();
        let row_parsed = videotag_core::parse_file_name(&file);
        assert_eq!(row_parsed.episode, Some(3));
        assert_eq!(row_parsed.season, None);
        app.rows.push(Row {
            path: root.join("某番").join(&file),
            root: root.clone(),
            work: 0,
            name: file.clone(),
            parsed: row_parsed,
            subtitles: Vec::new(),
            companions: Vec::new(),
            companion_note: String::new(),
            small: false,
            media_tags: None,
            checked: true,
            preview: None,
            conflict: false,
            conflict_kind: None,
            ep_missing: false,
            done: false,
            exec_error: None,
        });
        app.works[0].candidates = vec![videotag_sources::Candidate {
            id: 999,
            source: IdPlatform::Bangumi,
            media_type: MediaType::Tv,
            title: "某番".to_string(),
            original_title: "某番".to_string(),
            year: Some(2024),
            overview: String::new(),
            popularity: 1.0,
            vote_average: 8.0,
            vote_count: 10,
            english_title: "某番".to_string(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            logo_path: String::new(),
            genres: Vec::new(),
            directors: Vec::new(),
            cast: Vec::new(),
        }];
        app.works[0].chosen = Some(0);
        app.stamp_default_season(0);
        assert_eq!(app.rows[0].parsed.season, Some(1));
        app.refresh_work_previews(0);
        let preview = app.rows[0].preview.clone().expect("preview built");
        assert!(preview.contains("Season 01"), "{preview}");
        assert!(preview.contains("S01E03"), "{preview}");
    }

    #[test]
    fn apply_pass_writes_stashed_results_into_the_list() {
        let root = PathBuf::from("/nas/lib");
        let mut app = VideoTagApp::default();
        for w in 0..2usize {
            let parsed = videotag_core::parse_directory_name(&format!("Show {w}"));
            app.works.push(Work::new(parsed, Method::Id, true));
            for e in 1..=3usize {
                let file = format!("Show {w} - S01E{e:02}.mkv");
                app.rows.push(Row {
                    path: root.join(format!("Show {w}")).join(&file),
                    root: root.clone(),
                    work: w,
                    name: file.clone(),
                    parsed: videotag_core::parse_file_name(&file),
                    subtitles: Vec::new(),
                    companions: Vec::new(),
                    companion_note: String::new(),
                    small: false,
                    media_tags: None,
                    checked: true,
                    preview: None,
                    conflict: false,
                    conflict_kind: None,
                    ep_missing: false,
                    done: false,
                    exec_error: None,
                });
            }
        }
        // The batch stashed one success (work 0) and one failure
        // (work 1); nothing has been applied to the list yet.
        let cand = videotag_sources::Candidate {
            id: 4242,
            source: IdPlatform::Tmdb,
            media_type: MediaType::Tv,
            title: "剧名零".to_string(),
            original_title: "Show 0".to_string(),
            year: Some(2020),
            overview: String::new(),
            popularity: 1.0,
            vote_average: 8.5,
            vote_count: 100,
            english_title: "Show 0".to_string(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            logo_path: String::new(),
            genres: Vec::new(),
            directors: Vec::new(),
            cast: Vec::new(),
        };
        let ep = |number: u32, title: &str| Episode {
            number,
            title: title.to_string(),
            air_date: None,
            overview: String::new(),
        };
        app.apply = Some(ApplyState {
            queue: VecDeque::from([
                PendingResult::Done {
                    work: 0,
                    candidates: vec![cand],
                    chosen: 0,
                    detail: None,
                    episodes: vec![(1, vec![ep(1, "Pilot"), ep(2, "Second"), ep(3, "Third")])],
                    uncertain: false,
                },
                PendingResult::Failed {
                    work: 1,
                    reason: "x".to_string(),
                },
            ]),
            current: None,
            final_status: "SUMMARY".to_string(),
            works_total: 2,
            works_done: 0,
        });
        let ctx = egui::Context::default();
        for _ in 0..1000 {
            if app.apply.is_none() {
                break;
            }
            app.poll_apply(&ctx);
        }
        assert!(app.apply.is_none(), "apply pass drains");
        assert_eq!(app.status, "SUMMARY");
        assert!(app.works[0].matched().is_some());
        assert!(app
            .rows
            .iter()
            .filter(|r| r.work == 0)
            .all(|r| r.preview.is_some()));
        assert!(app.works[1].failed);
        assert!(app
            .rows
            .iter()
            .filter(|r| r.work == 1)
            .all(|r| r.preview.is_none()));
    }

    #[test]
    fn collect_walks_real_files_and_skips_symlink_cycles() {
        let base = std::env::temp_dir().join(format!("videotag-collect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let show = base.join("Show");
        let season = show.join("Season 1");
        std::fs::create_dir_all(&season).unwrap();
        std::fs::write(season.join("01.mkv"), b"x").unwrap();
        std::fs::write(season.join("02.mkv"), b"x").unwrap();
        std::fs::write(show.join("movie.mp4"), b"x").unwrap();
        // A directory symlink pointing back at an ancestor: the
        // old walk followed it forever and overflowed the stack.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&show, season.join("loop")).unwrap();
        let (mut videos, mut subs) = (Vec::new(), Vec::new());
        let mut comps = Vec::new();
        collect_work_files(&show, &mut videos, &mut subs, &mut comps);
        assert_eq!(videos.len(), 3, "{videos:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn collect_survives_deep_trees() {
        let base = std::env::temp_dir().join(format!("videotag-deep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let mut dir = base.clone();
        for i in 0..80 {
            dir = dir.join(format!("d{i}"));
        }
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bottom.mkv"), b"x").unwrap();
        std::fs::write(base.join("top.mkv"), b"x").unwrap();
        let (mut videos, mut subs) = (Vec::new(), Vec::new());
        let mut comps = Vec::new();
        collect_work_files(&base, &mut videos, &mut subs, &mut comps);
        // Top file found; the walk stops at the depth cap
        // instead of recursing without bound.
        assert!(videos.iter().any(|p| p.ends_with("top.mkv")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn junk_directories_are_filtered_but_seasons_stay() {
        for name in [
            "BDMV",
            "@eaDir",
            "#recycle",
            "$RECYCLE.BIN",
            "System Volume Information",
            "Sample",
            "samples",
            "Trailer",
            "Extras",
            "Featurettes",
            "预告片",
            "花絮",
        ] {
            assert!(is_junk_dir(name), "{name}");
        }
        for name in ["Season 1", "Specials", "S01", "刘老根", "CD1", "Subs"] {
            assert!(!is_junk_dir(name), "{name}");
        }
    }

    #[test]
    fn sample_files_are_filtered_by_whole_token() {
        assert!(is_sample_file(Path::new("Show.S01E01.sample.mkv")));
        assert!(is_sample_file(Path::new("movie-sample.mp4")));
        assert!(!is_sample_file(Path::new("Show.S01E01.mkv")));
        assert!(!is_sample_file(Path::new("Samplers.2024.mkv")));
    }

    #[test]
    fn tmdb_id_input_accepts_bare_and_padded_numbers() {
        assert_eq!(parse_tmdb_id_input("48455"), Some(48455));
        assert_eq!(parse_tmdb_id_input("  48455  "), Some(48455));
        assert_eq!(parse_tmdb_id_input("00048455"), Some(48455));
        assert_eq!(parse_tmdb_id_input("ID: 48455"), Some(48455));
    }

    #[test]
    fn tmdb_id_input_follows_the_tmdb_anchor() {
        assert_eq!(parse_tmdb_id_input("TMDB-48455"), Some(48455));
        assert_eq!(parse_tmdb_id_input("tmdb-00048455"), Some(48455));
        assert_eq!(parse_tmdb_id_input("{tmdb=48455}"), Some(48455));
        assert_eq!(parse_tmdb_id_input("[TMDB-00115782]"), Some(115782));
        // A whole library folder name: rating and year digits
        // before the anchor must not leak into the id.
        assert_eq!(
            parse_tmdb_id_input("[7.9] [1991] [TMDB-00048455]《101次求婚》(The 101st Proposal)"),
            Some(48455)
        );
    }

    #[test]
    fn tmdb_id_input_reads_a_tmdb_page_url() {
        assert_eq!(
            parse_tmdb_id_input("https://www.themoviedb.org/movie/115782"),
            Some(115782)
        );
        assert_eq!(
            parse_tmdb_id_input("https://www.themoviedb.org/tv/48455"),
            Some(48455)
        );
    }

    #[test]
    fn tmdb_id_input_rejects_junk() {
        assert_eq!(parse_tmdb_id_input(""), None);
        assert_eq!(parse_tmdb_id_input("abc"), None);
        assert_eq!(parse_tmdb_id_input("0"), None);
        assert_eq!(parse_tmdb_id_input("TMDB-"), None);
        // Two competing numbers and no anchor: ambiguous.
        assert_eq!(parse_tmdb_id_input("1991 48455"), None);
        // Overflow is not an id.
        assert_eq!(parse_tmdb_id_input("99999999999999999999999999"), None);
    }

    #[test]
    fn platform_id_input_uses_the_platform_anchor() {
        // Each platform's own tag anchors the parse; the anchor
        // wins over other digit runs (a folder name with a year).
        assert_eq!(
            parse_platform_id_input("[TVDB-00078801]", IdPlatform::Tvdb),
            Some(78801)
        );
        assert_eq!(
            parse_platform_id_input(
                "[7.9] [1991] [TVDB-00078801]《101次求婚》",
                IdPlatform::Tvdb
            ),
            Some(78801)
        );
        assert_eq!(
            parse_platform_id_input("bgm 64131", IdPlatform::Bangumi),
            Some(64131)
        );
        assert_eq!(
            parse_platform_id_input("https://bgm.tv/subject/64131", IdPlatform::Bangumi),
            Some(64131)
        );
        // A bare number parses on any platform.
        assert_eq!(
            parse_platform_id_input("48455", IdPlatform::Tvdb),
            Some(48455)
        );
        // Several runs and no anchor at all: ambiguous.
        assert_eq!(
            parse_platform_id_input("2024 115", IdPlatform::Bangumi),
            None
        );
    }

    fn temp_base(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("videotag-scan-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"").unwrap();
    }

    fn candidate(title: &str, original_title: &str, english_title: &str) -> Candidate {
        Candidate {
            poster_path: String::new(),
            backdrop_path: String::new(),
            logo_path: String::new(),
            genres: Vec::new(),
            directors: Vec::new(),
            cast: Vec::new(),
            id: 1,
            source: IdPlatform::Tmdb,
            media_type: MediaType::Tv,
            title: title.to_string(),
            original_title: original_title.to_string(),
            year: Some(2004),
            overview: String::new(),
            popularity: 0.0,
            vote_average: 0.0,
            vote_count: 0,
            english_title: english_title.to_string(),
        }
    }

    #[test]
    fn tv_show_title_prefers_chinese_when_present() {
        // TMDB's zh-CN names head the file name even though the
        // original titles are English.
        let cand = candidate("豪斯医生", "House", "House");
        assert_eq!(tv_file_show_title(&cand, Lang::Zh), "豪斯医生");
        let cand = candidate("绝命毒师", "Breaking Bad", "Breaking Bad");
        assert_eq!(tv_file_show_title(&cand, Lang::Zh), "绝命毒师");
    }

    #[test]
    fn tv_show_title_falls_back_when_no_chinese() {
        // No zh-CN translation: `title` fell back to the foreign
        // name, so the chain continues original → English → title.
        let cand = candidate("Original Name", "Original Name", "English Name");
        assert_eq!(tv_file_show_title(&cand, Lang::Zh), "Original Name");
        let cand = candidate("Foreign Title", "", "English Name");
        assert_eq!(tv_file_show_title(&cand, Lang::Zh), "English Name");
    }

    #[test]
    fn tv_show_title_english_mode() {
        // English naming: the en-US title first, then the original.
        let cand = candidate("House", "House", "House");
        assert_eq!(tv_file_show_title(&cand, Lang::En), "House");
        let cand = candidate("", "Breaking Bad", "");
        assert_eq!(tv_file_show_title(&cand, Lang::En), "Breaking Bad");
    }

    #[test]
    fn house_episode_file_name_uses_chinese_show_title() {
        // House example under the Chinese-first rule,
        // assembled the way build_preview assembles it.
        let cand = candidate("豪斯医生", "House", "House");
        let wt = WorkTitle {
            title: tv_file_show_title(&cand, Lang::Zh).to_string(),
            ..Default::default()
        };
        let tags = videotag_core::extract_tech_tags("House.S01E01.1080p.x264.8bit.AAC 2ch 2.0.mkv");
        assert_eq!(tags, vec!["1080p", "x264", "8bit", "AAC", "2ch", "2.0"]);
        assert_eq!(
            videotag_core::build_tv_file_name(
                &wt,
                1,
                1,
                None,
                Some("人人都说谎"),
                Some("2004-11-16"),
                &tags,
                "mkv",
                NameLang::Zh,
            ),
            "豪斯医生 - S01E01 - 人人都说谎 (2004-11-16)-1080p-x264-8bit-AAC 2ch 2.0.mkv"
        );
    }

    #[test]
    fn preview_path_parts_split_name_and_dir() {
        let p = "[7.9] [1991] [TMDB-00048455]《101次求婚》(The 101st Proposal)/Season 01/101次求婚 - S01E01 - 第一乐章：宿命的相亲 (1991-07-01).mkv";
        assert_eq!(
            preview_file_name(p),
            "101次求婚 - S01E01 - 第一乐章：宿命的相亲 (1991-07-01).mkv"
        );
        assert_eq!(
            preview_dir(p),
            "[7.9] [1991] [TMDB-00048455]《101次求婚》(The 101st Proposal)/Season 01"
        );
        assert_eq!(
            save_to_line(p, &Settings::default(), Lang::Zh),
            "保存至：[7.9] [1991] [TMDB-00048455]《101次求婚》(The 101st Proposal)/Season 01"
        );
        assert_eq!(
            save_to_line(p, &Settings::default(), Lang::En),
            "Save to: [7.9] [1991] [TMDB-00048455]《101次求婚》(The 101st Proposal)/Season 01"
        );
        // A bare file name has no directory part.
        assert_eq!(preview_file_name("file.mkv"), "file.mkv");
        assert_eq!(preview_dir("file.mkv"), "");
    }

    fn movie_work() -> Work {
        let mut work = Work::new(
            videotag_core::parse_directory_name("Movie"),
            Method::Fallback,
            false,
        );
        let mut cand = candidate("片名", "Title", "Title");
        cand.media_type = MediaType::Movie;
        work.detail = Some(cand);
        work
    }

    #[test]
    fn preview_prefers_probed_tags_over_name_tags() {
        let base = temp_base("probe-pref");
        let file = base.join("Movie.2160p.WEB-DL.mkv");
        std::fs::write(&file, b"").unwrap();
        let mut row = make_row(file, &base, 0, &[], &[]);
        // As if `ffmpeg -i` reported a 1080p AVC file: the probed
        // values win over the (wrong) ones in the file name.
        row.media_tags = Some(vec![
            "1080p".to_string(),
            "AVC".to_string(),
            "8bit".to_string(),
        ]);
        let preview =
            build_preview(&row, &movie_work(), &Settings::default(), Lang::Zh).expect("a preview");
        assert!(preview.contains("-1080p-AVC-8bit"), "{preview}");
        assert!(!preview.contains("2160p"), "{preview}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn preview_falls_back_to_name_tags_without_probe() {
        let base = temp_base("probe-fallback");
        let file = base.join("Movie.2160p.WEB-DL.mkv");
        std::fs::write(&file, b"").unwrap();
        let row = make_row(file, &base, 0, &[], &[]);
        assert!(row.media_tags.is_none());
        let preview =
            build_preview(&row, &movie_work(), &Settings::default(), Lang::Zh).expect("a preview");
        assert!(preview.contains("2160p"), "{preview}");
        assert!(preview.contains("WEB-DL"), "{preview}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Case: a show's folder is added directly and its
    /// files are 01.mkv .. 12.mkv. One TV work named after the
    /// folder, episodes 1..12 in season 1 — not twelve "movies"
    /// named "01", "02", ...
    #[test]
    fn root_named_show_folder_groups_numbered_files() {
        let base = temp_base("hlm-root");
        let show = base.join("红楼梦");
        std::fs::create_dir_all(&show).unwrap();
        for ep in 1..=12 {
            touch(&show, &format!("{ep:02}.mkv"));
        }
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "红楼梦");
        assert!(!works[0].unrecognized);
        assert_eq!(rows.len(), 12);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.season, Some(1));
            assert_eq!(row.parsed.title, "红楼梦");
        }
        assert_eq!(ep_code(&rows[0].parsed).as_deref(), Some("S01E01"));
        assert_eq!(ep_code(&rows[11].parsed).as_deref(), Some("S01E12"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Same grouping when the show sits in a subdirectory of the
    /// added root.
    #[test]
    fn show_subdirectory_groups_numbered_files() {
        let root = temp_base("hlm-sub");
        let show = root.join("红楼梦");
        std::fs::create_dir_all(&show).unwrap();
        for ep in 1..=3 {
            touch(&show, &format!("{ep:02}.mkv"));
        }
        let (works, rows) = scan_root(&root);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "红楼梦");
        assert_eq!(rows.len(), 3);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.season, Some(1));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Numbered files under a season directory keep that season.
    #[test]
    fn numbered_files_in_season_dir_keep_that_season() {
        let root = temp_base("hlm-season");
        let season = root.join("红楼梦").join("Season 2");
        std::fs::create_dir_all(&season).unwrap();
        touch(&season, "01.mkv");
        touch(&season, "02.mkv");
        let (works, rows) = scan_root(&root);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(rows.len(), 2);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.season, Some(2));
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The show's folder is the root and holds nothing but a
    /// season directory: the season directory is not a work, its
    /// files are episodes of the root show.
    #[test]
    fn season_dir_under_show_root_merges_into_root_work() {
        let base = temp_base("season-merge");
        let show = base.join("红楼梦");
        let season = show.join("Season 1");
        std::fs::create_dir_all(&season).unwrap();
        touch(&season, "01.mkv");
        touch(&season, "02.mkv");
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "红楼梦");
        assert!(!works[0].unrecognized);
        assert_eq!(rows.len(), 2);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.work, 0);
            assert_eq!(row.parsed.season, Some(1));
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.title, "红楼梦");
        }
        assert_eq!(ep_code(&rows[0].parsed).as_deref(), Some("S01E01"));
        assert_eq!(ep_code(&rows[1].parsed).as_deref(), Some("S01E02"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Several season directories under the show root all merge
    /// into the same root work, each keeping its own season.
    #[test]
    fn multiple_season_dirs_merge_into_one_root_work() {
        let base = temp_base("season-multi");
        let show = base.join("红楼梦");
        let s1 = show.join("Season 1");
        let s2 = show.join("Season 2");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::create_dir_all(&s2).unwrap();
        touch(&s1, "01.mkv");
        touch(&s1, "02.mkv");
        touch(&s2, "01.mkv");
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(rows.len(), 3);
        let seasons: Vec<Option<u32>> = rows.iter().map(|r| r.parsed.season).collect();
        assert_eq!(seasons, vec![Some(1), Some(1), Some(2)]);
        let episodes: Vec<Option<u32>> = rows.iter().map(|r| r.parsed.episode).collect();
        assert_eq!(episodes, vec![Some(1), Some(2), Some(1)]);
        assert_eq!(ep_code(&rows[2].parsed).as_deref(), Some("S02E01"));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Episode-named (non-numeric) files under a root season
    /// directory adopt the root work's identity and the
    /// directory's season too.
    #[test]
    fn episode_named_files_in_root_season_dir_adopt_identity() {
        let base = temp_base("season-epnamed");
        let show = base.join("101次求婚-TMDB48455");
        let season = show.join("Season 2");
        std::fs::create_dir_all(&season).unwrap();
        touch(&season, "E01.mkv");
        touch(&season, "E02.mkv");
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert_eq!(works[0].parsed.tmdb_id, Some(48455));
        assert_eq!(rows.len(), 2);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.season, Some(2));
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.title, "101次求婚");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// When the root name itself is meaningless and everything
    /// under it is season directories, the merged root work is
    /// still unrecognized — the structure is read, the title
    /// protection is not bypassed.
    #[test]
    fn season_dirs_under_meaningless_root_stay_unrecognized() {
        let base = temp_base("season-meaningless");
        let root = base.join("1");
        let season = root.join("Season 1");
        std::fs::create_dir_all(&season).unwrap();
        touch(&season, "01.mkv");
        touch(&season, "02.mkv");
        let (works, rows) = scan_root(&root);
        assert_eq!(works.len(), 1);
        assert!(works[0].unrecognized);
        assert_eq!(rows.len(), 2);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.season, Some(1));
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// In a mixed loose folder only the numeric files join the
    /// group; a real movie file keeps its own work.
    #[test]
    fn mixed_loose_files_only_group_the_numbered_ones() {
        let root = temp_base("mixed");
        touch(&root, "01.mkv");
        touch(&root, "02.mkv");
        touch(&root, "Some Movie (2020).mkv");
        let (works, rows) = scan_root(&root);
        assert_eq!(works.len(), 2);
        assert_eq!(rows.len(), 3);
        let group = works.iter().position(|w| w.is_tv).expect("a TV group work");
        let episodes: Vec<Option<u32>> = rows
            .iter()
            .filter(|r| r.work == group)
            .map(|r| r.parsed.episode)
            .collect();
        assert_eq!(episodes, vec![Some(1), Some(2)]);
        let movie = rows
            .iter()
            .find(|r| r.work != group)
            .expect("the movie keeps its own row");
        assert_eq!(movie.parsed.title, "Some Movie");
        assert_eq!(movie.parsed.episode, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Second case: the show folder itself is the root
    /// and its name carries a TMDB id. The numbered files form one
    /// work whose identity (title + id) comes from the root name,
    /// so matching goes by id lookup.
    #[test]
    fn root_with_tmdb_id_groups_numbered_files() {
        let base = temp_base("id-numeric");
        let show = base.join("101次求婚-TMDB48455");
        std::fs::create_dir_all(&show).unwrap();
        for ep in 1..=3 {
            touch(&show, &format!("{ep:02}.mkv"));
        }
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "101次求婚");
        assert_eq!(works[0].parsed.tmdb_id, Some(48455));
        assert!(!works[0].unrecognized);
        assert_eq!(rows.len(), 3);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.season, Some(1));
            assert_eq!(row.parsed.title, "101次求婚");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Same root, but the episodes are named E01/E02: they group
    /// into the same single work with the root's identity.
    #[test]
    fn root_with_tmdb_id_groups_episode_named_files() {
        let base = temp_base("id-epnamed");
        let show = base.join("101次求婚-TMDB48455");
        std::fs::create_dir_all(&show).unwrap();
        touch(&show, "E01.mkv");
        touch(&show, "E02.mkv");
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "101次求婚");
        assert_eq!(works[0].parsed.tmdb_id, Some(48455));
        assert_eq!(rows.len(), 2);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.season, Some(1));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Episode-named files group under a plainly named root too.
    #[test]
    fn plain_root_groups_episode_named_files() {
        let base = temp_base("plain-epnamed");
        let show = base.join("红楼梦");
        std::fs::create_dir_all(&show).unwrap();
        touch(&show, "E01.mkv");
        touch(&show, "E02.mkv");
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "红楼梦");
        assert_eq!(rows.len(), 2);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.parsed.episode, Some(i as u32 + 1));
            assert_eq!(row.parsed.season, Some(1));
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A single episode file forms no group, but still inherits
    /// the identity of a root whose name carries a TMDB id.
    #[test]
    fn single_episode_file_inherits_id_root_identity() {
        let base = temp_base("id-single");
        let show = base.join("101次求婚-TMDB48455");
        std::fs::create_dir_all(&show).unwrap();
        touch(&show, "E01.mkv");
        let (works, rows) = scan_root(&show);
        assert_eq!(works.len(), 1);
        assert!(works[0].is_tv);
        assert_eq!(works[0].parsed.title, "101次求婚");
        assert_eq!(works[0].parsed.tmdb_id, Some(48455));
        assert!(!works[0].unrecognized);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].parsed.episode, Some(1));
        assert_eq!(rows[0].parsed.season, Some(1));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A single numeric file forms no group: it stays a standalone
    /// work, and its meaningless title marks it unrecognized so the
    /// matcher skips it instead of searching "01".
    #[test]
    fn lone_numeric_file_is_unrecognized_not_a_group() {
        let root = temp_base("lone");
        touch(&root, "01.mkv");
        let (works, rows) = scan_root(&root);
        assert_eq!(works.len(), 1);
        assert_eq!(rows.len(), 1);
        assert!(!works[0].is_tv);
        assert!(works[0].unrecognized);
        assert_eq!(rows[0].parsed.episode, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn roots_in_use_drops_emptied_roots() {
        let a = PathBuf::from("/lib/a");
        let b = PathBuf::from("/lib/b");
        let roots = vec![a.clone(), b.clone()];
        let rows = vec![bare_row(&a, "01.mkv", None)];
        assert_eq!(roots_in_use(&roots, &rows), vec![a]);
        // No rows left: every root is forgotten, so the same
        // directory can be added again afterwards.
        assert!(roots_in_use(&roots, &[]).is_empty());
    }

    fn bare_row(root: &Path, name: &str, preview: Option<&str>) -> Row {
        Row {
            path: root.join(name),
            root: root.to_path_buf(),
            work: 0,
            name: name.to_string(),
            parsed: videotag_core::parse_file_name(name),
            subtitles: Vec::new(),
            companions: Vec::new(),
            companion_note: String::new(),
            small: false,
            media_tags: None,
            checked: true,
            preview: preview.map(|p| p.to_string()),
            conflict: false,
            conflict_kind: None,
            ep_missing: false,
            done: false,
            exec_error: None,
        }
    }

    #[test]
    fn targets_follow_the_output_dir_setting() {
        let root = PathBuf::from("/lib/root");
        let row = bare_row(&root, "01.mkv", Some("Folder/Season 01/ep.mkv"));
        // No output folder: the target stays under the row's root.
        assert_eq!(
            row_target(&row, &Settings::default()),
            Some(PathBuf::from("/lib/root/Folder/Season 01/ep.mkv"))
        );
        // With one set, the same relative layout hangs under it.
        let settings = Settings {
            output_dir: Some(PathBuf::from("/nas/out")),
            ..Default::default()
        };
        assert_eq!(
            row_target(&row, &settings),
            Some(PathBuf::from("/nas/out/Folder/Season 01/ep.mkv"))
        );
        // No preview, no target.
        let row = bare_row(&root, "01.mkv", None);
        assert_eq!(row_target(&row, &Settings::default()), None);
    }

    #[test]
    fn save_to_line_roots_at_the_output_dir() {
        let p = "Folder/Season 01/ep.mkv";
        let settings = Settings {
            output_dir: Some(PathBuf::from("/nas/out")),
            ..Default::default()
        };
        assert_eq!(
            save_to_line(p, &settings, Lang::Zh),
            "保存至：/nas/out/Folder/Season 01"
        );
        assert_eq!(
            save_to_line(p, &settings, Lang::En),
            "Save to: /nas/out/Folder/Season 01"
        );
    }

    #[test]
    fn conflicts_flag_duplicate_targets() {
        let srcs = vec![PathBuf::from("/a/1.mkv"), PathBuf::from("/b/2.mkv")];
        let tgts = vec![
            PathBuf::from("/out/Folder/ep.mkv"),
            PathBuf::from("/out/Folder/ep.mkv"),
        ];
        assert_eq!(
            conflicting_kinds(&srcs, &tgts, &mut HashMap::new()),
            vec![Some(ConflictKind::Duplicate), Some(ConflictKind::Duplicate)]
        );
    }

    #[test]
    fn conflicts_flag_existing_files_but_not_own_source() {
        let base = temp_base("conflict");
        let taken = base.join("taken.mkv");
        std::fs::write(&taken, b"x").unwrap();
        let srcs = vec![base.join("src.mkv"), taken.clone()];
        // Another row aims at the occupied path: conflict. The
        // row whose target is its own current path: no conflict.
        let tgts = vec![taken.clone(), taken.clone()];
        // Both rows share one target, so the duplicate rule fires
        // for both and outranks the exists rule; check the
        // exists rule in isolation below.
        assert_eq!(
            conflicting_kinds(&srcs, &tgts, &mut HashMap::new()),
            vec![Some(ConflictKind::Duplicate), Some(ConflictKind::Duplicate)]
        );
        let kinds = conflicting_kinds(
            &[base.join("src.mkv")],
            &[taken.clone()],
            &mut HashMap::new(),
        );
        assert_eq!(kinds, vec![Some(ConflictKind::TargetExists)]);
        let kinds = conflicting_kinds(&[taken.clone()], &[taken.clone()], &mut HashMap::new());
        assert_eq!(kinds, vec![None]);
        let kinds = conflicting_kinds(
            &[base.join("src.mkv")],
            &[base.join("free.mkv")],
            &mut HashMap::new(),
        );
        assert_eq!(kinds, vec![None]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_file_renames_within_a_directory() {
        let base = temp_base("move-rename");
        let src = base.join("a.mkv");
        let dst = base.join("b.mkv");
        std::fs::write(&src, b"video-bytes").unwrap();
        move_file(&src, &dst, Lang::Zh).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"video-bytes");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_file_refuses_to_overwrite() {
        let base = temp_base("move-clash");
        let src = base.join("a.mkv");
        let dst = base.join("b.mkv");
        std::fs::write(&src, b"new").unwrap();
        std::fs::write(&dst, b"old").unwrap();
        assert!(move_file(&src, &dst, Lang::Zh).is_err());
        assert_eq!(std::fs::read(&src).unwrap(), b"new");
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_file_same_path_is_a_no_op() {
        let base = temp_base("move-same");
        let file = base.join("a.mkv");
        std::fs::write(&file, b"data").unwrap();
        move_file(&file, &file, Lang::Zh).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"data");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn move_file_copies_across_filesystems() {
        // /dev/shm is a tmpfs on Linux while the temp dir sits on
        // the regular filesystem: a rename between them fails
        // with EXDEV, so the copy ladder has to take over. (If
        // they ever share a filesystem the rename path runs and
        // the same end state is asserted.)
        let shm = PathBuf::from("/dev/shm");
        if !shm.is_dir() {
            return;
        }
        let src_dir = shm.join(format!("videotag-xfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&src_dir);
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("movie.mkv");
        std::fs::write(&src, b"cross-volume").unwrap();
        let base = temp_base("move-xfs");
        let dst = base.join("movie.mkv");
        move_file(&src, &dst, Lang::Zh).unwrap();
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"cross-volume");
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_landed_needs_both_lengths_equal() {
        assert!(copy_landed(Some(10), Some(10)));
        assert!(copy_landed(Some(0), Some(0)));
        assert!(!copy_landed(Some(10), Some(9)));
        assert!(!copy_landed(Some(10), None));
        assert!(!copy_landed(None, Some(10)));
        assert!(!copy_landed(None, None));
    }

    #[test]
    fn streamed_copy_copies_bytes_exactly() {
        let base = temp_base("streamed");
        let src = base.join("a.bin");
        let dst = base.join("sub").join("b.bin");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        // Bigger than one read for small buffers, odd tail length.
        let data: Vec<u8> = (0..100_003u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        streamed_copy(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), data);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn subtitle_targets_carry_the_language_suffix() {
        let video_src = PathBuf::from("/lib/Show/ep01.mkv");
        let video_dst = PathBuf::from("/out/Folder/Show - S01E01.mkv");
        assert_eq!(
            subtitle_target(
                &PathBuf::from("/lib/Show/ep01.chs.srt"),
                &video_src,
                &video_dst
            ),
            PathBuf::from("/out/Folder/Show - S01E01.chs.srt")
        );
        assert_eq!(
            subtitle_target(&PathBuf::from("/lib/Show/ep01.srt"), &video_src, &video_dst),
            PathBuf::from("/out/Folder/Show - S01E01.srt")
        );
        assert_eq!(
            subtitle_target(
                &PathBuf::from("/lib/Show/ep01.zh.ass"),
                &video_src,
                &video_dst
            ),
            PathBuf::from("/out/Folder/Show - S01E01.zh.ass")
        );
    }

    #[test]
    fn emptied_dir_candidates_stop_below_the_root() {
        let root = PathBuf::from("/lib");
        let file = PathBuf::from("/lib/Work/Season 01/ep.mkv");
        assert_eq!(
            emptied_dir_candidates(&file, &root),
            vec![
                PathBuf::from("/lib/Work/Season 01"),
                PathBuf::from("/lib/Work")
            ]
        );
        // A loose file in the root itself leaves nothing behind.
        assert!(emptied_dir_candidates(&root.join("ep.mkv"), &root).is_empty());
    }

    #[test]
    fn execute_one_moves_video_and_subtitles() {
        let base = temp_base("exec-one");
        let src_dir = base.join("old");
        std::fs::create_dir_all(&src_dir).unwrap();
        let video = src_dir.join("ep01.mkv");
        let sub = src_dir.join("ep01.chs.srt");
        std::fs::write(&video, b"v").unwrap();
        std::fs::write(&sub, b"s").unwrap();
        let dst = base.join("New/Season 01/Show - S01E01.mkv");
        let job = ExecJob {
            src: video.clone(),
            video_dst: dst.clone(),
            subs: vec![(sub.clone(), subtitle_target(&sub, &video, &dst))],
            comps: Vec::new(),
            nfo_write: None,
            poster_download: None,
            fanart_download: None,
            logo_download: None,
            tvshow_follow: None,
            tvshow_write: None,
            show_poster_follow: None,
            show_fanart_follow: None,
            show_logo_follow: None,
            show_poster_download: None,
            show_fanart_download: None,
            show_logo_download: None,
            cleanup_dirs: Vec::new(),
        };
        let result = execute_one(&job, Lang::Zh);
        assert!(matches!(result.outcome, ExecOutcome::Done));
        assert!(dst.exists());
        assert_eq!(
            result.subs_dst,
            vec![base.join("New/Season 01/Show - S01E01.chs.srt")]
        );
        assert!(result.subs_dst[0].exists());
        assert!(!video.exists());
        assert!(!sub.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn execute_one_fails_clean_when_the_target_is_taken() {
        let base = temp_base("exec-clash");
        let video = base.join("ep01.mkv");
        std::fs::write(&video, b"v").unwrap();
        let dst = base.join("taken.mkv");
        std::fs::write(&dst, b"old").unwrap();
        let job = ExecJob {
            src: video.clone(),
            video_dst: dst.clone(),
            subs: Vec::new(),
            comps: Vec::new(),
            nfo_write: None,
            poster_download: None,
            fanart_download: None,
            logo_download: None,
            tvshow_follow: None,
            tvshow_write: None,
            show_poster_follow: None,
            show_fanart_follow: None,
            show_logo_follow: None,
            show_poster_download: None,
            show_fanart_download: None,
            show_logo_download: None,
            cleanup_dirs: Vec::new(),
        };
        let result = execute_one(&job, Lang::Zh);
        assert!(matches!(result.outcome, ExecOutcome::Failed(_)));
        // Source and target both untouched.
        assert_eq!(std::fs::read(&video).unwrap(), b"v");
        assert_eq!(std::fs::read(&dst).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn companion_targets_carry_suffix_after_new_stem() {
        let src = PathBuf::from("/old/ep01.mkv");
        let dst = PathBuf::from("/new/Season 01/Show - S01E01.mkv");
        assert_eq!(
            companion_target(&PathBuf::from("/old/ep01.nfo"), &src, &dst),
            PathBuf::from("/new/Season 01/Show - S01E01.nfo")
        );
        assert_eq!(
            companion_target(&PathBuf::from("/old/ep01-poster.jpg"), &src, &dst),
            PathBuf::from("/new/Season 01/Show - S01E01-poster.jpg")
        );
        assert_eq!(
            companion_target(&PathBuf::from("/old/ep01-fanart.jpg"), &src, &dst),
            PathBuf::from("/new/Season 01/Show - S01E01-fanart.jpg")
        );
    }

    #[test]
    fn companions_for_matches_same_stem_only() {
        let video = PathBuf::from("/lib/ep01.mkv");
        let comps = vec![
            PathBuf::from("/lib/ep01.nfo"),
            PathBuf::from("/lib/ep01-poster.jpg"),
            PathBuf::from("/lib/EP01-FANART.JPG"),
            PathBuf::from("/lib/other.nfo"),
            PathBuf::from("/lib/ep01.jpg"),
            PathBuf::from("/elsewhere/ep01.nfo"),
        ];
        let found = companions_for(&video, &comps);
        assert_eq!(found.len(), 3);
        assert!(found.contains(&PathBuf::from("/lib/ep01.nfo")));
        assert!(found.contains(&PathBuf::from("/lib/EP01-FANART.JPG")));
    }

    #[test]
    fn artwork_target_names_follow_source_format() {
        // jpg stays .jpg, png stays .png (never mislabeled),
        // tvshow uses the show-level names.
        assert_eq!(
            artwork_target_name(false, false, "My Movie", "jpg"),
            "My Movie-poster.jpg"
        );
        assert_eq!(
            artwork_target_name(false, true, "My Movie", "png"),
            "My Movie-fanart.png"
        );
        assert_eq!(
            artwork_target_name(false, false, "My Movie", "jpeg"),
            "My Movie-poster.jpeg"
        );
        assert_eq!(
            artwork_target_name(true, false, "Show", "jpg"),
            "poster.jpg"
        );
        assert_eq!(artwork_target_name(true, true, "Show", "png"), "fanart.png");
    }

    #[test]
    fn url_image_ext_reads_the_extension_and_falls_back() {
        assert_eq!(url_image_ext("https://img.example/x/abc.jpg", "png"), "jpg");
        assert_eq!(
            url_image_ext("https://img.example/x/abc.PNG?w=500", "jpg"),
            "png"
        );
        assert_eq!(url_image_ext("https://img.example/x/abc", "jpg"), "jpg");
        assert_eq!(url_image_ext("https://img.example/x/a.bmp", "png"), "png");
    }

    #[test]
    fn editor_fetch_by_id_fills_the_form() {
        let cand = videotag_sources::Candidate {
            id: 987621,
            source: IdPlatform::Tmdb,
            media_type: MediaType::Movie,
            title: "拉取到的片名".to_string(),
            original_title: "Fetched Title".to_string(),
            year: Some(2021),
            overview: "简介".to_string(),
            popularity: 1.0,
            vote_average: 7.5,
            vote_count: 42,
            english_title: "Fetched Title".to_string(),
            poster_path: String::new(),
            backdrop_path: String::new(),
            logo_path: String::new(),
            genres: vec!["剧情".to_string()],
            directors: vec!["某导演".to_string()],
            cast: vec![("某演员".to_string(), "主角".to_string())],
        };
        // Movie document: the full record lands.
        let mut st = NfoEditorState::default();
        editor_apply_candidate(&mut st, &cand);
        assert_eq!(st.kind, 0);
        assert_eq!(st.title, "拉取到的片名");
        assert_eq!(st.year, "2021");
        assert_eq!(st.genres, "剧情");
        assert_eq!(st.actors, "某演员 - 主角");
        assert_eq!(st.rating, "7.5");
        assert_eq!(st.uid_value, "987621");
        assert_eq!(st.uid_type, 0);
        // Episode document: only the show title (and rating)
        // land; the episode's own fields stay untouched.
        let mut ep = NfoEditorState::default();
        ep.kind = 1;
        ep.title = "本集标题".to_string();
        ep.season = "1".to_string();
        ep.episode = "3".to_string();
        editor_apply_candidate(&mut ep, &cand);
        assert_eq!(ep.show_title, "拉取到的片名");
        assert_eq!(ep.title, "本集标题");
        assert_eq!(ep.episode, "3");
    }

    #[test]
    fn nfo_editor_prefills_from_video_name() {
        let base = temp_base("editor-prefill");
        let video = base.join("My Concert 2024.mkv");
        std::fs::write(&video, b"v").unwrap();
        let state = nfo_editor_load(&video);
        assert_eq!(state.title, "My Concert");
        assert_eq!(state.year, "2024");
        assert_eq!(state.kind, 0);
        assert_eq!(
            nfo_editor_target(&state),
            Some(base.join("My Concert 2024.nfo"))
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn nfo_editor_loads_existing_same_stem_nfo() {
        let base = temp_base("editor-load");
        let video = base.join("ep.mkv");
        std::fs::write(&video, b"v").unwrap();
        let work = videotag_core::NfoWork {
            title: "已有标题".to_string(),
            original_title: String::new(),
            year: Some(2001),
            overview: "简介".to_string(),
            genres: vec!["纪录".to_string()],
            directors: Vec::new(),
            cast: Vec::new(),
            vote_average: 7.5,
            vote_count: 10,
            provider_id: 42,
            provider: "tmdb".to_string(),
        };
        std::fs::write(base.join("ep.nfo"), videotag_core::build_movie_nfo(&work)).unwrap();
        let state = nfo_editor_load(&video);
        assert_eq!(state.title, "已有标题");
        assert_eq!(state.year, "2001");
        assert_eq!(state.genres, "纪录");
        assert_eq!(state.uid_value, "42");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn nfo_editor_saves_home_video_nfo_and_poster() {
        // The headline offline case: a home video no database
        // knows gets an NFO + a poster with correct names.
        let base = temp_base("editor-home");
        let video = base.join("家庭录像 2023.mkv");
        std::fs::write(&video, b"v").unwrap();
        let poster_src = base.join("cover.png");
        std::fs::write(&poster_src, b"\x89PNG-fake-bytes").unwrap();
        let mut state = nfo_editor_load(&video);
        state.title = "家庭录像".to_string();
        state.year = "2023".to_string();
        state.premiered = "2023-08-15".to_string();
        state.plot = "海边度假的家庭录像。".to_string();
        state.genres = "家庭, 纪录".to_string();
        state.poster = Some(ArtworkSource::File(poster_src));
        let written = nfo_editor_save(&state).unwrap();
        let nfo = base.join("家庭录像 2023.nfo");
        assert!(written.contains(&nfo));
        let text = std::fs::read_to_string(&nfo).unwrap();
        assert!(text.contains("<title>家庭录像</title>"));
        assert!(text.contains("<premiered>2023-08-15</premiered>"));
        assert!(text.contains("<genre>家庭</genre>"));
        // A png poster keeps the .png extension — bytes copied
        // verbatim, format never mislabeled as jpg.
        let poster = base.join("家庭录像 2023-poster.png");
        assert!(written.contains(&poster));
        assert_eq!(std::fs::read(&poster).unwrap(), b"\x89PNG-fake-bytes");
        // Preset sets are embedded and selectable: three
        // variants per type, none empty, all different.
        assert!(PRESET_SETS.len() >= 2);
        assert!(PRESET_SETS.iter().all(|s| s
            .posters
            .iter()
            .chain(s.fanarts.iter())
            .all(|b| !b.is_empty())));
        assert!(PRESET_SETS
            .iter()
            .all(|s| s.posters[0] != s.posters[1] && s.posters[1] != s.posters[2]));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn nfo_editor_preset_writes_jpg_artwork() {
        let base = temp_base("editor-preset");
        let video = base.join("Live 2024.mkv");
        std::fs::write(&video, b"v").unwrap();
        let mut state = nfo_editor_load(&video);
        state.title = "Live 2024".to_string();
        state.poster = Some(ArtworkSource::Preset("concert", 0));
        state.fanart = Some(ArtworkSource::Preset("concert", 0));
        let written = nfo_editor_save(&state).unwrap();
        assert!(written.contains(&base.join("Live 2024-poster.jpg")));
        assert!(written.contains(&base.join("Live 2024-fanart.jpg")));
        // A dealt variant writes THAT variant's bytes, not the
        // first set's.
        state.poster = Some(ArtworkSource::Preset("concert", 2));
        state.fanart = Some(ArtworkSource::Preset("concert", 2));
        nfo_editor_save(&state).unwrap();
        let concert = PRESET_SETS.iter().find(|s| s.id == "concert").unwrap();
        assert_eq!(
            std::fs::read(base.join("Live 2024-poster.jpg")).unwrap(),
            concert.posters[2]
        );
        assert_eq!(
            std::fs::read(base.join("Live 2024-fanart.jpg")).unwrap(),
            concert.fanarts[2]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn execute_one_writes_nfo_and_moves_companions() {
        let base = temp_base("exec-companion");
        let src_dir = base.join("old");
        std::fs::create_dir_all(&src_dir).unwrap();
        let video = src_dir.join("ep01.mkv");
        let poster = src_dir.join("ep01-poster.jpg");
        std::fs::write(&video, b"v").unwrap();
        std::fs::write(&poster, b"p").unwrap();
        let dst = base.join("New/Show - S01E01.mkv");
        let nfo_dst = base.join("New/Show - S01E01.nfo");
        let job = ExecJob {
            src: video.clone(),
            video_dst: dst.clone(),
            subs: Vec::new(),
            comps: vec![(poster.clone(), companion_target(&poster, &video, &dst))],
            nfo_write: Some((
                nfo_dst.clone(),
                "<movie><title>X</title></movie>".to_string(),
            )),
            poster_download: None,
            fanart_download: None,
            logo_download: None,
            tvshow_follow: None,
            tvshow_write: None,
            show_poster_follow: None,
            show_fanart_follow: None,
            show_logo_follow: None,
            show_poster_download: None,
            show_fanart_download: None,
            show_logo_download: None,
            cleanup_dirs: Vec::new(),
        };
        let result = execute_one(&job, Lang::Zh);
        assert!(matches!(result.outcome, ExecOutcome::Done));
        assert!(dst.exists());
        // Existing poster followed; it was NOT re-downloaded.
        assert_eq!(
            result.comps_dst,
            vec![base.join("New/Show - S01E01-poster.jpg")]
        );
        assert!(result.comps_dst[0].exists());
        // Generated NFO landed with the exact new stem.
        assert_eq!(
            std::fs::read_to_string(&nfo_dst).unwrap(),
            "<movie><title>X</title></movie>"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// About-window icon miniature: blue tile, film perforations, play mark.
fn about_icon(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(88.0, 88.0), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(
        rect,
        egui::CornerRadius::same(20),
        egui::Color32::from_rgb(38, 92, 160),
    );
    let w = egui::Color32::WHITE;
    for i in 0..5 {
        let x = rect.left() + 12.0 + i as f32 * 14.0;
        p.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(x, rect.top() + 10.0),
                egui::pos2(x + 8.0, rect.top() + 18.0),
            ),
            2.0,
            w,
        );
    }
    let c = rect.center();
    p.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(c.x - 12.0, c.y - 2.0),
            egui::pos2(c.x - 12.0, c.y + 30.0),
            egui::pos2(c.x + 16.0, c.y + 14.0),
        ],
        w,
        egui::Stroke::NONE,
    ));
}
