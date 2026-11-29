//! Read-only preview of a file, in a tab of its own.
//!
//! A preview tab keeps the folder holding its file as `current_path`: the view
//! keeps an address, a parent to go up to and a place for new tabs, and only
//! its body shows the file instead of a listing. The file is read off the
//! interface thread, with the thumbnail generators for anything drawn and a
//! bounded reader for text, then published to the `panel-previews` model.
//! Nothing here ever opens a file for writing.

use super::tabs::TabId;
use super::*;
use crate::navigation_history::NavHistory;

mod floating;
pub(super) use floating::{
    apply_language as apply_floating_language, close as close_floating, paint as paint_floating,
};

/// Most text read for a preview: any script or configuration file fits, and
/// a large log never costs more than this.
const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Most lines laid out. A text element lays out everything it holds, again on
/// every resize, so the excerpt is bounded in lines as well as in bytes.
const MAX_TEXT_LINES: usize = 5_000;
/// Bytes inspected to tell text from binary data.
const SNIFF_BYTES: usize = 8 * 1024;
/// Largest SVG handed to the renderer, which decodes it on the interface
/// thread like the thumbnails do.
const MAX_SVG_BYTES: u64 = 4 * 1024 * 1024;
/// Tab stops of a text preview: tabs are expanded, a text element would
/// otherwise draw them as a single blank.
const TAB_WIDTH: usize = 4;

/// Where a preview is opened, as the interface names it.
const HERE: i32 = 0;
const BESIDE: i32 = 1;
const BELOW: i32 = 2;
/// The shortcut: closes a preview from inside it, otherwise reuses the
/// preview already on screen before opening one in this view.
const TOGGLE: i32 = 3;
const WORKSPACE: i32 = 4;

/// How long a followed selection rests before the preview reads the file
/// it now shows.
const FOLLOW_DELAY: Duration = Duration::from_millis(150);

/// Entries of the right-click menu of a preview tab, as the interface names
/// them.
const TAB_OPEN: i32 = 0;
const TAB_SHOW_IN_FOLDER: i32 = 1;

/// How a file is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// Rendered to pixels by the thumbnail generators.
    Image,
    /// A PDF, rendered one page at a time.
    Pdf,
    /// Decoded by the interface, which draws it as a vector.
    Svg,
    /// Read as text, if its first bytes are text.
    Text,
    /// Nothing to show: a folder or an archive.
    None,
}

fn route(path: &Path, kind: FileKind) -> Route {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    match kind {
        FileKind::Folder | FileKind::Archive => Route::None,
        FileKind::Image if extension.eq_ignore_ascii_case("svg") => Route::Svg,
        FileKind::Image | FileKind::Audio | FileKind::Video => Route::Image,
        FileKind::Document if extension.eq_ignore_ascii_case("pdf") => Route::Pdf,
        FileKind::File if thumbnail::is_model_preview_extension(extension) => Route::Image,
        // Everything else may be text: scripts, configuration, sources,
        // logs, files without an extension. The first bytes decide.
        _ => Route::Text,
    }
}

/// Text decoded for display, with the encoding named when it is not UTF-8.
#[derive(Debug, PartialEq)]
struct Decoded {
    text: String,
    encoding: Option<&'static str>,
}

/// Decodes the start of a file as text, or `None` when it is binary data.
/// UTF-16 is read when a byte order mark announces it, then UTF-8 is tried,
/// and Windows-1252 otherwise, which never fails and keeps every byte visible.
/// `cut` says the bytes stop before the end of the file, so a character
/// split at the cut is dropped rather than read as an error.
fn decode_text(bytes: &[u8], cut: bool) -> Option<Decoded> {
    if let Some(rest) = bytes
        .strip_prefix(&[0xFF, 0xFE])
        .or_else(|| bytes.strip_prefix(&[0xFE, 0xFF]))
    {
        let little = bytes[0] == 0xFF;
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|pair| {
                if little {
                    u16::from_le_bytes([pair[0], pair[1]])
                } else {
                    u16::from_be_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        return Some(Decoded {
            text: String::from_utf16_lossy(&units),
            encoding: Some("UTF-16"),
        });
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    if bytes[..bytes.len().min(SNIFF_BYTES)].contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(Decoded {
            text: text.to_string(),
            encoding: None,
        }),
        // Only an incomplete character at the cut: the rest is UTF-8.
        Err(error) if cut && error.error_len().is_none() => Some(Decoded {
            text: String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned(),
            encoding: None,
        }),
        Err(_) => Some(Decoded {
            text: bytes.iter().map(|&byte| windows_1252(byte)).collect(),
            encoding: Some("Windows-1252"),
        }),
    }
}

/// A byte of Windows-1252, the legacy encoding of western text files. It is
/// Latin-1 except for 0x80 to 0x9F, which hold typographic quotes, dashes,
/// the euro sign and a few letters. The five codes it leaves undefined keep
/// their Latin-1 control character, as Windows does.
fn windows_1252(byte: u8) -> char {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{81}', '\u{201A}', '\u{192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{2C6}', '\u{2030}', '\u{160}', '\u{2039}', '\u{152}', '\u{8D}', '\u{17D}',
        '\u{8F}', '\u{90}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}',
        '\u{2014}', '\u{2DC}', '\u{2122}', '\u{161}', '\u{203A}', '\u{153}', '\u{9D}', '\u{17E}',
        '\u{178}',
    ];
    match byte {
        0x80..=0x9F => HIGH[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// The lines a text preview shows: at most `max_lines`, line endings unified
/// and tabs expanded. Returns the excerpt, its line count, and whether lines
/// were left out.
fn excerpt(text: &str, max_lines: usize) -> (String, usize, bool) {
    if text.is_empty() {
        return (String::new(), 0, false);
    }
    let mut out = String::with_capacity(text.len().min(MAX_TEXT_BYTES));
    let mut count = 0;
    let mut lines = text.split('\n').peekable();
    while let Some(line) = lines.next() {
        // A final line ending is not a line of its own.
        if lines.peek().is_none() && line.is_empty() && count > 0 {
            break;
        }
        if count == max_lines {
            return (out, count, true);
        }
        if count > 0 {
            out.push('\n');
        }
        let mut column = 0;
        for c in line.trim_end_matches('\r').chars() {
            if c == '\t' {
                let spaces = TAB_WIDTH - column % TAB_WIDTH;
                out.extend(std::iter::repeat_n(' ', spaces));
                column += spaces;
            } else {
                out.push(c);
                column += 1;
            }
        }
        count += 1;
    }
    (out, count, false)
}

/// Matches of `query` in `text`, ignoring case, as byte ranges of `text`.
/// The text is lowered once with, for each lowered byte, the start of the
/// character it came from: a letter whose lower case is longer or shorter
/// still maps back to whole characters of the original.
fn find_all(text: &str, query: &str) -> Vec<(usize, usize)> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut lowered = String::with_capacity(text.len());
    let mut origin = Vec::with_capacity(text.len());
    for (start, c) in text.char_indices() {
        for lower in c.to_lowercase() {
            lowered.push(lower);
            origin.extend(std::iter::repeat_n(start, lower.len_utf8()));
        }
    }
    lowered
        .match_indices(&needle)
        .map(|(at, found)| {
            let first = origin[at];
            let last = origin[at + found.len() - 1];
            let end = last + text[last..].chars().next().map_or(0, char::len_utf8);
            (first, end)
        })
        .collect()
}

/// The match to show from byte `from` of `text`: the first one starting at
/// or after it going forward, the last one starting before it going back,
/// round to the other end when there is none that way.
fn find_from(text: &str, query: &str, from: usize, forward: bool) -> PreviewMatch {
    let found = find_all(text, query);
    let chosen = if forward {
        found
            .iter()
            .position(|&(start, _)| start >= from)
            .or((!found.is_empty()).then_some(0))
    } else {
        found
            .iter()
            .rposition(|&(start, _)| start < from)
            .or(found.len().checked_sub(1))
    };
    let Some(index) = chosen else {
        return PreviewMatch::default();
    };
    let (start, end) = found[index];
    let before = &text[..start];
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    PreviewMatch {
        start: start as i32,
        end: end as i32,
        index: index as i32 + 1,
        count: found.len() as i32,
        line: before.matches('\n').count() as i32,
        column: text[line_start..start].chars().count() as i32,
    }
}

/// What the worker found, sent back to the interface thread.
enum Found {
    Image(Thumbnail),
    /// The interface decodes the resolved file, not its shortcut.
    Svg(PathBuf),
    Text {
        text: String,
        lines: usize,
        truncated: bool,
        encoding: Option<&'static str>,
    },
    Unsupported,
    /// The renderer this type needs is not installed; its name. Windows
    /// renders these types with its own providers.
    #[cfg(not(windows))]
    NeedsTool(&'static str),
    /// Stored online only: reading it would download it.
    OnlineOnly,
    Missing,
    Failed,
}

/// A file to read for a preview tab, and the page of a document.
#[derive(Clone)]
struct Job {
    tab: TabId,
    file: PathBuf,
    page: u32,
    serial: u64,
}

struct Delivery {
    job: Job,
    resolved: Option<PathBuf>,
    found: Found,
    size: u64,
    modified: Option<i64>,
    dimensions: Option<(u32, u32)>,
    /// Pages of a document, when known.
    pages: Option<u32>,
    /// Length of a video, in seconds.
    duration: Option<f64>,
}

/// What a preview tab shows, kept while it is the active tab of a view.
struct Shown {
    /// File and page asked for, which may still be on their way.
    file: PathBuf,
    page: u32,
    view: PreviewView,
    /// Facts about the file, shown in the view's footer.
    info: SharedString,
    /// File and page whose content the view holds.
    content_of: Option<(PathBuf, u32)>,
}

/// Preview requests and their results, shared by every view of the window.
#[derive(Default)]
pub(super) struct State {
    floating: RefCell<Option<floating::Floating>>,
    palette: RefCell<Option<(favnyr_core::theme::Palette, bool)>>,
    serial: Cell<u64>,
    /// Latest request per tab: an older result arriving late is dropped.
    requests: RefCell<HashMap<TabId, u64>>,
    /// Tabs a worker is reading for. One at a time per tab: requests made
    /// meanwhile, by a held Page Down or a quick walk through a folder, wait
    /// as one job, the latest.
    running: RefCell<HashSet<TabId>>,
    queued: RefCell<HashMap<TabId, Job>>,
    shown: RefCell<HashMap<TabId, Shown>>,
    deliveries: Arc<Mutex<Vec<Delivery>>>,
    /// One watch per preview on screen, and the tabs whose file changed
    /// since the last reading, read again together once changes settle.
    watches: RefCell<HashMap<TabId, Watch>>,
    changed: Arc<Mutex<HashSet<TabId>>>,
    settle: slint::Timer,
    /// Waits for a followed selection to rest.
    follow_timer: slint::Timer,
    /// First change still waiting to be read again.
    pending_since: Cell<Option<Instant>>,
    /// Watches are off while a drive is ejected, as their handles on its
    /// folders would make the system refuse the removal.
    suspended: Cell<bool>,
}

/// Changes to a previewed file come in bursts while it is written: the
/// preview is read again once they stop for this long, and in any case this
/// long after the first one, for a file written without pause such as a log.
const SETTLE: Duration = Duration::from_millis(300);
const SETTLE_AT_MOST: Duration = Duration::from_secs(1);

/// Watches the folder of a previewed file, so that the preview is read again
/// when the file changes or goes. The folder rather than the file: saving
/// often replaces a file by renaming another one over it, which a watch on
/// the old file would miss. Going from file to file in one folder only
/// changes the file the watch looks for.
struct Watch {
    folder: PathBuf,
    target: RefCell<Option<Box<Watch>>>,
    file: Arc<Mutex<PathBuf>>,
    alive: Arc<AtomicBool>,
    watcher: Arc<Mutex<Option<RecommendedWatcher>>>,
}

impl Watch {
    /// Created on a worker, as opening a handle on a network folder can wait
    /// for a reconnection.
    fn start(
        window: &MainWindow,
        changed: &Arc<Mutex<HashSet<TabId>>>,
        tab: TabId,
        file: PathBuf,
    ) -> Self {
        let folder = file.parent().map(Path::to_path_buf).unwrap_or_default();
        let watch = Self {
            folder: folder.clone(),
            target: RefCell::new(None),
            file: Arc::new(Mutex::new(file)),
            alive: Arc::new(AtomicBool::new(true)),
            watcher: Arc::new(Mutex::new(None)),
        };
        if folder.as_os_str().is_empty() {
            return watch;
        }
        let alive = watch.alive.clone();
        let slot = watch.watcher.clone();
        let file = watch.file.clone();
        let changed = changed.clone();
        let weak = window.as_weak();
        let event_alive = alive.clone();
        let spawned = std::thread::Builder::new()
            .name("favnyr-preview-watch".into())
            .spawn(move || {
                let created = RecommendedWatcher::new(
                    move |result: notify::Result<Event>| {
                        let Ok(event) = result else { return };
                        // Reading the file for its preview raises access and
                        // metadata events, which must not read it again.
                        let concerns_content = matches!(
                            event.kind,
                            EventKind::Create(_)
                                | EventKind::Remove(_)
                                | EventKind::Modify(
                                    notify::event::ModifyKind::Data(_)
                                        | notify::event::ModifyKind::Name(_)
                                        | notify::event::ModifyKind::Any
                                )
                        );
                        if !concerns_content || !event_alive.load(Ordering::SeqCst) {
                            return;
                        }
                        let watched = file
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .clone();
                        if !event
                            .paths
                            .iter()
                            .any(|path| ops::paths_equal(path, &watched))
                        {
                            return;
                        }
                        changed
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .insert(tab);
                        let weak = weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(window) = weak.upgrade() {
                                window.invoke_preview_changed();
                            }
                        });
                    },
                    notify::Config::default(),
                );
                let mut watcher = match created {
                    Ok(watcher) => watcher,
                    Err(error) => {
                        warn!(%error, "preview watcher creation failed");
                        return;
                    }
                };
                if let Err(error) = watcher.watch(&folder, RecursiveMode::NonRecursive) {
                    debug!(%error, path = %folder.display(), "preview watcher not installed");
                    return;
                }
                let mut slot = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // A preview closed meanwhile drops its watcher here, off the
                // interface thread.
                if alive.load(Ordering::SeqCst) {
                    *slot = Some(watcher);
                }
            });
        if let Err(error) = spawned {
            warn!(%error, "preview watcher could not start");
        }
        watch
    }

    /// Looks for `file` from now on, in the same folder.
    fn follow(&self, file: &Path) {
        if *self.file.lock().unwrap_or_else(|e| e.into_inner()) != file
            && let Some(target) = self.target.borrow_mut().take()
        {
            target.stop();
        }
        *self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = file.to_path_buf();
    }

    /// Stops the watch. Its handle is released on a worker, as releasing one
    /// on a network folder can wait too.
    fn stop(&self) {
        if let Some(target) = self.target.borrow_mut().take() {
            target.stop();
        }
        self.alive.store(false, Ordering::SeqCst);
        let watcher = self
            .watcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(watcher) = watcher {
            let _ = std::thread::Builder::new()
                .name("favnyr-preview-watch".into())
                .spawn(move || drop(watcher));
        }
    }
}

pub(super) fn install(window: &MainWindow, state: &AppState) {
    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_ready(move || {
        let Some(w) = weak.upgrade() else { return };
        apply_deliveries(&w, &st);
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_changed(move || {
        let Some(w) = weak.upgrade() else { return };
        let previews = &st.preview;
        let first = *previews
            .pending_since
            .get()
            .get_or_insert_with(Instant::now);
        previews.pending_since.set(Some(first));
        if first.elapsed() >= SETTLE_AT_MOST {
            previews.settle.stop();
            reread_changed(&w, &st);
            return;
        }
        let weak = weak.clone();
        let later = st.clone();
        previews
            .settle
            .start(slint::TimerMode::SingleShot, SETTLE, move || {
                let Some(w) = weak.upgrade() else { return };
                reread_changed(&w, &later);
            });
    });

    let st = state.clone();
    window.on_preview_find(move |panel, query, from, forward| {
        let Some(job) = preview_of(&st, panel as usize) else {
            return PreviewMatch::default();
        };
        find_in_preview(&st.preview, &job, &query, from, forward)
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_action_preview(move |placement| {
        let Some(w) = weak.upgrade() else { return };
        open(&w, &st, placement);
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_open(move |panel| {
        let Some(w) = weak.upgrade() else { return };
        let target = if panel == -1 {
            st.preview
                .floating
                .borrow()
                .as_ref()
                .map(|floating| floating.job.clone())
        } else {
            preview_of(&st, panel as usize)
        };
        if let Some(target) = target {
            open_file_default(&w, &st, std::slice::from_ref(&target.file));
        }
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_turn(move |panel, delta| {
        let Some(w) = weak.upgrade() else { return };
        turn_page(&w, &st, panel as usize, delta);
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_step(move |panel, delta| {
        let Some(w) = weak.upgrade() else { return };
        step(&w, &st, panel as usize, delta);
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_detach(move |panel| {
        let Some(w) = weak.upgrade() else { return };
        floating::detach(&w, &st, panel as usize);
    });

    // The right-click menu of a preview tab, which may not be the active one.
    let st = state.clone();
    let weak = window.as_weak();
    window.on_tab_preview_command(move |panel, tab, command| {
        let Some(w) = weak.upgrade() else { return };
        let (Ok(panel), Ok(tab)) = (usize::try_from(panel), usize::try_from(tab)) else {
            return;
        };
        let file = st
            .panels
            .borrow()
            .get(panel)
            .and_then(|p| p.tabs.tabs.get(tab))
            .and_then(|t| t.preview_file.clone());
        let Some(file) = file else { return };
        match command {
            TAB_OPEN => open_file_default(&w, &st, std::slice::from_ref(&file)),
            TAB_SHOW_IN_FOLDER => {
                *st.active_panel.borrow_mut() = panel;
                st.with_tabs_mut(|book| book.select(tab));
                show_in_folder(&w, &st);
            }
            _ => {}
        }
    });

    let st = state.clone();
    let weak = window.as_weak();
    window.on_preview_show_in_folder(move |panel| {
        let Some(w) = weak.upgrade() else { return };
        let Ok(panel) = usize::try_from(panel) else {
            return;
        };
        if panel >= st.panels.borrow().len() {
            return;
        }
        *st.active_panel.borrow_mut() = panel;
        show_in_folder(&w, &st);
    });
}

fn find_in_preview(
    state: &State,
    job: &Job,
    query: &str,
    from: i32,
    forward: bool,
) -> PreviewMatch {
    let shown = state.shown.borrow();
    let Some(shown) = shown.get(&job.tab).filter(|shown| shown.file == job.file) else {
        return PreviewMatch::default();
    };
    let text = shown.view.text.as_str();
    let from = usize::try_from(from).unwrap_or(0).min(text.len());
    find_from(text, query, from, forward)
}

/// What the preview shown by view `panel` asks for, if it shows one. The
/// serial is set when the job is sent.
fn preview_of(state: &AppState, panel: usize) -> Option<Job> {
    let panels = state.panels.borrow();
    let book = &panels.get(panel)?.tabs;
    let file = book.active_preview()?.to_path_buf();
    let tab = &book.tabs[book.active];
    // Following a selection with nothing to preview, it reads no file.
    if tab.preview_blank.is_some() {
        return None;
    }
    Some(Job {
        tab: tab.id,
        file,
        page: tab.preview_page,
        serial: 0,
    })
}

/// The file a preview is asked for: the selected one, or the one under the
/// keyboard cursor when several are selected. A folder has no preview.
fn chosen_file(state: &AppState) -> Option<PathBuf> {
    let model = state.active_rows_model();
    let selected: Vec<FileRow> = model.iter().filter(|row| row.selected).collect();
    let row = match selected.as_slice() {
        [only] => Some(only.clone()),
        _ => usize::try_from(state.with_tabs(|book| book.tabs[book.active].cursor))
            .ok()
            .and_then(|cursor| model.row_data(cursor)),
    }?;
    (!row.is_dir).then(|| row_path(&row))
}

/// Files of the active listing in the order it shows them, which the
/// previous and next file of a preview opened from it follow.
fn listed_files(state: &AppState) -> Rc<[PathBuf]> {
    files_of(&state.active_rows_model())
}

fn files_of(rows: &VecModel<FileRow>) -> Rc<[PathBuf]> {
    rows.iter()
        .filter(|row| !row.is_dir)
        .map(|row| row_path(&row))
        .collect()
}

/// The file `delta` places from `current` among `siblings`. Not round: past
/// either end there is no further file.
fn neighbour<'a>(siblings: &'a [PathBuf], current: &Path, delta: i32) -> Option<&'a PathBuf> {
    let at = siblings.iter().position(|file| file == current)?;
    siblings.get(at.checked_add_signed(isize::try_from(delta).ok()?)?)
}

fn open(window: &MainWindow, state: &AppState, placement: i32) {
    if placement == WORKSPACE
        && let Some(job) = preview_of(state, *state.active_panel.borrow())
    {
        floating::open_file(window, state, job.file, job.page);
        return;
    }
    // From inside a preview, the shortcut closes it.
    if placement == TOGGLE && state.with_tabs(|book| book.active_preview().is_some()) {
        dismiss_active(window, state);
        return;
    }
    let Some(file) = chosen_file(state) else {
        return;
    };
    if placement == WORKSPACE {
        floating::open_file(window, state, file, 0);
        return;
    }
    let siblings = listed_files(state);
    // A preview opened beside this view follows it: the next file goes
    // there, and the shortcut on the file it already shows closes it.
    match (placement, linked_preview(state)) {
        (TOGGLE, Some((panel, shown))) if shown == file => dismiss(window, state, panel),
        (TOGGLE, Some((panel, _))) => {
            retarget(window, state, panel, file, siblings);
        }
        (BESIDE | BELOW, Some((panel, _))) => {
            retarget(window, state, panel, file, siblings);
            notice(
                window,
                i18n::tr(state.config.borrow().language, "preview_already_open"),
                NoticeKind::Preview,
            );
        }
        (BESIDE | BELOW, None) => {
            if !open_in_new_view(
                window,
                state,
                file.clone(),
                siblings.clone(),
                placement == BELOW,
            ) {
                open_here(window, state, file, siblings);
            }
        }
        (TOGGLE | HERE, _) => open_here(window, state, file, siblings),
        _ => {}
    }
}

/// Shows the file `delta` places away from the one view `panel` previews,
/// in the listing it was opened from.
fn step(window: &MainWindow, state: &AppState, panel: usize, delta: i32) {
    {
        let mut panels = state.panels.borrow_mut();
        let Some(book) = panels.get_mut(panel).map(|panel| &mut panel.tabs) else {
            return;
        };
        let Some(current) = book.active_preview().map(Path::to_path_buf) else {
            return;
        };
        let tab = &book.tabs[book.active];
        let Some(next) = tab
            .preview_siblings
            .as_deref()
            .and_then(|siblings| neighbour(siblings, &current, delta))
            .cloned()
        else {
            return;
        };
        let source = tab.preview_source;
        point_at(&mut book.tabs[book.active], next.clone());
        if let Some(source) = source
            && let Some(origin) = panels
                .iter_mut()
                .find(|p| p.tabs.identity == source && p.tabs.shows_listing())
        {
            let index = origin
                .rows_model
                .iter()
                .position(|row| row_path(&row) == next);
            if let Some(index) = index {
                let index = index as i32;
                selection_set_only(&origin.rows_model, index);
                let tab = &mut origin.tabs.tabs[origin.tabs.active];
                tab.selection_anchor = index;
                tab.cursor = index;
                tab.scroll_gen += 1;
            }
        }
    }
    show(window, state, panel);
    update_panels_ui(window, state);
    state.persist_workspace();
}

/// What a followed selection gives a preview to show.
#[derive(Debug, PartialEq)]
enum Followed {
    File(PathBuf),
    /// Nothing to preview: a folder, a type with no preview, several items
    /// or none. Says what is selected, or nothing when nothing is.
    Nothing(String),
}

/// What a preview following a listing shows for a selection of `count`
/// items, the first one being `first` (its path, and whether a folder).
fn followed(count: usize, first: Option<(PathBuf, bool)>, lang: Lang) -> Followed {
    match (count, first) {
        (1, Some((path, is_dir))) => {
            let extension = path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase());
            let kind = rfs::classify_kind(extension.as_deref(), is_dir);
            if !is_dir && route(&path, kind) != Route::None {
                Followed::File(path)
            } else {
                Followed::Nothing(file_title(&path))
            }
        }
        (0, _) | (_, None) => Followed::Nothing(String::new()),
        (count, _) => Followed::Nothing(i18n::footer_selection_text(lang, count)),
    }
}

/// The selection of the active view changed: the previews following it
/// catch up once it rests, so holding an arrow key reads only the file it
/// stops on.
pub(super) fn selection_changed(window: &MainWindow, state: &AppState) {
    let following = state.panels.borrow().iter().any(follows_a_view);
    let floating = floating::selection_changed(state);
    if following || floating {
        schedule_follow(window, state, true);
    }
}

/// Whether view `panel` shows a preview that follows another view.
fn follows_a_view(panel: &Panel) -> bool {
    let book = &panel.tabs;
    book.active_preview().is_some() && book.tabs[book.active].preview_source.is_some()
}

/// Looks at the followed selections after `FOLLOW_DELAY`. `restart` puts the
/// look off again, for a change of selection; otherwise one already planned
/// is kept, for the updates of the views that may also change it.
fn schedule_follow(window: &MainWindow, state: &AppState, restart: bool) {
    let timer = &state.preview.follow_timer;
    if !restart && timer.running() {
        return;
    }
    let weak = window.as_weak();
    let later = state.clone();
    timer.start(slint::TimerMode::SingleShot, FOLLOW_DELAY, move || {
        if let Some(window) = weak.upgrade() {
            follow_now(&window, &later);
        }
    });
}

/// Brings every preview that follows a view in step with its selection.
fn follow_now(window: &MainWindow, state: &AppState) {
    floating::follow(window, &state.preview);
    let lang = state.config.borrow().language;
    let mut changes = Vec::new();
    {
        let panels = state.panels.borrow();
        for (index, panel) in panels.iter().enumerate() {
            if !follows_a_view(panel) {
                continue;
            }
            let book = &panel.tabs;
            let tab = &book.tabs[book.active];
            let Some(origin) = panels
                .iter()
                .find(|other| Some(other.tabs.identity) == tab.preview_source)
            else {
                continue;
            };
            // A source showing a preview or a group page has no selection.
            if !origin.tabs.shows_listing() {
                continue;
            }
            let rows = &origin.rows_model;
            let mut selected = rows.iter().filter(|row| row.selected);
            let first = selected.next().map(|row| (row_path(&row), row.is_dir));
            let count = usize::from(first.is_some()) + selected.count();
            let wanted = followed(count, first, lang);
            let unchanged = match &wanted {
                Followed::File(file) => {
                    tab.preview_blank.is_none() && tab.preview_file.as_ref() == Some(file)
                }
                Followed::Nothing(what) => tab.preview_blank.as_ref() == Some(what),
            };
            if !unchanged {
                let siblings = matches!(wanted, Followed::File(_)).then(|| files_of(rows));
                changes.push((index, wanted, siblings));
            }
        }
    }
    if changes.is_empty() {
        return;
    }
    {
        let mut panels = state.panels.borrow_mut();
        for (index, wanted, siblings) in &mut changes {
            let book = &mut panels[*index].tabs;
            let tab = &mut book.tabs[book.active];
            match wanted {
                Followed::File(file) => {
                    point_at(tab, file.clone());
                    tab.preview_siblings = siblings.take();
                }
                Followed::Nothing(what) => tab.preview_blank = Some(std::mem::take(what)),
            }
        }
    }
    // Following is not a change of the workspace worth writing at each step:
    // the file shown is saved with the next one.
    for (index, wanted, _) in &changes {
        if matches!(wanted, Followed::File(_)) {
            show(window, state, *index);
        }
    }
    update_panels_ui(window, state);
}

/// The view showing a preview that follows the active view, and its file.
pub(super) fn linked_preview(state: &AppState) -> Option<(usize, PathBuf)> {
    let active = *state.active_panel.borrow();
    let panels = state.panels.borrow();
    let source = panels.get(active)?.tabs.identity;
    panels.iter().enumerate().find_map(|(index, panel)| {
        let book = &panel.tabs;
        let file = book.active_preview()?;
        (index != active && book.tabs[book.active].preview_source == Some(source))
            .then(|| (index, file.to_path_buf()))
    })
}

/// Shows `file` in a preview tab of the active view: the one it already has,
/// or a new one right after the current tab.
fn open_here(window: &MainWindow, state: &AppState, file: PathBuf, siblings: Rc<[PathBuf]>) {
    state.with_tabs_mut(|book| {
        let active = book.active;
        let Some(origin) = book.tabs.get(active).map(|tab| tab.id) else {
            return;
        };
        match book.preview_tab() {
            Some(index) => {
                point_at(&mut book.tabs[index], file);
                book.tabs[index].preview_siblings = Some(siblings);
                // Shown here, it no longer follows another view.
                book.tabs[index].preview_source = None;
                if book.tabs[active].preview_file.is_none() {
                    book.tabs[index].preview_origin = Some(origin);
                }
                book.select(index);
            }
            None => {
                let mut tab = Tab::previewing(file, &book.tabs[active]);
                tab.preview_origin = Some(origin);
                tab.preview_siblings = Some(siblings);
                let _ = book.insert_after(active, tab);
            }
        }
    });
    let panel = *state.active_panel.borrow();
    show(window, state, panel);
    update_panels_ui(window, state);
    state.persist_workspace();
}

/// Points the preview shown by view `panel` at another file, leaving the
/// keyboard in the active view.
fn retarget(
    window: &MainWindow,
    state: &AppState,
    panel: usize,
    file: PathBuf,
    siblings: Rc<[PathBuf]>,
) {
    {
        let mut panels = state.panels.borrow_mut();
        let Some(book) = panels.get_mut(panel).map(|p| &mut p.tabs) else {
            return;
        };
        let active = book.active;
        point_at(&mut book.tabs[active], file);
        book.tabs[active].preview_siblings = Some(siblings);
    }
    show(window, state, panel);
    update_panels_ui(window, state);
    state.persist_workspace();
}

/// Points a preview at `file`. Its history restarts at the file's folder:
/// going from file to file is not navigation, and Back from the listing the
/// tab may become must not walk through every folder previewed.
fn point_at(tab: &mut Tab, file: PathBuf) {
    if let Some(folder) = file.parent() {
        tab.current_path = folder.to_path_buf();
        tab.history = NavHistory::default();
        tab.history.push(folder.to_path_buf());
    }
    if tab.preview_file.as_ref() != Some(&file) {
        tab.preview_page = 0;
    }
    tab.preview_file = Some(file);
    tab.preview_blank = None;
}

/// Opens `file` in a new view beside or below the active one. The keyboard
/// stays in the view it came from, so the next file is one key away.
fn open_in_new_view(
    window: &MainWindow,
    state: &AppState,
    file: PathBuf,
    siblings: Rc<[PathBuf]>,
    below: bool,
) -> bool {
    let source = *state.active_panel.borrow();
    let tab = {
        let panels = state.panels.borrow();
        let Some(book) = panels.get(source).map(|panel| &panel.tabs) else {
            return false;
        };
        let Some(like) = book.tabs.get(book.active) else {
            return false;
        };
        let mut tab = Tab::previewing(file, like);
        tab.preview_source = Some(book.identity);
        tab.preview_siblings = Some(siblings);
        tab
    };
    let dir = if below {
        SplitDir::Column
    } else {
        SplitDir::Row
    };
    if !split_with_tab(state, tab, source, dir, false) {
        return false;
    }
    let created = *state.active_panel.borrow();
    *state.active_panel.borrow_mut() = source;
    show(window, state, created);
    refresh_all_panels(window, state);
    state.persist_workspace();
    true
}

/// Closes the preview shown by view `panel` and gives back what was there
/// before: the tab it was opened from, with the file selected, or the view
/// it was opened beside. A preview alone in the only view becomes the
/// listing of its folder. Unlike closing its tab, this is not recorded in
/// the closed tabs: files previewed one after the other would push out the
/// tabs the user really closed.
fn dismiss(window: &MainWindow, state: &AppState, panel: usize) {
    let (alone, several_views) = {
        let panels = state.panels.borrow();
        let Some(book) = panels.get(panel).map(|panel| &panel.tabs) else {
            return;
        };
        if book.active_preview().is_none() {
            return;
        }
        (book.tabs.len() == 1, panels.len() > 1)
    };
    let active = *state.active_panel.borrow();
    if alone && several_views {
        if let Some(closed) = take_view(state, panel) {
            if panel == active {
                return_to_source(state, &closed);
            }
            switch_active_panel(window, state);
            state.persist_workspace();
        }
        return;
    }
    if alone {
        show_in_folder(window, state);
        return;
    }
    let file = close_tab(state, panel);
    if panel != active {
        // A preview following this view, sharing its own view with tabs.
        relist_panel(state, panel);
        update_panels_ui(window, state);
    } else {
        let folder = state.current_path();
        load_directory(window, state, &folder, false);
        if let Some(file) = file
            && state.with_tabs(TabBook::shows_listing)
        {
            select_child_from(window, state, &folder, &file);
        }
    }
    state.persist_workspace();
}

/// Closes the preview of the active view, as the preview key does there.
pub(super) fn dismiss_active(window: &MainWindow, state: &AppState) {
    dismiss(window, state, *state.active_panel.borrow());
}

/// Closes the active preview tab of view `panel` after selecting the tab it
/// was opened from, and returns the file it showed.
fn close_tab(state: &AppState, panel: usize) -> Option<PathBuf> {
    let mut panels = state.panels.borrow_mut();
    let book = &mut panels.get_mut(panel)?.tabs;
    let index = book.active;
    let tab = book.tabs.get(index)?;
    let file = tab.preview_file.clone();
    let origin = tab
        .preview_origin
        .and_then(|id| book.tabs.iter().position(|tab| tab.id == id))
        .filter(|&origin| origin != index);
    if let Some(origin) = origin {
        book.select(origin);
    }
    // Selecting a tab leaves the order alone: `index` is still the preview.
    book.close(index)?;
    file
}

/// After view `closed` was closed while active: when it showed a preview
/// opened beside another view, that view gets the keyboard back.
pub(super) fn return_to_source(state: &AppState, closed: &Panel) {
    let book = &closed.tabs;
    let Some(source) = book
        .tabs
        .get(book.active)
        .and_then(|tab| tab.preview_source)
    else {
        return;
    };
    let index = state
        .panels
        .borrow()
        .iter()
        .position(|panel| panel.tabs.identity == source);
    if let Some(index) = index {
        *state.active_panel.borrow_mut() = index;
    }
}

/// Shows the file of the active preview in its folder. The tab the preview
/// was opened from takes it back when it lists that folder; otherwise the
/// preview tab itself becomes the listing. The file is selected either way.
pub(super) fn show_in_folder(window: &MainWindow, state: &AppState) {
    let origin_lists_folder = state.with_tabs(|book| {
        let tab = &book.tabs[book.active];
        book.tabs.len() > 1
            && book.tabs.iter().any(|other| {
                Some(other.id) == tab.preview_origin
                    && other.preview_file.is_none()
                    && ops::paths_equal(&other.current_path, &tab.current_path)
            })
    });
    if origin_lists_folder {
        dismiss_active(window, state);
        return;
    }
    let Some((folder, file)) = state.with_tabs_mut(|book| {
        let tab = book.tabs.get_mut(book.active)?;
        let file = tab.stop_previewing()?;
        Some((tab.current_path.clone(), file))
    }) else {
        return;
    };
    load_directory(window, state, &folder, false);
    select_child_from(window, state, &folder, &file);
    state.persist_workspace();
}

/// Moves the active preview off its file when it is among `paths`, about to
/// be deleted: on to the next file of its list, or the previous one at the
/// end, as an image viewer does, the deleted ones leaving the list. With no
/// file left, the view goes back to the folder, where the file is seen to go.
pub(super) fn leave_deleted(window: &MainWindow, state: &AppState, paths: &[PathBuf]) {
    let panel = *state.active_panel.borrow();
    let moved_on = {
        let mut panels = state.panels.borrow_mut();
        let Some(book) = panels.get_mut(panel).map(|panel| &mut panel.tabs) else {
            return;
        };
        let Some(file) = book.active_preview().map(Path::to_path_buf) else {
            return;
        };
        if !paths.contains(&file) {
            return;
        }
        let tab = &mut book.tabs[book.active];
        let next = tab.preview_siblings.as_deref().and_then(|siblings| {
            let at = siblings.iter().position(|sibling| *sibling == file)?;
            let after = siblings[at + 1..]
                .iter()
                .find(|sibling| !paths.contains(sibling));
            let before = siblings[..at]
                .iter()
                .rev()
                .find(|sibling| !paths.contains(sibling));
            after.or(before).cloned()
        });
        if let Some(siblings) = tab.preview_siblings.take() {
            tab.preview_siblings = Some(
                siblings
                    .iter()
                    .filter(|sibling| !paths.contains(sibling))
                    .cloned()
                    .collect(),
            );
        }
        match next {
            Some(next) => {
                point_at(tab, next);
                true
            }
            None => false,
        }
    };
    if moved_on {
        show(window, state, panel);
        update_panels_ui(window, state);
        state.persist_workspace();
    } else {
        dismiss_active(window, state);
    }
}

/// Points the previews of renamed or moved files at their new paths, and the
/// lists they step through too, a renamed folder carrying the files in it.
pub(super) fn follow_renames(window: &MainWindow, state: &AppState, steps: &[(PathBuf, PathBuf)]) {
    let mut panels = state.panels.borrow_mut();
    for tab in panels
        .iter_mut()
        .flat_map(|panel| panel.tabs.tabs.iter_mut())
    {
        let Some(file) = tab.preview_file.clone() else {
            continue;
        };
        let moved = bulk_rename::relocated(&file, steps);
        if moved != file {
            // The same document under another name keeps its page.
            let page = tab.preview_page;
            point_at(tab, moved);
            tab.preview_page = page;
        }
        if let Some(siblings) = tab.preview_siblings.as_deref()
            && siblings
                .iter()
                .any(|sibling| bulk_rename::relocated(sibling, steps) != *sibling)
        {
            let renamed = siblings
                .iter()
                .map(|sibling| bulk_rename::relocated(sibling, steps))
                .collect();
            tab.preview_siblings = Some(renamed);
        }
    }
    drop(panels);
    floating::renamed(window, &state.preview, steps);
}

/// Paths the clipboard actions copy: the previewed file in a preview, the
/// selection everywhere else.
pub(super) fn subject_paths(state: &AppState) -> Vec<PathBuf> {
    match state.with_tabs(|book| book.active_preview().map(Path::to_path_buf)) {
        Some(file) => vec![file],
        None => selected_paths(state),
    }
}

/// Makes sure view `panel` has something to show for its preview tab:
/// nothing to do when that file and page are already shown or on their way,
/// a read started otherwise.
pub(super) fn show(window: &MainWindow, state: &AppState, panel: usize) {
    let Some(job) = preview_of(state, panel) else {
        return;
    };
    let current = state
        .preview
        .shown
        .borrow()
        .get(&job.tab)
        .is_some_and(|shown| shown.file == job.file && shown.page == job.page);
    if !current {
        request(window, &state.preview, job);
    }
}

/// Reads the preview of view `panel` again, after the file may have changed.
pub(super) fn reload(window: &MainWindow, state: &AppState, panel: usize) {
    if let Some(job) = preview_of(state, panel) {
        request(window, &state.preview, job);
        update_panels_ui(window, state);
    }
}

/// Shows the next or previous page of the document previewed by view `panel`.
fn turn_page(window: &MainWindow, state: &AppState, panel: usize, delta: i32) {
    let Some(job) = preview_of(state, panel) else {
        return;
    };
    let page = page_for_delta(&state.preview, &job, delta);
    if page == job.page {
        return;
    }
    {
        let mut panels = state.panels.borrow_mut();
        let Some(book) = panels.get_mut(panel).map(|panel| &mut panel.tabs) else {
            return;
        };
        let active = book.active;
        book.tabs[active].preview_page = page;
    }
    show(window, state, panel);
    update_panels_ui(window, state);
}

fn page_for_delta(preview: &State, job: &Job, delta: i32) -> u32 {
    let pages = preview
        .shown
        .borrow()
        .get(&job.tab)
        .filter(|shown| shown.file == job.file)
        .map_or(0, |shown| shown.view.pages);
    let last = i64::from(pages.max(1) - 1);
    (i64::from(job.page) + i64::from(delta)).clamp(0, last) as u32
}

/// Asks for `job` to be read. Whatever the tab shows stays on screen, marked
/// busy, until the new content arrives: following the selection or turning a
/// page never flashes an empty pane. A first preview says it is loading.
fn request(window: &MainWindow, previews: &State, mut job: Job) {
    let serial = previews.serial.get().wrapping_add(1);
    previews.serial.set(serial);
    job.serial = serial;
    previews.requests.borrow_mut().insert(job.tab, serial);
    {
        let mut shown = previews.shown.borrow_mut();
        let entry = shown.entry(job.tab).or_insert_with(|| Shown {
            file: job.file.clone(),
            page: job.page,
            view: PreviewView::default(),
            info: SharedString::new(),
            content_of: None,
        });
        entry.view.file_id = file_id(&job.file);
        if entry.file != job.file {
            // Facts and pages of the previous file would describe the wrong one.
            entry.info = SharedString::new();
            entry.view.pages = 0;
            entry.view.pixel_width = 0;
        }
        // The page counter follows the keys at once, while the page itself
        // is on its way.
        entry.view.page = job.page as i32;
        entry.file = job.file.clone();
        entry.page = job.page;
        entry.view.title = file_title(&job.file).into();
        entry.view.busy = true;
    }
    if previews.running.borrow().contains(&job.tab) {
        previews.queued.borrow_mut().insert(job.tab, job);
    } else {
        spawn(window, previews, job);
    }
}

fn spawn(window: &MainWindow, state: &State, job: Job) {
    let tab = job.tab;
    let size = state
        .floating
        .borrow()
        .as_ref()
        .filter(|floating| floating.job.tab == tab)
        .map_or_else(
            || window.window().size(),
            |floating| floating.window.window().size(),
        );
    let max_px = render_size(size);
    let deliveries = state.deliveries.clone();
    let weak = window.as_weak();
    let spawned = std::thread::Builder::new()
        .name("favnyr-preview".into())
        .spawn(move || {
            let delivery = read(job, max_px);
            if let Ok(mut queue) = deliveries.lock() {
                queue.push(delivery);
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.invoke_preview_ready();
                }
            });
        });
    match spawned {
        Ok(_) => {
            state.running.borrow_mut().insert(tab);
        }
        Err(error) => error!(%error, "preview worker could not start"),
    }
}

fn file_title(file: &Path) -> String {
    file.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.display().to_string())
}

/// Pixels asked of a generator: the longest side of the window, in steps, so
/// a preview is sharp at any size the view can take without being rendered
/// again on every resize.
fn render_size(size: slint::PhysicalSize) -> u32 {
    let longest = size.width.max(size.height);
    [1024, 2048, 4096]
        .into_iter()
        .find(|&step| longest <= step)
        .unwrap_or(4096)
}

/// Resolves local links on the worker with bounded traversal and cloud guards.
fn resolve_preview_file(source: &Path) -> Result<PathBuf, Found> {
    let mut file = source.to_path_buf();
    let mut visited = HashSet::new();
    for _ in 0..32 {
        if !visited.insert(file.clone()) {
            return Err(Found::Unsupported);
        }
        let metadata = match std::fs::symlink_metadata(&file) {
            Ok(metadata) => metadata,
            // Keep the destination so its parent can be watched for recreation.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && file != source => {
                return Ok(file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Found::Missing);
            }
            Err(_) => return Err(Found::Failed),
        };
        if !crate::cloud_content_guard::may_read_automatically(&file) {
            return Err(Found::OnlineOnly);
        }
        if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&file).map_err(|_| Found::Failed)?;
            file = if target.is_absolute() {
                target
            } else {
                file.parent().unwrap_or(Path::new("")).join(target)
            };
            continue;
        }
        #[cfg(windows)]
        if file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
        {
            file = cached_link_target(&file).ok_or(Found::Missing)?.path;
            continue;
        }
        return Ok(file);
    }
    Err(Found::Unsupported)
}

/// Resolves links and reads content off the interface thread.
fn read(job: Job, max_px: u32) -> Delivery {
    let mut delivery = Delivery {
        job,
        resolved: None,
        found: Found::Failed,
        size: 0,
        modified: None,
        dimensions: None,
        pages: None,
        duration: None,
    };
    let file = match resolve_preview_file(&delivery.job.file) {
        Ok(file) => file,
        Err(found) => {
            delivery.found = found;
            return delivery;
        }
    };
    if file != delivery.job.file {
        delivery.resolved = Some(file.clone());
    }
    let metadata = match std::fs::metadata(&file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            delivery.found = Found::Missing;
            return delivery;
        }
        Err(error) => {
            debug!(%error, path = %file.display(), "preview: file not readable");
            return delivery;
        }
    };
    if !metadata.is_file() {
        delivery.found = Found::Unsupported;
        return delivery;
    }
    delivery.size = metadata.len();
    delivery.modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_secs() as i64);
    let extension = file
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    let kind = extension
        .as_deref()
        .and_then(rfs::ambiguous::rule_for_extension)
        .map_or_else(
            || rfs::classify_kind(extension.as_deref(), false),
            |rule| ambiguous::probe(&file, rule).kind(),
        );
    let route = route(&file, kind);
    // Reading a file kept online only downloads it: going through a folder
    // with the preview key must not pull every file of a synced drive. A
    // type with no preview at all is said so, without inviting a download.
    if route != Route::None && !crate::cloud_content_guard::may_read_automatically(&file) {
        delivery.found = Found::OnlineOnly;
        return delivery;
    }
    delivery.found = match route {
        Route::Image => {
            match kind {
                FileKind::Image => {
                    delivery.dimensions =
                        thumbnail::image_meta(&file).map(|(width, height, ..)| (width, height));
                }
                FileKind::Video => delivery.duration = thumbnail::video_duration_secs(&file),
                _ => {}
            }
            generate_thumb(&file, kind, max_px, None)
                .map_or_else(|| not_rendered(kind), Found::Image)
        }
        Route::Pdf => match render_pdf(&file, delivery.job.page, max_px) {
            Some((pixels, pages)) => {
                delivery.pages = pages;
                Found::Image(pixels)
            }
            None => not_rendered(kind),
        },
        Route::Svg if delivery.size <= MAX_SVG_BYTES => Found::Svg(file.clone()),
        Route::Svg | Route::None => Found::Unsupported,
        Route::Text => read_text(&file),
    };
    delivery
}

/// Page `page` of a PDF, counted from 0, with the document's page count
/// when it is known.
fn render_pdf(file: &Path, page: u32, max_px: u32) -> Option<(Thumbnail, Option<u32>)> {
    #[cfg(windows)]
    {
        crate::winthumb::pdf_page(file, page, max_px).map(|(pixels, count)| (pixels, Some(count)))
    }
    #[cfg(not(windows))]
    {
        let pixels = thumbnail::from_pdf_page(file, page, max_px)?;
        Some((pixels, thumbnail::pdf_page_count(file)))
    }
}

/// Why a file of `kind` was not rendered: the optional tool its type needs on
/// this system is missing, or the file itself could not be read. A picture or
/// model in a variant no decoder knows has no preview of its type.
fn not_rendered(kind: FileKind) -> Found {
    #[cfg(not(windows))]
    {
        let missing = match kind {
            FileKind::Video => !crate::actions::ffmpeg_available(),
            FileKind::Document => {
                crate::actions::resolve_program(&["pdftoppm", "pdftocairo"]).is_none()
            }
            _ => false,
        };
        if missing {
            return Found::NeedsTool(if kind == FileKind::Video {
                "ffmpeg"
            } else {
                "Poppler (poppler-utils)"
            });
        }
    }
    // The PDF engine reads any valid document, and so does ffmpeg any video:
    // a failure there is the file's. Windows previews a video only through
    // a provider for its format, which may simply not be installed.
    match kind {
        FileKind::Document => Found::Failed,
        #[cfg(not(windows))]
        FileKind::Video => Found::Failed,
        _ => Found::Unsupported,
    }
}

fn read_text(file: &Path) -> Found {
    use std::io::Read;
    let mut bytes = Vec::new();
    let read = std::fs::File::open(file)
        .and_then(|f| f.take(MAX_TEXT_BYTES as u64 + 1).read_to_end(&mut bytes));
    if let Err(error) = read {
        debug!(%error, path = %file.display(), "preview: text not readable");
        return Found::Failed;
    }
    let cut = bytes.len() > MAX_TEXT_BYTES;
    bytes.truncate(MAX_TEXT_BYTES);
    let Some(decoded) = decode_text(&bytes, cut) else {
        return Found::Unsupported;
    };
    let (text, lines, more) = excerpt(&decoded.text, MAX_TEXT_LINES);
    Found::Text {
        text,
        lines,
        truncated: cut || more,
        encoding: decoded.encoding,
    }
}

/// Applies what the workers found, on the interface thread.
fn apply_deliveries(window: &MainWindow, state: &AppState) {
    let deliveries = match state.preview.deliveries.lock() {
        Ok(mut queue) => std::mem::take(&mut *queue),
        Err(_) => return,
    };
    if deliveries.is_empty() {
        return;
    }
    let lang = state.config.borrow().language;
    let floating_id = state
        .preview
        .floating
        .borrow()
        .as_ref()
        .map(|floating| floating.job.tab);
    let mut update_panels = false;
    let mut update_floating = false;
    for delivery in deliveries {
        let tab = delivery.job.tab;
        state.preview.running.borrow_mut().remove(&tab);
        // The latest job asked meanwhile starts now; this result is then stale.
        let next = state.preview.queued.borrow_mut().remove(&tab);
        if let Some(job) = next {
            spawn(window, &state.preview, job);
        }
        if state.preview.requests.borrow().get(&tab) != Some(&delivery.job.serial) {
            continue;
        }
        state.preview.requests.borrow_mut().remove(&tab);
        if !state.preview.suspended.get()
            && let Some(watch) = state.preview.watches.borrow().get(&tab)
        {
            let mut target = watch.target.borrow_mut();
            let same = target.as_ref().is_some_and(|watch| {
                delivery.resolved.as_deref()
                    == Some(
                        watch
                            .file
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_path(),
                    )
            });
            if !same {
                if let Some(previous) = target.take() {
                    previous.stop();
                }
                if let Some(file) = delivery.resolved.as_ref() {
                    *target = Some(Box::new(Watch::start(
                        window,
                        &state.preview.changed,
                        tab,
                        file.clone(),
                    )));
                }
            }
        }
        if floating_id == Some(tab) {
            update_floating = true;
        } else {
            update_panels = true;
        }
        let mut previews = state.preview.shown.borrow_mut();
        // A file read again after a change that cannot be read for a moment,
        // held by the program writing it, keeps what it showed.
        if matches!(delivery.found, Found::Failed)
            && let Some(kept) = previews.get_mut(&tab)
            && kept.content_of.as_ref() == Some(&(delivery.job.file.clone(), delivery.job.page))
            && (kept.view.state == 1 || kept.view.state == 2)
        {
            kept.view.busy = false;
            continue;
        }
        previews.insert(tab, shown_from(&delivery, lang));
    }
    if update_floating {
        floating::publish(&state.preview);
    }
    if update_panels {
        update_panels_ui(window, state);
    }
}

/// A number standing for a file, which the interface watches to start a
/// newly shown file afresh: its top, no zoom, no selection. A path rather
/// than a name, so two files of the same name in a list of search results
/// are told apart.
fn file_id(file: &Path) -> i32 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    file.hash(&mut hasher);
    hasher.finish() as i32
}

fn shown_from(delivery: &Delivery, lang: Lang) -> Shown {
    let file = &delivery.job.file;
    let mut view = PreviewView {
        title: file_title(file).into(),
        file_id: file_id(file),
        page: delivery.job.page as i32,
        pages: delivery.pages.map_or(0, |pages| pages as i32),
        pixel_width: delivery.dimensions.map_or(0, |(width, _)| width as i32),
        ..Default::default()
    };
    let mut facts = Vec::new();
    match &delivery.found {
        Found::Image(pixels) => {
            view.state = 1;
            view.image = image_from_thumb(pixels);
        }
        Found::Svg(target) => match Image::load_from_path(target) {
            Ok(image) => {
                view.state = 1;
                view.image = image;
            }
            Err(_) => {
                view.state = 3;
                view.message = i18n::tr(lang, "preview_failed").into();
            }
        },
        Found::Text { lines: 0, .. } => {
            view.state = 3;
            view.message = i18n::tr(lang, "preview_empty").into();
        }
        Found::Text {
            text,
            lines,
            truncated,
            encoding,
        } => {
            view.state = 2;
            view.text = text.as_str().into();
            view.lines = *lines as i32;
            facts.push(i18n::preview_lines_text(lang, *lines, *truncated));
            if let Some(encoding) = encoding {
                facts.push((*encoding).to_string());
            }
        }
        Found::Unsupported => {
            view.state = 3;
            view.message = i18n::tr(lang, "preview_unsupported").into();
        }
        #[cfg(not(windows))]
        Found::NeedsTool(tool) => {
            view.state = 3;
            view.message = i18n::tr(lang, "preview_needs_tool")
                .replace("{tool}", tool)
                .into();
        }
        Found::OnlineOnly => {
            view.state = 3;
            view.message = i18n::tr(lang, "preview_online_only").into();
        }
        Found::Missing => {
            view.state = 3;
            view.message = i18n::tr(lang, "preview_missing").into();
        }
        Found::Failed => {
            view.state = 3;
            view.message = i18n::tr(lang, "preview_failed").into();
        }
    }
    let mut info = Vec::new();
    if !matches!(delivery.found, Found::Missing) {
        info.push(rfs::format_size(delivery.size, i18n::size_units(lang)));
        if let Some(modified) = delivery.modified {
            info.push(rfs::format_mtime(modified, mtime_offset()));
        }
        if let Some((width, height)) = delivery.dimensions {
            info.push(format!("{width} × {height}"));
        }
        if let Some(duration) = delivery.duration {
            // Named, so it never reads as a second time next to the date.
            info.push(
                i18n::tr(lang, "preview_duration").replace("{time}", &format_duration(duration)),
            );
        }
    }
    info.extend(facts);
    Shown {
        file: file.clone(),
        page: delivery.job.page,
        view,
        info: info.join(" · ").into(),
        content_of: Some((file.clone(), delivery.job.page)),
    }
}

/// Reads again the previews whose file changed, once the changes settled. A
/// file gone shows as missing; a preview no longer on screen is left alone.
fn reread_changed(window: &MainWindow, state: &AppState) {
    state.preview.pending_since.set(None);
    let changed = std::mem::take(
        &mut *state
            .preview
            .changed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    let panels: Vec<usize> = state
        .panels
        .borrow()
        .iter()
        .enumerate()
        .filter(|(_, panel)| {
            panel.tabs.active_preview().is_some()
                && changed.contains(&panel.tabs.tabs[panel.tabs.active].id)
        })
        .map(|(index, _)| index)
        .collect();
    for panel in panels {
        reload(window, state, panel);
    }
    let job = state
        .preview
        .floating
        .borrow()
        .as_ref()
        .filter(|floating| changed.contains(&floating.job.tab))
        .map(|floating| floating.job.clone());
    if let Some(job) = job {
        floating::request_file(window, &state.preview, job);
    }
}

/// A length of time as a clock shows it: `4:05`, or `1:02:03` past an hour.
fn format_duration(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let (hours, minutes, seconds) = (total / 3600, total / 60 % 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Content of view `panel` for the `panel-previews` model.
pub(super) fn view_of(state: &AppState, panel: &Panel) -> PreviewView {
    let Some(file) = panel.tabs.active_preview() else {
        return PreviewView::default();
    };
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let mut view = match &tab.preview_blank {
        // The followed selection has nothing to preview: said, with what it is.
        Some(what) => PreviewView {
            state: 4,
            blank_detail: what.as_str().into(),
            ..Default::default()
        },
        None => state
            .preview
            .shown
            .borrow()
            .get(&tab.id)
            .filter(|shown| shown.file == file)
            .map(|shown| shown.view.clone())
            .unwrap_or_else(|| PreviewView {
                title: file_title(file).into(),
                ..Default::default()
            }),
    };
    // Where the file stands among those it steps through, when it does.
    if tab.preview_blank.is_none()
        && let Some(siblings) = tab.preview_siblings.as_deref()
        && let Some(at) = siblings.iter().position(|sibling| sibling == file)
    {
        view.sibling = at as i32 + 1;
        view.siblings = siblings.len() as i32;
    }
    view
}

/// Footer of view `panel` when it shows a preview: facts about the file.
pub(super) fn footer_of(state: &AppState, panel: &Panel) -> Option<SharedString> {
    let file = panel.tabs.active_preview()?;
    if panel.tabs.tabs[panel.tabs.active].preview_blank.is_some() {
        return Some(SharedString::new());
    }
    let tab = panel.tabs.tabs[panel.tabs.active].id;
    Some(
        state
            .preview
            .shown
            .borrow()
            .get(&tab)
            .filter(|shown| shown.file == file)
            .map(|shown| shown.info.clone())
            .unwrap_or_default(),
    )
}

/// Releases every watch before a drive is ejected, and keeps them off until
/// `resume_watches`: a handle on one of its folders would make the system
/// refuse the removal.
pub(super) fn release_watches(state: &AppState) {
    state.preview.suspended.set(true);
    for (_, watch) in state.preview.watches.borrow_mut().drain() {
        watch.stop();
    }
}

/// Lets the previews on screen watch their files again, from the next update
/// of the views.
pub(super) fn resume_watches(state: &AppState) {
    state.preview.suspended.set(false);
}

/// Keeps the state of the previews in step with the ones on screen. Hidden
/// previews forget what they showed: an image is rendered again when its tab
/// comes back, rather than held for every preview tab ever opened. Each one
/// on screen watches its file, and only those.
pub(super) fn track(window: &MainWindow, state: &AppState, panels: &[Panel]) {
    // A preview following a selection with nothing to preview holds no file.
    let floating = state.preview.floating.borrow();
    let mut on_screen: HashMap<TabId, &Path> = panels
        .iter()
        .filter_map(|panel| {
            let file = panel.tabs.active_preview()?;
            let tab = &panel.tabs.tabs[panel.tabs.active];
            tab.preview_blank.is_none().then_some((tab.id, file))
        })
        .collect();
    if let Some(floating) = floating.as_ref() {
        on_screen.insert(floating.job.tab, &floating.job.file);
    }
    if !state.preview.suspended.get() {
        let mut watches = state.preview.watches.borrow_mut();
        watches.retain(|tab, watch| {
            if on_screen.contains_key(tab) {
                true
            } else {
                watch.stop();
                false
            }
        });
        drop(watches);
        for (tab, file) in &on_screen {
            sync_watch(window, &state.preview, *tab, file);
        }
    }
    let active: HashSet<TabId> = on_screen.into_keys().collect();
    drop(floating);
    state
        .preview
        .shown
        .borrow_mut()
        .retain(|tab, _| active.contains(tab));
    state
        .preview
        .requests
        .borrow_mut()
        .retain(|tab, _| active.contains(tab));
    // A read already running finishes and is dropped; one still waiting is
    // simply not started.
    state
        .preview
        .queued
        .borrow_mut()
        .retain(|tab, _| active.contains(tab));
    // A preview that came on screen without asking for its file, a tab moved
    // to another view, duplicated or received from another window, reads it
    // now.
    let missing: Vec<Job> = panels
        .iter()
        .filter_map(|panel| {
            let file = panel.tabs.active_preview()?;
            let tab = &panel.tabs.tabs[panel.tabs.active];
            if tab.preview_blank.is_some() {
                return None;
            }
            let known = state
                .preview
                .shown
                .borrow()
                .get(&tab.id)
                .is_some_and(|shown| shown.file == file && shown.page == tab.preview_page);
            (!known).then(|| Job {
                tab: tab.id,
                file: file.to_path_buf(),
                page: tab.preview_page,
                serial: 0,
            })
        })
        .collect();
    for job in missing {
        request(window, &state.preview, job);
    }
    // A view update may come from a change of the selection a preview
    // follows, a listing replaced by another folder for one.
    if panels.iter().any(follows_a_view) {
        schedule_follow(window, state, false);
    }
}

fn sync_watch(window: &MainWindow, state: &State, tab: TabId, file: &Path) {
    if state.suspended.get() {
        return;
    }
    let mut watches = state.watches.borrow_mut();
    if let Some(watch) = watches.get(&tab) {
        if file.parent() == Some(watch.folder.as_path()) {
            watch.follow(file);
            return;
        }
        watch.stop();
    }
    watches.insert(
        tab,
        Watch::start(window, &state.changed, tab, file.to_path_buf()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_reads_link_targets_without_replacing_the_requested_identity() {
        let folder = crate::test_support::TestFolder::new();
        let target = folder.0.join("file01.txt");
        std::fs::write(&target, "File01").unwrap();
        #[cfg(windows)]
        let link = {
            let link = folder.0.join("file02.lnk");
            crate::openwith::create_shortcut(&link, &target).unwrap();
            link
        };
        #[cfg(not(windows))]
        let link = {
            let link = folder.0.join("file02");
            std::os::unix::fs::symlink("file01.txt", &link).unwrap();
            link
        };
        let job = Job {
            tab: TabId::new(),
            file: link.clone(),
            page: 0,
            serial: 1,
        };
        let delivery = read(job.clone(), 1024);
        assert_eq!(delivery.job.file, link);
        assert_eq!(delivery.resolved.as_ref(), Some(&target));
        assert!(matches!(delivery.found, Found::Text { ref text, .. } if text == "File01"));
        std::fs::remove_file(&target).unwrap();
        assert!(matches!(read(job, 1024).found, Found::Missing));
    }

    #[test]
    fn a_file_is_routed_by_kind_and_extension() {
        let route_of = |name: &str| {
            let path = PathBuf::from(name);
            let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase());
            route(&path, rfs::classify_kind(extension.as_deref(), false))
        };
        assert_eq!(route_of("photo01.png"), Route::Image);
        assert_eq!(route_of("drawing01.svg"), Route::Svg);
        assert_eq!(route_of("manual01.pdf"), Route::Pdf);
        assert_eq!(route_of("part01.stl"), Route::Image);
        assert_eq!(route_of("clip01.mp4"), Route::Image);
        for text in [
            "notes01.txt",
            "build01.sh",
            "config01.yaml",
            "Makefile",
            "app01.rs",
        ] {
            assert_eq!(route_of(text), Route::Text, "{text}");
        }
        assert_eq!(route_of("bundle01.zip"), Route::None);
    }

    #[test]
    fn text_is_told_from_binary_and_decoded() {
        let utf8 = decode_text("key = \"é\"\n".as_bytes(), false).unwrap();
        assert_eq!(utf8.text, "key = \"é\"\n");
        assert_eq!(utf8.encoding, None);
        // A character cut by the read limit is dropped, not misread.
        let cut = decode_text(&"aé".as_bytes()[..2], true).unwrap();
        assert_eq!((cut.text.as_str(), cut.encoding), ("a", None));
        let legacy = decode_text(&[b'a', 0xE9, b'x', 0x92, 0x80], false).unwrap();
        assert_eq!(
            (legacy.text.as_str(), legacy.encoding),
            ("aéx\u{2019}\u{20AC}", Some("Windows-1252"))
        );
        let utf16 = decode_text(&[0xFF, 0xFE, b'h', 0, b'i', 0], false).unwrap();
        assert_eq!(
            (utf16.text.as_str(), utf16.encoding),
            ("hi", Some("UTF-16"))
        );
        assert!(decode_text(&[0x7F, b'E', b'L', b'F', 0, 1], false).is_none());
    }

    #[test]
    fn a_search_ignores_case_and_points_at_whole_characters() {
        let text = "alpha\nÉté été\nété";
        assert_eq!(
            find_all(text, "ÉTÉ"),
            [(6, 11), (12, 17), (18, 23)],
            "byte ranges of a two-byte accented letter"
        );
        let next = find_from(text, "été", 8, true);
        assert_eq!(
            (next.index, next.count, next.line, next.column),
            (2, 3, 1, 4)
        );
        // Past the last one going forward, or before the first going back,
        // the search goes round.
        assert_eq!(find_from(text, "été", 20, true).index, 1);
        assert_eq!(find_from(text, "été", 6, false).index, 3);
        assert_eq!(find_from(text, "absent", 0, true), PreviewMatch::default());
        assert_eq!(find_from(text, "", 0, true).count, 0);
    }

    #[test]
    fn the_next_file_is_taken_in_the_listing_order_without_going_round() {
        let siblings: Vec<PathBuf> = ["photo01.jpg", "photo02.jpg", "photo03.jpg"]
            .into_iter()
            .map(|name| PathBuf::from("folder01").join(name))
            .collect();
        let at = |name: &str| PathBuf::from("folder01").join(name);
        assert_eq!(
            neighbour(&siblings, &at("photo01.jpg"), 1),
            Some(&siblings[1])
        );
        assert_eq!(
            neighbour(&siblings, &at("photo02.jpg"), -1),
            Some(&siblings[0])
        );
        assert_eq!(neighbour(&siblings, &at("photo03.jpg"), 1), None);
        assert_eq!(neighbour(&siblings, &at("photo01.jpg"), -1), None);
        // A file no longer in the list has no neighbour.
        assert_eq!(neighbour(&siblings, &at("photo04.jpg"), 1), None);
    }

    #[test]
    fn a_followed_selection_shows_one_file_or_says_there_is_nothing() {
        let lang = Lang::default();
        let at = |name: &str| PathBuf::from("folder01").join(name);
        assert_eq!(
            followed(1, Some((at("photo01.jpg"), false)), lang),
            Followed::File(at("photo01.jpg"))
        );
        // A folder, and a type with no preview, are named.
        assert_eq!(
            followed(1, Some((at("folder02"), true)), lang),
            Followed::Nothing("folder02".into())
        );
        assert_eq!(
            followed(1, Some((at("bundle01.zip"), false)), lang),
            Followed::Nothing("bundle01.zip".into())
        );
        assert_eq!(followed(0, None, lang), Followed::Nothing(String::new()));
        assert_eq!(
            followed(3, Some((at("photo01.jpg"), false)), lang),
            Followed::Nothing(i18n::footer_selection_text(lang, 3))
        );
    }

    #[test]
    fn a_duration_reads_like_a_clock() {
        assert_eq!(format_duration(245.4), "4:05");
        assert_eq!(format_duration(3723.0), "1:02:03");
        assert_eq!(format_duration(0.2), "0:00");
    }

    #[test]
    fn an_excerpt_is_bounded_and_readable() {
        let (text, lines, more) = excerpt("a\r\n\tb\nc\n", 10);
        assert_eq!((text.as_str(), lines, more), ("a\n    b\nc", 3, false));
        let (text, lines, more) = excerpt("1\n2\n3\n", 2);
        assert_eq!((text.as_str(), lines, more), ("1\n2", 2, true));
        assert_eq!(excerpt("", 5), (String::new(), 0, false));
    }
}
