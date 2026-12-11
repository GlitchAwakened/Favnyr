//! Bridge between Rust state and the Slint UI.
//!
//! Responsibilities:
//!   - filesystem navigation (open a folder, parent,
//!     home, back/forward via history),
//!   - column sorting (click on header, cyclic asc/desc),
//!   - refresh (F5 / button),
//!   - `notify` watcher on the current folder (auto-refresh),
//!   - preference persistence (language, theme, window size).
//!
//! Fast local listings can be handled on the UI thread. The
//! initial population, network paths, and expensive work (thumbnails,
//! recursive mtime, image metadata) are offloaded to background threads.

use crate::favorites_view::fav_drag_target;
use crate::path_bar::breadcrumbs;
use crate::row_labels::{column_info, reorder_column_by_delta};

use std::cell::Cell;
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use slint::{
    ComponentHandle, FilterModel, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    SharedString, VecModel,
};
use tracing::{debug, error, info, warn};

use favnyr_core::SidebarSection;
use favnyr_core::config::{
    DEFAULT_THUMBNAIL_ZOOM, DEFAULT_VIEW_TEXT_FONT_SIZE, MAX_THUMBNAIL_ZOOM, MAX_VIEW_ITEM_SPACING,
    MAX_VIEW_TEXT_FONT_SIZE, MIN_THUMBNAIL_ZOOM, MIN_VIEW_ITEM_SPACING, MIN_VIEW_TEXT_FONT_SIZE,
    WorkspaceLoadPolicy,
};
use favnyr_core::favorites::{self, FlatFav};
use favnyr_core::folder_state::FolderStateStore;
use favnyr_core::fs as rfs;
use favnyr_core::fs::ops::{self};
use favnyr_core::fs::{
    Entry, ExtensionKey, FileKind, GroupBy, GroupMode, GroupSettings, Initial, SecondarySort,
    SectionKey, SortColumn, SortOrder,
};
use favnyr_core::layout::{Layout, LayoutNode, NodePath, Rect, SplitDir};
use favnyr_core::openers;
use favnyr_core::shortcuts::{self, Chord};
use favnyr_core::thumbnail::{self, Thumbnail};
use favnyr_core::workspace::{
    self, ItemArrangement, SidebarSectionsState, TabState, ViewState, WorkspaceState,
};
use favnyr_core::{Config, Lang, paths};

use crate::actions;
use crate::clipboard;
use crate::i18n;
use crate::item_geometry;
#[cfg(test)]
use crate::item_geometry::zoom_to_height;
use crate::item_geometry::{COMPACT_ICON_ROW_HEIGHT, effective_row_height};
use crate::openwith;
use crate::preview_images::{image_from_thumb, reserves_preview_space, thumbnail_kind_for_row};
use crate::sidebar::drive_space_ui;
use crate::transfer::TransferMeter;
use favnyr_core::columns::{self, ColumnSpec};

use crate::{
    ColumnInfo, CtxNav, FavNode, FileRow, KeyAdapter, MainWindow, MenuShortcuts, NavKeys,
    OpProgress, OpenerItem, OrphanRow, OwRecipe, PanelBox, PanelView, PreviewMatch, PreviewView,
    SectionRow, ShellCtxEntry, ShellExtRow, ShortcutCap, ShortcutGroup, ShortcutRow, SidebarPlace,
    SplitterView, TabInfo, WorkspaceEntry,
};

/// Minimum ratio for one side of a split (guards against degenerate panels).
const MIN_SPLIT_RATIO: f32 = 0.08;

mod address_complete;
mod ambiguous;
mod app_picker;
mod archive;
mod bulk_rename;
mod folder_stats;
mod preview;
mod properties;
mod recovery;
#[cfg(windows)]
mod registered_documents;
mod search;
mod shutdown;
mod sidebar_hidden;
mod sidebar_tree;
mod tabs;
mod terminals;
#[cfg(test)]
mod thumbnail_tests;
mod workspace_quicklaunch;

use crate::{TabBarState, TabDropGap, TabGroupChoice};
use favnyr_core::reorder;
use tabs::projection::vbar_width;
use tabs::{Tab, TabBook, TabDisplayDefaults, tab_from_state, tab_to_state};

use folder_stats::{Job as FolderStatsJob, request_folder_stats};
use item_geometry::{
    GridLayout, GridSpan, ItemAnchor, ItemBand, ItemBands, SectionedGrid, grid_from_ui,
    grid_image_size, grid_to_ui,
};

// ---------- Internal clipboard ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipOp {
    Copy,
    Cut,
}

/// Owns a private staging directory from an incoming drop or archive job.
/// Keeping the guard in the paste/operation state guarantees cleanup on
/// success, error, conflict cancellation, or an early return.
struct TransientDropGuard(Option<PathBuf>);

impl TransientDropGuard {
    /// Transfers an exclusively owned temporary tree into the paste lifecycle.
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
}

impl Drop for TransientDropGuard {
    fn drop(&mut self) {
        let Some(path) = self.0.take() else { return };
        crate::background_work::cleanup(path);
    }
}

/// Staging handed over by an OLE drop: the directory to clean up, and whether
/// its contents are copied out or moved out. Windows only — it is produced by
/// `winddrag` and consumed by `on_external_file_drop`, both gated the same way.
#[cfg(windows)]
struct IncomingDropStaging {
    cleanup: TransientDropGuard,
    op: ClipOp,
}

#[derive(Debug, Default)]
struct ClipboardState {
    paths: Vec<PathBuf>,
    op: Option<ClipOp>,
    /// The system clipboard received these files too. Once it stops offering
    /// them, something else was copied since, here or in another application.
    /// Where it could not take them (no backend for this session), it says
    /// nothing about them and these paths remain the only record.
    shared: bool,
}

/// Paste operation currently resolving name conflicts.
/// Items with no conflict are directly "resolved" (original name); those
/// whose name is already taken wait for a user decision via the popup.
/// Once all conflicts are settled, `resolved` is executed.
struct PasteJob {
    op: ClipOp,
    dst_dir: PathBuf,
    /// Original selection order, kept independently because conflict items are
    /// resolved later than immediately available destinations.
    source_order: Vec<PathBuf>,
    /// Sources still waiting to be arbitrated (name conflict).
    pending: std::collections::VecDeque<PathBuf>,
    /// Triples (source, final target, placement) ready to execute.
    resolved: Vec<(PathBuf, PathBuf, Placement)>,
    /// Source whose conflict is currently shown in the popup.
    current: Option<PathBuf>,
    /// Conflicts this paste met, for the "1 / 3" counter of the popup.
    conflicts: usize,
    /// Answer given once for every conflict left ("Apply to the others").
    apply_to_rest: Option<ConflictChoice>,
    /// Keeps external staging data alive until this paste is resolved and its
    /// background copy/move has completed.
    transient_cleanup: Option<TransientDropGuard>,
    /// Requested position when an internal drag targets a manual-order view.
    /// Clipboard and external OLE pastes leave it empty.
    manual_insertion: Option<ManualOrderInsertion>,
}

/// How a pasted item reaches its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Placement {
    /// The target is free (no conflict, or a new name).
    Free,
    /// The existing target goes to the trash first.
    Replace,
    /// A folder is merged into the existing folder of the same name.
    Merge,
}

/// An answer of the conflict popup, as the interface numbers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictChoice {
    /// Merge two folders, or replace a file.
    Primary,
    /// Keep both, the pasted item under another name.
    KeepBoth,
    Skip,
}

impl ConflictChoice {
    fn from_ui(choice: i32) -> Self {
        match choice {
            0 => Self::Primary,
            1 => Self::KeepBoth,
            _ => Self::Skip,
        }
    }
}

/// What faces what in a name conflict, which decides the answers offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictKind {
    /// Two files: replace, keep both or skip.
    Files,
    /// Two folders: merge, keep both or skip.
    Folders,
    /// A file and a folder: nothing merges; replacing is offered, never
    /// assumed, so it is asked each time.
    Mixed,
    /// Only another name makes sense: a copy into its own folder, a target
    /// another item of this paste or a running operation already claims, or
    /// a folder pasted into a folder of its own.
    RenameOnly,
}

impl ConflictKind {
    fn to_ui(self) -> i32 {
        match self {
            Self::Files => 0,
            Self::Folders => 1,
            Self::Mixed => 2,
            Self::RenameOnly => 3,
        }
    }

    /// The answer preselected in the popup.
    fn default_choice(self) -> ConflictChoice {
        match self {
            Self::Files | Self::Folders => ConflictChoice::Primary,
            Self::Mixed | Self::RenameOnly => ConflictChoice::KeepBoth,
        }
    }
}

impl PasteJob {
    /// `true` if this paste already sends one of its sources to `target`.
    /// Nothing exists on disk while the job is being arbitrated, so this is the
    /// only thing keeping two of its items off the same destination.
    ///
    /// The comparison follows the platform's case rules. The filesystem check
    /// beside it does so for free — `exists` answers for a name spelled
    /// differently — but that check cannot see a destination no item has
    /// written yet. Two names typed in the popup differing only in case would
    /// otherwise both be accepted, and the second copy would land on the first.
    fn claims(&self, target: &Path) -> bool {
        self.resolved
            .iter()
            .any(|(_, dst, _)| ops::paths_equal(dst, target))
    }
}

/// Context frozen at the moment of the drop, before the possible opening of the
/// Move/Copy/Link menu. Visual indices can change due to the watcher;
/// the paths, however, remain the ones the user actually targeted.
struct PendingFileDrop {
    sources: Vec<PathBuf>,
    destination: PathBuf,
}

/// Stable context for placing the successful results of an inter-view drop.
/// Neighbor names survive a refresh better than a raw visual row index; the
/// directory keeps the request valid even if the originating view navigates
/// or closes before the filesystem operation completes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ManualOrderInsertion {
    directory: PathBuf,
    before: Option<String>,
    after: Option<String>,
    fallback_gap: usize,
}

// ---------- Sort state ----------

#[derive(Debug, Clone, Copy)]
struct SortState {
    column: SortColumn,
    order: SortOrder,
    secondary: Option<SecondarySort>,
}

impl Default for SortState {
    fn default() -> Self {
        Self {
            column: SortColumn::Name,
            order: SortOrder::Asc,
            secondary: None,
        }
    }
}

// View panel ----------

/// A panel represents an independent file view: tabs, row
/// model, and selection. A global watcher tracks the active panel and rearms on
/// each navigation.
struct Panel {
    tabs: TabBook,
    tab_presentation: tabs::projection::Presentation,
    rows_model: Rc<VecModel<FileRow>>,
    /// Virtualized window over `rows_model`. The filter follows the
    /// technical field `FileRow.rendered`; operations keep using the
    /// full model and its stable indices.
    rendered_rows_model: ModelRc<FileRow>,
    /// A listing-time gate, kept outside Slint. Ordinary icon-only views never
    /// scan their rows for content work during a thumbnail refresh.
    has_ambiguous_files: Cell<bool>,
    /// Revision of order/geometry. Unlike content notifications
    /// (selection, thumbnail...), it forces hit-tests under a motionless pointer.
    rows_revision: Cell<i32>,
    /// Context change (folder/tab) requiring an exact return to the top.
    viewport_reset_gen: Cell<i32>,
    /// Last exact viewport published by Slint, in content coordinates.
    viewport_top: Cell<f32>,
    /// One-shot scroll anchor after optional previews change row heights.
    thumbnail_restore_top: Cell<Option<f32>>,
    viewport_height: Cell<f32>,
    item_grid: Cell<Option<GridLayout>>,
    /// Sections of the listing shown, in order, with their header bands.
    /// Empty for a flat listing.
    sections: RefCell<Vec<Section>>,
    /// The sections as Slint renders them; replaced in place so a publication
    /// never rewrites the `PanelView` that carries it.
    sections_model: Rc<VecModel<SectionRow>>,
    /// Rows hidden by a collapsed section, kept with their thumbnails and
    /// computed data so expanding the section restores them without reading
    /// the folder again. Never selected while here.
    stashed_rows: RefCell<Vec<FileRow>>,
    /// Half-open interval currently accepted by `rendered_rows_model`.
    rendered_first: Cell<usize>,
    rendered_end: Cell<usize>,
    /// Path actually loaded into `rows_model`. Lets us distinguish
    /// a refresh on the same folder (preserve selection) from a
    /// context change like a tab/panel switch (reset selection).
    displayed_path: PathBuf,
    /// Native sort data retained only when recursive dates participate in sorting.
    /// Background results can then reorder existing rows without filesystem I/O.
    folder_stat_entries: Vec<Entry>,
    /// Columns specific to the panel (order, visibility, and width).
    /// Independent from other panels; persisted per panel in the
    /// workspace .toml. Always normalized (`columns::sanitize`).
    columns: Vec<ColumnSpec>,
    /// Number of hidden entries in the displayed folder, recomputed on
    /// each listing. Feeds the "· K hidden" footer reminder when
    /// hidden entries aren't shown. Session only (not persisted).
    hidden_count: usize,
    /// The displayed folder is UNAVAILABLE (doesn't exist / network drive not
    /// started) → "not found" banner + automatic re-check. Session.
    unavailable: bool,
    /// Last listing failed, including access denials which use a notice.
    listing_failed: bool,
    /// Throttles explicit recovery clicks without changing rendered models.
    last_recovery: Option<Instant>,
    /// Current scroll of the tab bar along its MAIN AXIS
    /// (`content-x` in horizontal mode, `content-y` in vertical mode, ≤ 0),
    /// REPORTED by the view (`panel-tabs-scrolled`). Used for the hit-test of the
    /// insertion gap for a tab received from another instance. Session.
    tabs_viewport_x: f32,
    /// Tab bar position: 0 = horizontal at the top,
    /// 1 = vertical on the left, 2 = vertical on the right, 3 = hidden.
    tab_bar_mode: u8,
    /// Last visible position, retained while the tab bar is hidden.
    tab_bar_restore_mode: u8,
    /// USER width of the vertical bar (logical px), set via the
    /// handle. `0` = automatic (clamped 40% formula). Persisted per view.
    vbar_user_w: f32,
    /// INITIAL listing still awaited from the startup thread: the
    /// startup population is asynchronous so as not to block the display
    /// on a slow network path. Cleared by delivery or by any more
    /// recent listing (navigation, F5, watcher) so as to discard a stale result.
    pending_initial: bool,
    /// Ordinary network listing in progress. Distinct from `pending_initial` so
    /// that a stale initial result can't win a race during an
    /// A → B → A navigation.
    pending_listing: bool,
    /// Identifier of the network request awaited by this panel.
    listing_gen: u64,
    /// Child to select after an asynchronous upward navigation.
    pending_select: Option<String>,
    search: Option<search::Session>,
}

impl Panel {
    /// New panel with an explicit tab bar position (settings
    /// default, inherited on split, instance detached via tear-off).
    fn with_mode(
        initial: PathBuf,
        columns: Vec<ColumnSpec>,
        tab_bar_mode: u8,
        display: impl Into<TabDisplayDefaults>,
    ) -> Self {
        Self::from_tab(Tab::new(initial, display), columns, tab_bar_mode, 0.0)
    }

    /// Shared panel initialization for a new location and a tab moved by drag.
    /// The latter keeps its history and view options instead of rebuilding it.
    fn from_tab(tab: Tab, columns: Vec<ColumnSpec>, tab_bar_mode: u8, vbar_user_w: f32) -> Self {
        Self::from_book(
            TabBook {
                identity: Default::default(),
                selection: Default::default(),
                focused_group: None,
                active_group: None,
                groups: Default::default(),
                tabs: vec![tab],
                active: 0,
            },
            columns,
            tab_bar_mode,
            vbar_user_w,
        )
    }

    /// Restored and newly created views share all transient model state.
    fn from_book(
        mut tabs: TabBook,
        columns: Vec<ColumnSpec>,
        tab_bar_mode: u8,
        vbar_user_w: f32,
    ) -> Self {
        tabs.groups.normalize(&mut tabs.tabs);
        tabs.reset_selection();
        tabs.highlight_active_group();
        let initial = tabs.tabs[tabs.active].current_path.clone();
        let (rows_model, rendered_rows_model) = new_row_models();
        Self {
            tabs,
            tab_presentation: Default::default(),
            rows_model,
            rendered_rows_model,
            has_ambiguous_files: Cell::new(false),
            rows_revision: Cell::new(0),
            viewport_reset_gen: Cell::new(0),
            viewport_top: Cell::new(0.0),
            thumbnail_restore_top: Cell::new(None),
            viewport_height: Cell::new(DEFAULT_RENDER_VIEWPORT_HEIGHT),
            item_grid: Cell::new(None),
            sections: RefCell::new(Vec::new()),
            sections_model: Rc::new(VecModel::default()),
            stashed_rows: RefCell::new(Vec::new()),
            rendered_first: Cell::new(0),
            rendered_end: Cell::new(0),
            displayed_path: initial,
            folder_stat_entries: Vec::new(),
            columns: columns::sanitize(columns),
            hidden_count: 0,
            unavailable: false,
            listing_failed: false,
            last_recovery: None,
            tabs_viewport_x: 0.0,
            tab_bar_mode: tab_bar_mode.min(3),
            tab_bar_restore_mode: if tab_bar_mode < 3 { tab_bar_mode } else { 0 },
            vbar_user_w: vbar_user_w.max(0.0),
            pending_initial: false,
            pending_listing: false,
            listing_gen: 0,
            pending_select: None,
            search: None,
        }
    }

    fn bump_rows_revision(&self) {
        self.rows_revision
            .set(self.rows_revision.get().wrapping_add(1));
    }

    /// Negative mode toggles visibility; explicit modes choose a position.
    fn set_tab_bar_mode(&mut self, mode: i32) -> bool {
        let mode = if mode < 0 {
            if self.tab_bar_mode == 3 {
                self.tab_bar_restore_mode.min(2)
            } else {
                3
            }
        } else {
            mode.clamp(0, 3) as u8
        };
        if self.tab_bar_mode == mode {
            return false;
        }
        if self.tab_bar_mode < 3 {
            self.tab_bar_restore_mode = self.tab_bar_mode;
        }
        self.tab_bar_mode = mode;
        // The old offset belongs to a different axis or an invisible bar.
        self.tabs_viewport_x = 0.0;
        true
    }

    fn from_detached(view: &ViewState, dirs: &[PathBuf], group_name: &str) -> Option<Self> {
        if dirs.is_empty() || dirs.len() != view.tabs.len() {
            return None;
        }
        let tabs = dirs
            .iter()
            .zip(&view.tabs)
            .map(|(path, saved)| Tab::received(path.clone(), saved))
            .collect();
        let mut panel = Self::from_book(
            TabBook {
                identity: Default::default(),
                selection: Default::default(),
                focused_group: None,
                active_group: None,
                groups: view.tab_groups.clone(),
                tabs,
                active: view.active_tab.min(dirs.len() - 1),
            },
            view.columns.clone(),
            view.tab_bar_mode,
            view.vbar_width,
        );
        panel.tab_bar_restore_mode = view.tab_bar_restore_mode.min(2);
        panel.repair_group_names(group_name);
        Some(panel)
    }

    fn repair_group_names(&mut self, fallback: &str) {
        if let Err(error) = self.tabs.groups.repair_names(fallback) {
            tracing::warn!(?error, "Invalid tab group name fallback");
        }
    }

    fn reset_rows_viewport(&self) {
        self.thumbnail_restore_top.set(None);
        self.viewport_top.set(0.0);
        self.viewport_reset_gen
            .set(self.viewport_reset_gen.get().wrapping_add(1));
    }

    /// Replaces the logical model, marking BEFORE the notification the small
    /// interval to render around the current viewport.
    /// A plain replacement is a flat listing: no section, nothing stashed.
    fn replace_rows(&self, rows: Vec<FileRow>) {
        self.sections.borrow_mut().clear();
        self.stashed_rows.borrow_mut().clear();
        self.publish_rows(rows);
    }

    /// Installs an arrangement: sections and stash first, so the render
    /// window below is computed on the geometry the sections give the rows.
    fn install_arranged(&self, arranged: Arranged) {
        *self.sections.borrow_mut() = arranged.sections;
        *self.stashed_rows.borrow_mut() = arranged.stashed;
        self.publish_rows(arranged.shown);
    }

    fn publish_rows(&self, mut rows: Vec<FileRow>) {
        self.has_ambiguous_files
            .set(rows.iter().any(|row| ambiguous::rule(row).is_some()));
        let (first, end) = mark_render_window(
            &mut rows,
            self.viewport_top.get(),
            self.viewport_height.get(),
            self.sectioned_grid(),
        );
        self.rendered_first.set(first);
        self.rendered_end.set(end);
        self.rows_model.set_vec(rows);
        self.bump_rows_revision();
    }

    /// The grid as the rows are laid out in it, sections included; `None`
    /// while the list is shown.
    fn sectioned_grid(&self) -> Option<SectionedGrid> {
        let layout = self.item_grid.get()?;
        Some(SectionedGrid {
            layout,
            spans: grid_spans(&self.sections.borrow()),
        })
    }

    /// The lattice a new arrangement of the rows must follow. The tab decides,
    /// not the last lattice Slint published: after a switch to the list, that
    /// one lingers until the view reports its next viewport, and laying the
    /// sections out on it would leave the rows without their header bands.
    fn arranged_grid(&self) -> Option<GridLayout> {
        let tab = &self.tabs.tabs[self.tabs.active];
        if tab.item_arrangement == ItemArrangement::Grid {
            self.item_grid.get()
        } else {
            None
        }
    }

    /// Places the sections again after the grid changed, and pushes their new
    /// bands to Slint in place: a resize touches these few headers, not the
    /// rows.
    fn relayout_sections(&self) {
        let Some(layout) = self.item_grid.get() else {
            return;
        };
        let mut sections = self.sections.borrow_mut();
        if sections.is_empty() {
            return;
        }
        let shown: Vec<usize> = sections.iter().map(|section| section.shown).collect();
        let placed = SectionedGrid::lay_out(layout, &shown, SECTION_HEADER_HEIGHT);
        for (section, span) in sections.iter_mut().zip(&placed.spans) {
            section.top = span.header_top;
            section.grid_top = span.top;
        }
        for (index, section) in sections.iter().enumerate() {
            if let Some(mut row) = self.sections_model.row_data(index)
                && (row.top != section.top || row.grid_top != section.grid_top)
            {
                row.top = section.top;
                row.grid_top = section.grid_top;
                self.sections_model.set_row_data(index, row);
            }
        }
    }

    /// Every row of the current listing, shown or stashed, back in listing
    /// order, with the sections they fall into. Rows are cloned: the caller
    /// arranges them again and installs the result. `colored_folders` says
    /// whether that arrangement subdivides folders by colour, a fact of the
    /// tab and of the manual order rather than of the rows.
    fn listing(&self, colored_folders: bool) -> Listing {
        self.listing_with(self.rows_model.iter().collect(), colored_folders)
    }

    /// The listing again, with `shown` standing for the rows of the model:
    /// a caller that changed their visuals hands them back here.
    fn listing_with(&self, mut rows: Vec<FileRow>, colored_folders: bool) -> Listing {
        rows.extend(self.stashed_rows.borrow().iter().cloned());
        // A section is either fully shown or fully stashed, so a stable sort
        // by section restores the listing order.
        rows.sort_by_key(|row| row.section);
        Listing {
            rows,
            sections: self.sections.borrow().clone(),
            colored_folders,
        }
    }
}

fn file_row_is_rendered(row: &FileRow) -> bool {
    row.rendered
}

fn panel_to_state(panel: &Panel) -> ViewState {
    ViewState {
        tab_groups: panel.tabs.groups.clone(),
        // Split proportions live in the workspace layout tree.
        stretch: 1.0,
        active_tab: panel.tabs.active,
        tabs: panel.tabs.tabs.iter().map(tab_to_state).collect(),
        columns: panel.columns.clone(),
        tab_bar_mode: panel.tab_bar_mode,
        tab_bar_restore_mode: panel.tab_bar_restore_mode,
        vbar_width: panel.vbar_user_w,
    }
}

fn new_row_models() -> (Rc<VecModel<FileRow>>, ModelRc<FileRow>) {
    let rows = Rc::new(VecModel::<FileRow>::default());
    let rendered = FilterModel::new(rows.clone(), file_row_is_rendered as fn(&FileRow) -> bool);
    (rows, ModelRc::new(rendered))
}

/// What a worker needs to list and order one panel's folder at startup.
struct InitialListingJob {
    panel: usize,
    path: PathBuf,
    show_hidden: bool,
    sort: SortState,
    group_mode: GroupMode,
    sections: Option<GroupSettings>,
    manual_order: bool,
}

type AsyncListingResult = std::result::Result<(Vec<Entry>, usize), bool>;

/// Send delivery of a network listing. `Err(true)` = access denied; other
/// errors become an unavailable path, same as in the synchronous path.
struct AsyncListingDelivery {
    panel: usize,
    r#gen: u64,
    path: PathBuf,
    result: AsyncListingResult,
    lang: Lang,
    preserved_selected: Vec<String>,
    preserved_anchor: Option<String>,
    recover_favorites: bool,
}

/// Send events produced by the trash workers then consumed on the
/// Slint thread. `PathBuf`s remain native: no non-UTF-8 name is lost
/// during a delete/restore on Linux.
/// What a worker thread reports back once it has finished with an item, drained
/// on the UI thread where the application state is reachable. Named for the
/// operation rather than the trash: a move reports here too.
enum OpDelivery {
    BulkRenamed {
        op_id: i32,
        plan: favnyr_core::bulk_rename::Plan,
        outcome: favnyr_core::bulk_rename::Outcome,
        lang: Lang,
    },
    Trashed(PathBuf),
    /// An item the worker ACTUALLY moved, so its colour and its note can follow
    /// it. Reported per item rather than per operation: a move that fails
    /// halfway must carry only what really moved.
    Moved {
        from: PathBuf,
        to: PathBuf,
    },
    /// An item removed beyond recovery. The trash is NOT reported here — it can
    /// be restored, so its annotation is kept.
    PermanentlyDeleted(PathBuf),
    /// A path whose content was replaced by the operation. Its colour and note
    /// described what used to be there, and something else is there now, so
    /// they must not stay: a copy landing on the name would otherwise wear the
    /// annotation of the file it displaced. A move immediately writes the
    /// source's own annotation over it, which is the same rule seen from the
    /// other side.
    Replaced(PathBuf),
    RestoreFinished {
        /// Registry entry to release once the restore is applied.
        op_id: i32,
        original_path: PathBuf,
        error: Option<favnyr_core::fs::ops::TrashError>,
    },
}

/// A long operation in flight, tracked in `OpRegistry` under a unique id.
/// Keying by id (rather than a single "one is running" flag) lets the toast,
/// the cancel button and the completion handler each target one exact operation.
struct OpHandle {
    /// Cooperative cancellation flag shared with the worker thread. `None` for
    /// operations that cannot be interrupted (restoring from the trash).
    cancel: Option<Arc<AtomicBool>>,
    /// Items to select once THIS operation finishes: the final targets of a
    /// paste/move, in the order they were pasted. Full paths, since the active
    /// view may have changed folder during the copy, in which case nothing is
    /// highlighted. Empty for an operation that leaves nothing to show.
    pending_focus: Vec<PathBuf>,
    /// Paths this operation WRITES to. Held until it completes so that another
    /// operation started meanwhile cannot resolve to the same destination.
    /// Deletions write nothing and reserve nothing.
    targets: Vec<PathBuf>,
    /// Paths this operation READS or removes: the items a copy reads, a move
    /// takes away, a deletion removes or an archive packs. A rename must not
    /// pull them, or a folder holding them, from under the running worker.
    sources: Vec<PathBuf>,
    /// Source and destination names whose content-thumbnail identity may have
    /// changed when this operation finishes.
    thumbnail_invalidations: Vec<PathBuf>,
    /// Held until the worker reports completion, then dropped before refresh.
    transient_cleanup: Option<TransientDropGuard>,
    /// Optional placement requested by an internal drop into a manual-order
    /// view. Applied only to targets the worker records as created.
    manual_insertion: Option<ManualOrderInsertion>,
    /// Top-level destinations actually produced by the worker. Sharing this
    /// small vector avoids changing the progress and OLE delivery protocols.
    completed_targets: Arc<Mutex<Vec<PathBuf>>>,
}

/// Key a destination is reserved under.
///
/// Reservations are matched by hash, so the platform's case rules have to be
/// folded into the key rather than into the comparison. Without it, a name
/// typed in the conflict popup differing only in case from one a running
/// operation is about to write would read as free — `Path::exists` cannot help
/// there, since neither file is on disk yet — and both would land on the same
/// one.
fn reservation_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// The long operations currently running, each under a session-unique id.
#[derive(Default)]
struct OpRegistry {
    active: RefCell<HashMap<i32, OpHandle>>,
    /// Union of every in-flight operation's `targets`, for O(1) lookup.
    /// A destination is claimed as soon as its operation starts, well before the
    /// file physically exists — that is precisely the window in which a second
    /// operation would otherwise pick the very same name.
    reserved: RefCell<HashSet<PathBuf>>,
    /// Last id handed out; ids start at 1, so 0 always means "no operation".
    serial: Cell<i32>,
}

impl OpRegistry {
    /// `true` while at least one operation is in flight.
    fn in_flight(&self) -> bool {
        !self.active.borrow().is_empty()
    }

    /// Registers an operation and returns the id identifying it until it
    /// completes. Ids are never reused within a session, so a late completion
    /// can't release an operation started afterwards.
    fn register(&self, handle: OpHandle) -> i32 {
        let id = self.serial.get().wrapping_add(1).max(1);
        self.serial.set(id);
        self.reserved
            .borrow_mut()
            .extend(handle.targets.iter().map(|target| reservation_key(target)));
        self.active.borrow_mut().insert(id, handle);
        id
    }

    /// Removes a finished operation, releases the destinations it held and
    /// hands back its handle, whose `pending_focus` the caller consumes. `None`
    /// for an unknown id (already released — a completion delivered twice).
    fn finish(&self, id: i32) -> Option<OpHandle> {
        let handle = self.active.borrow_mut().remove(&id)?;
        let mut reserved = self.reserved.borrow_mut();
        for target in &handle.targets {
            reserved.remove(&reservation_key(target));
        }
        Some(handle)
    }

    /// `true` if a running operation has already claimed this destination.
    /// Used alongside `Path::exists` wherever a free name is picked, so the
    /// answer covers files that are about to exist.
    fn is_reserved(&self, path: &Path) -> bool {
        self.reserved.borrow().contains(&reservation_key(path))
    }

    /// `true` if a running operation reads, removes or writes one of these
    /// paths, a folder holding one of them, or an item inside one of them.
    /// A rename asks this before it moves anything, so it only waits for the
    /// operations that actually work where it would. Both sides are looked
    /// up through their ancestors in a set, which keeps the cost linear in
    /// the number of paths rather than in their product.
    fn touches(&self, paths: &[PathBuf]) -> bool {
        let active = self.active.borrow();
        let busy: HashSet<PathBuf> = active
            .values()
            .flat_map(|handle| handle.sources.iter().chain(&handle.targets))
            .map(|path| reservation_key(path))
            .collect();
        if busy.is_empty() {
            return false;
        }
        let wanted: HashSet<PathBuf> = paths.iter().map(|path| reservation_key(path)).collect();
        let within = |set: &HashSet<PathBuf>, path: &Path| {
            path.ancestors().any(|ancestor| set.contains(ancestor))
        };
        wanted.iter().any(|path| within(&busy, path))
            || busy.iter().any(|path| within(&wanted, path))
    }

    /// Raises the cancellation flag of one operation, if it is still running
    /// and interruptible. Unknown or uninterruptible ids are a no-op.
    fn cancel(&self, id: i32) {
        if let Some(handle) = self.active.borrow().get(&id)
            && let Some(flag) = handle.cancel.as_ref()
        {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn cancel_all(&self) {
        for handle in self.active.borrow().values() {
            if let Some(flag) = &handle.cancel {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Width (px) of a column by its id, or the default width.
fn col_width(cols: &[ColumnSpec], id: &str) -> f32 {
    cols.iter()
        .find(|c| c.id == id)
        .map(|c| c.width)
        .unwrap_or_else(|| columns::default_width(id))
}

/// Applies a width to column `id` (if present).
fn set_col_width(cols: &mut [ColumnSpec], id: &str, w: f32) {
    if let Some(c) = cols.iter_mut().find(|c| c.id == id) {
        c.width = w;
    }
}

/// Pushes the DEFAULT columns (config) to the Settings panel.
fn push_settings_columns(window: &MainWindow, lang: Lang, cols: &[ColumnSpec]) {
    let infos: Vec<ColumnInfo> = columns::sanitize(cols.to_vec())
        .iter()
        .map(|c| column_info_explicit(lang, c, 0.0))
        .collect();
    window.set_settings_columns(ModelRc::new(VecModel::from(infos)));
}

/// [`column_info`] with the wording used wherever a column is CHOSEN from a
/// list — the Settings checkboxes and the header's context menu. Both name the
/// columns reserved for images outright ("Resolution (image)"), because a list
/// of column names read out of context gives no clue what "Depth" measures.
///
/// The header itself keeps the short form from [`column_info`]: it sits in a
/// resizable width the user may have narrowed, and there the surrounding
/// values say what the column holds.
fn column_info_explicit(lang: Lang, c: &ColumnSpec, offset: f32) -> ColumnInfo {
    let mut info = column_info(lang, c, offset);
    // The i18n keys keep their `settings_` prefix: the wording is the same in
    // both lists, and renaming them across five catalogues would buy nothing.
    match c.id.as_str() {
        "resolution" => info.label = i18n::tr(lang, "settings_col_resolution").into(),
        "depth" => info.label = i18n::tr(lang, "settings_col_depth").into(),
        _ => {}
    }
    info
}

// ---------- Shared application state ----------
//
// Since Slint is single-threaded, `AppState` uses `Rc<RefCell<…>>` and doesn't need
// to be `Send`/`Sync`. The `notify` watcher stays on its internal thread without
// accessing the state; it only schedules a callback on the Slint event loop.

/// Memoized image metadata: `(unix mtime, resolution, depth)`. The mtime
/// is the file VERSION for which resolution/depth were read.
type ImgMeta = (i64, String, String);

/// Shared state of the window.
///
/// EVERY field must sit behind an `Rc`. `install` takes this by value and each
/// callback keeps a `clone()` of it, so a field that is not shared is
/// DEEP-COPIED: the handler that writes it and the handler that reads it then
/// hold two different values, and the second sees nothing. It compiles, it runs,
/// and the feature silently does nothing.
#[derive(Clone)]
pub struct AppState {
    pub config: Rc<RefCell<Config>>,
    panels: Rc<RefCell<Vec<Panel>>>,
    active_panel: Rc<RefCell<usize>>,
    /// Layout tree — source of truth for the arrangement. Leaves
    /// reference an index into `panels`. Always valid for
    /// `panels.len()`.
    layout: Rc<RefCell<LayoutNode>>,
    /// Watcher for the displayed folder. `Arc<Mutex>` allows its creation and
    /// installation on a background thread, since `watch` can suffer SMB latency.
    watcher: Arc<std::sync::Mutex<Option<RecommendedWatcher>>>,
    /// Watcher generation: incremented on each (re)installation or release
    /// → a STALE background install (more recent navigation, ejection) discards its
    /// watcher instead of installing it.
    watcher_gen: Arc<std::sync::atomic::AtomicU64>,
    /// Results of network listings produced off the UI thread then drained via a
    /// Slint callback. The queue is shared since `AppState` itself is `Rc`.
    async_listings: Arc<std::sync::Mutex<VecDeque<AsyncListingDelivery>>>,
    listing_serial: Arc<AtomicU64>,
    clipboard: Rc<RefCell<ClipboardState>>,
    /// Paths received from an OLE drop coming from another Windows instance/app.
    /// Kept until the Move/Copy/Link choice from the drop menu.
    external_drop_paths: Rc<RefCell<Vec<PathBuf>>>,
    pending_file_drop: Rc<RefCell<Option<PendingFileDrop>>>,
    /// Directory captured when a single-folder file drag begins. Opening it
    /// never depends on a selection or row index that may have changed later.
    folder_drag_path: Rc<RefCell<Option<PathBuf>>>,
    /// Paste in progress (resolving name conflicts). `None` at rest.
    paste_job: Rc<RefCell<Option<PasteJob>>>,
    archive: Rc<archive::State>,
    /// Requests and results of the previews shown by preview tabs.
    preview: Rc<preview::State>,
    shutdown: Rc<shutdown::State>,
    tab_ipc: Rc<tabs::ipc::State>,
    /// Tab drag in progress. Shared so a drop query can tell what is being
    /// dragged: a group offers no destination inside its own span.
    tab_drag: Rc<tabs::drag::Session>,
    recovery: Rc<recovery::State>,
    /// Exact source of the rename popup. A path, not the visual row
    /// index: a watcher/re-sort can rebuild the model while the
    /// dialog is open without ever causing a different entry to be renamed.
    rename_source: Rc<RefCell<Option<PathBuf>>>,
    bulk_rename: Rc<bulk_rename::State>,
    /// Selection frozen at the moment the permanent-delete warning
    /// is opened. A watcher may re-list underneath the popup: the confirmation must
    /// always apply to the announced paths, never to a new row.
    delete_pending: Rc<RefCell<Vec<PathBuf>>>,
    /// Last item actually sent to a recoverable trash.
    /// History deliberately limited to one entry, session-only.
    last_trashed: Rc<RefCell<Option<PathBuf>>>,
    /// Deliveries from the trash workers to the UI thread.
    op_deliveries: Arc<std::sync::Mutex<VecDeque<OpDelivery>>>,
    /// Long operations currently in flight. Empty at rest.
    ops: Rc<OpRegistry>,
    /// Items the next re-listing should select, and the first of them scroll to:
    /// the result of the last operation to finish. Staged here rather than
    /// applied on the spot, since the rows only exist once the views have been
    /// re-read.
    focus_after_refresh: Rc<RefCell<Vec<PathBuf>>>,
    /// One row per operation toast on screen. Tracks `ops` loosely: a row only
    /// appears past the deferred-appearance threshold, and outlives its
    /// operation until the toast is dismissed.
    ops_model: Rc<VecModel<OpProgress>>,
    // Previews / thumbnails -----
    /// Decode scheduler. It deduplicates paths, drops
    /// requests that became unnecessary, and re-prioritizes the queue based on the
    /// visible row ranges published by each panel while scrolling.
    thumb_scheduler: Arc<ThumbScheduler>,
    /// In-memory LRU cache (path → image). Session only, nothing on disk.
    thumb_cache: Rc<RefCell<ThumbLru>>,
    /// Coalesces optional-provider geometry updates without a permanent timer.
    thumb_layout_pending: Rc<Cell<bool>>,
    /// Per-path annotations: the colour assigned to a folder, and the note
    /// attached to an item. Global and written the moment it changes, like the
    /// favorites tree — the data belongs to a path, not to a window layout, so
    /// it deliberately stays out of the workspace "modified" signature.
    ///
    /// Never reached directly: go through `annotations_now` to read and
    /// `annotations_for_update` to write, so the file is re-read first when
    /// another instance has touched it.
    annotations: Rc<RefCell<favnyr_core::annotations::AnnotationStore>>,
    /// Set by both local edits and shared-store reloads. Reading the store
    /// during navigation must not consume a pending cosmetic refresh.
    annotations_dirty: Rc<Cell<bool>>,
    /// Directory-owned presentation state. Manual orders are global so a
    /// folder keeps the same arrangement across navigation, workspaces and
    /// windows.
    folder_state: Rc<RefCell<FolderStateStore>>,
    /// The way back from the last "even out the views": where it was applied,
    /// the ratios it replaced, and the ones it wrote.
    ///
    /// Session only, never written to disk: a set of proportions is worth
    /// something for a few seconds, unlike a closed tab. Keeping the ratios it
    /// WROTE is what tells a second double-click apart from one that follows a
    /// hand resize — no need to hook every other thing that moves the layout.
    equalize_undo: Rc<RefCell<Option<EqualizeUndo>>>,
    /// Annotations whose item is gone, as they stood when the settings panel
    /// was opened, and the keys currently ticked for removal.
    ///
    /// The snapshot is taken once — listing them is a filesystem walk — and the
    /// tick set lives HERE rather than in the view: that is what lets "Select
    /// all" cover every orphan instead of only the rows on screen, and what
    /// keeps the view holding nothing but a mirror of it.
    orphans: Rc<RefCell<Vec<favnyr_core::annotations::Orphan>>>,
    orphan_selection: Rc<RefCell<std::collections::BTreeSet<String>>>,
    /// Files waiting on the "open all these?" answer. Replaced at every
    /// request, so a selection the user turned down can never be opened later
    /// by a stale confirmation.
    pending_open: Rc<RefCell<Vec<PathBuf>>>,
    /// What the file looked like when it was last read or written — modified
    /// time and length. Two Favnyr instances share one file, and a hand edit
    /// changes it too; comparing this is how a stale copy is noticed.
    annotations_stamp: Rc<RefCell<Option<(std::time::SystemTime, u64)>>>,
    /// Fingerprint of the directory-owned presentation store.
    folder_state_stamp: Rc<RefCell<Option<(std::time::SystemTime, u64)>>>,
    /// Same role for the favorites tree, which is shared the same way.
    favorites_stamp: Rc<RefCell<Option<(std::time::SystemTime, u64)>>>,
    /// Volumes seen but not mounted, with the block-topology signature they
    /// were read at. Listing them costs a subprocess, so it is paid only when
    /// that signature moves — plugging or removing a disk — and never on the
    /// twelve-second beat that merely refreshes capacities.
    volumes_cache: Rc<RefCell<(u64, Vec<favnyr_core::places::Place>)>>,
    /// Paths reported by the filesystem watcher whose cached content texture
    /// must be invalidated on the UI thread before the debounced re-list.
    thumb_invalidations: Arc<Mutex<HashSet<PathBuf>>>,
    // Recursive folder stats: modification date + size -----
    /// Queue of recursive folder-stats computations — mtime + size in ONE shared
    /// walk — consumed by the background worker.
    rmtime_tx: mpsc::Sender<FolderStatsJob>,
    rmtime_rx: Rc<RefCell<Option<mpsc::Receiver<FolderStatsJob>>>>,
    /// Generation: invalidates stale jobs (folder left / a depth changed).
    rmtime_gen: Arc<AtomicU64>,
    /// In-memory cache (folder path → recursive Unix mtime). Session only.
    rmtime_cache: Rc<RefCell<HashMap<String, i64>>>,
    /// In-memory cache (folder path → recursive total size in bytes). Session
    /// only. Separate from the mtime cache: the two options toggle independently.
    size_cache: Rc<RefCell<HashMap<String, u64>>>,
    // Image metadata: resolution / depth -----
    /// Queue of image header reads (background worker).
    imgmeta_tx: mpsc::Sender<ImgMetaJob>,
    imgmeta_rx: Rc<RefCell<Option<mpsc::Receiver<ImgMetaJob>>>>,
    /// Generation: invalidates stale jobs (folder left).
    imgmeta_gen: Arc<AtomicU64>,
    /// Cache (file path → (unix mtime, resolution, depth)). Session
    /// only. The mtime records the file VERSION for which the
    /// metadata was read: if the file is modified (image editing → new
    /// mtime), the cache is detected as stale and recomputed (resolution/depth
    /// columns update on their own, without F5).
    imgmeta_cache: Rc<RefCell<HashMap<String, ImgMeta>>>,
    /// "Type-ahead" filter of the active view (substring, case-insensitive).
    /// Cleared on navigation / active panel change. Session only.
    filter: Rc<RefCell<String>>,
    /// Bounded history of actually closed tabs, persisted in the
    /// current workspace. Order old → recent; `pop()` restores the last one.
    closed_tabs: Rc<RefCell<Vec<TabState>>>,
    /// Name of the named workspace the current state derives from, for the
    /// window title. `None` = ad hoc state → title "Favnyr". Persisted in the
    /// current state file via `capture_workspace`.
    current_workspace: Rc<RefCell<Option<String>>>,
    /// SAVED snapshot of the current named workspace. This is the single
    /// reference for "modified" detection: both the title and the Update button
    /// query `current_workspace_is_dirty`, which compares this snapshot to the live state
    /// via `workspace_signature`. No I/O is done during normal use.
    saved_workspace: Rc<RefCell<Option<WorkspaceState>>>,
    /// Collapsed state of the Shortcuts/Favorites/Drives/Network sections. Copyable and
    /// purely in-memory: it feeds into `capture_workspace` and thus into the same
    /// dirty signature as the tabs, without reading the visual state from Slint at
    /// save time.
    sidebar_sections: Rc<Cell<SidebarSectionsState>>,
    /// Effective shortcut map: defaults + config overrides.
    /// Rebuilt on every rebind/reset.
    keymap: Rc<RefCell<shortcuts::Keymap>>,
    /// Shortcut conflict pending resolution:
    /// (targeted action, other conflicting action, serialized proposed chord).
    pending_conflict: Rc<RefCell<Option<(String, String, String)>>>,
    /// Search filter for the shortcuts list (settings).
    shortcut_filter: Rc<RefCell<String>>,
    /// Favorites tree, shared storage (`favorites.toml`).
    favorites: Rc<RefCell<favorites::FavStore>>,
    /// "Open with" openers, dedicated store `openers.toml`.
    openers: Rc<RefCell<openers::OpenerStore>>,
    /// Filter for the Settings > Open with > Open with list.
    opener_filter: Rc<RefCell<String>>,
    /// Full model already built (icons included). Typing in the filter
    /// only clones/filters these items: no new icon extraction
    /// nor path check is triggered on every keystroke.
    opener_settings_cache: Rc<RefCell<Vec<OpenerItem>>>,
    /// Application picker context: ext + path + handlers
    /// enumerated by the OS, remembered between opening the picker and the choice.
    ow_pick_ctx: Rc<RefCell<Option<app_picker::Context>>>,
    /// Paths waiting to be saved by the "Save as favorite" popup.
    fav_save_pending: Rc<RefCell<Vec<PathBuf>>>,
    /// Container ids in the popup dropdown order (index 0 = root).
    fav_container_ids: Rc<RefCell<Vec<String>>>,
    /// Subfolders unfolded under the places of the side panel. Session only.
    sidebar_tree: Rc<sidebar_tree::State>,
    /// The folder read behind the address bar, for the names it offers while
    /// one is being typed. Session only.
    address_completion: Rc<crate::path_bar::Completion>,
    /// Last drives signature seen. The periodic poll of the
    /// "Drives" sidebar compares `places::drives_signature()` to this value
    /// and only rebuilds the model if it has changed (subst, USB, `net use`…).
    last_drives_sig: Rc<Cell<u64>>,
    /// Folder launches and detached windows never persist the shared workspace,
    /// so their mutations cannot overwrite the main instance's layout.
    ephemeral: Rc<Cell<bool>>,
    /// Windows SHELL context menu session: the `IContextMenu` object
    /// and its HMENU stay alive between opening the menu and invocation
    /// (the ids are only valid for this instance). UI thread only (STA).
    shell_menu: Rc<RefCell<Option<crate::shellmenu::ShellMenuSession>>>,
    /// Submenus (cascades) of the current shell menu: children ready to
    /// push into the flyout when hovering the parent (index = `ShellCtxEntry.sub`).
    shell_subs: Rc<RefCell<Vec<Vec<ShellCtxEntry>>>>,
    /// Top-level shell menu labels SEEN (lazy probe + right-clicks) —
    /// feeds the "Detected Windows entries" box in settings. Session.
    shell_known: Rc<RefCell<Vec<String>>>,
    /// Has the lazy shell menu probe already run? Only once
    /// per session: right-clicks then enrich the list.
    shell_scanned: Rc<Cell<bool>>,
    /// Latest native OS scale, kept separate from Favnyr's UI zoom.
    /// Updated after startup and native DPI changes so `apply_ui_scale` can
    /// always compute `native scale x user factor`. `0.0` means unknown.
    ui_base_scale: Rc<Cell<f32>>,
    window_placement: Rc<crate::window_placement::State>,
}

/// Maximum number of panels. Splits are "unlimited" by design;
/// this generous ceiling is just a safeguard against pathological
/// layouts (the minimum size bounds the useful depth anyway).
pub const MAX_PANELS: usize = 32;

impl AppState {
    /// Default state: one panel, one tab on `$HOME`. The tab bar
    /// takes the DEFAULT position from settings.
    pub fn new(config: Config) -> Self {
        let mode = config.default_tab_bar_mode.min(3);
        Self::new_at(config, home_dir(), mode)
    }

    /// Opens `dirs` as further tabs of the sole view, then comes back to the
    /// first one.
    ///
    /// Used by folder launches and detached views: the new instance starts on
    /// the first requested folder and adopts the rest in their original order.
    pub fn adopt_tabs(&self, dirs: &[PathBuf]) {
        if dirs.is_empty() {
            return;
        }
        let default_display = TabDisplayDefaults::from(&*self.config.borrow());
        self.with_tabs_mut(|book| {
            for dir in dirs {
                book.open(dir.clone(), default_display);
            }
            book.active = 0;
            book.reset_selection();
        });
    }

    /// Applies a validated detached view before installing UI callbacks.
    /// Native paths remain authoritative; the TOML carries only settings.
    pub fn adopt_detached_view(&self, view: &ViewState, dirs: &[PathBuf]) {
        let group_name = i18n::tr(self.config.borrow().language, "tab_group_default_name");
        if let Some(panel) = Panel::from_detached(view, dirs, &group_name) {
            self.panels.borrow_mut()[0] = panel;
        }
    }

    /// Starts a single view on `initial` for folder launches and tab tear-off.
    /// `tab_bar_mode` is the configured or inherited tab bar position
    /// (0 top / 1 left / 2 right).
    pub fn new_at(config: Config, initial: PathBuf, tab_bar_mode: u8) -> Self {
        let (rmtime_tx, rmtime_rx) = mpsc::channel();
        let (imgmeta_tx, imgmeta_rx) = mpsc::channel();
        let default_cols = config.default_columns.clone();
        let default_display = TabDisplayDefaults::from(&config);
        let keymap = shortcuts::Keymap::build(&config.shortcut_overrides);
        Self {
            config: Rc::new(RefCell::new(config)),
            panels: Rc::new(RefCell::new(vec![Panel::with_mode(
                initial,
                default_cols,
                tab_bar_mode,
                default_display,
            )])),
            active_panel: Rc::new(RefCell::new(0)),
            layout: Rc::new(RefCell::new(LayoutNode::Leaf { panel: 0 })),
            watcher: Arc::new(std::sync::Mutex::new(None)),
            watcher_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            async_listings: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            listing_serial: Arc::new(AtomicU64::new(0)),
            clipboard: Rc::new(RefCell::new(ClipboardState::default())),
            external_drop_paths: Rc::new(RefCell::new(Vec::new())),
            pending_file_drop: Rc::new(RefCell::new(None)),
            folder_drag_path: Rc::new(RefCell::new(None)),
            paste_job: Rc::new(RefCell::new(None)),
            archive: Rc::new(archive::State::default()),
            preview: Rc::new(preview::State::default()),
            shutdown: Rc::new(shutdown::State::default()),
            tab_ipc: Rc::new(tabs::ipc::State::default()),
            tab_drag: Rc::new(tabs::drag::Session::default()),
            recovery: Rc::new(recovery::State::default()),
            rename_source: Rc::new(RefCell::new(None)),
            bulk_rename: Rc::default(),
            delete_pending: Rc::new(RefCell::new(Vec::new())),
            last_trashed: Rc::new(RefCell::new(None)),
            op_deliveries: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            ops: Rc::new(OpRegistry::default()),
            focus_after_refresh: Rc::default(),
            ops_model: Rc::new(VecModel::default()),
            thumb_scheduler: Arc::new(ThumbScheduler::new()),
            thumb_cache: Rc::new(RefCell::new(ThumbLru::new(512))),
            thumb_layout_pending: Rc::new(Cell::new(false)),
            annotations: Rc::new(RefCell::new(
                favnyr_core::annotations::AnnotationStore::load(&paths::annotations_path()),
            )),
            annotations_stamp: Rc::new(RefCell::new(annotations_stamp())),
            annotations_dirty: Rc::new(Cell::new(false)),
            folder_state: Rc::new(RefCell::new(FolderStateStore::load(
                &paths::folder_state_path(),
            ))),
            folder_state_stamp: Rc::new(RefCell::new(folder_state_stamp())),
            favorites_stamp: Rc::new(RefCell::new(favorites_stamp())),
            equalize_undo: Rc::new(RefCell::new(None)),
            pending_open: Rc::new(RefCell::new(Vec::new())),
            orphans: Rc::new(RefCell::new(Vec::new())),
            orphan_selection: Rc::new(RefCell::new(std::collections::BTreeSet::new())),
            volumes_cache: Rc::new(RefCell::new((0, Vec::new()))),
            thumb_invalidations: Arc::new(Mutex::new(HashSet::new())),
            rmtime_tx,
            rmtime_rx: Rc::new(RefCell::new(Some(rmtime_rx))),
            rmtime_gen: Arc::new(AtomicU64::new(0)),
            rmtime_cache: Rc::new(RefCell::new(HashMap::new())),
            size_cache: Rc::new(RefCell::new(HashMap::new())),
            imgmeta_tx,
            imgmeta_rx: Rc::new(RefCell::new(Some(imgmeta_rx))),
            imgmeta_gen: Arc::new(AtomicU64::new(0)),
            imgmeta_cache: Rc::new(RefCell::new(HashMap::new())),
            filter: Rc::new(RefCell::new(String::new())),
            closed_tabs: Rc::new(RefCell::new(Vec::new())),
            current_workspace: Rc::new(RefCell::new(None)),
            saved_workspace: Rc::new(RefCell::new(None)),
            sidebar_sections: Rc::new(Cell::new(SidebarSectionsState::default())),
            keymap: Rc::new(RefCell::new(keymap)),
            pending_conflict: Rc::new(RefCell::new(None)),
            shortcut_filter: Rc::new(RefCell::new(String::new())),
            favorites: Rc::new(RefCell::new(favorites::FavStore::load(
                &paths::favorites_path(),
            ))),
            openers: Rc::new(RefCell::new(openers::OpenerStore::load(
                &paths::openers_path(),
            ))),
            opener_filter: Rc::new(RefCell::new(String::new())),
            opener_settings_cache: Rc::new(RefCell::new(Vec::new())),
            ow_pick_ctx: Rc::new(RefCell::new(None)),
            fav_save_pending: Rc::new(RefCell::new(Vec::new())),
            fav_container_ids: Rc::new(RefCell::new(Vec::new())),
            sidebar_tree: Rc::new(sidebar_tree::State::default()),
            address_completion: Rc::default(),
            last_drives_sig: Rc::new(Cell::new(0)),
            ephemeral: Rc::new(Cell::new(false)),
            shell_menu: Rc::new(RefCell::new(None)),
            shell_subs: Rc::new(RefCell::new(Vec::new())),
            shell_known: Rc::new(RefCell::new(Vec::new())),
            shell_scanned: Rc::new(Cell::new(false)),
            ui_base_scale: Rc::new(Cell::new(0.0)),
            window_placement: Rc::new(crate::window_placement::State::default()),
        }
    }

    /// Builds application state from a restored workspace.
    /// Unavailable paths are retained so that their tabs can recover later.
    pub fn from_workspace(config: Config, ws: WorkspaceState) -> Self {
        let current_workspace = ws.workspace_name.clone();
        let closed_tabs = ws.closed_tabs.clone();
        let sidebar_sections = ws.sidebar_sections;
        let keymap = shortcuts::Keymap::build(&config.shortcut_overrides);
        let group_name = i18n::tr(config.language, "tab_group_default_name");
        let (panels, layout, active_panel) = build_panels(ws, &group_name);
        let (rmtime_tx, rmtime_rx) = mpsc::channel();
        let (imgmeta_tx, imgmeta_rx) = mpsc::channel();
        let state = Self {
            config: Rc::new(RefCell::new(config)),
            panels: Rc::new(RefCell::new(panels)),
            active_panel: Rc::new(RefCell::new(active_panel)),
            layout: Rc::new(RefCell::new(layout)),
            watcher: Arc::new(std::sync::Mutex::new(None)),
            watcher_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            async_listings: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            listing_serial: Arc::new(AtomicU64::new(0)),
            clipboard: Rc::new(RefCell::new(ClipboardState::default())),
            external_drop_paths: Rc::new(RefCell::new(Vec::new())),
            pending_file_drop: Rc::new(RefCell::new(None)),
            folder_drag_path: Rc::new(RefCell::new(None)),
            paste_job: Rc::new(RefCell::new(None)),
            archive: Rc::new(archive::State::default()),
            preview: Rc::new(preview::State::default()),
            shutdown: Rc::new(shutdown::State::default()),
            tab_ipc: Rc::new(tabs::ipc::State::default()),
            tab_drag: Rc::new(tabs::drag::Session::default()),
            recovery: Rc::new(recovery::State::default()),
            rename_source: Rc::new(RefCell::new(None)),
            bulk_rename: Rc::default(),
            delete_pending: Rc::new(RefCell::new(Vec::new())),
            last_trashed: Rc::new(RefCell::new(None)),
            op_deliveries: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            ops: Rc::new(OpRegistry::default()),
            focus_after_refresh: Rc::default(),
            ops_model: Rc::new(VecModel::default()),
            thumb_scheduler: Arc::new(ThumbScheduler::new()),
            thumb_cache: Rc::new(RefCell::new(ThumbLru::new(512))),
            thumb_layout_pending: Rc::new(Cell::new(false)),
            annotations: Rc::new(RefCell::new(
                favnyr_core::annotations::AnnotationStore::load(&paths::annotations_path()),
            )),
            annotations_stamp: Rc::new(RefCell::new(annotations_stamp())),
            annotations_dirty: Rc::new(Cell::new(false)),
            folder_state: Rc::new(RefCell::new(FolderStateStore::load(
                &paths::folder_state_path(),
            ))),
            folder_state_stamp: Rc::new(RefCell::new(folder_state_stamp())),
            favorites_stamp: Rc::new(RefCell::new(favorites_stamp())),
            equalize_undo: Rc::new(RefCell::new(None)),
            pending_open: Rc::new(RefCell::new(Vec::new())),
            orphans: Rc::new(RefCell::new(Vec::new())),
            orphan_selection: Rc::new(RefCell::new(std::collections::BTreeSet::new())),
            volumes_cache: Rc::new(RefCell::new((0, Vec::new()))),
            thumb_invalidations: Arc::new(Mutex::new(HashSet::new())),
            rmtime_tx,
            rmtime_rx: Rc::new(RefCell::new(Some(rmtime_rx))),
            rmtime_gen: Arc::new(AtomicU64::new(0)),
            rmtime_cache: Rc::new(RefCell::new(HashMap::new())),
            size_cache: Rc::new(RefCell::new(HashMap::new())),
            imgmeta_tx,
            imgmeta_rx: Rc::new(RefCell::new(Some(imgmeta_rx))),
            imgmeta_gen: Arc::new(AtomicU64::new(0)),
            imgmeta_cache: Rc::new(RefCell::new(HashMap::new())),
            filter: Rc::new(RefCell::new(String::new())),
            closed_tabs: Rc::new(RefCell::new(closed_tabs)),
            current_workspace: Rc::new(RefCell::new(current_workspace)),
            saved_workspace: Rc::new(RefCell::new(None)),
            sidebar_sections: Rc::new(Cell::new(sidebar_sections)),
            keymap: Rc::new(RefCell::new(keymap)),
            pending_conflict: Rc::new(RefCell::new(None)),
            shortcut_filter: Rc::new(RefCell::new(String::new())),
            favorites: Rc::new(RefCell::new(favorites::FavStore::load(
                &paths::favorites_path(),
            ))),
            openers: Rc::new(RefCell::new(openers::OpenerStore::load(
                &paths::openers_path(),
            ))),
            opener_filter: Rc::new(RefCell::new(String::new())),
            opener_settings_cache: Rc::new(RefCell::new(Vec::new())),
            ow_pick_ctx: Rc::new(RefCell::new(None)),
            fav_save_pending: Rc::new(RefCell::new(Vec::new())),
            fav_container_ids: Rc::new(RefCell::new(Vec::new())),
            sidebar_tree: Rc::new(sidebar_tree::State::default()),
            address_completion: Rc::default(),
            last_drives_sig: Rc::new(Cell::new(0)),
            ephemeral: Rc::new(Cell::new(false)),
            shell_menu: Rc::new(RefCell::new(None)),
            shell_subs: Rc::new(RefCell::new(Vec::new())),
            shell_known: Rc::new(RefCell::new(Vec::new())),
            shell_scanned: Rc::new(Cell::new(false)),
            ui_base_scale: Rc::new(Cell::new(0.0)),
            window_placement: Rc::new(crate::window_placement::State::default()),
        };
        // A single read at startup: subsequent live comparisons are
        // entirely in memory.
        state.reload_saved_workspace();
        state
    }

    /// Rebuilds the shortcut map from the config overrides.
    fn rebuild_keymap(&self) {
        let km = shortcuts::Keymap::build(&self.config.borrow().shortcut_overrides);
        *self.keymap.borrow_mut() = km;
    }

    /// Replaces the current layout **in place** (panels/tabs/
    /// stretches/active) with that of a loaded workspace. Mutates the content
    /// of the `Rc<RefCell<…>>` without changing the `Rc`s themselves, so that all
    /// shared clones (captured by closures) see the change.
    /// The caller must then repopulate the rows + refresh the UI.
    pub fn replace_with_workspace(&self, ws: WorkspaceState) {
        let closed_tabs = ws.closed_tabs.clone();
        let sidebar_sections = ws.sidebar_sections;
        let group_name = i18n::tr(self.config.borrow().language, "tab_group_default_name");
        let (panels, layout, active_panel) = build_panels(ws, &group_name);
        *self.panels.borrow_mut() = panels;
        *self.layout.borrow_mut() = layout;
        *self.active_panel.borrow_mut() = active_panel;
        *self.closed_tabs.borrow_mut() = closed_tabs;
        self.sidebar_sections.set(sidebar_sections);
    }

    /// Resets the layout to the "blank" first-launch state:
    /// a single panel, a single tab on `$HOME`. Mutates the
    /// `Rc<RefCell<…>>` in place (same `Rc`s, so shared closures see the
    /// change). The caller repopulates the rows + refreshes the UI afterwards.
    pub fn reset_to_blank(&self) {
        // Reset → default columns and tab bar position from the
        // config (user settings).
        let default_cols = self.config.borrow().default_columns.clone();
        let default_mode = self.config.borrow().default_tab_bar_mode.min(3);
        let default_display = TabDisplayDefaults::from(&*self.config.borrow());
        *self.panels.borrow_mut() = vec![Panel::with_mode(
            home_dir(),
            default_cols,
            default_mode,
            default_display,
        )];
        *self.layout.borrow_mut() = LayoutNode::Leaf { panel: 0 };
        *self.active_panel.borrow_mut() = 0;
        self.closed_tabs.borrow_mut().clear();
        self.external_drop_paths.borrow_mut().clear();
        *self.pending_file_drop.borrow_mut() = None;
        *self.folder_drag_path.borrow_mut() = None;
        // Ad hoc state: no longer tied to a named workspace → title "Favnyr".
        *self.current_workspace.borrow_mut() = None;
        *self.saved_workspace.borrow_mut() = None;
        self.sidebar_sections.set(SidebarSectionsState::default());
    }

    /// Reloads the saved snapshot of the current workspace from disk.
    /// Called at startup only; subsequent saves/loads then update
    /// the snapshot directly from the live state.
    fn reload_saved_workspace(&self) {
        let name = self.current_workspace.borrow().clone();
        let saved = name.as_deref().and_then(|name| {
            let dir = paths::workspaces_dir();
            let meta = workspace::list_named_workspaces(&dir)
                .into_iter()
                .find(|m| m.name == name)?;
            workspace::load_named_workspace(&dir, &meta.id)
                .ok()
                .map(|(_, ws)| ws)
        });
        *self.saved_workspace.borrow_mut() = saved;
    }

    /// The live state was just saved successfully: it becomes the new
    /// shared reference for the title and the Update button.
    fn remember_workspace_saved(&self) {
        *self.saved_workspace.borrow_mut() = Some(self.capture_workspace().sanitized());
    }

    /// Captures the current panels/tabs state into a serializable
    /// `WorkspaceState`.
    pub fn capture_workspace(&self) -> WorkspaceState {
        let panels = self.panels.borrow();
        let panel_states = panels.iter().map(panel_to_state).collect();
        WorkspaceState {
            active_panel: *self.active_panel.borrow(),
            panels: panel_states,
            layout: Some(self.layout.borrow().clone()),
            workspace_name: self.current_workspace.borrow().clone(),
            closed_tabs: self.closed_tabs.borrow().clone(),
            sidebar_sections: self.sidebar_sections.get(),
        }
    }

    /// Marks this instance as ephemeral: all workspace persistence
    /// becomes no-ops so that a folder or detached window never replaces
    /// the shared state of the main instance.
    pub fn set_ephemeral(&self) {
        self.ephemeral.set(true);
    }

    /// Serializes and writes the current workspace to disk. Errors are
    /// logged without preventing the application from closing.
    pub fn persist_workspace(&self) {
        if self.ephemeral.get() {
            return; // ephemeral instance: never write the shared workspace
        }
        let ws = self.capture_workspace();
        if let Err(err) = ws.save(&paths::workspace_path()) {
            error!(error = %err, "saving workspace failed");
        }
    }

    pub fn snapshot_config(&self) -> Config {
        self.config.borrow().clone()
    }

    fn persist_config(&self, mutator: impl FnOnce(&mut Config)) {
        // Several instances share `config.toml`. Starting from the latest
        // on-disk version before each mutation prevents an older instance from
        // later overwriting its full snapshot and reverting, for example,
        // the global sidebar order chosen in another window.
        let path = paths::config_path();
        let mut cfg = match Config::load_or_default(&path) {
            Ok(latest) => latest,
            Err(err) => {
                error!(error = %err, "reloading config before update failed");
                self.config.borrow().clone()
            }
        };
        mutator(&mut cfg);
        let cfg = cfg.sanitized();
        *self.config.borrow_mut() = cfg.clone();
        if let Err(err) = cfg.save(&path) {
            error!(error = %err, "saving config failed");
        }
    }

    /// Current path of the active panel (clone of the active Tab).
    fn current_path(&self) -> PathBuf {
        self.with_tabs(|book| {
            let a = book.active;
            book.tabs[a].current_path.clone()
        })
    }

    /// A new browsing surface starts at home when no folder is active.
    fn new_view_path(&self) -> PathBuf {
        if self.with_tabs(|book| book.group_page().is_some()) {
            home_dir()
        } else {
            self.current_path()
        }
    }

    /// Selection anchor of the active panel (-1 if none).
    fn selection_anchor(&self) -> i32 {
        self.with_tabs(|book| {
            let a = book.active;
            book.tabs[a].selection_anchor
        })
    }

    fn set_selection_anchor(&self, anchor: i32) {
        self.with_tabs_mut(|book| {
            let a = book.active;
            book.tabs[a].selection_anchor = anchor;
            // The keyboard cursor follows the selection made by the click, so
            // that arrow keys continue from the last clicked row.
            book.tabs[a].cursor = anchor;
        });
    }

    fn active_rows_model(&self) -> Rc<VecModel<FileRow>> {
        let panels = self.panels.borrow();
        let idx = *self.active_panel.borrow();
        panels[idx].rows_model.clone()
    }

    /// Read/write access to the active panel's TabBook.
    fn with_tabs<R>(&self, f: impl FnOnce(&TabBook) -> R) -> R {
        let panels = self.panels.borrow();
        let idx = *self.active_panel.borrow();
        f(&panels[idx].tabs)
    }
    fn with_tabs_mut<R>(&self, f: impl FnOnce(&mut TabBook) -> R) -> R {
        let mut panels = self.panels.borrow_mut();
        let idx = *self.active_panel.borrow();
        f(&mut panels[idx].tabs)
    }
    /// Is the active tab's "extension filter" mode enabled?
    /// Used to route keyboard input (shared with the type-ahead filter).
    fn active_ext_filter_on(&self) -> bool {
        self.with_tabs(|b| b.tabs[b.active].ext_filter_on)
    }

    fn active_manual_order(&self) -> bool {
        let path = self.with_tabs(|book| book.tabs[book.active].current_path.clone());
        folder_state_now(self).is_manual(&path)
    }

    /// Is part of this view's listing hidden by a filter? A drag can then only
    /// permute what is on screen, which would rearrange a subset of the stored
    /// order while leaving the rest in place. Reordering is suspended instead.
    /// The by-name filter belongs to the active view; the extension one is
    /// carried by each tab.
    fn panel_filter_active(&self, panel_index: usize) -> bool {
        let by_name =
            panel_index == *self.active_panel.borrow() && !self.filter.borrow().is_empty();
        by_name
            || self
                .panels
                .borrow()
                .get(panel_index)
                .and_then(|panel| panel.tabs.tabs.get(panel.tabs.active))
                .is_some_and(|tab| tab.ext_filter_on)
    }

    fn remember_closed_tab(&self, tab: Tab) {
        let mut history = self.closed_tabs.borrow_mut();
        if history.len() >= workspace::MAX_CLOSED_TABS {
            history.remove(0);
        }
        let mut saved = tab_to_state(&tab);
        saved.tab_group_id = None;
        history.push(saved);
    }

    fn pop_closed_tab(&self) -> Option<TabState> {
        self.closed_tabs.borrow_mut().pop()
    }

    fn has_closed_tabs(&self) -> bool {
        !self.closed_tabs.borrow().is_empty()
    }
}

/// Records all tabs of an explicitly closed panel. The tab that
/// was active is pushed last: "Reopen" therefore restores it first.
fn remember_closed_panel(state: &AppState, panel: Panel) {
    let active = panel.tabs.tabs.get(panel.tabs.active).map(|tab| tab.id);
    remember_closed_tabs(state, panel.tabs.tabs, active);
}

/// Shares closure history ordering between a whole view and a group.
fn remember_closed_tabs(state: &AppState, mut closed: Vec<Tab>, active: Option<tabs::TabId>) {
    let active_tab = closed
        .iter()
        .position(|tab| Some(tab.id) == active)
        .map(|index| closed.remove(index));
    for tab in closed {
        state.remember_closed_tab(tab);
    }
    if let Some(tab) = active_tab {
        state.remember_closed_tab(tab);
    }
}

// ---------- Callback installation ----------

pub fn install(window: &MainWindow, state: AppState) {
    shutdown::install(window, &state);
    recovery::install(window, &state);
    archive::install(window, &state);
    preview::install(window, &state);
    bulk_rename::install(window, &state);
    #[cfg(windows)]
    registered_documents::install(window, &state);
    search::install(window, &state);
    address_complete::install(window, &state);
    // (The row model of the active panel no longer needs to be pushed as a
    // global `rows` — each panel carries its own model in
    // its PanelView via update_panels_ui.)

    // Initialization from config.
    {
        let metrics = window.global::<crate::TextMetrics>();
        metrics.on_byte_length(|text: SharedString| byte_offset(text.as_str().len()));
        metrics.on_rename_caret_offset(|name: SharedString, is_dir: bool| {
            filename_caret_offset(name.as_str(), is_dir)
        });
    }
    let cfg = state.snapshot_config();
    apply_language(window, cfg.language);
    window.set_restore_window_position(cfg.restore_window_position);
    window.set_restore_window_monitor(cfg.restore_window_monitor);
    {
        let placement_state = state.clone();
        let scale_state = state.clone();
        let scale_window = window.as_weak();
        crate::window_placement::install(
            window,
            state.window_placement.clone(),
            &cfg,
            !state.ephemeral.get(),
            move || placement_state.config.borrow().restore_window_position,
            move |native_scale| {
                if !native_scale.is_finite() || native_scale <= 0.0 {
                    return;
                }
                scale_state.ui_base_scale.set(native_scale);
                let st = scale_state.clone();
                let weak = scale_window.clone();
                // The native event must reach Slint before Favnyr applies its
                // multiplier, otherwise Wayland's scale update wins last.
                defer(move || {
                    let Some(window) = weak.upgrade() else {
                        return;
                    };
                    let factor = st.config.borrow().ui_scale;
                    apply_ui_scale(&window, &st, factor);
                });
            },
        );
    }
    // One toast row per running operation, owned by the state so that the
    // worker threads can address a row by its operation id.
    window.set_ops(state.ops_model.clone().into());
    window.set_closed_tabs_available(state.has_closed_tabs());
    // The "Open with…" entry (native picker) only exists on Windows.
    window.set_platform_windows(cfg!(windows));
    window.set_platform_linux(cfg!(target_os = "linux"));
    {
        let st = state.clone();
        let previews = Rc::clone(&state.preview);
        crate::theme::install(
            window,
            &cfg,
            move |preference, id| {
                st.persist_config(|c| {
                    c.theme = preference;
                    c.theme_id = id;
                })
            },
            show_notice,
            move |palette, custom| preview::paint_floating(&previews, palette, custom),
        );
        // A restored session names the workspace it was on, which may impose a
        // theme of its own. Neither of the paths that normally apply one runs
        // at startup, so it is resolved here.
        apply_workspace_theme(window, &state);
    }
    // Default tab bar position (settings).
    window.set_tabbar_default_pref(cfg.default_tab_bar_mode.min(3) as i32);
    // Display mode for newly created tabs and views (settings).
    window.set_default_view_mode_index(if cfg.default_preview_mode { 1 } else { 0 });
    window.set_default_thumbnail_zoom(cfg.default_thumbnail_zoom);
    window.set_default_item_arrangement_index(i32::from(
        cfg.default_item_arrangement == ItemArrangement::Grid,
    ));
    window.set_default_show_hidden(cfg.default_show_hidden);
    // Tooltip preferences are applied once per view, without updating row models.
    window.set_tab_tooltip_enabled(cfg.tab_path_tooltip);
    window.set_grid_name_tooltip_enabled(cfg.grid_name_tooltip);
    window.set_search_path_tooltip_enabled(cfg.search_path_tooltip);
    push_double_click_ui(window, &cfg);
    window.set_reorder_enables_manual(cfg.reorder_enables_manual_order);
    window.set_ws_panel_save_index(cfg.panel_save_policy().index());
    window.set_ws_shortcut_save_index(cfg.workspace_shortcut_save.index());
    // Hybrid Previews mode: single-icon types stay compact.
    window.set_compact_preview_rows_enabled(cfg.compact_icon_rows_in_preview);
    // Timezone for the "Modified" column (settings): 0 = local time
    // (default), 1 = UTC. The effective offset is cached for the rows.
    window.set_clock_utc_pref(if cfg.clock_utc { 1 } else { 0 });
    refresh_mtime_offset(&state);
    // Windows shell context menu (shell extensions) — checked by default.
    window.set_shell_menu_enabled(cfg.shell_ctx_menu);
    window.set_registered_types_enabled(cfg.registered_file_types);
    // Left panel: any positive state opens the unified Places +
    // Favorites panel. This normalization also accepts the serialized value 2.
    window.set_left_panel(if cfg.left_panel >= 1 { 1 } else { 0 });
    window.set_sidebar_width(cfg.sidebar_width.max(140) as f32);
    push_sidebar_sections_ui(window, &state);
    refresh_sidebar(window, &state);
    sidebar_hidden::install(window, &state);
    // The Slint chevrons immediately update the live workspace state.
    // The title then re-reads the single dirty source; the Workspaces panel
    // already resynchronizes each time it opens via `ws-refresh`.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_section_state_changed(move |section: i32, collapsed: bool| {
            let mut sections = st.sidebar_sections.get();
            let target = match SidebarSection::from_index(section as usize) {
                Some(SidebarSection::Drives) => &mut sections.drives_collapsed,
                Some(SidebarSection::Shortcuts) => &mut sections.shortcuts_collapsed,
                Some(SidebarSection::Favorites) => &mut sections.favorites_collapsed,
                Some(SidebarSection::Network) => &mut sections.network_collapsed,
                _ => return,
            };
            if *target != collapsed {
                *target = collapsed;
                st.sidebar_sections.set(sections);
                if let Some(w) = weak.upgrade() {
                    update_window_title(&w, &st);
                }
            }
        });
    }
    // The target is the FINAL index (0..3) among the four sections. The order is
    // a GLOBAL preference: a single config write on drop, no
    // workspace snapshot change or churn during the moves.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_section_reordered(move |section: i32, target_index: i32| {
            let Some(section) = usize::try_from(section)
                .ok()
                .and_then(SidebarSection::from_index)
            else {
                return;
            };
            let Ok(target_index) = usize::try_from(target_index) else {
                return;
            };
            if target_index >= SidebarSection::COUNT {
                return;
            }

            let mut order = st.snapshot_config().sidebar_section_order;
            if SidebarSection::reorder(&mut order, section, target_index) {
                st.persist_config(|cfg| cfg.sidebar_section_order = order);
                if let Some(w) = weak.upgrade() {
                    push_sidebar_sections_ui(&w, &st);
                }
            }
        });
    }
    // Initial drives signature, so the first poll doesn't trigger
    // an unnecessary rebuild.
    state.last_drives_sig.set(sidebar_drives_signature());
    // The Shell/WPD can block on a slow driver: the initial phone scan
    // only starts after the initial snapshot and off the UI thread.
    // Its revision will cause the sidebar to rebuild on the next poll if needed.
    #[cfg(windows)]
    crate::winportable::request_refresh();
    push_favorites_ui(window, &state);
    push_openers_ui(window, &state);
    push_recipes_ui(window, &state);
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_place_clicked(move |path: SharedString, kind: i32| {
            let Some(w) = weak.upgrade() else { return };
            // kind 5 = MTP portable device. This is NOT a file path: the
            // handle stays opaque and goes back to the platform backend that
            // produced it, which opens the device in the desktop's own file
            // manager.
            // kind 7 = an encrypted volume, still locked. Unlocking it is
            // deliberately not offered: it would mean holding a passphrase,
            // which Favnyr never does. Saying so beats a click that does
            // nothing.
            if kind == 7 {
                let lang = st.snapshot_config().language;
                show_notice_unavailable(&w, i18n::tr(lang, "volume_locked"));
                return;
            }
            // kind 6 = a volume the machine sees but has not mounted, with
            // the block device travelling in `path`. Mounting blocks for as
            // long as an authorisation agent keeps its prompt open, so it runs
            // off the UI thread and its outcome comes back through the event
            // loop. Favnyr never sees the password: polkit runs its own agent.
            if kind == 6 {
                let device = path.to_string();
                let lang = st.snapshot_config().language;
                let weak_window = w.as_weak();
                std::thread::spawn(move || {
                    let outcome = favnyr_core::mount::mount(&device);
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = weak_window.upgrade() else {
                            return;
                        };
                        match outcome {
                            Ok(mount_point) => {
                                // The volume just left the unmounted list for
                                // the drives: the panel is rebuilt before the
                                // view moves into it.
                                w.invoke_sidebar_refresh();
                                w.invoke_navigate_to(mount_point.display().to_string().into());
                            }
                            Err(err) => {
                                show_notice_unavailable(&w, i18n::mount_error_message(lang, &err))
                            }
                        }
                    });
                });
                return;
            }
            #[cfg(any(windows, target_os = "linux"))]
            if kind == 5 {
                if let Err(err) = open_portable_device(path.as_str()) {
                    error!(error = %err, "open portable device");
                }
                return;
            }
            // kind 3 = trash. On Windows it's virtual (empty path)
            // → open it in Explorer; elsewhere, navigate into it.
            #[cfg(windows)]
            if kind == 3 {
                if let Err(err) = actions::open_trash() {
                    error!(error = %err, "open recycle bin");
                }
                return;
            }
            let _ = kind;
            let p = PathBuf::from(path.to_string());
            if p.as_os_str().is_empty() {
                return;
            }
            // `is_dir()` on a NETWORK path = a full SMB round trip (possibly
            // even a session reconnect: seconds) ON THE UI THREAD, before the
            // listing even happens. We only pre-check LOCAL paths (instant); the network
            // case is resolved by the listing itself (failure → "unavailable" banner,
            // same safety net as Explorer).
            if favnyr_core::places::is_network_path(&p) || p.is_dir() {
                load_directory(&w, &st, &p, true);
            } else {
                warn!(path = %p.display(), "sidebar: target no longer exists, ignoring");
            }
        });
    }
    // Middle-click on a sidebar shortcut / drive → opens the target
    // in a NEW tab of the active view (same pattern as `on_action_open_new_tab`).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_place_open_new_tab(move |path: SharedString, kind: i32| {
            let Some(w) = weak.upgrade() else { return };
            // Trash (3), portable device (5) and volumes that are not mounted
            // (6, 7) have no path Favnyr can navigate: middle-click "new tab"
            // does not apply. The last two carry a block device in `path`,
            // which the guard below would reject anyway — saying so here states
            // the intent instead of relying on that.
            if kind == 3 || kind == 5 || kind == 6 || kind == 7 {
                return;
            }
            // Same resolver as a drag from the sidebar: network paths are
            // handed to the asynchronous listing without a blocking probe.
            let Some(p) = resolve_sidebar_place_dir(path.as_str()) else {
                return;
            };
            let default_display = TabDisplayDefaults::from(&*st.config.borrow());
            let opened = st.with_tabs_mut(|book| {
                let a = book.open_after_active(p, default_display);
                book.tabs[a].current_path.clone()
            });
            load_directory(&w, &st, &opened, false);
        });
    }
    // Re-scan of places (mounted/unmounted volumes) when the sidebar opens.
    {
        let weak = window.as_weak();
        let st = state.clone();
        window.on_sidebar_refresh(move || {
            if let Some(w) = weak.upgrade() {
                #[cfg(windows)]
                crate::winportable::request_refresh();
                refresh_sidebar(&w, &st);
                sidebar_tree::refresh_visible(&w, &st);
                recovery::request_favorites(&w, &st);
            }
        });
    }
    // Chevron of a place or of one of its unfolded subfolders.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_place_toggle(
            move |section: i32, root: SharedString, path: SharedString| {
                if let Some(w) = weak.upgrade() {
                    sidebar_tree::toggle(&w, &st, section, root.as_str(), path.as_str());
                }
            },
        );
    }
    // Subfolder listings coming back from their worker threads.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_tree_drain(move || {
            if let Some(w) = weak.upgrade() {
                sidebar_tree::drain(&w, &st);
            }
        });
    }
    // Cross-instance IPC initialization: called by a Slint Timer shortly
    // after startup (the window exists → HWND available), RETRIED as long as
    // the window isn't found (returns `true` = initialized, the Timer
    // stops). Marks + subclasses the window to receive tabs
    // transferred from another Favnyr instance. No-op outside Windows.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_init_ipc(move || -> bool {
            let tab_state = st.clone();
            let tab_weak = weak.clone();
            let ipc_ready = crate::winmsg::init(move |incoming| {
                let Some(w) = tab_weak.upgrade() else { return };
                match incoming {
                    crate::winmsg::Incoming::Transfer(payload) => {
                        // `on_tab_received` handles the favorites hover itself (replays
                        // the drop point then clears the preview).
                        on_tab_received(&w, &tab_state, &payload);
                    }
                    crate::winmsg::Incoming::Batch(sender, payload) => {
                        tabs::ipc::receive(&w, &tab_state, sender, &payload)
                    }
                    crate::winmsg::Incoming::BatchHover(sx, sy, count) => {
                        if !tabs::ipc::receiving(&tab_state) {
                            set_external_hover(&w, sx, sy);
                            w.set_external_tab_legacy(false);
                            w.set_tab_drag_count(count as i32);
                        }
                    }
                    // Hover from another instance: simulates a local drag at
                    // this point → the insertion preview lights up in the targeted panel.
                    crate::winmsg::Incoming::Hover(sx, sy) => {
                        if !tabs::ipc::receiving(&tab_state) {
                            set_external_hover(&w, sx, sy);
                        }
                    }
                    crate::winmsg::Incoming::HoverEnd => {
                        if !tabs::ipc::receiving(&tab_state) {
                            clear_external_hover(&w);
                        }
                    }
                    // A device was plugged in or removed. The scan runs off the
                    // UI thread and publishes a new revision, which the drives
                    // poll below turns into a sidebar rebuild.
                    crate::winmsg::Incoming::DevicesChanged => {
                        #[cfg(windows)]
                        crate::winportable::request_refresh();
                    }
                    // Coming back from sleep, Favnyr's OLE drop target has been
                    // observed to stop being consulted: the pointer carrying a
                    // drag gets the system's own refusal, and only restarting
                    // the application brought it back. Re-asserting the
                    // registration is idempotent and costs one call, so it is
                    // done here rather than diagnosed after the fact.
                    crate::winmsg::Incoming::PowerResumed => {
                        #[cfg(windows)]
                        if let Some(hwnd) = crate::winmsg::self_hwnd() {
                            crate::winddrag::rebind_drop_target(hwnd);
                        }
                    }
                }
            });
            if !ipc_ready {
                return false;
            }

            // OLE file target: replaces the winit target (which doesn't surface
            // DragOver) to get a real-time folder/executable hover
            // and reuse the Move/Copy/Link menu between Favnyr instances.
            #[cfg(windows)]
            {
                let Some(hwnd) = crate::winmsg::self_hwnd() else {
                    return false;
                };
                let file_state = st.clone();
                let file_weak = weak.clone();
                let registered = crate::winddrag::init_drop_target(hwnd, move |incoming| {
                    match incoming {
                        crate::winddrag::IncomingFileDrag::Hover {
                            screen_x,
                            screen_y,
                            action,
                        } => {
                            if let Some(w) = file_weak.upgrade() {
                                set_external_file_hover(&w, screen_x, screen_y, action);
                            }
                        }
                        crate::winddrag::IncomingFileDrag::Leave => {
                            if let Some(w) = file_weak.upgrade() {
                                clear_external_file_hover(&w);
                            }
                        }
                        crate::winddrag::IncomingFileDrag::Drop {
                            paths,
                            screen_x,
                            screen_y,
                            action,
                            staging,
                        } => {
                            let source_thread = crate::winmsg::drop_source_thread();
                            // Request activation while handling the user's OLE
                            // gesture, then restore focus after the source unwinds.
                            crate::winmsg::focus_self();
                            // Own the staging directory before deferring. If
                            // the window closes before the next UI tick, RAII
                            // still removes it instead of leaking temp data.
                            let staging = staging.map(|staging| IncomingDropStaging {
                                cleanup: TransientDropGuard::new(staging.temp_dir),
                                op: if staging.copy_from_staging {
                                    ClipOp::Copy
                                } else {
                                    ClipOp::Cut
                                },
                            });
                            // Wait for native capture to settle before exposing
                            // an interactive menu. A zero-delay UI tick can run
                            // inside the source's nested OLE message loop.
                            let drop_state = file_state.clone();
                            let drop_weak = file_weak.clone();
                            let delivery_lease = crate::background_work::acquire();
                            crate::winmsg::after_native_drop(source_thread, move |ready| {
                                let _delivery_lease = delivery_lease;
                                let Some(w) = drop_weak.upgrade() else { return };
                                if shutdown::stopping(&drop_state) {
                                    return;
                                }
                                if !ready {
                                    clear_external_file_hover(&w);
                                    notice(
                                        &w,
                                        i18n::tr(
                                            drop_state.config.borrow().language,
                                            "drop_input_not_ready",
                                        ),
                                        NoticeKind::Error,
                                    );
                                    return;
                                }
                                on_external_file_drop(
                                    &w,
                                    &drop_state,
                                    paths,
                                    screen_x,
                                    screen_y,
                                    action,
                                    staging,
                                );
                            });
                        }
                        crate::winddrag::IncomingFileDrag::ExternalDropFailed => {
                            let drop_state = file_state.clone();
                            let drop_weak = file_weak.clone();
                            defer(move || {
                                let Some(w) = drop_weak.upgrade() else { return };
                                crate::winmsg::focus_self();
                                clear_external_file_hover(&w);
                                let lang = drop_state.snapshot_config().language;
                                notice(
                                    &w,
                                    i18n::tr(lang, "virtual_drop_failed"),
                                    NoticeKind::Error,
                                );
                            });
                        }
                    }
                });
                if registered {
                    // This delay starts while the event loop is already
                    // running, unlike the declarative 250 ms startup timer.
                    // Rebinding once avoids winit reclaiming the HWND's minimal
                    // CF_HDROP target while the native window is finalized.
                    slint::Timer::single_shot(std::time::Duration::from_millis(500), move || {
                        crate::winddrag::rebind_drop_target(hwnd);
                    });
                }
                registered
            }
            #[cfg(not(windows))]
            true
        });
    }
    // Scrolling of a panel's tab bar: the view reports
    // `tabs-flick.content-x` (plain) on every change → used for the hit-test of the
    // insertion gap for a tab received from another instance.
    {
        let st = state.clone();
        window.on_panel_tabs_scrolled(move |idx: i32, vx: f32| {
            let mut panels = st.panels.borrow_mut();
            if let Some(p) = panels.get_mut(idx.max(0) as usize) {
                p.tabs_viewport_x = vx;
            }
        });
    }
    // LIGHTWEIGHT periodic poll of drives while the "Drives" sidebar is
    // open: external changes (subst, USB, `net use`, mount)
    // don't always emit a system event → we compare the signature and
    // only rebuild the model if it has moved. See the Timer on the Slint side.
    {
        let weak = window.as_weak();
        let sig = state.last_drives_sig.clone();
        let st = state.clone();
        // Free space moves without any mount changing, so the mount signature
        // alone would leave every capacity gauge frozen until the next plug or
        // unplug. It gets its own check, on a slower beat: a capacity is worth
        // re-reading every few seconds, not every one and a half, and the
        // reading costs a `statvfs` per volume.
        let space_beat = Cell::new(0u32);
        let space_sig = Cell::new(drives_space_signature(state.snapshot_config().language));
        // The files the shortcuts are read from, edited by the desktop or by
        // another file manager. A few `stat` calls, so every beat can afford it.
        let shortcuts_sig = Cell::new(favnyr_core::places::shortcuts_signature());
        window.on_poll_drives(move || {
            let Some(w) = weak.upgrade() else { return };
            // Plug and unplug now arrive as a device-change message, so the
            // Shell is no longer enumerated on every beat: walking "This PC"
            // instantiates each namespace extension registered there (cloud
            // clients, vendor drivers) inside this process, which is far too
            // much to repeat every second and a half for an event the system
            // already announces. The one case the message cannot cover is a
            // driver still initializing when it fired — the scan is then
            // retried until it resolves, and only until then.
            #[cfg(windows)]
            if crate::winportable::has_unresolved() {
                crate::winportable::request_refresh();
            }
            let lang = st.snapshot_config().language;
            let mut stale = false;
            let cur = sidebar_drives_signature();
            if cur != sig.get() {
                sig.set(cur);
                stale = true;
                recovery::request_favorites(&w, &st);
            }
            let cur_shortcuts = favnyr_core::places::shortcuts_signature();
            if cur_shortcuts != shortcuts_sig.get() {
                shortcuts_sig.set(cur_shortcuts);
                stale = true;
            }
            // One beat in eight of the 1.5 s poll, so roughly every 12 s.
            let beat = space_beat.get().wrapping_add(1);
            space_beat.set(beat);
            if beat.is_multiple_of(8) {
                let cur_space = drives_space_signature(lang);
                if cur_space != space_sig.get() {
                    space_sig.set(cur_space);
                    stale = true;
                }
            }
            if stale {
                refresh_sidebar(&w, &st);
            }
        });
    }
    // Retry unavailable tabs only after a drive change. The signature is local;
    // actual listings stay on workers and never request credentials here.
    {
        let st = state.clone();
        let weak = window.as_weak();
        let last_sig = std::cell::Cell::new(favnyr_core::places::drives_signature());
        window.on_recheck_unavailable(move || {
            let Some(w) = weak.upgrade() else { return };
            let cur = favnyr_core::places::drives_signature();
            if cur == last_sig.get() {
                return; // nothing changed on the drives side → no blocking test
            }
            last_sig.set(cur);
            recheck_unavailable_panels(&w, &st);
            recovery::request_favorites(&w, &st);
        });
    }

    // Shared colours and notes also update idle windows with a closed sidebar.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_poll_annotations(move || {
            let Some(w) = weak.upgrade() else { return };
            let folder_state_changed = sync_folder_state(&st);
            refresh_annotations_ui(&w, &st);
            if folder_state_changed {
                refresh_all_panels(&w, &st);
            }
        });
    }

    // A swatch was clicked in the shared "Colour & note" flyout. The same
    // strip serves a view selection, a tab, and a directory favorite.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_folder_color_picked(move |slot: i32| {
            let Some(w) = weak.upgrade() else { return };
            let targets = annotation_target_paths(&w, &st, true);
            {
                let mut annotations = annotations_for_update(&st);
                for path in &targets {
                    // Slot 0 clears the entry rather than storing a default,
                    // which is what makes the first swatch a reset.
                    annotations.set_color(path, u8::try_from(slot).unwrap_or(0));
                }
                // A colour is cosmetic: a failure to persist it is logged and
                // the view updates anyway.
                save_annotations(&st, &annotations);
            }
            refresh_annotations_ui(&w, &st);
        });
    }

    // Opening the note editor: the menu row knows neither the item's name nor
    // the note already stored, so the bridge fills both before showing it.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_open_comment_editor(move || {
            let Some(w) = weak.upgrade() else { return };
            // Every route addresses exactly one item. The popup is modal, so
            // the target cannot drift while its note is being edited.
            let Some(path) = annotation_target_paths(&w, &st, false).into_iter().next() else {
                return;
            };
            w.set_comment_target_name(path_notice_name(&path).into());
            w.set_comment_text(annotations_now(&st).note_of(&path).into());
            w.set_comment_popup_open(true);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_comment_confirmed(move |text: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let Some(path) = annotation_target_paths(&w, &st, false).into_iter().next() else {
                return;
            };
            {
                let mut annotations = annotations_for_update(&st);
                // A blank note clears the entry rather than storing an empty
                // string, which is what makes "Clear" then "Save" a removal.
                annotations.set_note(&path, text.as_str());
                save_annotations(&st, &annotations);
            }
            refresh_annotations_ui(&w, &st);
        });
    }

    // Eject / network disconnect -----
    // These operations can block (unmounting, power loss, network
    // I/O) → background thread, then back to the UI (toast + sidebar re-scan).
    window.on_place_copy_path(move |path: SharedString| {
        if let Err(err) = crate::actions::copy_to_clipboard(&path) {
            warn!(error = %err, "copy path failed");
        }
    });
    // The remaining actions of a Shortcuts entry. Each takes its folder as an
    // argument: there is no selection to read outside a view, and the active
    // view may well be showing something else.
    window.on_place_copy_name(move |path: SharedString| {
        let name = Path::new(path.as_str())
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            // A filesystem root has no name of its own; its path says it all.
            .unwrap_or_else(|| path.to_string());
        if let Err(err) = crate::actions::copy_to_clipboard(&name) {
            warn!(error = %err, "copy name failed");
        }
    });
    window.on_place_open_parent(move |path: SharedString| {
        let target = PathBuf::from(path.as_str());
        if let Err(err) = actions::open_parent(&target) {
            error!(error = %err, path = %target.display(), "open_parent failed");
        }
    });
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_place_properties(move |path: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            open_properties_for(&w, &st, &PathBuf::from(path.as_str()));
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_place_open_new_pane(move |path: SharedString, orientation: i32| {
            let Some(w) = weak.upgrade() else { return };
            // Same resolver as the sidebar's other navigations: a shortcut whose
            // folder disappeared since the last scan opens nothing.
            let Some(target) = resolve_sidebar_place_dir(path.as_str()) else {
                return;
            };
            let panel = *st.active_panel.borrow();
            // Same zones as the folder entry of the view's own menu.
            let zone = if orientation == 1 { 5 } else { 3 };
            open_directory_at_drop(&w, &st, target, panel as i32, -1, zone, "");
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_drive_eject(move |device: SharedString, hotplug: bool| {
            let Some(w) = weak.upgrade() else { return };
            spawn_eject(&w, &st, device.to_string(), EjectOp::SafeRemove, hotplug);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_drive_disconnect(move |device: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            // A mapped network drive is disconnected, never unplugged.
            spawn_eject(&w, &st, device.to_string(), EjectOp::Disconnect, false);
        });
    }

    // Tree favorites -----
    // Click on a row: container → collapses/expands; favorite → new tab.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_row_activate(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let id = id.to_string();
            let info = st
                .favorites
                .borrow()
                .nodes
                .iter()
                .find(|n| n.id == id)
                .map(|n| (n.is_container(), n.expanded));
            match info {
                Some((true, expanded)) => {
                    favorites_for_update(&st).set_expanded(&id, !expanded);
                    save_favorites(&st);
                    push_favorites_ui(&w, &st);
                }
                // LEFT click on a favorite (leaf) → navigates the ACTIVE tab
                // (overwrites it). MIDDLE click (on_fav_row_middle) keeps the new
                // tab.
                Some((false, _)) => fav_open_here(&w, &st, &id),
                None => {}
            }
        });
    }
    // Drop a navigable sidebar item on a tab gap or panel zone. Exact gaps
    // insert at that position; a panel center appends a tab; an edge creates a
    // split. Only directories travel this way: a favorite pointing at a file
    // never starts a drag towards a view, so the target is rechecked here as a
    // directory whichever destination it reached.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sidebar_item_dropped(
            move |source: SharedString,
                  kind: i32,
                  panel: i32,
                  gap: i32,
                  zone: i32,
                  group: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let target = if kind == -1 {
                    let stored = {
                        let favorites = favorites_now(&st);
                        favorites.path_of(source.as_str()).map(PathBuf::from)
                    };
                    stored
                        .and_then(|path| resolve_fav_dir(&w, &path, st.snapshot_config().language))
                } else {
                    dragged_place_dir(source.as_str(), kind)
                };
                let Some(target) = target else { return };

                open_directory_at_drop(&w, &st, target, panel, gap, zone, &group);
            },
        );
    }
    // Drop a place of the side panel (drive, shortcut, network folder) on the
    // favorites: it is bookmarked in the hovered container, or at the root,
    // exactly as a tab dropped there.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_place_to_favorite(
            move |path: SharedString, kind: i32, container: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let Some(target) = dragged_place_dir(path.as_str(), kind) else {
                    return;
                };
                add_paths_to_favorite(&w, &st, &[target], &container);
            },
        );
    }
    // Middle click: opens a favorite in a new tab.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_row_middle(move |id: SharedString| {
            if let Some(w) = weak.upgrade() {
                fav_open(&w, &st, &id);
            }
        });
    }
    // Open a favorite (context menu).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_open(move |id: SharedString| {
            if let Some(w) = weak.upgrade() {
                fav_open(&w, &st, &id);
            }
        });
    }
    // Container: open ALL descendant favorites (one tab each).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_open_all(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            // Directories only: this command opens tabs, and a container
            // holding files must not turn one click into a burst of launched
            // programs. Each file favorite stays launchable on its own.
            let paths = favorites_now(&st).descendant_paths(&id);
            for p in paths {
                let path = PathBuf::from(p);
                if path.is_dir() {
                    fav_open_path_new_tab(&w, &st, path);
                }
            }
        });
    }
    // Naming or renaming a container/favorite via a modal popup. Validation
    // reuses `ops::is_valid_entry_name` (empty, separators, "." and "..").
    {
        let weak = window.as_weak();
        window.on_fav_name_check(move |name: SharedString| {
            if let Some(w) = weak.upgrade() {
                w.set_fav_name_invalid(!ops::is_valid_entry_name(name.trim()));
            }
        });
    }
    // Confirms the popup: creates a (sub-)container or renames a node, with the
    // same protections as the New folder / Rename popups.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_name_confirm(move || {
            let Some(w) = weak.upgrade() else { return };
            let raw = w.get_fav_name_value();
            let name = raw.trim();
            // Final guard (the button is already disabled on an invalid name).
            if !ops::is_valid_entry_name(name) {
                return;
            }
            let target = w.get_fav_name_target().to_string();
            if w.get_fav_name_rename() {
                favorites_for_update(&st).rename(&target, name);
            } else {
                favorites_for_update(&st).add_container(&target, name);
            }
            save_favorites(&st);
            push_favorites_ui(&w, &st);
            w.set_fav_name_open(false);
        });
    }
    // Collapse all.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_collapse_all(move || {
            let Some(w) = weak.upgrade() else { return };
            favorites_for_update(&st).collapse_all();
            save_favorites(&st);
            push_favorites_ui(&w, &st);
        });
    }
    // Expand all.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_expand_all(move || {
            let Some(w) = weak.upgrade() else { return };
            favorites_for_update(&st).expand_all();
            save_favorites(&st);
            push_favorites_ui(&w, &st);
        });
    }
    // Delete a node (+ descendants).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_delete(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            favorites_for_update(&st).delete(&id);
            save_favorites(&st);
            if w.get_fav_selected_id() == id {
                w.set_fav_selected_id(SharedString::new());
            }
            push_favorites_ui(&w, &st);
        });
    }
    // Copy a favorite's path to the clipboard.
    {
        let st = state.clone();
        window.on_fav_copy_path(move |id: SharedString| {
            if let Some(p) = favorites_now(&st).path_of(&id)
                && let Err(err) = actions::copy_to_clipboard(&p)
            {
                error!(error = %err, "fav copy path failed");
            }
        });
    }
    // Save the current tab as a favorite (popup).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_save_tab(move |panel: i32, tab: i32| {
            let Some(w) = weak.upgrade() else { return };
            let path = {
                let panels = st.panels.borrow();
                panels.get(panel as usize).and_then(|p| {
                    p.tabs
                        .tabs
                        .get(tab as usize)
                        .map(|t| t.current_path.clone())
                })
            };
            if let Some(path) = path {
                open_fav_save_popup(&w, &st, vec![path]);
            }
        });
    }
    // Save ALL tabs of the view as favorites (multi popup).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_save_all_tabs(move |panel: i32| {
            let Some(w) = weak.upgrade() else { return };
            let paths: Vec<PathBuf> = {
                let panels = st.panels.borrow();
                panels
                    .get(panel as usize)
                    // A preview tab stands for its file, not for the folder
                    // its origin tab already saves.
                    .map(|p| {
                        p.tabs
                            .tabs
                            .iter()
                            .map(|t| {
                                t.preview_file
                                    .clone()
                                    .unwrap_or_else(|| t.current_path.clone())
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            open_fav_save_popup(&w, &st, paths);
        });
    }
    // Dropping the SELECTION of a view (files/folders) onto a favorites
    // folder via DRAG. The file-drag target is a favorites container
    // → the selection is saved there (no file operation). Same paths
    // as the native drag (`panel_selected_paths`).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_file_to_favorite(move |panel: i32, container: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let paths = panel_selected_paths(&st, panel.max(0) as usize);
            add_paths_to_favorite(&w, &st, &paths, &container);
        });
    }
    // Add the current selection (files) to favorites (popup).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_add_selection(move || {
            if let Some(w) = weak.upgrade() {
                open_fav_save_popup(&w, &st, selected_paths(&st));
            }
        });
    }
    // Create a container "on the fly" from the popup and select it.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_save_new_container(move |name: SharedString, parent_index: i32| {
            let Some(w) = weak.upgrade() else { return };
            // Parent container chosen in the sub-popup (index 0 = root).
            let parent = st
                .fav_container_ids
                .borrow()
                .get(parent_index.max(0) as usize)
                .cloned()
                .unwrap_or_default();
            let id = favorites_for_update(&st).add_container(&parent, &name);
            save_favorites(&st);
            push_favorites_ui(&w, &st);
            // Selects the freshly created container as the destination.
            if let Some(id) = id {
                let idx = st
                    .fav_container_ids
                    .borrow()
                    .iter()
                    .position(|c| *c == id)
                    .unwrap_or(0) as i32;
                w.set_fav_container_index(idx);
            }
        });
    }
    // Confirm the save: creates the favorite(s) in the chosen container.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_save_commit(move |alias: SharedString, index: i32| {
            let Some(w) = weak.upgrade() else { return };
            let container = st
                .fav_container_ids
                .borrow()
                .get(index.max(0) as usize)
                .cloned()
                .unwrap_or_default();
            let mut paths = std::mem::take(&mut *st.fav_save_pending.borrow_mut());
            // Recheck at commit time as the filesystem may have changed while
            // the popup was open.
            paths.retain(|path| favorite_target_exists(path));
            if paths.is_empty() {
                return;
            }
            let multi = paths.len() > 1;
            // Deduplication: we do NOT add a path already present in the
            // target container (otherwise a silent duplicate). We count the additions
            // to choose the toast (added vs already present).
            let mut added = 0usize;
            {
                let mut fav = favorites_for_update(&st);
                for p in &paths {
                    let path_str = p.display().to_string();
                    if fav.container_has_path(&container, &path_str) {
                        continue; // already in this favorites folder → ignored
                    }
                    let alias = if !multi {
                        let a = alias.to_string();
                        if a.trim().is_empty() {
                            default_alias(p)
                        } else {
                            a
                        }
                    } else {
                        default_alias(p)
                    };
                    fav.add_favorite(&container, &alias, &path_str);
                    added += 1;
                }
            }
            let lang = st.config.borrow().language;
            if added > 0 {
                save_favorites(&st);
                push_favorites_ui(&w, &st);
                notice(&w, i18n::tr(lang, "fav_toast_added"), NoticeKind::FavAdded);
            } else {
                // Nothing added = everything already existed → neutral info (bookmark accent),
                // not an error.
                notice(
                    &w,
                    i18n::tr(lang, "fav_toast_exists"),
                    NoticeKind::FavExists,
                );
            }
        });
    }
    // Reorder drag: updates the insertion indicator.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_drag_move(move |row_idx: i32, cur_y: f32, row_top: f32| {
            let Some(w) = weak.upgrade() else { return };
            let flat = favorites_now(&st).flatten();
            let count = flat.len() as i32;
            let (ti, zone) = fav_drag_target(cur_y, row_top, row_idx, count);
            w.set_fav_drag_active(true);
            w.set_fav_drag_target_index(ti);
            w.set_fav_drag_zone(zone);
            // Collapsed (non-empty) container targeted "inside" → auto-expand candidate.
            let hover = flat
                .get(ti.max(0) as usize)
                .filter(|n| n.is_container && n.has_children && !n.expanded && zone == 1)
                .map(|n| n.id.clone())
                .unwrap_or_default();
            w.set_fav_drag_hover_container(hover.into());
        });
    }
    // Reorder drag release: always clears transient state, and mutates the
    // tree only when the UI confirms that the cursor is in its visible frame.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_drag_drop(
            move |row_idx: i32, cur_y: f32, row_top: f32, commit_reorder: bool| {
                let Some(w) = weak.upgrade() else { return };
                let (src_id, count) = {
                    let fav = favorites_now(&st);
                    let flat = fav.flatten();
                    (
                        flat.get(row_idx.max(0) as usize).map(|n| n.id.clone()),
                        flat.len() as i32,
                    )
                };
                w.set_fav_drag_active(false);
                w.set_fav_drag_target_index(-1);
                w.set_fav_drag_zone(0);
                w.set_fav_drag_hover_container(SharedString::new());
                if let (Some(src_id), Some((ti, zone))) = (
                    src_id,
                    fav_drop_target(commit_reorder, cur_y, row_top, row_idx, count),
                ) && fav_perform_move(&st, &src_id, ti, zone)
                {
                    save_favorites(&st);
                    push_favorites_ui(&w, &st);
                }
            },
        );
    }
    // Auto-expand during a drag: expands a container IN PLACE (inserting the
    // subtree into the existing VecModel → row components, including the
    // dragged row and its grab handle, survive; `push_favorites_ui` would destroy them).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_fav_expand(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let id = id.to_string();
            let model = w.get_fav_nodes();
            // Graceful no-op if the model isn't a VecModel (the drag stays sane).
            let Some(vm) = model.as_any().downcast_ref::<VecModel<FavNode>>() else {
                return;
            };
            // Locates the container's row in the visible list.
            let mut ti = None;
            for i in 0..vm.row_count() {
                if vm.row_data(i).map(|r| r.id == id).unwrap_or(false) {
                    ti = Some(i);
                    break;
                }
            }
            let Some(ti) = ti else { return };
            let Some(mut crow) = vm.row_data(ti) else {
                return;
            };
            if !crow.is_container || crow.expanded {
                return;
            }
            let base_depth = crow.depth + 1;
            let children = {
                let mut fav = favorites_for_update(&st);
                fav.set_expanded(&id, true);
                fav.flatten_children(&id, base_depth)
            };
            save_favorites(&st);
            crow.expanded = true;
            vm.set_row_data(ti, crow);
            let annotations = annotations_now(&st);
            for (k, fc) in children.iter().enumerate() {
                vm.insert(ti + 1 + k, flat_to_favnode(fc, &annotations));
            }
            w.set_fav_drag_hover_container(SharedString::new());
        });
    }
    // default columns (Settings) — initial state + toggle.
    push_settings_columns(window, cfg.language, &cfg.default_columns);
    // recursive mtime depth (initial state + handler).
    window.set_rmtime_depth(cfg.recursive_mtime_depth);
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_rmtime_depth_changed(move |v: i32| {
            let Some(w) = weak.upgrade() else { return };
            let v = v.clamp(0, favnyr_core::config::MAX_FOLDER_STAT_DEPTH);
            st.persist_config(|c| c.recursive_mtime_depth = v);
            w.set_rmtime_depth(v);
            // Depth changed → the mtime values are stale. Re-list (restoring the
            // folders' OWN mtime), then `request_folder_stats` re-applies them if
            // depth > 0.
            st.rmtime_cache.borrow_mut().clear();
            refresh_all_panels(&w, &st);
        });
    }
    // recursive size depth (initial state + handler), mirroring the mtime one.
    window.set_size_depth(cfg.recursive_size_depth);
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_size_depth_changed(move |v: i32| {
            let Some(w) = weak.upgrade() else { return };
            let v = v.clamp(0, favnyr_core::config::MAX_FOLDER_STAT_DEPTH);
            st.persist_config(|c| c.recursive_size_depth = v);
            w.set_size_depth(v);
            // Depth changed → the recursive sizes are stale; re-list, then
            // `request_folder_stats` recomputes them if depth > 0.
            st.size_cache.borrow_mut().clear();
            refresh_all_panels(&w, &st);
        });
    }
    // Dedicated file-view text size. Both properties stay live so the UI can
    // enable or disable the override without rebuilding any row model.
    window.set_view_text_font_size_override(cfg.view_text_font_size_override);
    window.set_view_text_font_size(cfg.view_text_font_size);
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_text_font_size_override_changed(move |enabled: bool| {
            st.persist_config(|c| c.view_text_font_size_override = enabled);
            if let Some(w) = weak.upgrade() {
                w.set_view_text_font_size_override(enabled);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_text_font_size_changed(move |size: i32| {
            let size = size.clamp(MIN_VIEW_TEXT_FONT_SIZE, MAX_VIEW_TEXT_FONT_SIZE);
            st.persist_config(|c| c.view_text_font_size = size);
            if let Some(w) = weak.upgrade() {
                w.set_view_text_font_size(size);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_text_font_size_reset(move || {
            st.persist_config(|c| {
                c.view_text_font_size_override = false;
                c.view_text_font_size = DEFAULT_VIEW_TEXT_FONT_SIZE;
            });
            if let Some(w) = weak.upgrade() {
                w.set_view_text_font_size_override(false);
                w.set_view_text_font_size(DEFAULT_VIEW_TEXT_FONT_SIZE);
            }
        });
    }
    // Extra row spacing changes geometry only. Applying it in memory keeps the
    // setting responsive without re-reading directories or decoding previews.
    window.set_view_item_spacing(cfg.view_item_spacing);
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_item_spacing_changed(move |spacing: i32| {
            let Some(w) = weak.upgrade() else { return };
            let spacing = spacing.clamp(MIN_VIEW_ITEM_SPACING, MAX_VIEW_ITEM_SPACING);
            st.persist_config(|c| c.view_item_spacing = spacing);
            w.set_view_item_spacing(spacing);
            refresh_view_item_spacing(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_item_spacing_reset(move || {
            let Some(w) = weak.upgrade() else { return };
            st.persist_config(|c| c.view_item_spacing = MIN_VIEW_ITEM_SPACING);
            w.set_view_item_spacing(MIN_VIEW_ITEM_SPACING);
            refresh_view_item_spacing(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_default_column_toggle(move |id: SharedString, visible: bool| {
            let id = id.to_string();
            if id == "name" {
                return; // anchor can't be unchecked
            }
            st.persist_config(|c| {
                c.default_columns = columns::sanitize(std::mem::take(&mut c.default_columns));
                if let Some(col) = c.default_columns.iter_mut().find(|x| x.id == id) {
                    col.visible = visible;
                }
            });
            let (lang, cols) = {
                let c = st.config.borrow();
                (c.language, c.default_columns.clone())
            };
            if let Some(w) = weak.upgrade() {
                push_settings_columns(&w, lang, &cols);
            }
        });
    }
    // Keyboard compatibility is live and does not rebuild or rewrite bindings.
    window.set_letter_layout_index(cfg.letter_layout().index());
    {
        let st = state.clone();
        window.on_letter_layout_changed(move |index| {
            let layout = favnyr_core::shortcuts::LetterLayout::from_index(index);
            st.persist_config(|c| c.letter_shortcut_layout = layout.id().to_string());
        });
    }
    // Configurable shortcuts: list, rebind, reset and search.
    push_shortcuts_ui(window, &state);
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shortcut_search(move |text: SharedString| {
            *st.shortcut_filter.borrow_mut() = text.to_string();
            if let Some(w) = weak.upgrade() {
                push_shortcuts_ui(&w, &st);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shortcut_rebind(move |action_id: SharedString, chord_raw: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            w.set_shortcut_capturing(SharedString::new());
            let action_id = action_id.to_string();
            // Normalizes the entered combination; ignores it if there's no real key.
            let Some(chord) = Chord::parse(chord_raw.as_str()).map(|c| c.serialize()) else {
                return;
            };
            // Conflict with another action?
            let other = st
                .keymap
                .borrow()
                .conflict(&action_id, &chord)
                .map(|s| s.to_string());
            if let Some(other_id) = other {
                let lang = st.config.borrow().language;
                let other_name = i18n::shortcut_action_name(lang, &other_id);
                let msg = i18n::shortcut_conflict_message(lang, &other_name);
                *st.pending_conflict.borrow_mut() = Some((action_id.clone(), other_id, chord));
                w.set_shortcut_conflict_action(action_id.into());
                w.set_shortcut_conflict_message(msg.into());
                return;
            }
            apply_shortcut_override(&st, &action_id, &chord);
            push_shortcuts_ui(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shortcut_resolve_conflict(move |reassign: bool| {
            let Some(w) = weak.upgrade() else { return };
            if let Some((action_id, other_id, chord)) = st.pending_conflict.borrow_mut().take()
                && reassign
            {
                apply_shortcut_override(&st, &action_id, &chord);
                // Frees the other action (marks it "unassigned").
                st.persist_config(|c| {
                    c.shortcut_overrides.insert(other_id.clone(), String::new());
                });
                st.rebuild_keymap();
            }
            w.set_shortcut_conflict_action(SharedString::new());
            w.set_shortcut_conflict_message(SharedString::new());
            push_shortcuts_ui(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shortcut_reset(move |action_id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let id = action_id.to_string();
            // Resetting = (re)assigning the action ITS factory default — via the
            // SAME assignment path as capture (single uniqueness rule:
            // no path can create a duplicate). If this default is already held
            // by ANOTHER action, we open the same conflict banner
            // ("Reassign here" / "Keep") instead of silently restoring it
            // (which would produce two actions sharing the same combination).
            let default = shortcuts::ACTIONS
                .iter()
                .find(|a| a.id == id)
                .map(|a| a.default)
                .unwrap_or("");
            if !default.is_empty() {
                let other = st
                    .keymap
                    .borrow()
                    .conflict(&id, default)
                    .map(|s| s.to_string());
                if let Some(other_id) = other {
                    let lang = st.config.borrow().language;
                    let other_name = i18n::shortcut_action_name(lang, &other_id);
                    let msg = i18n::shortcut_conflict_message(lang, &other_name);
                    *st.pending_conflict.borrow_mut() =
                        Some((id.clone(), other_id, default.to_string()));
                    w.set_shortcut_conflict_action(id.into());
                    w.set_shortcut_conflict_message(msg.into());
                    return;
                }
            }
            // Free default (or "unassigned") → apply it (removes the override).
            apply_shortcut_override(&st, &id, default);
            push_shortcuts_ui(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shortcut_unassign(move |action_id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            // Unassigning = setting an EMPTY override (no conflict possible). If
            // the action has a factory default, `overridden` becomes true → the
            // "restore default" button (circular arrow) shows up in the list.
            apply_shortcut_override(&st, action_id.as_ref(), "");
            push_shortcuts_ui(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shortcut_reset_all(move || {
            let Some(w) = weak.upgrade() else { return };
            st.persist_config(|c| c.shortcut_overrides.clear());
            st.rebuild_keymap();
            w.set_shortcut_conflict_action(SharedString::new());
            push_shortcuts_ui(&w, &st);
        });
    }

    // Empty the trash (permanent — already confirmed on the UI side in 2 steps).
    // Background thread: enumerating + shell-purging a full
    // trash can take seconds — the UI thread doesn't wait.
    {
        let st = state.clone();
        window.on_empty_trash(move || {
            if shutdown::stopping(&st) {
                return;
            }
            let lease = crate::background_work::acquire();
            if let Err(error) = std::thread::Builder::new()
                .name("empty-trash".into())
                .spawn(move || {
                    let _lease = lease;
                    match favnyr_core::fs::ops::empty_trash() {
                        Ok(()) => info!("trash emptied"),
                        Err(err) => error!(error = %err, "empty_trash failed"),
                    }
                })
            {
                error!(%error, "cannot start empty trash worker");
            }
        });
    }
    // Sorting is stored per panel and pushed by `update_panels_ui`.

    // ----- Language -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_language_changed(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let lang = Lang::all().get(idx as usize).copied().unwrap_or_default();
            info!(lang = lang.code(), "language changed");
            // Commit the language to config BEFORE any refresh: `update_panels_ui`
            // (via `refresh_listing`) reads the language back from CONFIG for the
            // VIEW texts (footer, columns, title). Otherwise they stayed one
            // language behind ("you have to change it twice").
            st.persist_config(|c| c.language = lang);
            apply_language(&w, lang);
            preview::apply_floating_language(&w, &st, lang);
            // Footer, sizes, ages and column labels all depend on the
            // language, and they are baked into every view's rows — not just
            // the active one. Refreshing a single panel left the others
            // reading in the previous language until they happened to be
            // re-listed. The image depth is cached as ALREADY FORMATTED text,
            // so that cache is dropped first; the re-listing below refills it.
            st.imgmeta_cache.borrow_mut().clear();
            refresh_all_panels(&w, &st);
            push_settings_columns(&w, lang, &st.config.borrow().default_columns);
            push_shortcuts_ui(&w, &st); // localized shortcut labels
            push_recipes_ui(&w, &st); // localized recipe labels
            // Surfaces that build localized text outside the `Strings` global,
            // so `apply_language` above does not reach them. Anything added
            // later that formats with `lang` or reads a catalog belongs in
            // this list too — the drive gauge was missing from it and stayed in
            // the previous language until the sidebar was toggled by hand.
            refresh_sidebar(&w, &st); // capacity gauges + their hover hint
            push_favorites_ui(&w, &st); // "Favorites (root)" in the container list
            // Workspace rows name the theme they impose and the holder of each
            // keyboard slot, both composed here from the catalog.
            refresh_workspaces_ui(&w, &st);
        });
    }

    // UI zoom (settings): applies live + persists -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ui_scale_changed(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let factor = UI_SCALE_PRESETS
                .get(idx.max(0) as usize)
                .copied()
                .unwrap_or(1.0);
            info!(factor, "UI scale changed");
            st.persist_config(|c| c.ui_scale = factor);
            apply_ui_scale(&w, &st, factor);
        });
    }
    // Zoom picker: labels (language-independent) + index from the config.
    // The native window event hook applies it once the real OS scale is known.
    {
        let ui_scale = state.config.borrow().ui_scale;
        window.set_ui_scale_labels(ModelRc::new(VecModel::from(ui_scale_labels())));
        window.set_ui_scale_index(ui_scale_nearest_index(ui_scale));
    }
    // Optional Linux tools are detected only when their expandable settings
    // card opens, and again on explicit request.
    // Which annotations point at something that is gone. A filesystem walk, so
    // it is taken when the settings panel opens rather than kept live — and
    // taken ONCE: the badge reads its length, and the cleanup list reads the
    // snapshot itself, so opening the list costs nothing.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_count_annotation_orphans(move || {
            let Some(w) = weak.upgrade() else { return };
            *st.orphans.borrow_mut() = annotations_now(&st).orphans();
            push_orphan_count(&w, &st);
        });
    }
    // Sweeping them, on an explicit request only. An item in the trash looks
    // exactly like a deleted one from here, so this is never done on the user's
    // behalf — and an unplugged drive is protected by the rule itself, which
    // requires the parent folder to still be there.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_clean_annotations(move || {
            let Some(w) = weak.upgrade() else { return };
            // Everything arrives ticked: getting here already took opening the
            // settings and asking for a cleanup. What was missing was seeing
            // what goes — not one more step to click through.
            *st.orphan_selection.borrow_mut() = st
                .orphans
                .borrow()
                .iter()
                .map(|orphan| orphan.path.clone())
                .collect();
            push_orphan_rows(&w, &st);
            w.set_orphans_open(true);
        });
    }
    // Ticking one entry, or all of them. The set lives in the state, so
    // "Select all" covers every orphan rather than the rows on screen.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_orphan_toggled(move |key: SharedString, on: bool| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut chosen = st.orphan_selection.borrow_mut();
                if on {
                    chosen.insert(key.to_string());
                } else {
                    chosen.remove(key.as_str());
                }
            }
            push_orphan_rows(&w, &st);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_orphans_select_all(move |on: bool| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut chosen = st.orphan_selection.borrow_mut();
                chosen.clear();
                if on {
                    chosen.extend(st.orphans.borrow().iter().map(|o| o.path.clone()));
                }
            }
            push_orphan_rows(&w, &st);
        });
    }
    // The answer. Each ticked entry is re-checked before it goes: the list was
    // a snapshot, and an item restored from the trash while the question was on
    // screen keeps its annotation. The figure reported is what really left.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_orphans_confirmed(move || {
            let Some(w) = weak.upgrade() else { return };
            let chosen: Vec<String> = st.orphan_selection.borrow().iter().cloned().collect();
            let removed = {
                let mut annotations = annotations_for_update(&st);
                let removed = annotations.remove_selected(&chosen);
                if removed > 0 {
                    save_annotations(&st, &annotations);
                }
                removed
            };
            st.orphan_selection.borrow_mut().clear();
            // Recounted from the store rather than assumed to be zero: a
            // partial answer leaves the rest, and the badge must say so.
            *st.orphans.borrow_mut() = annotations_now(&st).orphans();
            push_orphan_count(&w, &st);
            let lang = st.snapshot_config().language;
            show_notice_ok(&w, annotations_cleaned_text(lang, removed));
            refresh_annotations_ui(&w, &st);
        });
    }
    {
        let weak = window.as_weak();
        window.on_optional_tools_recheck(move || {
            if let Some(w) = weak.upgrade() {
                apply_optional_tools_info(&w);
            }
        });
    }

    #[cfg(all(target_os = "linux", feature = "xdg-portal-filechooser-backend"))]
    crate::filechooser::integration::attach(window);

    // DEFAULT tab bar position (settings) -----
    // Only applies to views created "from scratch" (new workspace /
    // reset); existing views keep their PER-VIEW setting.
    {
        let st = state.clone();
        window.on_tabbar_default_changed(move |idx: i32| {
            let mode = idx.clamp(0, 3) as u8;
            info!(mode, "default tab bar position changed");
            st.persist_config(|c| c.default_tab_bar_mode = mode);
        });
    }
    // Display mode for newly created tabs and views. Existing tabs keep their
    // per-tab mode until the user changes it directly.
    {
        let st = state.clone();
        window.on_default_view_mode_changed(move |idx: i32| {
            let preview = idx == 1;
            info!(preview, "default view mode changed");
            st.persist_config(|c| c.default_preview_mode = preview);
        });
    }
    {
        let st = state.clone();
        window.on_default_item_arrangement_changed(move |index| {
            let arrangement = if index == 1 {
                ItemArrangement::Grid
            } else {
                ItemArrangement::List
            };
            st.persist_config(|config| config.default_item_arrangement = arrangement);
        });
    }
    // Hidden entries in newly created tabs and views. Existing tabs keep the
    // setting saved with them.
    {
        let st = state.clone();
        window.on_default_show_hidden_changed(move |on: bool| {
            info!(on, "default hidden entries toggled");
            st.persist_config(|c| c.default_show_hidden = on);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_restore_window_position_changed(move |enabled| {
            st.persist_config(|config| config.restore_window_position = enabled);
            if enabled && let Some(window) = weak.upgrade() {
                st.window_placement.capture(&window);
            }
        });
    }
    {
        let st = state.clone();
        window.on_restore_window_monitor_changed(move |enabled| {
            st.persist_config(|config| config.restore_window_monitor = enabled);
        });
    }
    // Tooltip preferences are persisted independently.
    {
        let st = state.clone();
        window.on_tab_tooltip_changed(move |on: bool| {
            info!(on, "tab path tooltip toggled");
            st.persist_config(|c| c.tab_path_tooltip = on);
        });
    }
    // The panel is rebuilt so its rows lose or regain their subfolders at once.
    {
        let st = state.clone();
        window.on_grid_name_tooltip_changed(move |on: bool| {
            info!(on, "grid name tooltip toggled");
            st.persist_config(|c| c.grid_name_tooltip = on);
        });
    }
    {
        let st = state.clone();
        window.on_search_path_tooltip_changed(move |on: bool| {
            info!(on, "search path tooltip toggled");
            st.persist_config(|c| c.search_path_tooltip = on);
        });
    }
    // Read by the views to offer the reorder, and by the bridge at the drop.
    {
        let st = state.clone();
        window.on_reorder_enables_manual_changed(move |on: bool| {
            info!(on, "reorder switches folders to manual order toggled");
            st.persist_config(|c| c.reorder_enables_manual_order = on);
        });
    }
    // Both double-click gestures report their whole state, so one handler
    // covers the switch and the list of each.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_double_click_setting_changed(move |gutter, enabled, index| {
            let Some(w) = weak.upgrade() else { return };
            let Some(action) = usize::try_from(index)
                .ok()
                .and_then(|index| shortcuts::DOUBLE_CLICK_ACTIONS.get(index))
            else {
                return;
            };
            info!(gutter, enabled, action, "double-click gesture changed");
            st.persist_config(|c| {
                if gutter {
                    c.gutter_double_click = enabled;
                    c.gutter_double_click_action = (*action).to_string();
                } else {
                    c.empty_double_click = enabled;
                    c.empty_double_click_action = (*action).to_string();
                }
            });
            push_double_click_ui(&w, &st.snapshot_config());
        });
    }
    // Manual loading and numbered shortcuts have independent save policies.
    {
        let st = state.clone();
        window.on_ws_panel_save_changed(move |index| {
            let policy = WorkspaceLoadPolicy::from_index(index);
            st.persist_config(|c| c.workspace_panel_save = Some(policy));
        });
    }
    // Hybrid height of Previews mode: persists then only recomputes the
    // geometry of models already in memory (no relisting, no I/O).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_compact_preview_rows_changed(move |on: bool| {
            let Some(w) = weak.upgrade() else { return };
            info!(on, "compact icon rows in preview toggled");
            st.persist_config(|c| c.compact_icon_rows_in_preview = on);
            refresh_preview_panel_visuals(&st);
            update_panels_ui(&w, &st);
            request_thumbnails(&st);
        });
    }
    // Timezone for the "Modified" column (settings): 0 = local, 1 = UTC.
    // Persists, recomputes the offset, then rebuilds the rows of ALL
    // panels to reflect the new timezone immediately.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_clock_mode_changed(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            info!(idx, "modified-column time zone changed");
            st.persist_config(|c| c.clock_utc = idx == 1);
            refresh_mtime_offset(&st);
            refresh_all_panels(&w, &st);
        });
    }
    // Windows context menu (settings): persisted kill-switch.
    {
        let st = state.clone();
        window.on_shell_menu_changed(move |on: bool| {
            info!(on, "windows shell context menu toggled");
            st.persist_config(|c| c.shell_ctx_menu = on);
        });
    }

    // ----- Navigation -----
    install_nav_callback(window, &state, NavAction::Back);
    install_nav_callback(window, &state, NavAction::Forward);
    install_nav_callback(window, &state, NavAction::Parent);
    install_nav_callback(window, &state, NavAction::Home);
    install_nav_callback(window, &state, NavAction::Refresh);

    // ----- Editable address bar -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_navigate_to(move |path: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            // An address whose scheme names another world is not navigated to:
            // the view says so and offers the desktop, which does know how to
            // reach it. Tested before expansion, since none of the shorthands
            // below applies to one.
            if let Some(scheme) = favnyr_core::address::foreign_uri_scheme(path.as_str()) {
                info!(scheme, "address offered to the desktop instead of browsed");
                show_foreign_uri(&w, &st, path.as_str());
                return;
            }
            // `~` for the home folder, and the environment variables written
            // the way this platform writes them. The rule lives in the core,
            // where it is testable without a window; an address that expands to
            // nothing reaches the check below unchanged and gets the usual
            // "not listable" answer.
            let p = rfs::expand_typed_folder_path(&path);
            // NEVER pre-test a network path on the UI thread: `is_dir`
            // can block on SMB for several seconds. The listing worker
            // will decide and prompt for credentials if needed.
            let network = rfs::is_unc_path(&p) || favnyr_core::places::is_network_path(&p);
            // `%TEMP%` answers with an 8.3 spelling whenever the account name is
            // long, where the system's own file manager shows the full one.
            // Adopting it keeps ONE spelling per folder, which matters to
            // everything that keys on a path — a colour, a note. Asked of the
            // filesystem, so only when a component actually looks mangled, and
            // never over the network, whose round trip would land on this thread.
            #[cfg(windows)]
            let p = if !network && crate::winutil::has_short_component(&p) {
                crate::winutil::long_path(&p).unwrap_or(p)
            } else {
                p
            };
            if network || rfs::is_listable(&p) {
                load_directory(&w, &st, &p, true);
            } else {
                // An unreachable path used to be dropped in silence, leaving
                // the user staring at an unchanged view: say so with a toast.
                warn!(path = %p.display(), "URL bar: path not listable");
                let lang = st.config.borrow().language;
                notice(
                    &w,
                    i18n::tr(lang, "fav_toast_missing"),
                    NoticeKind::FavMissing,
                );
            }
        });
    }
    // Hands the refused address to whatever the desktop registered for its
    // scheme. The message goes once the desktop has taken it: the view has
    // nothing left to say, and its folder is still what it should show.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_open_foreign_uri(move || {
            let Some(w) = weak.upgrade() else { return };
            let uri = w.get_foreign_uri();
            if uri.is_empty() {
                return;
            }
            match actions::open_uri(uri.as_str()) {
                Ok(()) => clear_foreign_uri(&w),
                Err(error) => {
                    error!(error = %error, "the desktop refused the address");
                    let lang = st.config.borrow().language;
                    notice(&w, i18n::tr(lang, "op_reason_system"), NoticeKind::Error);
                }
            }
        });
    }

    // The URL menu's "Copy" and "Paste" are handled entirely in the interface,
    // by the field itself. Driving them from here meant working on the whole
    // text: copying took the current path whatever was selected, and pasting
    // replaced the entire line instead of dropping the clipboard at the caret.
    // Only the field knows its selection and its caret.

    // ----- Row activation (double-click) -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_row_activated(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let rows = st.active_rows_model();
            let Some(row) = slint::Model::row_data(&rows, idx as usize) else {
                return;
            };
            // `row.path` = parent folder path; we append the name to it.
            let target = row_path(&row);
            if row.is_dir {
                load_directory(&w, &st, &target, true);
            } else if !open_shortcut_as_tab(&w, &st, &target) {
                // File: SAME logic as Enter / the "Open" menu entry — Favnyr's
                // per-extension default if set, otherwise the OS default. (Double-click
                // used to ignore the Favnyr default, which made the Settings field
                // look like it did nothing.) A folder .lnk shortcut has already
                // been opened as a tab above.
                open_file_default(&w, &st, &[target]);
            }
        });
    }

    // Selection: single / Ctrl / Shift-click -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        // Returns whether the row was ALREADY the whole selection. A click that
        // shrinks a multiple selection down to one entry must not also arm the
        // deferred rename: the user is dropping the other entries, not asking
        // to edit this one's name.
        window.on_row_clicked(move |idx: i32| -> bool {
            let (count, was_alone) = selection_set_only(&st.active_rows_model(), idx);
            st.set_selection_anchor(idx);
            if let Some(w) = weak.upgrade() {
                push_active_footer(&w, &st, count);
            }
            was_alone
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_row_ctrl_clicked(move |idx: i32| {
            let count = selection_toggle(&st.active_rows_model(), idx);
            st.set_selection_anchor(idx);
            if let Some(w) = weak.upgrade() {
                push_active_footer(&w, &st, count);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_row_shift_clicked(move |idx: i32| {
            let anchor = st.selection_anchor();
            let from = if anchor < 0 { idx } else { anchor };
            let count = selection_set_range(&st.active_rows_model(), from, idx);
            if anchor < 0 {
                st.set_selection_anchor(idx);
            }
            if let Some(w) = weak.upgrade() {
                push_active_footer(&w, &st, count);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_select_all(move || {
            let count = selection_set_all(&st.active_rows_model(), true);
            st.set_selection_anchor(if count > 0 { 0 } else { -1 });
            if let Some(w) = weak.upgrade() {
                push_active_footer(&w, &st, count);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_deselect_all(move || {
            let count = selection_set_all(&st.active_rows_model(), false);
            st.set_selection_anchor(-1);
            if let Some(w) = weak.upgrade() {
                push_active_footer(&w, &st, count);
            }
        });
    }

    // Rubber-band: we receive (x1, y1, x2, y2) in **content coordinates**
    // (the Slint side has already subtracted the exact Flickable `content-y`).
    // Lists use vertical bands; grids also restrict the intersecting columns.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_rubber_band_update(move |x1, y1, x2, y2| {
            let model = st.active_rows_model();
            let (lo, hi) = row_band_for_content_range(&model, y1, y2);
            let grid = st.panels.borrow()[*st.active_panel.borrow()].sectioned_grid();
            let selection = grid.map(|grid| grid.selection(model.row_count(), x1, y1, x2, y2));
            // Combine the band with the base captured at drag start, depending on
            // the mode (replace / add Shift / subtract Ctrl). Empty band (hi < lo):
            // lo > hi → no row is "in_band" → base kept (add/sub) or everything
            // deselected (replace).
            let (mode, count) = RB_STATE.with(|s| {
                let s = s.borrow();
                let count = selection_apply_membership(&model, s.0, &s.1, |index| {
                    selection
                        .as_ref()
                        .map_or((index as i32) >= lo && (index as i32) <= hi, |selection| {
                            selection.contains(index)
                        })
                });
                (s.0, count)
            });
            // The anchor follows the top edge of the band (for a future Shift+click) — only
            // in replace mode, where the band defines the whole selection.
            let first = selection.as_ref().map_or_else(
                || (hi >= lo).then_some(lo),
                |selection| selection.first().map(|index| index as i32),
            );
            if mode == 0
                && let Some(first) = first
            {
                st.set_selection_anchor(first);
            }
            if let Some(w) = weak.upgrade() {
                push_active_footer(&w, &st, count);
            }
        });
    }
    // Start of a rubber-band: captures the base selection + the mode
    // (0 replace, 1 add [Shift], 2 subtract [Ctrl]).
    {
        let st = state.clone();
        window.on_rubber_band_begin(move |mode: i32| {
            let base = snapshot_selection(&st.active_rows_model());
            RB_STATE.with(|s| *s.borrow_mut() = (mode, base));
        });
    }

    // Configurable shortcuts -----
    // Resolves a key combination → action id according to the effective map. Called
    // on every keystroke by the Slint `key-scope`; returns "" if no action matches.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_match_action(
            move |keyname: SharedString,
                  ctrl: bool,
                  alt: bool,
                  shift: bool,
                  meta: bool|
                  -> SharedString {
                let Some(chord) = Chord::from_event(&keyname, ctrl, alt, shift) else {
                    return SharedString::new();
                };
                // A Meta chord is the desktop's, never ours to reinterpret
                // through a layout assumption.
                let layout = if meta {
                    favnyr_core::shortcuts::LetterLayout::Off
                } else {
                    st.config.borrow().letter_layout()
                };
                let action = st.keymap.borrow().action_for_with_fallback(&chord, layout);
                if action.is_none() && !meta && st.keymap.borrow().asks_for_a_layout(&chord, layout)
                {
                    offer_a_letter_layout(&weak, &st);
                }
                action.map(SharedString::from).unwrap_or_default()
            },
        );
    }
    // Both text input components share the same opt-in fallback and exact-key priority.
    {
        let st = state.clone();
        window
            .global::<KeyAdapter>()
            .on_normalize_key(move |text: SharedString| {
                let layout = st.config.borrow().letter_layout();
                st.keymap
                    .borrow()
                    .text_edit_key(&text, layout)
                    .map(|key| SharedString::from(key.to_string()))
                    .unwrap_or(text)
            });
    }

    // Keyboard cursor navigation (arrows / Shift+arrows / Home / End).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_move_cursor(move |kind: i32, extend: bool| {
            let Some(w) = weak.upgrade() else { return };
            let model = st.active_rows_model();
            let n = model.row_count() as i32;
            if n == 0 {
                return;
            }
            let (cur, anchor) = st.with_tabs(|b| {
                let a = b.active;
                (b.tabs[a].cursor, b.tabs[a].selection_anchor)
            });
            let base = if cur < 0 { 0 } else { cur.min(n - 1) };
            let grid = st.panels.borrow()[*st.active_panel.borrow()].sectioned_grid();
            let new_cursor = if let Some(grid) = grid {
                if cur < 0 && kind != 3 {
                    0
                } else {
                    grid.move_cursor(n as usize, base as usize, kind) as i32
                }
            } else {
                match kind {
                    0 => (base - 1).max(0),     // up
                    1 => (base + 1).min(n - 1), // down
                    2 => 0,                     // start
                    3 => n - 1,                 // end
                    4 | 5 => return,
                    _ => base,
                }
            };
            if extend {
                // Extend from the anchor (set if absent) to the new cursor.
                let anc = if anchor < 0 { base } else { anchor };
                let _ = selection_set_range(&model, anc, new_cursor);
                st.with_tabs_mut(|b| {
                    let a = b.active;
                    b.tabs[a].selection_anchor = anc;
                });
            } else {
                let _ = selection_set_only(&model, new_cursor);
                st.with_tabs_mut(|b| {
                    let a = b.active;
                    b.tabs[a].selection_anchor = new_cursor;
                });
            }
            st.with_tabs_mut(|b| {
                let a = b.active;
                b.tabs[a].cursor = new_cursor;
                b.tabs[a].scroll_gen += 1; // triggers the scroll-into-view on the Slint side
            });
            preview::selection_changed(&w, &st);
            update_panels_ui(&w, &st);
        });
    }

    // : file operations -----

    // Row the Menu key aims its context menu at, in the active view. The
    // selection anchor is the entry the user last put the focus on, so it is
    // preferred; a selection built some other way (Ctrl+A, a rectangle) leaves
    // it stale, and the first selected row then stands for the whole set. With
    // nothing selected, `-1` asks for the background menu.
    {
        let st = state.clone();
        window.on_keyboard_context_row(move || -> i32 {
            let rows = st.active_rows_model();
            let anchor = st.selection_anchor();
            if anchor >= 0
                && rows
                    .row_data(anchor as usize)
                    .map(|r| r.selected)
                    .unwrap_or(false)
            {
                return anchor;
            }
            (0..rows.row_count())
                .find(|i| rows.row_data(*i).map(|r| r.selected).unwrap_or(false))
                .map(|i| i as i32)
                .unwrap_or(-1)
        });
    }

    // Right-click: selects the row if not already selected, then opens the menu.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_row_right_clicked(move |idx: i32, x: f32, y: f32| {
            let Some(w) = weak.upgrade() else { return };
            let rows = st.active_rows_model();
            let already_selected = rows
                .row_data(idx as usize)
                .map(|r| r.selected)
                .unwrap_or(false);
            if !already_selected {
                let (count, _) = selection_set_only(&rows, idx);
                st.set_selection_anchor(idx);
                push_active_footer(&w, &st, count);
            }
            // "Use as application": visible if the selection = 1 executable.
            let sel = selected_paths(&st);
            // The PRIMARY item treated as a folder: a real directory, a folder
            // symlink/junction (already reflected by `is_dir`), or a Windows
            // `.lnk` pointing at a folder (resolved on demand — one COM call,
            // and only for an actual `.lnk`). Shared by every file/folder choice
            // below, so a folder shortcut behaves like the folder it targets:
            // no "Open with", "new tab" instead of "open as admin", and
            // folder-context pinned commands.
            let primary_dir = sel.first().map(|p| acts_as_dir(p)).unwrap_or(false);
            let is_file = sel.len() == 1 && !primary_dir;
            w.set_selection_is_executable(sel.len() == 1 && is_executable_path(&sel[0]));
            // "Open as administrator" (Windows): target = a SINGLE real file.
            w.set_ctx_selection_is_file(is_file);
            // A single item (file OR folder) → "Create a shortcut" is offered.
            w.set_ctx_selection_single(sel.len() == 1);
            // The "new tab" entry turns plural once the selection points at
            // several folders. Files picked together in one folder still name
            // that one folder, hence the shared rule rather than a count.
            w.set_ctx_new_tab_many(new_tab_targets(&st, &sel).len() > 1);
            let can_reveal_result = search::reveal_target(&st, &sel).is_some();
            w.set_ctx_can_reveal_result(can_reveal_result);
            w.set_ctx_preview_linked(preview::linked_preview(&st).is_some());
            // A folder (or folder shortcut) as the primary item → "Open with" is
            // hidden (it hands a file to an application; a folder is opened by
            // navigating into it).
            w.set_ctx_selection_is_dir(primary_dir);
            // Distinct from the line above, which describes only the PRIMARY
            // item: a selection whose first entry happens to be a file may
            // still hold folders worth colouring.
            let has_dir = sel.iter().any(|p| acts_as_dir(p));
            let has_favorite_target = sel.iter().any(|p| favorite_target_exists(p));
            w.set_ctx_selection_has_dir(has_dir);
            w.set_ctx_selection_has_favorite_target(has_favorite_target);
            // Same rule as the delete action, so the entry names what it will do.
            w.set_ctx_selection_in_trash(sel.iter().any(|p| ops::is_in_trash(p)));
            // Slot already applied, so the strip can point at it. Taken from
            // the primary item: with a mixed selection the strip shows what the
            // first folder carries and assigns to all of them.
            w.set_mark_current_color(i32::from(
                sel.iter()
                    .find(|p| acts_as_dir(p))
                    .map_or(0, |p| annotations_now(&st).color_of(p)),
            ));
            // Pinned user commands, filtered by target: file (bit 1) or folder
            // (bit 2) — same folder rule as the built-in entries above.
            let bit = if primary_dir {
                openers::CTX_DIR
            } else {
                openers::CTX_FILE
            };
            push_ctx_custom_entries(&w, &st, bit, &sel);
            terminals::push_menu_entries(&w, &st);
            w.set_ctx_custom_bg(false);
            // Windows SHELL context menu for the selection.
            refresh_shell_menu(&w, &st, &sel);
            // Refreshes the "Open with" flyout filtered by the TARGETED file's
            // extension → programs suited to this specific file.
            push_openers_ui(&w, &st);
            w.set_ctx_on_empty(false);
            // The pointer position goes out as it came in. Keeping the menu
            // inside the window takes its height, which depends on the rows
            // just pushed above, so the view does it where that height is
            // already known rather than having this side predict it.
            w.set_ctx_menu_x(x);
            w.set_ctx_menu_y(y);
            arm_context_menu_navigation(&w);
            w.set_ctx_menu_open(true);
        });
    }
    {
        let weak = window.as_weak();
        window.on_ctx_close(move || {
            if let Some(w) = weak.upgrade() {
                w.set_ctx_menu_open(false);
                w.global::<CtxNav>().invoke_disarm();
            }
        });
    }
    // Pinned user command in the context menu: on the view BACKGROUND
    // it targets the current folder ({dir} = current), otherwise the selection.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ctx_custom_run(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let Some(op) = st.openers.borrow().get(&id).cloned() else {
                return;
            };
            let result = if w.get_ctx_custom_bg() {
                if crate::archives::action(&op).is_some() {
                    archive::run_opener(&w, &st, &op, &[st.current_path()])
                } else {
                    actions::run_opener_dir(&op, &st.current_path())
                }
            } else {
                archive::run_opener(&w, &st, &op, &selected_paths(&st))
            };
            if let Err(err) = result {
                error!(error = %err, label = op.label, "pinned context command failed");
                let lang = st.config.borrow().language;
                notice(
                    &w,
                    i18n::tr(lang, "ow_run_failed").replace("{name}", &op.label),
                    NoticeKind::Error,
                );
            }
        });
    }
    // Windows SHELL context menu entry: InvokeCommand on the live
    // session. The session is TAKEN OUT of the state during the call (some
    // handlers pump messages → re-entrancy must not find the RefCell
    // already borrowed), then put back.
    {
        let st = state.clone();
        window.on_ctx_shell_run(move |offset: i32| {
            let session = st.shell_menu.borrow_mut().take();
            if let Some(s) = session {
                let offset = offset.max(0) as u32;
                // The modern "Share" verb fails when invoked via the shell from an
                // unpackaged host (ERROR_INVALID_WINDOW_HANDLE): the share flyout
                // needs a DataTransferManager registered for the window first. We
                // drive it natively instead. "share" is the only standard verb
                // containing that token, so the match is language-independent.
                if crate::shellmenu::verb_for(&s, offset).contains("share") {
                    #[cfg(windows)]
                    {
                        let paths = selected_paths(&st);
                        if let Some(hwnd) = crate::winmsg::self_hwnd()
                            && !paths.is_empty()
                            && let Err(err) = crate::winshare::share_files(hwnd, &paths)
                        {
                            error!(error = %err, "native share failed");
                        }
                    }
                } else if let Err(err) = crate::shellmenu::invoke(&s, offset) {
                    error!(error = %err, "shell context command failed");
                }
                *st.shell_menu.borrow_mut() = Some(s);
            }
        });
    }
    // Hovering a shell CASCADE: pushes the children into the flyout.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ctx_shell_sub_hover(move |sub: i32| {
            let Some(w) = weak.upgrade() else { return };
            let subs = st.shell_subs.borrow();
            if let Some(children) = subs.get(sub.max(0) as usize) {
                w.set_ctx_shell_sub_entries(ModelRc::new(VecModel::from(children.clone())));
            }
        });
    }
    // Opening the "Detected Windows entries" sub-tab: lazy probe.
    // Deferred by one event-loop tick → the tab appears BEFORE the (potentially
    // slow) COM scan, the list fills in right after.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shell_ext_scan(move || {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                if let Some(w) = weak.upgrade() {
                    scan_shell_ext(&w, &st);
                }
            });
        });
    }
    // Checkbox of the "detected Windows entries" panel: hides/shows
    // the entry (by label), persisted.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_shell_ext_toggle(move |label: SharedString, on: bool| {
            let Some(w) = weak.upgrade() else { return };
            let label = label.to_string();
            info!(label, on, "shell context entry toggled");
            st.persist_config(|c| {
                if on {
                    c.shell_menu_disabled.retain(|x| x != &label);
                } else if !c.shell_menu_disabled.contains(&label) {
                    c.shell_menu_disabled.push(label.clone());
                }
            });
            refresh_shell_ext_rows(&w, &st);
        });
    }

    // Open: for a folder, navigate; for a file, xdg-open.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_open(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = selected_paths(&st);
            let Some(first) = paths.first() else { return };
            // Files chosen together open together, the way the desktop file
            // manager does it — but ONLY when no folder is in the lot.
            // Navigating is not something several items can share, and a folder
            // handed to the system would open a window outside Favnyr. This is
            // the one action that spreads over a selection: renaming and the
            // rest still act on a single item.
            if paths.len() > 1 && paths.iter().all(|p| !acts_as_dir(p)) {
                open_selected_files(&w, &st, paths);
                return;
            }
            let is_dir = first.is_dir();
            if is_dir {
                load_directory(&w, &st, first, true);
            } else if !open_shortcut_as_tab(&w, &st, first) {
                // FAVNYR's per-extension default if set, otherwise the OS default.
                // Logic shared with double-click (`open_file_default`).
                // A folder .lnk shortcut has already been opened as a tab.
                //
                // The FIRST item only: getting here with several selected means
                // a folder is among them, and handing that folder to the system
                // would open a window outside Favnyr.
                open_file_default(&w, &st, std::slice::from_ref(first));
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_open_many_confirmed(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = std::mem::take(&mut *st.pending_open.borrow_mut());
            open_file_default(&w, &st, &paths);
        });
    }
    // Open in new tab(s), in the ACTIVE panel. Every targeted item names a
    // folder of its own, so a selection of folders opens a tab each, in the
    // order they appear in the view.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_open_new_tab(move || {
            let Some(w) = weak.upgrade() else { return };
            let targets = new_tab_targets(&st, &selected_paths(&st));
            open_dirs_in_new_tabs(&w, &st, &targets);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_open_new_pane(move |orientation: i32| {
            let Some(w) = weak.upgrade() else { return };
            let paths = selected_paths(&st);
            let Some(target) = single_directory_target(&paths) else {
                return;
            };
            let panel = *st.active_panel.borrow();
            let zone = if orientation == 1 { 5 } else { 3 };
            open_directory_at_drop(&w, &st, target, panel as i32, -1, zone, "");
        });
    }
    // "Create shortcut": opens the popup (kind 3) pre-filled to create,
    // in the current folder, a link (.lnk or symlink) to the selected file.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_create_link(move || {
            let Some(w) = weak.upgrade() else { return };
            if search::reject_ambiguous_destination(&w, &st) {
                return;
            }
            let Some(file) = selected_paths(&st).into_iter().next() else {
                return;
            };
            // Default name = the file's stem (avoids colliding with the
            // file itself for a symlink in the same folder).
            let default_name = file
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            w.set_create_kind(3);
            w.set_create_name(default_name.into());
            w.set_create_target(file.display().to_string().into());
            // Linux: no `.lnk` → Symlink tab forced.
            w.set_create_link_symlink(!cfg!(windows));
            w.set_create_popup_open(true); // arms focus via `changed create-popup-open`
        });
    }
    // "Open as administrator": launches the targeted file ELEVATED via
    // ShellExecuteW("runas") → UAC prompt. Windows only (the menu entry is
    // hidden elsewhere via `platform-windows`).
    {
        let st = state.clone();
        window.on_action_open_admin(move || {
            let paths = selected_paths(&st);
            let Some(first) = paths.first() else { return };
            if let Err(err) = actions::open_elevated(first) {
                error!(error = %err, path = %first.display(), "open as admin failed");
            }
        });
    }
    // Open with: openers -----
    // Settings filter: doesn't rebuild the items and therefore doesn't re-extract
    // any icons while typing.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_opener_search(move |text: SharedString| {
            *st.opener_filter.borrow_mut() = text.to_string();
            if let Some(w) = weak.upgrade() {
                push_filtered_openers_ui(&w, &st);
            }
        });
    }
    // Launches an opener on the current selection.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_run_opener(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let opener = st.openers.borrow().get(&id).cloned();
            if let Some(op) = opener {
                let paths = selected_paths(&st);
                // Extension of the opened file → learned for the opener.
                let ext = paths.first().and_then(|p| {
                    p.extension()
                        .map(|e| e.to_string_lossy().to_ascii_lowercase())
                });
                match archive::run_opener(&w, &st, &op, &paths) {
                    Ok(()) => {
                        st.openers.borrow_mut().record_use(&op.id, ext.as_deref());
                        save_openers(&st);
                        push_openers_ui(&w, &st);
                    }
                    Err(err) => {
                        error!(error = %err, label = op.label, "run_opener failed");
                        let lang = st.config.borrow().language;
                        notice(
                            &w,
                            i18n::tr(lang, "ow_run_failed").replace("{name}", &op.label),
                            NoticeKind::Error,
                        );
                    }
                }
            }
        });
    }
    // Blank "Custom command" popup (menu / Settings).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_add(move || {
            if let Some(w) = weak.upgrade() {
                open_ow_create(&w, &st, "", "");
            }
        });
    }
    // Ready-made archiving command: opens the editor prefilled rather than
    // saving straight away, so the template stays reviewable and editable.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_recipe_add(move |index: i32| {
            let Some(w) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            let Some(recipe) = RECIPES.get(index) else {
                return;
            };
            let Some(program) = actions::resolve_program(recipe.programs) else {
                return; // the tool disappeared since the list was built
            };
            let lang = st.snapshot_config().language;
            open_ow_create(&w, &st, &program, &recipe.label(lang));
            w.set_ow_popup_icon_kind(recipe.icon.as_i32());
            w.set_ow_popup_archive_dialog(recipe.archive_dialog);
            w.set_ow_popup_args(recipe.args.into());
            w.set_ow_popup_ctx_file(recipe.ctx & openers::CTX_FILE != 0);
            w.set_ow_popup_ctx_ext(recipe.ctx_exts.join(", ").into());
            w.set_ow_popup_ctx_dir(recipe.ctx & openers::CTX_DIR != 0);
            w.set_ow_popup_ctx_bg(recipe.ctx & openers::CTX_BACKGROUND != 0);
            recompute_ow_preview(&w, &st);
        });
    }
    // "…" button of the Program field: native exe picker.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_browse(move || {
            let Some(w) = weak.upgrade() else { return };
            let lang = st.snapshot_config().language;
            if let Some(path) = openwith::browse_for_exe(lang) {
                w.set_ow_popup_program(path.into());
                recompute_ow_preview(&w, &st);
            }
        });
    }
    app_picker::install(window, &state);
    // "Use as application": pre-fills from the selected exe.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_use_as_app(move || {
            let Some(w) = weak.upgrade() else { return };
            let sel = selected_paths(&st);
            if let Some(p) = sel.first() {
                let name = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                open_ow_create(&w, &st, &p.display().to_string(), &name);
            }
        });
    }
    // Editing an existing opener.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_edit(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            if let Some(op) = st.openers.borrow().get(&id) {
                w.set_ow_popup_id(op.id.clone().into());
                w.set_ow_popup_name(op.label.clone().into());
                w.set_ow_popup_program(op.program.clone().into());
                w.set_ow_popup_icon_kind(effective_opener_icon(op).as_i32());
                w.set_ow_popup_archive_dialog(op.archive_dialog);
                // OS/Store app (assoc, without exe) → Program field frozen.
                w.set_ow_popup_is_store(op.assoc.is_some());
                w.set_ow_popup_args(join_args(&op.args).into());
                w.set_ow_popup_default_ext(op.default_exts.join(", ").into());
                w.set_ow_popup_default_no_ext(op.default_no_ext);
                // Learned/manual extensions → offered in "Open with".
                w.set_ow_popup_used_ext(op.used_exts.join(", ").into());
                w.set_ow_popup_elevated(op.elevated); // "run as admin"
                // Pinning to the context menu.
                w.set_ow_popup_ctx_file(op.ctx_menu & openers::CTX_FILE != 0);
                // Empty in an opener saved before this field existed → show the
                // wildcard rather than a blank that would read as "none".
                w.set_ow_popup_ctx_ext(if op.ctx_exts.is_empty() {
                    openers::CTX_EXT_ALL.to_string().into()
                } else {
                    op.ctx_exts.join(", ").into()
                });
                w.set_ow_popup_ctx_dir(op.ctx_menu & openers::CTX_DIR != 0);
                w.set_ow_popup_ctx_bg(op.ctx_menu & openers::CTX_BACKGROUND != 0);
                w.set_ow_popup_open(true);
                w.set_ow_popup_focus_armed(true);
            }
            recompute_ow_preview(&w, &st);
        });
    }
    // Deleting an opener.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_delete(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            st.openers.borrow_mut().remove(&id);
            save_openers(&st);
            push_openers_ui(&w, &st);
        });
    }
    // Duplicating an entry: clone inserted right after the original.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_duplicate(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            if st.openers.borrow_mut().duplicate(&id).is_some() {
                save_openers(&st);
            }
            push_openers_ui(&w, &st);
        });
    }
    // Reordering (up/down) in Settings.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_move(move |id: SharedString, dir: i32| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut s = st.openers.borrow_mut();
                let id = id.to_string();
                if let Some(pos) = s.openers.iter().position(|o| o.id == id) {
                    let n = s.openers.len();
                    let target = if dir < 0 {
                        pos.checked_sub(1)
                    } else if pos + 1 < n {
                        Some(pos + 1)
                    } else {
                        None
                    };
                    if let Some(t) = target {
                        s.openers.swap(pos, t);
                    }
                }
            }
            save_openers(&st);
            push_openers_ui(&w, &st);
        });
    }
    // Live preview (on every keystroke in the popup).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_popup_changed(move || {
            if let Some(w) = weak.upgrade() {
                recompute_ow_preview(&w, &st);
            }
        });
    }
    // Popup submission: updates the edited command, or saves a new one.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ow_popup_commit(move || {
            let Some(w) = weak.upgrade() else { return };
            let id = w.get_ow_popup_id().to_string();
            let label = w.get_ow_popup_name().to_string();
            let program = w.get_ow_popup_program().to_string();
            let args = split_args(&w.get_ow_popup_args());
            let exts = parse_exts(&w.get_ow_popup_default_ext());
            let no_ext = w.get_ow_popup_default_no_ext();
            // "Compatible" extensions (used_exts) edited by hand → the opener
            // is listed in the "Open with" flyout for these.
            let used = parse_exts(&w.get_ow_popup_used_ext());
            // Run as administrator (Windows) — checkbox checked in the popup.
            let elevated = w.get_ow_popup_elevated();
            let icon = openers::OpenerIcon::from_i32(w.get_ow_popup_icon_kind());
            let archive_dialog = w.get_ow_popup_archive_dialog();
            // Pinning to the context menu: 3 checkboxes → bitmask.
            // A lone "*" is stored as-is: `matches_ctx_ext` reads it as the
            // wildcard, and an empty field means the same thing.
            let ctx_exts = parse_exts(&w.get_ow_popup_ctx_ext());
            let ctx_mask = (if w.get_ow_popup_ctx_file() {
                openers::CTX_FILE
            } else {
                0
            }) | (if w.get_ow_popup_ctx_dir() {
                openers::CTX_DIR
            } else {
                0
            }) | (if w.get_ow_popup_ctx_bg() {
                openers::CTX_BACKGROUND
            } else {
                0
            });
            if !id.is_empty() {
                st.openers.borrow_mut().update(&id, &label, &program, args);
                st.openers.borrow_mut().set_icon(&id, icon);
                st.openers
                    .borrow_mut()
                    .set_archive_dialog(&id, archive_dialog);
                apply_default_exts(&st, &id, &exts);
                st.openers.borrow_mut().set_default_no_ext(&id, no_ext);
                st.openers.borrow_mut().set_used_exts(&id, &used);
                st.openers.borrow_mut().set_elevated(&id, elevated);
                st.openers.borrow_mut().set_ctx_menu(&id, ctx_mask);
                st.openers.borrow_mut().set_ctx_exts(&id, &ctx_exts);
                save_openers(&st);
            } else {
                let new_id = st.openers.borrow_mut().add(&label, &program, args);
                st.openers.borrow_mut().set_icon(&new_id, icon);
                st.openers
                    .borrow_mut()
                    .set_archive_dialog(&new_id, archive_dialog);
                apply_default_exts(&st, &new_id, &exts);
                st.openers.borrow_mut().set_default_no_ext(&new_id, no_ext);
                st.openers.borrow_mut().set_used_exts(&new_id, &used);
                st.openers.borrow_mut().set_elevated(&new_id, elevated);
                st.openers.borrow_mut().set_ctx_menu(&new_id, ctx_mask);
                st.openers.borrow_mut().set_ctx_exts(&new_id, &ctx_exts);
                save_openers(&st);
            }
            push_openers_ui(&w, &st);
        });
    }

    // ext: Open parent folder / Open terminal here -----
    {
        let st = state.clone();
        window.on_action_open_parent(move || {
            let paths = selected_paths(&st);
            // If there's a selection: open the parent of the first item.
            // Otherwise: open the parent of the current folder.
            let target = paths.first().cloned().unwrap_or_else(|| st.current_path());
            if let Err(err) = actions::open_parent(&target) {
                error!(error = %err, "open_parent failed");
            }
        });
    }
    terminals::install(window, &state);

    // ext: Copy path / Copy name -----
    {
        let st = state.clone();
        window.on_action_copy_path(move || {
            // The previewed file in a preview, the selection otherwise.
            let paths = preview::subject_paths(&st);
            // If several are selected, join them with a newline.
            let text = if paths.is_empty() {
                st.current_path().display().to_string()
            } else {
                paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if let Err(err) = actions::copy_to_clipboard(&text) {
                error!(error = %err, "copy_to_clipboard (path) failed");
            } else {
                info!(len = text.len(), "copied path(s)");
            }
        });
    }
    {
        let st = state.clone();
        window.on_action_copy_name(move || {
            let paths = preview::subject_paths(&st);
            let text = if paths.is_empty() {
                // No selection → name of the current folder.
                st.current_path()
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_default()
            } else {
                paths
                    .iter()
                    .filter_map(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.to_string())
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if let Err(err) = actions::copy_to_clipboard(&text) {
                error!(error = %err, "copy_to_clipboard (name) failed");
            } else {
                info!(len = text.len(), "copied name(s)");
            }
        });
    }

    // Copy: snapshot of the selected paths into the internal clipboard.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_copy(move || {
            if weak.upgrade().is_none() {
                return;
            }
            let paths = preview::subject_paths(&st);
            if paths.is_empty() {
                return;
            }
            // OS clipboard (Explorer / Wayland compositor) — best-effort.
            let shared = clipboard::write_files(&paths, false)
                .inspect_err(|err| debug!(error = %err, "clipboard write (copy) failed"))
                .is_ok();
            {
                let mut clip = st.clipboard.borrow_mut();
                clip.paths = paths;
                clip.op = Some(ClipOp::Copy);
                clip.shared = shared;
            }
            clear_cut_marks(&st.active_rows_model());
            info!(count = ?st.clipboard.borrow_mut().paths.len(), "copy");
        });
    }

    // Cut: same as Copy but with ClipOp::Cut + visual marking.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_cut(move || {
            if weak.upgrade().is_none() {
                return;
            }
            let paths = preview::subject_paths(&st);
            if paths.is_empty() {
                return;
            }
            // OS clipboard (Explorer / Wayland) — "cut" = move.
            let shared = clipboard::write_files(&paths, true)
                .inspect_err(|err| debug!(error = %err, "clipboard write (cut) failed"))
                .is_ok();
            {
                let mut clip = st.clipboard.borrow_mut();
                clip.paths = paths.clone();
                clip.op = Some(ClipOp::Cut);
                clip.shared = shared;
            }
            let cut_paths = paths.iter().cloned().collect();
            apply_cut_marks(&st.active_rows_model(), &cut_paths);
            info!(count = paths.len(), "cut");
        });
    }

    // Paste: prepares a PasteJob. Items without a name conflict are
    // resolved directly; those whose name is already taken open the
    // conflict popup (one at a time). The actual execution happens once everything is resolved.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_paste(move || {
            let Some(w) = weak.upgrade() else { return };
            if search::reject_ambiguous_destination(&w, &st) {
                return;
            }
            let cur = st.current_path();
            if cur.as_os_str().is_empty() {
                return;
            }
            // Priority to the OS clipboard (files copied/cut in
            // Explorer, Dolphin, or another app). Falls back to the
            // internal state if the clipboard doesn't contain files.
            let (paths, op) = match clipboard::read_files() {
                Some((paths, cut)) => (paths, Some(if cut { ClipOp::Cut } else { ClipOp::Copy })),
                None => {
                    let (paths, op, shared) = {
                        let clip = st.clipboard.borrow();
                        (clip.paths.clone(), clip.op, clip.shared)
                    };
                    // Text pasted into a folder becomes a new file. It wins
                    // over files this window copied only when the system
                    // clipboard had them and has been given something else
                    // since. Where it never had them, nothing tells which
                    // came last, so the files keep their priority.
                    if (op.is_none() || paths.is_empty() || shared)
                        && let Some(text) = actions::clipboard_text()
                    {
                        offer_text_file(&w, &st, &cur, text);
                        return;
                    }
                    (paths, op)
                }
            };
            let Some(op) = op else { return };
            if paths.is_empty() {
                return;
            }
            // A Cut pasted back into the folder its items already live in can
            // move nothing (each source would be skipped by `begin_paste`):
            // treat it as CANCELLING the cut rather than silently doing nothing.
            // Un-grey the rows now and drop the clipboard so the cancellation is
            // clean and no later paste keeps a stale move pending.
            if matches!(op, ClipOp::Cut)
                && paths.iter().all(|p| {
                    p.parent()
                        .is_some_and(|parent| ops::paths_equal(parent, &cur))
                })
            {
                clear_cut_marks(&st.active_rows_model());
                let mut clip = st.clipboard.borrow_mut();
                clip.paths.clear();
                clip.op = None;
                return;
            }
            begin_paste(&w, &st, op, cur, paths, None);
        });
    }
    // Live validation of the name typed in the conflict popup.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_paste_conflict_check(move |name: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            w.set_paste_conflict_name_taken(paste_name_invalid(&st, &name));
        });
    }
    // Answers the current conflict: merge or replace, keep both under the
    // typed name, or skip; and, when asked, the conflicts left the same way.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_paste_conflict_resolve(
            move |choice: i32, name: SharedString, apply_to_rest: bool| {
                let Some(w) = weak.upgrade() else { return };
                let choice = ConflictChoice::from_ui(choice);
                let name = name.to_string();
                if choice == ConflictChoice::KeepBoth && paste_name_invalid(&st, &name) {
                    // Safeguard: name taken/invalid → we don't close, we flag it again.
                    w.set_paste_conflict_name_taken(true);
                    return;
                }
                {
                    let mut guard = st.paste_job.borrow_mut();
                    if let Some(job) = guard.as_mut()
                        && let Some(src) = job.current.take()
                    {
                        resolve_conflict(&st, job, src, choice, Some(name));
                        if apply_to_rest {
                            job.apply_to_rest = Some(choice);
                        }
                    }
                }
                advance_paste(&w, &st);
            },
        );
    }
    // Cancels the whole paste operation (nothing has been executed yet).
    {
        let st = state.clone();
        window.on_paste_conflict_cancel(move || {
            *st.paste_job.borrow_mut() = None;
        });
    }
    // Cancels the ongoing long operation (raises the cooperative flag).
    {
        let st = state.clone();
        window.on_op_cancel(move |op_id: i32| {
            st.ops.cancel(op_id);
        });
    }
    // Creates or refreshes one operation's toast row (pushed from its worker).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_op_progress(move |row: OpProgress| {
            let Some(w) = weak.upgrade() else { return };
            upsert_op_row(&st.ops_model, row);
            refresh_ops_ui(&w, &st);
        });
    }
    // Closes one operation's toast, by hand or once its auto-dismiss fires.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_op_dismiss(move |op_id: i32| {
            let Some(w) = weak.upgrade() else { return };
            remove_op_row(&st, op_id);
            refresh_ops_ui(&w, &st);
        });
    }
    // End of a long operation: resets the state (from the thread, via invoke).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_op_finished(move |op_id: i32| {
            let Some(handle) = st.ops.finish(op_id) else {
                return; // unknown id: already released
            };
            let Some(w) = weak.upgrade() else { return };
            sync_op_busy(&w, &st);
            let completed_targets = std::mem::take(
                &mut *handle
                    .completed_targets
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            append_paths_to_manual_order(&st, &completed_targets);
            if let Some(insertion) = handle.manual_insertion.as_ref() {
                apply_manual_order_insertion(&st, insertion, &completed_targets);
            }
            // The items to highlight are handed to the upcoming re-listing: the
            // rows only exist once the views have been re-read. Operations
            // complete independently, so the last one to finish is the one
            // highlighted.
            if !handle.pending_focus.is_empty() {
                *st.focus_after_refresh.borrow_mut() = handle.pending_focus;
            }
            invalidate_thumbnail_paths(&st, &handle.thumbnail_invalidations);
            // The worker no longer needs its sources. Remove any virtual-file
            // staging tree before views are listed again.
            drop(handle.transient_cleanup);
            request_op_refresh(&w);
        });
    }

    // Duplicate: copies each selected row to a unique sibling
    // (background thread + progress bar).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_duplicate(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = selected_paths(&st);
            if paths.is_empty() {
                return;
            }
            let pairs: Vec<(PathBuf, PathBuf, Placement)> = paths
                .iter()
                .cloned()
                .zip(plan_unique_targets(&paths, |p| target_taken(&st, p)))
                .map(|(src, dst)| (src, dst, Placement::Free))
                .collect();
            let lang = st.snapshot_config().language;
            start_heavy_op(&w, &st, Heavy::Copy(pairs), lang, Vec::new(), None, None);
        });
    }

    // Rename selects the single-item editor or the batch preview. Exact source
    // paths are captured in AppState: a row
    // index can become stale if the watcher re-lists while the dialog is open.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_rename(move || {
            let Some(w) = weak.upgrade() else { return };
            // In a preview, the file it shows.
            if let Some(file) = st.with_tabs(|book| book.active_preview().map(Path::to_path_buf)) {
                let name: SharedString = file
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
                    .into();
                open_rename_popup(&w, &st, file, name, false);
                return;
            }
            let paths = selected_paths(&st);
            if paths.len() > 1 {
                bulk_rename::open(&w, &st, paths);
                return;
            }
            let rows = st.active_rows_model();
            let target = (0..rows.row_count())
                .find(|&i| rows.row_data(i).map(|r| r.selected).unwrap_or(false));
            let Some(idx) = target else { return };
            let Some(row) = rows.row_data(idx) else {
                return;
            };
            open_rename_popup(&w, &st, row_path(&row), row.name, row.is_dir);
        });
    }
    // Live check of the rename conflict (same spirit as paste).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_rename_check(move |name: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let status = st
                .rename_source
                .borrow()
                .as_deref()
                .map(|source| rename_name_status_now(&st, source, name.as_ref()))
                .unwrap_or(RenameNameStatus::Invalid);
            w.set_rename_conflict(status != RenameNameStatus::Valid);
            w.set_rename_replace_available(status == RenameNameStatus::ReplaceableFile);
            // Says WHICH problem blocks the rename: a name the filesystem
            // refuses is not a name somebody else already holds.
            let lang = st.snapshot_config().language;
            let availability = match status {
                RenameNameStatus::Valid => EntryNameAvailability::Available,
                RenameNameStatus::Invalid => EntryNameAvailability::Invalid,
                RenameNameStatus::Conflict | RenameNameStatus::ReplaceableFile => {
                    EntryNameAvailability::ExistingNonDirectory
                }
            };
            w.set_rename_name_error(name_error_text(lang, name.as_ref(), availability).into());
        });
    }
    // "Type-ahead" filter of the active view — SHARED with the
    // by-extension filter: the same keystrokes feed one OR the other depending
    // on whether the active tab's "extension filter" mode is on. -----
    //
    // Two ways in, and both end up in `edit_active_filter`. The bar edits the
    // whole text when it has the keyboard; single keystrokes come through
    // when the list has it instead and the bar is only showing the result.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_filter_set(move |text: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            edit_active_filter(&w, &st, |filter| {
                filter.clear();
                filter.push_str(text.as_ref());
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_filter_type(move |ch: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            edit_active_filter(&w, &st, |filter| filter.push_str(ch.as_ref()));
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_filter_backspace(move || {
            let Some(w) = weak.upgrade() else { return };
            edit_active_filter(&w, &st, |filter| {
                filter.pop();
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_filter_clear(move || {
            let Some(w) = weak.upgrade() else { return };
            // In extension mode: "close" = turn off the mode (hides the bar)
            // + clear it; otherwise clear the by-name type-ahead filter.
            if st.active_ext_filter_on() {
                st.with_tabs_mut(|b| {
                    let a = b.active;
                    b.tabs[a].ext_filter_on = false;
                    b.tabs[a].ext_filter.clear();
                });
            } else {
                st.filter.borrow_mut().clear();
            }
            let cur = st.current_path();
            refresh_listing(&w, &st, &cur);
            w.set_active_filter(st.filter.borrow().clone().into());
        });
    }
    // ----- Refreshes ALL panels (after a multi-view op: drag-drop…) -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_refresh_all(move || {
            let Some(w) = weak.upgrade() else { return };
            let _ = drain_thumbnail_invalidations(&st);
            // A file operation (copy/move/delete/trash/
            // duplicate/link/restore, or drop onto a folder) has modified the
            // CONTENTS of folders → their cached RECURSIVE mtime is stale. We
            // clear it, like F5, so the "folder modified date" column
            // recomputes on its own (otherwise F5 had to be pressed). Invisible: the
            // recompute is a separate background worker and thumbnails of
            // untouched paths still come from the LRU. No-op if the features
            // are off (empty caches).
            st.rmtime_cache.borrow_mut().clear();
            st.size_cache.borrow_mut().clear();
            refresh_all_panels(&w, &st);
            // The rows now exist, so a completed operation can point at its result.
            apply_focus_after_refresh(&w, &st);
        });
    }
    // File drag'n'drop between views -----
    // Drag start: ensures the grabbed row is selected in the SOURCE
    // view (if it wasn't, only it gets selected).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_file_drag_begin(move |src_panel: i32, row_idx: i32| -> bool {
            let Some(w) = weak.upgrade() else {
                return false;
            };
            w.set_file_drag_can_open(false);
            *st.folder_drag_path.borrow_mut() = None;
            // A previous drop menu may have been closed without choosing an action.
            // No new gesture should keep its stale frozen paths.
            *st.pending_file_drop.borrow_mut() = None;
            let src = src_panel.max(0) as usize;
            let changed_count = {
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(src) else {
                    return false;
                };
                let already = p
                    .rows_model
                    .row_data(row_idx.max(0) as usize)
                    .map(|r| r.selected)
                    .unwrap_or(false);
                if already {
                    None
                } else {
                    let (count, _) = selection_set_only(&p.rows_model, row_idx);
                    let active = p.tabs.active;
                    p.tabs.tabs[active].selection_anchor = row_idx;
                    p.tabs.tabs[active].cursor = row_idx;
                    Some(count)
                }
            };
            if let Some(count) = changed_count {
                // `sel-touch` activates the panel before starting the drag. The
                // footer and the Shift anchor must follow the implicit selection.
                if *st.active_panel.borrow() == src {
                    push_active_footer(&w, &st, count);
                }
            }
            let paths = panel_selected_paths(&st, src);
            let directory = single_directory_target(&paths);
            w.set_file_drag_can_open(directory.is_some());
            *st.folder_drag_path.borrow_mut() = directory;
            paths.iter().any(|path| favorite_target_exists(path))
        });
    }
    window.on_file_drag_action_for_modifiers(|control, shift| {
        crate::file_drag::DropAction::from_modifiers(control, shift) as i32
    });
    {
        let st = state.clone();
        window.on_folder_drag_cancelled(move || {
            *st.folder_drag_path.borrow_mut() = None;
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_folder_drag_dropped(
            move |panel: i32, gap: i32, zone: i32, group: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let path = st.folder_drag_path.borrow_mut().take();
                if let Some(path) = path {
                    open_directory_at_drop(&w, &st, path, panel, gap, zone, &group);
                }
            },
        );
    }
    // Real-time validation of the internal target. In the source view, the
    // `selected` flag allows an O(1) check of the common case (folder dropped onto itself).
    // Between two views, we compare paths to cover the same folder
    // displayed on both sides and a drop into a descendant.
    {
        let st = state.clone();
        window.on_file_drop_target_invalid(move |src_panel, target_panel, row, tab| {
            file_drop_target_invalid(&st, src_panel, target_panel, row, tab)
        });
    }
    {
        let st = state.clone();
        window.on_manual_order_gap_noop(move |panel, gap| {
            if panel < 0 || gap < 0 {
                return true;
            }
            manual_reorder_would_be_noop(&st, panel as usize, gap as usize)
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_manual_order_drop(move |source_panel, target_panel, gap| {
            let Some(window) = weak.upgrade() else { return };
            if source_panel < 0 || target_panel < 0 || gap < 0 {
                return;
            }
            let source_panel = source_panel as usize;
            let target_panel = target_panel as usize;
            if source_panel == target_panel {
                perform_manual_reorder(&window, &st, target_panel, gap as usize);
            } else {
                begin_cross_view_manual_move(
                    &window,
                    &st,
                    source_panel,
                    target_panel,
                    gap as usize,
                );
            }
        });
    }
    // Switches to NATIVE DRAG (OLE) when the cursor leaves the window during a
    // file drag → external applications receive the files as CF_HDROP.
    // Blocking (modal loop) until the
    // drop. Windows only; no-op elsewhere.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_start_native_drag(move |src_panel: i32| {
            let src = src_panel.max(0) as usize;
            let paths = panel_selected_paths(&st, src);
            #[cfg(windows)]
            {
                let weak = weak.clone();
                let st = st.clone();
                defer(move || {
                    let Some(w) = weak.upgrade() else { return };
                    release_native_drag_pointer(
                        &w,
                        w.get_file_drag_abs_x(),
                        w.get_file_drag_abs_y(),
                    );
                    if paths.is_empty() || !crate::winmsg::left_button_down() {
                        w.set_native_drag_active(false);
                        return;
                    }
                    let outcome = crate::winddrag::drag_files(&paths);
                    w.set_native_drag_active(false);
                    debug!(
                        count = paths.len(),
                        dropped = outcome.dropped,
                        "native OLE drag finished"
                    );
                    if !outcome.cleanup.is_empty() {
                        let lang = st.snapshot_config().language;
                        start_heavy_op(
                            &w,
                            &st,
                            Heavy::NativeMoveCleanup(outcome.cleanup),
                            lang,
                            Vec::new(),
                            None,
                            None,
                        );
                    } else if outcome.moved {
                        refresh_all_panels(&w, &st);
                    }
                });
            }
            #[cfg(not(windows))]
            {
                let _ = paths; // no native drag outside Windows (v1)
                if let Some(w) = weak.upgrade() {
                    w.set_native_drag_active(false);
                }
            }
        });
    }
    // Drop ONTO an executable: if the target row is a .exe/.cmd/.bat…,
    // we LAUNCH it with the dropped files as ARGUMENTS (instead of copying). The
    // Slint side sets file-drop-src/target/row BEFORE calling this callback; `true` =
    // launched (no menu). No-op → `false` (normal Copy/Move/Link menu).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_file_drop_onto_exec(move || -> bool {
            let Some(w) = weak.upgrade() else { return false };
            let target = w.get_file_drop_target_panel().max(0) as usize;
            let row = w.get_file_drop_target_row();
            let tab = w.get_file_drop_target_tab();
            let src = w.get_file_drop_src_panel();
            if file_drop_target_invalid(&st, src, target as i32, row, tab) {
                *st.pending_file_drop.borrow_mut() = None;
                return true;
            }
            let sources = if src < 0 {
                std::mem::take(&mut *st.external_drop_paths.borrow_mut())
            } else {
                panel_selected_paths(&st, src as usize)
            };
            if sources.is_empty() {
                *st.pending_file_drop.borrow_mut() = None;
                return false;
            }

            if tab < 0
                && row >= 0
                && let Some(exe) = panel_path_at_row(&st, target, row as usize)
                && is_drop_runnable(&exe)
            {
                // Don't launch on itself (the exe is part of the selection).
                let args: Vec<PathBuf> = sources
                    .iter()
                    .filter(|path| *path != &exe)
                    .cloned()
                    .collect();
                if !args.is_empty() {
                    *st.pending_file_drop.borrow_mut() = None;
                    match actions::run_with_files(&exe, &args) {
                        Ok(()) => info!(exe = %exe.display(), n = args.len(), "drop onto executable: run with args"),
                        Err(err) => error!(error = %err, "drop-onto-exe run failed"),
                    }
                    return true;
                }
            }

            let destination = if tab >= 0 {
                panel_tab_dir(&st, target, tab as usize).unwrap_or_default()
            } else if row >= 0 {
                panel_folder_at_row(&st, target, row as usize)
                    .unwrap_or_else(|| panel_dir(&st, target))
            } else {
                panel_dir(&st, target)
            };
            *st.pending_file_drop.borrow_mut() = if destination.as_os_str().is_empty() {
                None
            } else {
                Some(PendingFileDrop {
                    sources,
                    destination,
                })
            };
            false
        });
    }
    // Drop: executes the chosen action (0 move · 1 copy · 2 link) from the
    // source view to the target view's folder.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_file_drop_action(move |action: i32| {
            let Some(w) = weak.upgrade() else { return };
            let Some(PendingFileDrop {
                sources,
                destination: dst,
            }) = st.pending_file_drop.borrow_mut().take()
            else {
                return;
            };
            if sources.is_empty() || dst.as_os_str().is_empty() {
                return;
            }
            // Never drop a folder INTO itself or one of its
            // descendants (recursion), nor onto itself.
            let sources = filter_drop_sources(sources, &dst);
            if sources.is_empty() {
                return;
            }
            match action {
                0 => begin_paste(&w, &st, ClipOp::Cut, dst, sources, None), // move
                1 => begin_paste(&w, &st, ClipOp::Copy, dst, sources, None), // copy
                2 => {
                    // Link: symbolic link where allowed (both OSes), else a
                    // hard link / junction on the same volume (Windows). Sync
                    // (instant) → we refresh all views at the end. A failure
                    // (e.g. a cross-volume drop without Developer Mode, or a
                    // network share) is surfaced, not just logged.
                    let mut created = Vec::new();
                    let mut first_failure = None;
                    for src in &sources {
                        match ops::link_into(src, &dst) {
                            Ok(path) => created.push(path),
                            Err(err) => {
                                // Full reason (cross-volume, privilege, filesystem)
                                // goes to the log; the toast stays concise.
                                error!(error = %err, src = %src.display(), "link failed");
                                if first_failure.is_none() {
                                    first_failure = Some((src.clone(), err));
                                }
                            }
                        }
                    }
                    append_paths_to_manual_order(&st, &created);
                    invalidate_thumbnail_paths(&st, &created);
                    w.invoke_refresh_all();
                    if let Some((path, error)) = first_failure {
                        let lang = st.snapshot_config().language;
                        show_file_failure(&w, lang, "link_failed", &path, &error);
                    }
                }
                _ => {}
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_rename_confirmed(move |new_name: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let new = new_name.to_string();
            let Some(from) = st.rename_source.borrow().clone() else {
                return;
            };
            let old = from
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if new.is_empty() || new == old {
                return;
            }
            // Final safeguard: never overwrite an existing item (the UI already
            // blocks this; this protects against a race / a programmatic call).
            if rename_name_status_now(&st, &from, &new) != RenameNameStatus::Valid {
                warn!(name = %new, "rename: name conflicts, ignoring");
                return;
            }
            if rename_blocked_by_operation(&w, &st, &from) {
                *st.rename_source.borrow_mut() = None;
                return;
            }
            // The name ACTUALLY obtained (authoritative: the path returned by the OS), to
            // find the row again after re-sorting.
            let renamed_to = match ops::rename_in_place(&from, &new) {
                Ok(to) => {
                    info!(from = %from.display(), to = %to.display(), "renamed");
                    Some(to)
                }
                Err(err) => {
                    error!(error = %err, "rename failed");
                    report_rename_failure(
                        weak.clone(),
                        vec![from.clone()],
                        st.snapshot_config().language,
                        file_error_kind(&err),
                    );
                    None
                }
            };
            *st.rename_source.borrow_mut() = None;
            if let Some(to) = renamed_to.as_ref() {
                invalidate_thumbnail_paths(&st, &[from.clone(), to.clone()]);
                track_renamed_path(&w, &st, &from, to);
            }
            // Refresh EVERY panel, not just the active one, so other views on the
            // same folder show the rename immediately — harmonized with
            // delete/copy/move. Also clears the recursive-mtime cache.
            w.invoke_refresh_all();
            // Sorting may have moved the entry (sometimes off-screen): we
            // re-select it and bring it into view. A preview has no rows.
            if let Some(name) = renamed_to.and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            }) && st.with_tabs(TabBook::shows_listing)
            {
                focus_entry_by_name(&w, &st, &name);
            }
        });
    }
    // Forced replace: offered only for a file↔file conflict.
    // The core primitive uses the OS's atomic replace; no prior
    // `remove` that could lose both files.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_rename_force_replace(move |new_name: SharedString| -> bool {
            let Some(w) = weak.upgrade() else {
                return false;
            };
            let new = new_name.to_string();
            let Some(from) = st.rename_source.borrow().clone() else {
                return false;
            };
            if rename_name_status_now(&st, &from, &new) != RenameNameStatus::ReplaceableFile {
                warn!(name = %new, "rename force replace: target cannot be replaced");
                return false;
            }
            // The replaced file is touched as much as the renamed one.
            let replaced = from.with_file_name(&new);
            if rename_blocked_by_operation(&w, &st, &from)
                || rename_blocked_by_operation(&w, &st, &replaced)
            {
                return false;
            }
            let replaced_to = match ops::rename_in_place_replacing_file(&from, &new) {
                Ok(to) => {
                    info!(from = %from.display(), to = %to.display(), "renamed with replacement");
                    Some(to)
                }
                Err(err) => {
                    error!(error = %err, "rename force replace failed");
                    let mut candidates = vec![from.clone()];
                    if let Some(parent) = from.parent() {
                        candidates.push(parent.join(&new));
                    }
                    report_rename_failure(
                        weak.clone(),
                        candidates,
                        st.snapshot_config().language,
                        file_error_kind(&err),
                    );
                    None
                }
            };
            let Some(replaced_to) = replaced_to else {
                return false;
            };
            track_renamed_path(&w, &st, &from, &replaced_to);
            *st.rename_source.borrow_mut() = None;
            invalidate_thumbnail_paths(&st, &[from, replaced_to]);
            // Refresh every panel (see `on_rename_confirmed`).
            w.invoke_refresh_all();
            true
        });
    }
    // Live name check for New folder / New file. It
    // reuses exactly the same source of truth as Rename; the
    // shortcut/link modes keep their specific rules (derived name allowed).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_create_check(move |kind: i32, name: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            // A symlink names a plain entry in the current folder, so it is
            // judged like a new file and its reason reaches the field as the
            // user types, instead of the click doing nothing.
            if !matches!(kind, 0 | 1 | 3 | 4 | 5) {
                w.set_create_name_valid(true);
                w.set_create_conflict(false);
                // Clears whatever another mode had reported: a `.lnk` shortcut
                // appends its own extension and keeps its own rules, further
                // down.
                w.set_create_name_error(SharedString::new());
                return;
            }
            let cur = st.current_path();
            let trimmed = name.trim();
            // A reserved name is syntactically fine but already spoken for, so
            // it reads as a conflict just like an existing entry.
            let availability = entry_name_availability_now(&st, &cur, trimmed);
            let lang = st.snapshot_config().language;
            push_create_name_status(&w, lang, trimmed, availability);
        });
    }
    // Creation of a new folder / file / shortcut (empty-area popup) in
    // the active panel's current folder. `kind`: 0 = folder, 1 = file,
    // 2 = .lnk shortcut (Windows), 3 = link, 4 = registered document
    // (Windows), 5 = file holding pasted text.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_create_confirmed(
            move |kind: i32, name: SharedString, target: SharedString| -> bool {
                let Some(w) = weak.upgrade() else {
                    return false;
                };
                #[cfg(windows)]
                if kind == 4 {
                    return w.invoke_document_create_confirmed(name);
                }
                if search::reject_ambiguous_destination(&w, &st) {
                    return false;
                }
                let name = name.trim().to_string();
                let cur = st.current_path();
                let lang = st.snapshot_config().language;
                let created = if kind == 2 {
                    create_shortcut_entry(&w, lang, &cur, &name, target.trim())
                } else if kind == 3 {
                    create_link_entry(&w, lang, &cur, &name, target.trim())
                } else if name.is_empty() {
                    return false;
                } else {
                    // Final safeguard against an external navigation/change between the
                    // keystroke and the click. A creation never offers to replace.
                    let availability = entry_name_availability_now(&st, &cur, &name);
                    if availability != EntryNameAvailability::Available {
                        let lang = st.snapshot_config().language;
                        push_create_name_status(&w, lang, &name, availability);
                        return false;
                    }
                    // Kind 5 saves the clipboard text the popup was opened with.
                    let result = if kind == 5 {
                        ops::create_file_with_contents(
                            &cur,
                            &name,
                            w.get_create_content().as_bytes(),
                        )
                    } else {
                        ops::create_entry(&cur, &name, kind == 0)
                    };
                    match result {
                        Ok(p) => {
                            info!(path = %p.display(), kind, "created entry");
                            p.file_name().map(|n| n.to_string_lossy().into_owned())
                        }
                        Err(err) => {
                            error!(error = %err, "create entry failed");
                            // An entry may have appeared after the guard check. The popup
                            // stays open and then reflects the newly
                            // observed conflict; `create_entry` guarantees it is left intact.
                            let late = entry_name_availability_now(&st, &cur, &name);
                            if late != EntryNameAvailability::Available {
                                let lang = st.snapshot_config().language;
                                push_create_name_status(&w, lang, &name, late);
                            } else {
                                show_file_failure(
                                    &w,
                                    lang,
                                    "create_failed",
                                    &cur.join(&name),
                                    &err,
                                );
                            }
                            None
                        }
                    }
                };
                if let Some(created_name) = created {
                    reveal_created_entry(&w, &st, &cur, &created_name);
                    true
                } else {
                    w.invoke_refresh_all();
                    false
                }
            },
        );
    }
    // "Browse…" (shortcut popup): native picker → fills in the target and,
    // if the name is empty, pre-fills it from the target's name.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_create_browse_target(move || {
            let Some(w) = weak.upgrade() else { return };
            // Folder tab → folder picker; File tab → file
            // picker ("All files").
            let picked = if w.get_create_shortcut_folder() {
                openwith::browse_for_folder()
            } else {
                openwith::browse_for_target(st.snapshot_config().language)
            };
            if let Some(path) = picked {
                if w.get_create_name().trim().is_empty() {
                    // Pre-fills the name: folder name OR file name without extension.
                    let p = Path::new(&path);
                    let derived = if w.get_create_shortcut_folder() {
                        p.file_name()
                    } else {
                        p.file_stem()
                    };
                    if let Some(n) = derived {
                        w.set_create_name(n.to_string_lossy().into_owned().into());
                    }
                }
                w.set_create_target(path.into());
            }
        });
    }

    // Right-click in a panel's empty area → "background" menu.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_empty_right_clicked(move |x: f32, y: f32| {
            let Some(w) = weak.upgrade() else { return };
            // After deselection, targetless actions (Paste, copy path,
            // etc.) apply to the current folder.
            selection_set_all(&st.active_rows_model(), false);
            st.set_selection_anchor(-1);
            // Commands pinned to the view BACKGROUND (bit 4) — target the
            // current folder (e.g. "open a shell here").
            push_ctx_custom_entries(&w, &st, openers::CTX_BACKGROUND, &[]);
            terminals::push_menu_entries(&w, &st);
            w.set_ctx_custom_bg(true);
            // Shell menu of the CURRENT FOLDER "as an item":
            // exposes the full menus of archivers, shells, comparison tools…
            // where Windows's "background" menu is much sparser. A drive root
            // takes its background menu instead (see `shellmenu`).
            let cur = st.current_path();
            refresh_shell_menu(&w, &st, std::slice::from_ref(&cur));
            w.set_ctx_on_empty(true);
            w.set_ctx_menu_x(x);
            w.set_ctx_menu_y(y);
            arm_context_menu_navigation(&w);
            w.set_ctx_menu_open(true);
        });
    }

    // Deliveries from the trash workers. This single callback keeps the
    // native PathBufs until the UI thread and centralizes updating
    // the history, the notices, and the refresh.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_process_op_events(move || {
            let Some(w) = weak.upgrade() else { return };
            let events: Vec<OpDelivery> = {
                let mut queue = st
                    .op_deliveries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                queue.drain(..).collect()
            };
            // Annotation follow-ups are COLLECTED here and applied below, in a
            // single borrow. Two reasons, both real: the other arms re-enter
            // the interface — a restore asks every view to re-list — and a
            // listing needs the same store, so a borrow held across this loop
            // would meet itself. And borrowing per event would re-read the file
            // between two events of one batch, discarding what the previous
            // ones had just changed in memory.
            let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
            let mut gone: Vec<PathBuf> = Vec::new();
            let mut trashed: Vec<PathBuf> = Vec::new();
            let mut manual_added: Vec<PathBuf> = Vec::new();
            let mut refresh_after_restore = false;
            for event in events {
                match event {
                    OpDelivery::BulkRenamed {
                        op_id,
                        plan,
                        outcome,
                        lang,
                    } => {
                        bulk_rename::complete(&w, &st, op_id, plan, outcome, lang);
                    }
                    // The colour and the note are keyed by path, so they follow
                    // the item. Moving a folder carries what was annotated
                    // inside it.
                    OpDelivery::Moved { from, to } => {
                        moved.push((from, to));
                    }
                    // Nothing brings this one back, so its annotation goes with
                    // it — and everything that was annotated under it.
                    OpDelivery::PermanentlyDeleted(path) => {
                        gone.push(path);
                    }
                    OpDelivery::Replaced(path) => gone.push(path),
                    OpDelivery::Trashed(path) => {
                        trashed.push(path.clone());
                        *st.last_trashed.borrow_mut() = Some(path);
                    }
                    OpDelivery::RestoreFinished {
                        op_id,
                        original_path,
                        error,
                    } => {
                        if let Some(handle) = st.ops.finish(op_id) {
                            invalidate_thumbnail_paths(&st, &handle.thumbnail_invalidations);
                        }
                        sync_op_busy(&w, &st);
                        let lang = st.snapshot_config().language;
                        let name = original_path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| original_path.display().to_string());
                        if let Some(err) = error {
                            error!(
                                path = %original_path.display(),
                                error = ?err,
                                "restore from trash failed"
                            );
                            let reason = i18n::trash_error_message(lang, &err);
                            let message =
                                i18n::tr(lang, "trash_restore_failed").replace("{name}", &name);
                            show_notice(&w, format!("{message}: {reason}"));
                        } else {
                            if st.last_trashed.borrow().as_ref() == Some(&original_path) {
                                st.last_trashed.borrow_mut().take();
                            }
                            let message = i18n::tr(lang, "trash_restored").replace("{name}", &name);
                            notice(&w, message, NoticeKind::Success);
                            manual_added.push(original_path);
                            refresh_after_restore = true;
                        }
                    }
                }
            }
            if !trashed.is_empty()
                || !manual_added.is_empty()
                || !moved.is_empty()
                || !gone.is_empty()
            {
                update_folder_state(&st, |folder_state| {
                    let mut changed = false;
                    for path in &gone {
                        changed |= folder_state.forget(path);
                    }
                    for (from, to) in &moved {
                        changed |= folder_state.relocate(from, to);
                    }
                    changed |= folder_state.remove_paths(&trashed);
                    changed |= folder_state.append_paths(&manual_added);
                    changed
                });
            }
            if !moved.is_empty() || !gone.is_empty() {
                let mut annotations = annotations_for_update(&st);
                // Clearing comes FIRST, and the order is load-bearing. A move
                // onto an existing item reports both: the destination is
                // replaced, then the source arrives there. Renaming before
                // clearing would install the source's annotation and wipe it a
                // line later, losing what the user had written.
                for path in &gone {
                    annotations.forget(path);
                }
                for (from, to) in &moved {
                    annotations.rename(from, to);
                }
                // One operation reports item by item; the file is written once,
                // not per path. Cosmetic data: a failure is logged and never
                // interrupts the operation that just succeeded.
                save_annotations(&st, &annotations);
            }
            if refresh_after_restore {
                // Several views may be displaying the restored folder.
                w.invoke_refresh_all();
            }
        });
    }

    // Delete: move to trash (background thread + progress bar).
    // Windows + NETWORK volume: no trash → the deletion will be PERMANENT
    // (`ops::trash` switches to `permanent_delete`) → we confirm BEFORE,
    // like Explorer. `is_network_path` is a LOCAL (instant) check.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_delete(move || {
            let Some(w) = weak.upgrade() else { return };
            // In a preview, the file it shows.
            let paths = preview::subject_paths(&st);
            if paths.is_empty() {
                return;
            }
            // An item already in a trash cannot go back to one: deleting it is
            // permanent, so it gets the same confirmation as Shift+Delete.
            let in_trash = paths.iter().filter(|p| ops::is_in_trash(p)).count();
            if in_trash > 0 {
                w.set_delete_warning_from_trash(in_trash == paths.len());
                *st.delete_pending.borrow_mut() = paths;
                w.set_delete_warning_permanent(true);
                w.set_delete_warning_open(true);
                return;
            }
            if cfg!(windows)
                && paths
                    .iter()
                    .any(|p| favnyr_core::places::is_network_path(p))
            {
                *st.delete_pending.borrow_mut() = paths;
                w.set_delete_warning_from_trash(false);
                w.set_delete_warning_permanent(false);
                w.set_delete_warning_open(true);
                return;
            }
            let lang = st.snapshot_config().language;
            preview::leave_deleted(&w, &st, &paths);
            start_heavy_op(&w, &st, Heavy::Trash(paths), lang, Vec::new(), None, None);
        });
    }
    // Ctrl+Z (customizable) restores only the last deleted item,
    // and only if the active view still shows its original folder.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_restore_last_trashed(move || {
            let Some(w) = weak.upgrade() else { return };
            if shutdown::stopping(&st) {
                return;
            }
            let Some(original_path) = st.last_trashed.borrow().clone() else {
                return;
            };
            let current_path = st.current_path();
            let Some(original_parent) = original_path.parent() else {
                return;
            };
            if !ops::paths_equal(original_parent, &current_path) {
                return;
            }

            // Registered like any long operation, even though it shows no toast:
            // that is what keeps it mutually exclusive with the others.
            // Restoring is a single atomic move, so it offers no cancellation.
            // Restoring writes the item back to where it came from: that path is
            // claimed like any other destination. Moving it back is a single
            // atomic operation, so it offers no cancellation.
            let op_id = st.ops.register(OpHandle {
                cancel: None,
                pending_focus: Vec::new(),
                targets: vec![original_path.clone()],
                // The item comes back from the trash, outside every view.
                sources: Vec::new(),
                thumbnail_invalidations: vec![original_path.clone()],
                transient_cleanup: None,
                manual_insertion: None,
                completed_targets: Arc::new(Mutex::new(Vec::new())),
            });
            sync_op_busy(&w, &st);
            let deliveries = st.op_deliveries.clone();
            let weak = w.as_weak();
            std::thread::spawn(move || {
                let error = ops::restore_from_trash(&original_path).err();
                deliver_op_event(
                    &weak,
                    &deliveries,
                    OpDelivery::RestoreFinished {
                        op_id,
                        original_path,
                        error,
                    },
                );
            });
        });
    }
    // Shift+Delete: truly permanent deletion on both Windows AND Linux. The
    // combination is resolved by the configurable shortcut map; this
    // callback validates the selection before opening the same modal warning.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_delete_permanent(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = preview::subject_paths(&st);
            if paths.is_empty() {
                return;
            }
            w.set_delete_warning_from_trash(paths.iter().all(|p| ops::is_in_trash(p)));
            *st.delete_pending.borrow_mut() = paths;
            w.set_delete_warning_permanent(true);
            w.set_delete_warning_open(true);
        });
    }
    // Confirmation of the shared popup. We consume the selection frozen at
    // opening time: an asynchronous re-listing can't change the target. The explicit mode calls
    // `permanent_delete`; the network mode keeps the `trash` route, which performs
    // its permanent switch only for those Windows volumes.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_delete_warning_confirmed(move || {
            let Some(w) = weak.upgrade() else { return };
            let paths = std::mem::take(&mut *st.delete_pending.borrow_mut());
            if paths.is_empty() {
                return;
            }
            let lang = st.snapshot_config().language;
            preview::leave_deleted(&w, &st, &paths);
            let work = if w.get_delete_warning_permanent() {
                Heavy::PermanentDelete(paths)
            } else {
                Heavy::Trash(paths)
            };
            start_heavy_op(&w, &st, work, lang, Vec::new(), None, None);
        });
    }

    // Properties: the desktop's own dialog when it has one, Windows through the
    // shell, Linux through a file manager known to answer
    // `org.freedesktop.FileManager1` with a real dialog. Favnyr's panel
    // describes the item otherwise.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_action_properties(move || {
            let Some(w) = weak.upgrade() else { return };
            let Some(first) = preview::subject_paths(&st).first().cloned() else {
                return;
            };
            open_properties_for(&w, &st, &first);
        });
        {
            let weak = window.as_weak();
            window.on_prop_closed(move || {
                let Some(w) = weak.upgrade() else { return };
                properties::close(&w);
            });
        }
        {
            let weak = window.as_weak();
            window.on_prop_hash_start(move || {
                let Some(w) = weak.upgrade() else { return };
                let path = std::path::PathBuf::from(w.get_prop_path().as_str());
                properties::start_hashing(&w, &path);
            });
        }
        {
            let weak = window.as_weak();
            window.on_prop_hash_cancel(move || {
                let Some(w) = weak.upgrade() else { return };
                properties::cancel_hashing();
                w.set_prop_hashing(false);
            });
        }
        {
            let st = state.clone();
            let weak = window.as_weak();
            window.on_prop_expected_changed(move |typed: slint::SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let lang = st.snapshot_config().language;
                properties::compare_expected(&w, typed.as_str(), lang);
            });
        }
        // Permission changes. Unix only, which is also where the tab exists.
        #[cfg(unix)]
        {
            let st = state.clone();
            let weak = window.as_weak();
            window.on_prop_access_changed(move |class: i32, index: i32| {
                let Some(w) = weak.upgrade() else { return };
                let path = std::path::PathBuf::from(w.get_prop_path().as_str());
                let lang = st.snapshot_config().language;
                if let Err(reason) = properties::apply_access(
                    &w,
                    &path,
                    properties::access_class(class),
                    index,
                    lang,
                ) {
                    // The tab was repainted from disk before this point only
                    // on success, so what is shown still matches the file.
                    warn!(error = %reason, path = %path.display(), "permission change refused");
                    let msg = i18n::tr(lang, "prop_perm_failed").replace("{reason}", &reason);
                    notice(&w, msg, NoticeKind::Error);
                    properties::refresh_after_failure(&w, &path, lang);
                }
            });
        }
        #[cfg(unix)]
        {
            let st = state.clone();
            let weak = window.as_weak();
            window.on_prop_executable_changed(move |executable: bool| {
                let Some(w) = weak.upgrade() else { return };
                let path = std::path::PathBuf::from(w.get_prop_path().as_str());
                let lang = st.snapshot_config().language;
                if let Err(reason) = properties::apply_executable(&w, &path, executable, lang) {
                    warn!(error = %reason, path = %path.display(), "execute flag change refused");
                    let msg = i18n::tr(lang, "prop_perm_failed").replace("{reason}", &reason);
                    notice(&w, msg, NoticeKind::Error);
                    properties::refresh_after_failure(&w, &path, lang);
                }
            });
        }
    }

    // ----- Sort by clicking a header -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sort_clicked(move |col_id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            if st.active_manual_order() {
                return;
            }
            let Some(new_col) = SortColumn::from_code(&col_id) else {
                warn!(col = %col_id, "unknown sort column id");
                return;
            };
            st.with_tabs_mut(|book| {
                let a = book.active;
                let s = &mut book.tabs[a].sort;
                if s.column == new_col {
                    s.order = s.order.flip();
                } else {
                    let was_date = matches!(
                        s.column,
                        SortColumn::Modified | SortColumn::Created | SortColumn::Age
                    );
                    s.column = new_col;
                    s.order = SortOrder::Asc;
                    if let Some(secondary) = &mut s.secondary {
                        if secondary.column.same_field(new_col) {
                            secondary.column = if new_col == SortColumn::Name {
                                SortColumn::Modified
                            } else {
                                SortColumn::Name
                            };
                        }
                        if !was_date
                            && matches!(
                                new_col,
                                SortColumn::Modified | SortColumn::Created | SortColumn::Age
                            )
                        {
                            secondary.group_dates_by_day = true;
                        }
                    }
                }
                // sort-column / sort-asc will be pushed via update_panels_ui
                // in the refresh_listing that follows (see below).
                let _ = s;
            });
            let cur = st.current_path();
            if !cur.as_os_str().is_empty() {
                refresh_listing(&w, &st, &cur);
            }
            st.persist_workspace();
        });
    }

    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_secondary_sort_action(move |action: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            if st.active_manual_order() {
                return;
            }
            let changed = st.with_tabs_mut(|book| {
                let sort = &mut book.tabs[book.active].sort;
                match action.as_str() {
                    "enable" if sort.secondary.is_some() => false,
                    "toggle" | "enable" => {
                        sort.secondary = if sort.secondary.is_some() {
                            None
                        } else {
                            Some(SecondarySort {
                                column: if sort.column == SortColumn::Name {
                                    SortColumn::Modified
                                } else {
                                    SortColumn::Name
                                },
                                order: SortOrder::Asc,
                                group_dates_by_day: true,
                            })
                        };
                        true
                    }
                    "reverse" => {
                        if let Some(second) = &mut sort.secondary {
                            second.order = second.order.flip();
                            true
                        } else {
                            false
                        }
                    }
                    "day" => {
                        if let Some(second) = &mut sort.secondary {
                            second.group_dates_by_day = !second.group_dates_by_day;
                            true
                        } else {
                            false
                        }
                    }
                    code => {
                        let Some(column) = SortColumn::from_code(code) else {
                            return false;
                        };
                        if column.same_field(sort.column) {
                            return false;
                        }
                        if let Some(second) = &mut sort.secondary {
                            second.column = column;
                            true
                        } else {
                            false
                        }
                    }
                }
            });
            if changed {
                let path = st.current_path();
                if !path.as_os_str().is_empty() {
                    refresh_listing(&w, &st, &path);
                }
                st.persist_workspace();
            }
        });
    }

    // Grouping mode: header menu + Ctrl+G -----
    // The header menu and Ctrl+G first activate the target panel → `idx` is
    // the active panel. `refresh_listing` re-sorts (with the new group_mode read
    // from the active tab), applies the type-ahead filter, and preserves the selection.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_set_group_mode(move |idx: i32, mode: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let Some(gm) = GroupMode::from_code(&mode) else {
                warn!(mode = %mode, "unknown group mode");
                return;
            };
            let panel_idx = idx.max(0) as usize;
            let path = {
                let panels = st.panels.borrow();
                let Some(panel) = panels.get(panel_idx) else {
                    return;
                };
                panel.tabs.tabs[panel.tabs.active].current_path.clone()
            };
            if folder_state_now(&st).is_manual(&path) {
                return;
            }
            {
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(panel_idx) else {
                    return;
                };
                let a = p.tabs.active;
                p.tabs.tabs[a].group_mode = gm;
            }
            let cur = st.current_path();
            if !cur.as_os_str().is_empty() {
                refresh_listing(&w, &st, &cur);
            }
            st.persist_workspace();
        });
    }
    // Criterion the listing is split by, chosen or stepped to the next one.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_set_group_by(move |idx: i32, code: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let by = if code.as_str() == "none" {
                None
            } else if let Some(by) = GroupBy::from_code(&code) {
                Some(by)
            } else {
                warn!(code = %code, "unknown section criterion");
                return;
            };
            apply_group_by(&w, &st, idx, by);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_cycle_group_by(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let current = {
                let panels = st.panels.borrow();
                let Some(p) = panels.get(idx.max(0) as usize) else {
                    return;
                };
                p.tabs.tabs[p.tabs.active].group.by
            };
            apply_group_by(&w, &st, idx, GroupBy::after(current));
        });
    }
    // The two options of the split. Keeping folders apart changes the order,
    // so it lists again; a single open section only shapes the next expand.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_set_group_option(move |idx: i32, option: SharedString, value: bool| {
            let Some(w) = weak.upgrade() else { return };
            let relist = {
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(idx.max(0) as usize) else {
                    return;
                };
                let a = p.tabs.active;
                let tab = &mut p.tabs.tabs[a];
                match option.as_str() {
                    "single" => {
                        tab.group.single_open = value;
                        false
                    }
                    "folders" => {
                        if tab.group.folders_apart == value {
                            return;
                        }
                        tab.group.folders_apart = value;
                        tab.collapsed_sections = None;
                        true
                    }
                    _ => {
                        warn!(option = %option, "unknown section option");
                        return;
                    }
                }
            };
            if relist {
                let cur = st.current_path();
                if !cur.as_os_str().is_empty() {
                    refresh_listing(&w, &st, &cur);
                }
            } else {
                // Nothing to list again, but the menu shows the option's state
                // and reads it from the published view.
                update_panels_ui(&w, &st);
            }
            st.persist_workspace();
        });
    }
    // Collapsing or expanding sections rearranges the rows the panel already
    // holds: no listing, no disk access.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_section_toggle(move |idx: i32, index: i32| {
            let Some(w) = weak.upgrade() else { return };
            let (compact_icon_rows, item_spacing) = {
                let config = st.config.borrow();
                (
                    config.compact_icon_rows_in_preview,
                    config.view_item_spacing,
                )
            };
            let changed = {
                // Released with this block: the publication below reads the
                // folder state again.
                let folder_state = folder_state_now(&st);
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(idx.max(0) as usize) else {
                    return;
                };
                let keys: Vec<SectionKey> =
                    p.sections.borrow().iter().map(|s| s.key.clone()).collect();
                let Some(key) = usize::try_from(index)
                    .ok()
                    .and_then(|i| keys.get(i).cloned())
                else {
                    return;
                };
                let a = p.tabs.active;
                let colored_folders = colored_folders_of(&p.tabs.tabs[a], &folder_state);
                let tab = &mut p.tabs.tabs[a];
                let single_open = tab.group.single_open;
                fold_section(tab.collapsed_sections_mut(), keys, key, single_open);
                let listing = p.listing(colored_folders);
                replace_reordered_rows(p, listing, compact_icon_rows, item_spacing)
            };
            if changed {
                update_panels_ui(&w, &st);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_sections_set_all(move |idx: i32, collapse: bool| {
            let Some(w) = weak.upgrade() else { return };
            let (compact_icon_rows, item_spacing) = {
                let config = st.config.borrow();
                (
                    config.compact_icon_rows_in_preview,
                    config.view_item_spacing,
                )
            };
            let changed = {
                let folder_state = folder_state_now(&st);
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(idx.max(0) as usize) else {
                    return;
                };
                let keys: Vec<SectionKey> =
                    p.sections.borrow().iter().map(|s| s.key.clone()).collect();
                if keys.is_empty() {
                    return;
                }
                let a = p.tabs.active;
                let colored_folders = colored_folders_of(&p.tabs.tabs[a], &folder_state);
                let set = p.tabs.tabs[a].collapsed_sections_mut();
                set.clear();
                if collapse {
                    set.extend(keys);
                }
                let listing = p.listing(colored_folders);
                replace_reordered_rows(p, listing, compact_icon_rows, item_spacing)
            };
            if changed {
                update_panels_ui(&w, &st);
            }
        });
    }
    // Header under a content point, resolved on the model Slint already
    // holds, for the same reason as the row hit-test above it.
    {
        let weak = window.as_weak();
        window.on_panel_section_at_content_point(move |panel: i32, y: f32| -> i32 {
            if panel < 0 {
                return -1;
            }
            let Some(window) = weak.upgrade() else {
                return -1;
            };
            window
                .get_panels()
                .row_data(panel as usize)
                .map_or(-1, |view| section_at_content_y(&view.sections, y))
        });
    }
    // Extension filter — toggled from the columns menu: shows /
    // hides panel `idx`'s input bar (turning it off clears the text).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ext_filter_toggle(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let p = idx.max(0) as usize;
            let turned_on = {
                let mut panels = st.panels.borrow_mut();
                let Some(pn) = panels.get_mut(p) else { return };
                let a = pn.tabs.active;
                let t = &mut pn.tabs.tabs[a];
                t.ext_filter_on = !t.ext_filter_on;
                if !t.ext_filter_on {
                    t.ext_filter.clear();
                }
                t.ext_filter_on
            };
            // The two filters (name / extension) are MUTUALLY EXCLUSIVE: turning one on clears
            // the other → a single bar, a single keyboard stream.
            if turned_on {
                // Switching views restores a running search's query. Cancel it
                // first so it cannot revive the name filter being cleared here.
                search::clear(&st, p);
                st.filter.borrow_mut().clear();
            }
            *st.active_panel.borrow_mut() = p;
            switch_active_panel(&w, &st);
            w.set_active_filter(st.filter.borrow().clone().into());
        });
    }
    // Manual ordering belongs to the displayed directory. Sort and grouping
    // remain stored on the tab and are suspended while that directory is in
    // manual mode. Filters stay available and leave the stored order intact.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_manual_order_toggle(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let panel_idx = idx.max(0) as usize;
            let Some(current) = panel_folder(&st, panel_idx) else {
                return;
            };
            let (manual, has_order) = {
                let folder_state = folder_state_now(&st);
                (
                    folder_state.is_manual(&current),
                    folder_state
                        .order(&current)
                        .is_some_and(|order| !order.is_empty()),
                )
            };
            // Leaving the mode discards the order the folder was given, so
            // it is confirmed first whenever there is one to lose. Entering
            // it loses nothing and stays immediate.
            if has_order {
                w.set_manual_leave_panel(idx);
                w.set_manual_leave_open(true);
                return;
            }
            set_manual_order(&w, &st, panel_idx, &current, !manual);
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_manual_order_leave_confirmed(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let panel_idx = idx.max(0) as usize;
            if let Some(current) = panel_folder(&st, panel_idx) {
                set_manual_order(&w, &st, panel_idx, &current, false);
            }
        });
    }

    // : Tabs -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_tab_new(move || {
            let Some(w) = weak.upgrade() else { return };
            let default_display = TabDisplayDefaults::from(&*st.config.borrow());
            let inherited = st.new_view_path();
            let target = st.with_tabs_mut(|book| {
                book.open(inherited, default_display);
                let a = book.active;
                book.tabs[a].current_path.clone()
            });
            load_directory(&w, &st, &target, false);
        });
    }
    // Duplicate a tab (tab context menu): copy inserted right
    // after the targeted tab, in the targeted panel (may not be the active one).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_duplicate_tab(move |panel: i32, tab: i32| {
            let Some(w) = weak.upgrade() else { return };
            let p = (panel.max(0) as usize).min(st.panels.borrow().len().saturating_sub(1));
            let done = {
                let mut panels = st.panels.borrow_mut();
                panels[p].tabs.duplicate(tab.max(0) as usize)
            };
            if done {
                *st.active_panel.borrow_mut() = p;
                switch_active_panel(&w, &st);
            }
        });
    }
    // Scroll target of the tab bar (overflow): exact
    // geometric computation on the Rust side (`TabInfo` widths), returns the `content-x` in px.
    {
        let st = state.clone();
        window.on_panel_scroll_target(
            move |panel: i32, idx: i32, forward: bool, viewport_x: f32, view_w: f32| {
                tab_scroll_target(&st, panel.max(0) as usize, idx, forward, viewport_x, view_w)
            },
        );
    }
    // A folded group contributes one wheel destination without activating a member.
    {
        let st = state.clone();
        window.on_panel_tab_step(move |panel: i32, forward: bool| {
            tab_step(&st, panel.max(0) as usize, forward)
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_tab_closed(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            // Special case: if this is the active panel's last tab AND
            // there's > 1 panel, close the panel instead of refusing.
            let only_tab_left = st.with_tabs(|book| book.tabs.len() == 1);
            let multi_panel = st.panels.borrow().len() > 1;
            if only_tab_left && multi_panel {
                let active_panel = *st.active_panel.borrow();
                let closed_panel = {
                    let mut panels = st.panels.borrow_mut();
                    if active_panel >= panels.len()
                        || !st.layout.borrow_mut().remove_view(active_panel)
                    {
                        None
                    } else {
                        let closed = panels.remove(active_panel);
                        let mut a = st.active_panel.borrow_mut();
                        if *a >= panels.len() {
                            *a = panels.len() - 1;
                        }
                        Some(closed)
                    }
                };
                if let Some(panel) = closed_panel {
                    preview::return_to_source(&st, &panel);
                    remember_closed_panel(&st, panel);
                    w.set_closed_tabs_available(true);
                    switch_active_panel(&w, &st);
                    st.persist_workspace();
                }
                return;
            }
            // Standard case: close a tab among several.
            let closed_and_target: Option<(Tab, PathBuf)> = st.with_tabs_mut(|book| {
                if let Some(closed) = book.close(idx as usize) {
                    let a = book.active;
                    Some((closed, book.tabs[a].current_path.clone()))
                } else {
                    None
                }
            });
            if let Some((closed, p)) = closed_and_target {
                st.remember_closed_tab(closed);
                w.set_closed_tabs_available(true);
                if st.with_tabs(|book| book.group_page().is_some()) {
                    update_panels_ui(&w, &st);
                } else {
                    load_directory(&w, &st, &p, false);
                }
                st.persist_workspace();
            }
        });
    }
    tabs::ui::install(window, &state);

    // : Panels (split / close of the layout tree) -----
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_panel_split(move |dir: i32| {
            let Some(w) = weak.upgrade() else { return };
            let inherited = st.new_view_path();
            let default_display = TabDisplayDefaults::from(&*st.config.borrow());
            let new_active = {
                let mut panels = st.panels.borrow_mut();
                if panels.len() >= MAX_PANELS {
                    None
                } else {
                    let active = *st.active_panel.borrow();
                    let new_idx = panels.len();
                    let dir = if dir == 1 {
                        SplitDir::Column
                    } else {
                        SplitDir::Row
                    };
                    let split_ok = st
                        .layout
                        .borrow_mut()
                        .split_leaf(active, dir, new_idx, 0.5, false);
                    if split_ok {
                        // The new view inherits the columns AND the tab bar
                        // position of the source view (the chrome
                        // is duplicated, as the user expects on split).
                        let cols = panels[active].columns.clone();
                        let mode = panels[active].tab_bar_mode;
                        let mut panel = Panel::with_mode(inherited, cols, mode, default_display);
                        panel.tab_bar_restore_mode = panels[active].tab_bar_restore_mode;
                        panels.push(panel);
                        Some(new_idx)
                    } else {
                        None
                    }
                }
            };
            if let Some(idx) = new_active {
                *st.active_panel.borrow_mut() = idx;
                switch_active_panel(&w, &st);
            }
        });
    }
    // The position menu and visibility shortcut share the same mutation path.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_set_tab_bar_mode(move |panel: i32, mode: i32| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(panel.max(0) as usize) else {
                    return;
                };
                if !p.set_tab_bar_mode(mode) {
                    return;
                }
            }
            st.persist_workspace();
            update_panels_ui(&w, &st);
        });
    }
    // Vertical bar width set via the handle — persisted
    // per view. The view has already applied the LIVE resize; we store the
    // EFFECTIVE value (already clamped by the shared formula).
    {
        let st = state.clone();
        window.on_panel_vbar_resized(move |panel: i32, w: f32| {
            {
                let mut panels = st.panels.borrow_mut();
                let Some(p) = panels.get_mut(panel.max(0) as usize) else {
                    return;
                };
                p.vbar_user_w = w.clamp(110.0, 800.0);
            }
            st.persist_workspace();
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_panel_closed(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let idx = idx.max(0) as usize;
            let was_active = idx == *st.active_panel.borrow();
            if let Some(panel) = take_view(&st, idx) {
                if was_active {
                    preview::return_to_source(&st, &panel);
                }
                remember_closed_panel(&st, panel);
                w.set_closed_tabs_available(true);
                switch_active_panel(&w, &st);
                st.persist_workspace();
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_panel_clicked(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let idx = idx as usize;
            let changed = {
                let mut panels = st.panels.borrow_mut();
                let mut active = st.active_panel.borrow_mut();
                if idx < panels.len() && idx != *active {
                    panels[*active].tabs.reset_selection();
                    *active = idx;
                    true
                } else {
                    false
                }
            };
            if changed {
                // The type-ahead filter is specific to the active view → reset.
                st.filter.borrow_mut().clear();
                w.set_active_filter(SharedString::new());
                let failed = st.panels.borrow()[idx].listing_failed;
                if failed {
                    // The previous view's watcher must not refresh this view
                    // while its pending recovery or retry cooldown is retained.
                    st.watcher_gen.fetch_add(1, Ordering::SeqCst);
                    update_panels_ui(&w, &st);
                    recovery::retry_view(&w, &st, idx, true);
                } else {
                    switch_active_panel(&w, &st);
                }
            } else if idx == *st.active_panel.borrow() {
                recovery::retry_view(&w, &st, idx, true);
            }
        });
    }

    install_panel_cycle(window, state.layout.clone(), state.active_panel.clone());

    // Previews / thumbnails -----
    // Starts the scheduler's worker POOL for this application state.
    // The scheduler is already concurrency-safe (queue + `in_flight` under a mutex,
    // `take_next` skips an already-taken path, per-path wait/completion); the
    // heavy decoding runs outside the lock and never touches `AppState`. Going from
    // 1 to N threads therefore parallelizes the decoding without changing the logic.
    if state.thumb_scheduler.start_once() {
        let workers = thumb_worker_count();
        for _ in 0..workers {
            spawn_thumb_worker(state.thumb_scheduler.clone(), window.as_weak());
        }
        debug!(workers, "thumbnail pool started");
    }
    // The view publishes its exact viewport after every scroll/layout. The bridge
    // adjusts the rendered sub-model with an overscan screen, then re-prioritizes the
    // next thumbnail. No listing or folder scan is triggered.
    {
        let st = state.clone();
        let scheduler = state.thumb_scheduler.clone();
        window.on_panel_viewport_changed(
            move |panel: i32, top: f32, height: f32, grid: crate::ItemGrid| {
                if panel < 0 {
                    return top;
                }
                let layout = grid_from_ui(grid);
                let top = st
                    .panels
                    .try_borrow()
                    .ok()
                    .and_then(|panels| {
                        let panel = panels.get(panel as usize)?;
                        let old_grid = panel.sectioned_grid();
                        let old = panel.item_grid.replace(layout);
                        if old == layout {
                            return Some(top);
                        }
                        // The sections follow the new lattice before any
                        // geometry is read from it.
                        panel.relayout_sections();
                        let geometry = arranged_model_geometry(&*panel.rows_model, old_grid);
                        let anchor = geometry.capture_anchor(
                            panel.viewport_top.get(),
                            panel.viewport_height.get(),
                            0.0,
                            None,
                        );
                        Some(
                            arranged_model_geometry(&*panel.rows_model, panel.sectioned_grid())
                                .restore_top(anchor, top, height),
                        )
                    })
                    .unwrap_or(top);
                let top = st
                    .panels
                    .try_borrow()
                    .ok()
                    .and_then(|panels| {
                        panels
                            .get(panel as usize)
                            .and_then(|panel| panel.thumbnail_restore_top.take())
                    })
                    .unwrap_or(top);
                let (first, last) = update_panel_render_window(&st, panel as usize, top, height);
                scheduler.update_viewport(panel as usize, first, last);
                top
            },
        );
    }
    // All interactive uses (hover, click, drag, visible range) go
    // through this single hit-test on the rows' precomputed geometry.
    {
        let weak = window.as_weak();
        window.on_panel_item_at_content_point(
            move |panel: i32, x: f32, y: f32, grid: crate::ItemGrid| -> i32 {
                if panel < 0 {
                    return -1;
                }
                // Reading the model already exposed to Slint avoids borrowing `AppState`
                // during a synchronous notification from `VecModel::set_vec` (listings
                // apply their rows under a borrow_mut of the panels).
                let Some(window) = weak.upgrade() else {
                    return -1;
                };
                window
                    .get_panels()
                    .row_data(panel as usize)
                    .map(|view| match grid_from_ui(grid) {
                        Some(layout) => SectionedGrid {
                            layout,
                            spans: spans_from_rows(&view.sections),
                        }
                        .index_at(view.rows.row_count(), x, y)
                        .map_or(-1, |index| index as i32),
                        None => row_index_at_content_y(&view.rows, y),
                    })
                    .unwrap_or(-1)
            },
        );
    }
    window.on_grid_layout(|width, zoom, font, spacing, left| {
        grid_to_ui(GridLayout::fit(
            width,
            grid_image_size(zoom),
            font,
            spacing,
            left,
        ))
    });
    window.on_grid_item_rect(|grid, index| {
        grid_from_ui(grid)
            .filter(|_| index >= 0)
            .map(|layout| {
                let rect = layout.rect(index as usize);
                crate::ItemRect {
                    left: rect.left,
                    top: rect.top,
                    width: rect.width,
                    height: rect.height,
                }
            })
            .unwrap_or_default()
    });
    window.on_grid_insertion_gap(|grid, count, x, y, keep| {
        grid_from_ui(grid)
            .and_then(|layout| layout.insertion_gap(count.max(0) as usize, x, y, keep))
            .map_or(-1, |index| index as i32)
    });
    folder_stats::connect(window, &state);
    // Background worker for image metadata — same pattern.
    if let Some(rx) = state.imgmeta_rx.borrow_mut().take() {
        spawn_imgmeta_worker(rx, state.imgmeta_gen.clone(), window.as_weak());
    }
    // Image metadata ready (pushed by the worker): cache + apply it to the
    // rows at the matching path.
    {
        let st = state.clone();
        window.on_imgmeta_ready(
            move |panel_idx: i32,
                  row_idx: i32,
                  path: SharedString,
                  resolution: SharedString,
                  depth: SharedString,
                  mtime: SharedString| {
                let key = path.to_string();
                let mtime = mtime.parse::<i64>().unwrap_or(0);
                st.imgmeta_cache.borrow_mut().insert(
                    key.clone(),
                    (mtime, resolution.to_string(), depth.to_string()),
                );
                let target = PathBuf::from(&key);
                let panels = st.panels.borrow();
                let Some(panel) = usize::try_from(panel_idx)
                    .ok()
                    .and_then(|index| panels.get(index))
                else {
                    return;
                };
                let Some(row_index) = usize::try_from(row_idx).ok() else {
                    return;
                };
                let model = &panel.rows_model;
                let Some(mut row) = model.row_data(row_index) else {
                    return;
                };
                // A watcher/re-sort can recycle the index while reading:
                // the full path remains authoritative before any mutation.
                if row.resolution.is_empty() && row_path(&row) == target {
                    row.resolution = resolution.clone();
                    row.depth = depth.clone();
                    model.set_row_data(row_index, row);
                }
            },
        );
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_set_item_arrangement(move |idx, grid| {
            let Some(w) = weak.upgrade() else { return };
            {
                let mut panels = st.panels.borrow_mut();
                let Some(panel) = usize::try_from(idx)
                    .ok()
                    .and_then(|index| panels.get_mut(index))
                else {
                    return;
                };
                let tab = &mut panel.tabs.tabs[panel.tabs.active];
                let arrangement = if grid {
                    ItemArrangement::Grid
                } else {
                    ItemArrangement::List
                };
                if tab.item_arrangement == arrangement {
                    return;
                }
                tab.item_arrangement = arrangement;
                if !grid && tab.preview != (tab.zoom >= THUMB_ZOOM) {
                    tab.zoom = if tab.preview {
                        st.config.borrow().default_thumbnail_zoom
                    } else {
                        LIST_DEFAULT_ZOOM
                    };
                }
                let (preview, zoom) = (tab.preview, tab.zoom);
                let config = st.config.borrow();
                refresh_panel_visuals(
                    panel,
                    preview,
                    zoom,
                    config.compact_icon_rows_in_preview,
                    config.view_item_spacing,
                );
            }
            update_panels_ui(&w, &st);
            request_thumbnails(&st);
            request_imgmeta(&st);
        });
    }
    // Enabling previews applies the configured size. Turning them off keeps
    // the grid size, while the list returns to its compact icon rows.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_toggle_preview_mode(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let idx = idx as usize;
            let (compact, item_spacing, default_zoom) = {
                let config = st.config.borrow();
                (
                    config.compact_icon_rows_in_preview,
                    config.view_item_spacing,
                    config.default_thumbnail_zoom,
                )
            };
            let preview_now = {
                let mut panels = st.panels.borrow_mut();
                if idx >= panels.len() {
                    return;
                }
                let active = panels[idx].tabs.active;
                let (preview, zoom) = {
                    let t = &mut panels[idx].tabs.tabs[active];
                    t.preview = !t.preview;
                    // The button toggles between the list/thumbnail default levels.
                    if t.item_arrangement == ItemArrangement::List {
                        t.zoom = if t.preview {
                            default_zoom
                        } else {
                            LIST_DEFAULT_ZOOM
                        };
                    } else if t.preview {
                        t.grid_zoom = Some(default_zoom);
                    }
                    (t.preview, t.zoom)
                };
                refresh_panel_visuals(&panels[idx], preview, zoom, compact, item_spacing);
                preview
            };
            update_panels_ui(&w, &st);
            request_thumbnails(&st);
            // Turning on Previews is when thumbnails matter: it's
            // when we warn (once) if `ffmpeg` is missing for video (Linux).
            if preview_now {
                maybe_warn_ffmpeg_missing(&w, &st);
            }
        });
    }
    // Feedback reads the final level after the synchronous zoom callback.
    {
        let st = state.clone();
        window.on_zoom_label(move |idx| {
            let panels = st.panels.borrow();
            let Some(panel) = usize::try_from(idx).ok().and_then(|idx| panels.get(idx)) else {
                return SharedString::default();
            };
            let tab = &panel.tabs.tabs[panel.tabs.active];
            let level = if tab.item_arrangement == ItemArrangement::Grid {
                tab.grid_zoom.unwrap_or(GRID_DEFAULT_ZOOM)
            } else {
                tab.zoom
            };
            i18n::tr(st.config.borrow().language, "thumbnail_zoom_feedback")
                .replace("{level}", &level.to_string())
                .replace("{max}", &MAX_ZOOM.to_string())
                .into()
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_default_thumbnail_zoom_changed(move |zoom| {
            let zoom = zoom.clamp(MIN_THUMBNAIL_ZOOM, MAX_THUMBNAIL_ZOOM);
            st.persist_config(|config| config.default_thumbnail_zoom = zoom);
            if let Some(w) = weak.upgrade() {
                w.set_default_thumbnail_zoom(zoom);
            }
        });
    }
    // Entry zoom (Ctrl+wheel): adjusts the level of panel `idx`'s
    // active tab, derives the thumbnail mode from it, and recomputes in memory the
    // useful geometry/resolution without re-reading the folder.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_zoom_view(
            move |idx: i32,
                  delta: i32,
                  top: f32,
                  width: f32,
                  height: f32,
                  pointer_x: f32,
                  pointer_y: f32| {
                let Some(w) = weak.upgrade() else {
                    return top.max(0.0);
                };
                let idx = idx as usize;
                let grid_top = {
                    let mut panels = st.panels.borrow_mut();
                    panels
                        .get_mut(idx)
                        .filter(|panel| {
                            panel.tabs.tabs[panel.tabs.active].item_arrangement
                                == ItemArrangement::Grid
                        })
                        .map(|panel| {
                            zoom_grid(
                                panel,
                                &st.config.borrow(),
                                delta,
                                top,
                                width,
                                height,
                                (pointer_x, pointer_y),
                            )
                        })
                };
                if let Some(top) = grid_top {
                    let (first, last) = update_panel_render_window(&st, idx, top, height);
                    st.thumb_scheduler.update_viewport(idx, first, last);
                    update_panels_ui(&w, &st);
                    return top;
                }
                let crossed_mode;
                {
                    let mut panels = st.panels.borrow_mut();
                    if idx >= panels.len() {
                        return top.max(0.0);
                    }
                    let active = panels[idx].tabs.active;
                    let t = &mut panels[idx].tabs.tabs[active];
                    let new_zoom = (t.zoom + delta).clamp(MIN_ZOOM, MAX_ZOOM);
                    if new_zoom == t.zoom {
                        return top.max(0.0); // already at the bounds → nothing to do
                    }
                    let was_preview = t.preview;
                    t.zoom = new_zoom;
                    t.preview = new_zoom >= THUMB_ZOOM;
                    crossed_mode = t.preview != was_preview;
                }
                let (compact, item_spacing) = {
                    let config = st.config.borrow();
                    (
                        config.compact_icon_rows_in_preview,
                        config.view_item_spacing,
                    )
                };
                {
                    let panels = st.panels.borrow();
                    if let Some(panel) = panels.get(idx) {
                        let tab = &panel.tabs.tabs[panel.tabs.active];
                        // Captures the anchor on the old geometry and performs the
                        // relayout in the SAME pass over the rows. A single visible
                        // selection takes priority; otherwise the row under the pointer, then
                        // the viewport's center. No listing or disk access.
                        let anchored_top = zoom_panel_visuals(
                            panel,
                            tab.preview,
                            tab.zoom,
                            compact,
                            item_spacing,
                            crossed_mode,
                            ZoomViewport {
                                top,
                                height,
                                pointer_y,
                            },
                        );
                        // The final geometry is already available: publishing its
                        // visible range before even returning control prevents a
                        // worker from picking up a stale priority job during the
                        // very short interval preceding the Slint callback.
                        let (first, end) = row_range_for_content_span(
                            &*panel.rows_model,
                            anchored_top,
                            anchored_top + height.max(0.0),
                        );
                        if first < end {
                            st.thumb_scheduler.update_viewport(
                                idx,
                                first as i32,
                                end.saturating_sub(1) as i32,
                            );
                        } else {
                            st.thumb_scheduler.update_viewport(idx, -1, -1);
                        }
                        drop(panels);
                        update_panels_ui(&w, &st);
                        if crossed_mode {
                            request_thumbnails(&st);
                        }
                        return anchored_top;
                    }
                }
                top.max(0.0)
            },
        );
    }
    // Shows / hides hidden files for panel `idx`'s active tab
    //. The button calls `activate` beforehand → `idx` is the panel
    // active one, so `refresh_listing` (which honors the type-ahead filter and preserves
    // the selection) targets the right panel.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_toggle_show_hidden(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let idx = idx as usize;
            let path = {
                let mut panels = st.panels.borrow_mut();
                if idx >= panels.len() {
                    return;
                }
                let active = panels[idx].tabs.active;
                let t = &mut panels[idx].tabs.tabs[active];
                t.show_hidden = !t.show_hidden;
                t.current_path.clone()
            };
            refresh_listing(&w, &st, &path);
        });
    }
    // Thumbnail ready (pushed by the worker): we cache it + apply it
    // to the row(s) at the matching path, in preview panels.
    {
        let st = state.clone();
        window.on_thumb_ready(move |path, serial, img, remote| {
            let key = path.to_string();
            let target = PathBuf::from(&key);
            let locations = st.thumb_scheduler.in_flight_locations(&target, serial);
            if locations.is_empty() {
                // The path was invalidated or superseded while decoding. Never
                // let an old generation repopulate the cache under a reused name.
                st.thumb_scheduler.complete(&target, serial);
                return;
            }
            if let Some(resolution) = st.thumb_scheduler.take_probe_result(&target, serial) {
                let requests = ambiguous::apply(
                    &st.panels.borrow(),
                    &st.thumb_cache,
                    &st.config.borrow(),
                    &target,
                    &locations,
                    resolution,
                );
                st.thumb_scheduler.complete(&target, serial);
                if !requests.is_empty() {
                    st.thumb_scheduler.merge_pending(requests);
                }
                return;
            }
            if !remote && img.size().width == 0 {
                st.thumb_cache.borrow_mut().mark_failed(key);
                st.thumb_scheduler.complete(&target, serial);
                return;
            }
            if !remote {
                st.thumb_cache.borrow_mut().put(key.clone(), img.clone());
            } else {
                st.thumb_cache.borrow_mut().remove_path(&target);
            }
            let panels = st.panels.borrow();
            let mut needs_layout = false;
            for location in locations {
                let Some(panel) = panels.get(location.panel) else {
                    continue;
                };
                let tab = &panel.tabs.tabs[panel.tabs.active];
                if !tab.preview {
                    continue;
                }
                let model = &panel.rows_model;
                let Some(mut row) = model.row_data(location.row) else {
                    continue;
                };
                // The index may have been recycled by a watcher: the path remains
                // authoritative. A row outside the window keeps only the LRU.
                if row.rendered && row_path(&row) == target {
                    if remote {
                        row.content_remote = true;
                        row.thumbnail = Image::default();
                    } else if !row.content_remote && row.thumbnail.size().width == 0 {
                        needs_layout |= ambiguous::can_promote(&row) && !row.preview_capable;
                        row.thumbnail = img.clone();
                    } else {
                        continue;
                    }
                    model.set_row_data(location.row, row);
                }
            }
            drop(panels);
            if needs_layout && !st.thumb_layout_pending.replace(true) {
                let state = st.clone();
                slint::Timer::single_shot(Duration::from_millis(16), move || {
                    state.thumb_layout_pending.set(false);
                    promote_cached_previews(&state);
                });
            }
            // The worker waits for this acknowledgment before choosing the next job:
            // a scroll that happened during the decoding can therefore re-prioritize the
            // queue before the next thumbnail is started.
            st.thumb_scheduler.complete(Path::new(&key), serial);
        });
    }

    // ----- Column resizing: PER PANEL -----
    // The panel has already applied the widths locally (Slint in-out
    // property); we remember them on the Rust side so they survive
    // model rebuilds (navigation, sort, split, panel switch).
    {
        let st = state.clone();
        // End of a column resize: stores its width
        // per panel (survives model rebuilds). Uniform for any
        // resizable column (name/path/size/modified/ext/resolution/depth).
        window.on_panel_column_resized(move |idx: i32, id: SharedString, width: f32| {
            let mut panels = st.panels.borrow_mut();
            if let Some(p) = panels.get_mut(idx as usize) {
                set_col_width(&mut p.columns, &id, width);
            }
        });
    }
    // check/uncheck a column (right-click header → menu).
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_column_toggle(move |idx: i32, id: SharedString, visible: bool| {
            let Some(w) = weak.upgrade() else { return };
            let id = id.to_string();
            {
                let mut panels = st.panels.borrow_mut();
                if let Some(p) = panels.get_mut(idx as usize) {
                    // The "name" anchor column is never hideable.
                    if id != "name"
                        && let Some(c) = p.columns.iter_mut().find(|c| c.id == id)
                    {
                        c.visible = visible;
                    }
                }
            }
            update_panels_ui(&w, &st);
            // resolution/depth column enabled → computes the missing image
            // metadata (no-op if no relevant column is visible).
            request_imgmeta(&st);
            st.persist_workspace();
        });
    }
    // Reordering a column by drag-and-drop.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_column_moved(move |idx: i32, id: SharedString, delta: i32| {
            let Some(w) = weak.upgrade() else { return };
            let id = id.to_string();
            {
                let mut panels = st.panels.borrow_mut();
                if let Some(p) = panels.get_mut(idx as usize) {
                    reorder_column_by_delta(&mut p.columns, &id, delta as f32);
                }
            }
            update_panels_ui(&w, &st);
            st.persist_workspace();
        });
    }

    // App version (displayed in the Settings header).
    window.set_app_version(env!("CARGO_PKG_VERSION").into());

    // Web addresses of the About page. A click names one by its index, so
    // nothing else can be opened from there.
    let about_links = about_links();
    window.set_about_links(ModelRc::new(VecModel::from(
        about_links
            .iter()
            .map(|link| SharedString::from(link.as_str()))
            .collect::<Vec<_>>(),
    )));
    window.on_open_about_link(move |index| {
        let Some(link) = usize::try_from(index).ok().and_then(|i| about_links.get(i)) else {
            return;
        };
        if let Err(err) = actions::open_web_address(link) {
            error!(error = %err, "opening an About link failed");
        }
    });

    // ----- XDG paths (informational in the Settings panel) -----
    window.set_config_dir_path(paths::config_path().display().to_string().into());
    window.set_data_dir_path(paths::data_dir().display().to_string().into());
    window.set_cache_dir_path(paths::cache_dir().display().to_string().into());
    // Windows: `config_dir() == data_dir()` (%APPDATA%\favnyr) → `config.toml`
    // lives in the Data dir, so the "Configuration file" row is
    // redundant and hidden. Linux: separate folders → row kept.
    window.set_config_path_redundant(paths::config_dir() == paths::data_dir());

    // Open an XDG folder in the OS's file manager (xdg-open). For config,
    // we open the **folder** (not the toml file) to stay consistent with
    // the other two entries.
    window.on_open_config_dir(|| {
        if let Err(err) = actions::open_path(&paths::config_dir()) {
            error!(error = %err, "xdg_open(config_dir) failed");
        }
    });
    window.on_open_data_dir(|| {
        if let Err(err) = actions::open_path(&paths::data_dir()) {
            error!(error = %err, "xdg_open(data_dir) failed");
        }
    });
    window.on_open_cache_dir(|| {
        if let Err(err) = actions::open_path(&paths::cache_dir()) {
            error!(error = %err, "xdg_open(cache_dir) failed");
        }
    });

    tabs::drag::install(window, &state);
    tabs::ipc::install(window, &state);

    // Resizing a splitter -----
    // `frac` = the pointer's absolute position as a fraction [0,1] of the container along
    // the split axis. We convert it to a ratio local to the split via the area computed
    // from the tree, then adjust the node. This absolute computation requires
    // no snapshot and doesn't accumulate drift.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_splitter_resized(move |idx: i32, frac: f32| {
            let Some(w) = weak.upgrade() else { return };
            let geom = current_geom(&st);
            let Some(sp) = geom.splitters.get(idx as usize) else {
                return;
            };
            let (area_start, area_len) = match sp.dir {
                SplitDir::Row => (sp.area.x, sp.area.w),
                SplitDir::Column => (sp.area.y, sp.area.h),
            };
            if area_len <= f32::EPSILON {
                return;
            }
            let ratio =
                ((frac - area_start) / area_len).clamp(MIN_SPLIT_RATIO, 1.0 - MIN_SPLIT_RATIO);
            let path = sp.path.clone();
            let changed = st
                .layout
                .borrow_mut()
                .set_ratio(&path, ratio, MIN_SPLIT_RATIO);
            if changed {
                // Resizing by hand writes over the very sizes the way back
                // would restore, so it stops being offered.
                let was_armed = st.equalize_undo.borrow().is_some();
                *st.equalize_undo.borrow_mut() = None;
                push_geometry_inplace(&w, &st);
                if was_armed {
                    w.set_equalize_undone(false);
                }
            }
        });
    }

    // Even out the views a separator governs — or the whole layout, when the
    // request comes from the menu or a shortcut, which aim at no separator.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_equalize_views(move |idx: i32| {
            let Some(w) = weak.upgrade() else { return };
            let geom = current_geom(&st);
            // The tree is flattened over the unit square, so the root governs
            // it whole; any other separator governs the area recorded on it.
            let (path, area) = if idx < 0 {
                (NodePath::new(), UNIT_AREA)
            } else {
                match geom.splitters.get(idx as usize) {
                    Some(sp) => (sp.path.clone(), sp.area),
                    None => return,
                }
            };
            // Read the way back BEFORE holding the tree: looking it up needs
            // the tree too, and the edit below holds it mutably.
            let back = equalize_undo_for(&st, &path);
            let restored;
            let taken = {
                // ONE borrow for the whole edit. Evening out takes the tree
                // mutably and the ratios it wrote are read back through the
                // same guard: a second `borrow()` while the first is alive is a
                // run-time panic, which the compiler does not catch.
                let mut layout = st.layout.borrow_mut();
                restored = back.is_some_and(|before| layout.restore_ratios(&path, &before));
                if restored {
                    None
                } else {
                    layout.equalize(&path, area, LAYOUT_GAP, MIN_SPLIT_RATIO)
                }
            };
            if let Some((before, after)) = taken {
                // What a second double-click here will put back.
                *st.equalize_undo.borrow_mut() = Some((path, before, after));
            } else if restored {
                *st.equalize_undo.borrow_mut() = None;
            }
            // Neither: the views were already even. An older way back, taken
            // somewhere else in the tree, is left standing.
            push_geometry_inplace(&w, &st);
            push_equalize_state(&w, &st);
        });
    }

    // A view released OUTSIDE the window leaves for a window of its own, with
    // all its tabs.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_torn_off(move |src: i32, abs_x: f32, abs_y: f32| {
            let Some(w) = weak.upgrade() else { return };
            if !dropped_outside(&w, abs_x, abs_y) {
                return;
            }
            let at = window_logical_to_screen(&w, abs_x, abs_y);
            if tear_off_view(&st, src.max(0) as usize, at) {
                switch_active_panel(&w, &st);
                st.persist_workspace();
            }
        });
    }

    // Reposition whole views through the tree only. Panel indices and their
    // models stay stable, including every tab, selection and navigation history.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_view_dropped(move |source: i32, target: i32, zone: i32| {
            let Some(w) = weak.upgrade() else { return };
            let n = st.panels.borrow().len();
            if source < 0 || target < 0 || source as usize >= n || target as usize >= n {
                return;
            }
            let (source, target) = (source as usize, target as usize);
            let changed = match zone {
                1 => st.layout.borrow_mut().swap_views(source, target),
                2..=5 => st.layout.borrow_mut().move_view_beside(
                    source,
                    target,
                    if zone >= 4 {
                        SplitDir::Column
                    } else {
                        SplitDir::Row
                    },
                    zone == 2 || zone == 4,
                ),
                _ => false,
            };
            if changed {
                // A center swap preserves proportions. An edge move changes
                // the tree shape, so old equalize ratios no longer apply.
                if zone != 1 {
                    *st.equalize_undo.borrow_mut() = None;
                }
                push_geometry_inplace(&w, &st);
                push_equalize_state(&w, &st);
            }
        });
    }

    // : Named workspaces -----
    //
    // IMPORTANT: all these callbacks are triggered from an element of the
    // `workspaces` list (click on a row, on an icon, or submitting the
    // rename TextInput). But they modify Slint models
    // (`set_workspaces` via refresh_workspaces_ui, `set_panels` via
    // refresh_listing) — recreating the model DESTROYS the element whose callback
    // is currently executing → "Recursion detected".
    //
    // So we defer the work via `slint::Timer::single_shot(0, …)`: it
    // runs on the next event-loop tick, outside the item's callback.
    // (`invoke_from_event_loop` isn't usable here since it requires `Send`,
    // incompatible with `AppState` = `Rc<RefCell<…>>`.)
    refresh_workspaces_ui(window, &state);
    // Live validation of the "Workspace name" field. Names are compared after
    // trimming and case-insensitively: "Project" and "project" would be
    // impossible to properly distinguish in the title and the dirty indicator.
    {
        let weak = window.as_weak();
        window.on_ws_name_check(move |name: SharedString| {
            if let Some(w) = weak.upgrade() {
                w.set_ws_name_taken(workspace_name_exists(name.as_str()));
            }
        });
    }
    // Reopens the last tab actually closed in the panel whose dead
    // zone opened the menu. Transfers/tear-offs never go through
    // the history and therefore can't be accidentally duplicated.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_reopen_last_closed_tab(move |panel: i32| {
            let Some(w) = weak.upgrade() else { return };
            let Some(saved) = st.pop_closed_tab() else {
                w.set_closed_tabs_available(false);
                return;
            };
            let restored = tab_from_state(saved);
            let target = restored.current_path.clone();
            let panel = {
                let mut panels = st.panels.borrow_mut();
                let panel = (panel.max(0) as usize).min(panels.len().saturating_sub(1));
                let tabs = &mut panels[panel].tabs;
                tabs.insert_tab_at(tabs.tabs.len(), restored);
                panel
            };
            *st.active_panel.borrow_mut() = panel;
            w.set_closed_tabs_available(st.has_closed_tabs());
            load_directory(&w, &st, &target, false);
            st.persist_workspace();
        });
    }
    // Delivery of regular network listings. The worker never captures
    // the AppState (`Rc`): it pushes a Send value into the queue then simply
    // wakes Slint; all model mutation stays on the UI thread.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_async_listing_drain(move || {
            let Some(w) = weak.upgrade() else { return };
            loop {
                let next = st
                    .async_listings
                    .lock()
                    .ok()
                    .and_then(|mut queue| queue.pop_front());
                let Some(delivery) = next else { break };
                apply_async_listing(&w, &st, delivery);
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_save_new(move |name: SharedString| {
            let st = st.clone();
            let weak = weak.clone();
            let name = name.trim().to_string();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if name.is_empty() {
                    return;
                }
                // Final safeguard against a programmatic call or a concurrent
                // creation after the live validation.
                if workspace_name_exists(&name) {
                    w.set_ws_name_taken(true);
                    return;
                }
                let ws = st.capture_workspace();
                match workspace::save_named_workspace(&paths::workspaces_dir(), &name, &ws) {
                    Ok(id) => {
                        info!(id, name, "workspace saved");
                        // The saved workspace becomes the current reference.
                        *st.current_workspace.borrow_mut() = Some(name.clone());
                        st.remember_workspace_saved();
                        st.persist_workspace();
                        update_window_title(&w, &st);
                        // A new workspace carries no theme of its own, so the
                        // screen goes back to the global one. Without this it
                        // kept the colours of the workspace it was saved from,
                        // which that new workspace does not impose.
                        apply_workspace_theme(&w, &st);
                        w.set_ws_toast(w.global::<crate::Strings>().get_ws_toast_saved());
                        w.set_ws_name_taken(false);
                    }
                    Err(err) => error!(error = %err, "save named workspace failed"),
                }
                refresh_workspaces_ui(&w, &st);
            });
        });
    }
    workspace_quicklaunch::install(window, &state);
    // Theme of a workspace. Deferred like every other row action: refreshing
    // the list destroys the row whose callback is running.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_set_theme(move |id: SharedString, theme: SharedString| {
            let st = st.clone();
            let weak = weak.clone();
            let id = id.to_string();
            let theme = theme.to_string();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let wanted = (!theme.is_empty()).then_some(theme.as_str());
                let saved = match workspace::set_workspace_theme(&paths::workspaces_dir(), &id, wanted) {
                    Ok(()) => {
                        info!(id = %id, theme = %theme, "workspace theme set");
                        true
                    }
                    Err(err) => {
                        error!(error = %err, id = %id, theme = %theme, "set workspace theme failed");
                        false
                    }
                };
                // Share one fresh listing between the preview, picker, rows
                // and keyboard slots, including the result of a refused write.
                let metas = workspace::list_named_workspaces(&paths::workspaces_dir());
                let is_current = metas.iter().any(|meta| {
                    meta.id == id
                        && st.current_workspace.borrow().as_deref() == Some(meta.name.as_str())
                });
                if saved && is_current {
                    apply_workspace_theme_from_listing(&w, &st, &metas);
                }
                // The tick of the open picker, from what the file now holds
                // rather than from what was clicked, so a refused write shows
                // as the choice staying where it was.
                if w.get_ws_theme_picker_open() && w.get_ws_theme_picker_id() == id.as_str() {
                    let stored = metas
                        .iter()
                        .find(|meta| meta.id == id)
                        .and_then(|meta| meta.theme.clone())
                        .unwrap_or_default();
                    w.set_ws_theme_picker_current(stored.into());
                }
                if saved {
                    publish_workspaces_ui(&w, &st, metas);
                }
            });
        });
    }
    // Quick launch has its own save policy, independent of panel loading.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_load_slot_action(move |action: SharedString| {
            let step = match action.as_str() {
                "quicklaunch-next" => Some(true),
                "quicklaunch-prev" => Some(false),
                _ => None,
            };
            let slot = action
                .as_str()
                .strip_prefix("load-workspace-")
                .and_then(|digit| digit.parse::<u8>().ok());
            if step.is_none() && slot.is_none() {
                return;
            }
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if w.get_ws_dirty_warn_open() {
                    return;
                }
                let target = match (step, slot) {
                    // The pinned buttons as published, already in slot order.
                    (Some(forward), _) => {
                        let pinned: Vec<SharedString> = w
                            .get_quicklaunch_entries()
                            .iter()
                            .map(|entry| entry.id)
                            .collect();
                        workspace_quicklaunch::step_target(
                            &pinned,
                            w.get_quicklaunch_current().as_str(),
                            forward,
                        )
                        .map(|id| id.to_string())
                    }
                    (None, Some(slot)) => {
                        workspace::workspace_with_slot(&paths::workspaces_dir(), slot)
                    }
                    (None, None) => None,
                };
                // Nothing pinned, or a slot that answers to nobody. Staying
                // silent is the point: a stray key must not interrupt with a
                // message.
                let Some(target) = target else { return };
                workspace_quicklaunch::request_load(&w, &st, &target);
            });
        });
    }
    // Panel loading follows the independent manual-load policy.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_load_guarded(move |target_id: SharedString| {
            let st = st.clone();
            let weak = weak.clone();
            let target_id = target_id.to_string();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let policy = st.config.borrow().panel_save_policy();
                if prepare_workspace_load(&w, &st, policy, Some(&target_id), false) {
                    load_named_into(&w, &st, &target_id);
                    w.set_workspaces_open(false);
                }
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_shortcut_save_changed(move |index| {
            let policy = WorkspaceLoadPolicy::from_index(index);
            st.persist_config(|config| config.workspace_shortcut_save = policy);
            if let Some(w) = weak.upgrade() {
                w.set_ws_shortcut_save_index(policy.index());
            }
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_discard_and_load(move || {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if !w.get_ws_dirty_warn_open() {
                    return;
                }
                remember_workspace_load_choice(&w, &st, WorkspaceLoadPolicy::Discard);
                if w.get_ws_dirty_reset() {
                    reset_into(&w, &st);
                } else {
                    load_named_into(&w, &st, w.get_ws_dirty_target_id().as_str());
                }
                w.set_ws_dirty_warn_open(false);
                w.set_workspaces_open(false);
            });
        });
    }
    // "Save and…": overwrites the current workspace with the
    // live state, then executes the pending action: load `ws-dirty-target-id`, or
    // start over blank if `ws-dirty-reset`.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_save_and_load(move || {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if !w.get_ws_dirty_warn_open() {
                    return;
                }
                if !save_before_workspace_switch(&w, &st) {
                    return;
                }
                remember_workspace_load_choice(&w, &st, WorkspaceLoadPolicy::Save);
                if w.get_ws_dirty_reset() {
                    reset_into(&w, &st);
                } else {
                    let target_id = w.get_ws_dirty_target_id();
                    load_named_into(&w, &st, target_id.as_ref());
                }
                w.set_ws_dirty_warn_open(false);
                w.set_workspaces_open(false);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_overwrite(move |id: SharedString| {
            let st = st.clone();
            let weak = weak.clone();
            let id = id.to_string();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                match overwrite_named_from_live(&w, &st, &id) {
                    Ok(()) => {
                        info!(id = %id, "workspace overwritten");
                        update_window_title(&w, &st);
                        w.set_ws_toast(w.global::<crate::Strings>().get_ws_toast_updated());
                        refresh_workspaces_ui(&w, &st); // counters up to date
                    }
                    Err(err) => error!(error = %err, id = %id, "overwrite workspace failed"),
                }
            });
        });
    }
    // Quick save of the current named workspace (customizable action,
    // Ctrl+S by default). An ad-hoc state opens the panel to ask for a name.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_save_current(move || {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let Some(name) = st.current_workspace.borrow().clone() else {
                    // Workspace still unnamed: we open the panel AND arm the
                    // "name" field's focus — the user wanted to SAVE,
                    // so the cursor awaits them directly in the field.
                    w.set_workspaces_open(true);
                    w.set_ws_name_focus_armed(true);
                    return;
                };
                let Some(id) = current_workspace_id(&st) else {
                    let msg = w
                        .global::<crate::Strings>()
                        .get_ws_notice_save_failed()
                        .replace("{name}", &name);
                    notice(&w, msg, NoticeKind::Error);
                    w.set_workspaces_open(true);
                    return;
                };
                match overwrite_named_from_live(&w, &st, &id) {
                    Ok(()) => {
                        info!(id = %id, name, "workspace saved from shortcut");
                        update_window_title(&w, &st);
                        // The list carries the "unsaved changes" dot, and this
                        // save is reachable from the panel showing it: without
                        // this the dot would sit there contradicting the notice
                        // that just confirmed the save.
                        refresh_workspaces_ui(&w, &st);
                        let msg = w
                            .global::<crate::Strings>()
                            .get_ws_notice_saved()
                            .replace("{name}", &name);
                        notice_for(&w, msg, NoticeKind::Success, 2_000);
                    }
                    Err(err) => {
                        error!(error = %err, id = %id, "workspace shortcut save failed");
                        let msg = w
                            .global::<crate::Strings>()
                            .get_ws_notice_save_failed()
                            .replace("{name}", &name);
                        notice(&w, msg, NoticeKind::Error);
                    }
                }
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_delete(move |id: SharedString| {
            let st = st.clone();
            let weak = weak.clone();
            let id = id.to_string();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let deleting_current = current_workspace_id(&st).as_deref() == Some(id.as_str());
                match workspace::delete_named_workspace(&paths::workspaces_dir(), &id) {
                    Ok(()) => {
                        info!(id = %id, "workspace deleted");
                        if deleting_current {
                            *st.current_workspace.borrow_mut() = None;
                            *st.saved_workspace.borrow_mut() = None;
                            st.persist_workspace();
                            update_window_title(&w, &st);
                            // The theme it imposed went with its file, so the
                            // screen goes back to the global one instead of
                            // keeping colours nothing accounts for any more.
                            apply_workspace_theme(&w, &st);
                        }
                        w.set_ws_toast(w.global::<crate::Strings>().get_ws_toast_deleted());
                    }
                    Err(err) => error!(error = %err, id = %id, "delete workspace failed"),
                }
                refresh_workspaces_ui(&w, &st);
            });
        });
    }
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_rename(move |id: SharedString, new_name: SharedString| {
            let st = st.clone();
            let weak = weak.clone();
            let id = id.to_string();
            let new_name = new_name.trim().to_string();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                if new_name.is_empty() {
                    return;
                }
                let renaming_current = current_workspace_id(&st).as_deref() == Some(id.as_str());
                match workspace::rename_named_workspace(&paths::workspaces_dir(), &id, &new_name) {
                    Ok(()) => {
                        info!(id = %id, name = new_name, "workspace renamed");
                        if renaming_current {
                            *st.current_workspace.borrow_mut() = Some(new_name.clone());
                            st.persist_workspace();
                            update_window_title(&w, &st);
                            // Same theme, new name: only the sentence in the
                            // theme settings has to follow.
                            apply_workspace_theme(&w, &st);
                        }
                        w.set_ws_toast(w.global::<crate::Strings>().get_ws_toast_renamed());
                    }
                    Err(err) => error!(error = %err, id = %id, "rename workspace failed"),
                }
                refresh_workspaces_ui(&w, &st);
            });
        });
    }
    // Resets the current layout to the blank state (1 panel, $HOME).
    // Starting a workspace follows the panel policy used for named loads.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_reset_guarded(move || {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                let Some(w) = weak.upgrade() else { return };
                let policy = st.config.borrow().panel_save_policy();
                if prepare_workspace_load(&w, &st, policy, None, false) {
                    reset_into(&w, &st);
                    w.set_workspaces_open(false);
                }
            });
        });
    }
    // Reverses the sort order of the workspace list.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_toggle_sort(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_ws_sort_newest_first(!w.get_ws_sort_newest_first());
            refresh_workspaces_ui(&w, &st);
        });
    }
    // Recomputed when the menu opens (is-current/is-dirty flags from the
    // live state). Deferred: `changed workspaces-open` fires during
    // the processing of an event → we update the model on the next tick.
    {
        let st = state.clone();
        let weak = window.as_weak();
        window.on_ws_refresh(move || {
            let st = st.clone();
            let weak = weak.clone();
            defer(move || {
                if let Some(w) = weak.upgrade() {
                    refresh_workspaces_ui(&w, &st);
                }
            });
        });
    }

    // Initial async population of all panels: the window is displayed
    // immediately, then a background thread delivers each listing as it comes in.
    // Delays from various network paths thus never block the
    // interface's startup.
    initial_populate_async(window, &state);
    // The shell menu probe is lazy and only starts when the
    // "Detected Windows entries" sub-tab opens; see `scan_shell_ext`.
    // Window title: "{workspace} — Favnyr" (or "Favnyr") depending on the
    // named workspace the restored state comes from.
    update_window_title(window, &state);
}

/// Defers `f` to the next tick of the Slint event loop (single-shot 0 ms Timer).
/// Avoids "Recursion detected" re-entrancy when modifying a model from
/// one of its item's callbacks. Doesn't require `Send` (unlike
/// `invoke_from_event_loop`), so it's compatible with `AppState` (`Rc<RefCell>`).
fn defer(f: impl FnOnce() + 'static) {
    slint::Timer::single_shot(std::time::Duration::from_millis(0), f);
}

#[cfg(windows)]
fn release_native_drag_pointer(window: &MainWindow, x: f32, y: f32) {
    // OLE may consume the physical release. Finish Slint's captured press before
    // entering its modal loop, so the next drop menu receives pointer events.
    window
        .window()
        .dispatch_event(slint::platform::WindowEvent::PointerReleased {
            position: slint::LogicalPosition::new(x, y),
            button: slint::platform::PointerEventButton::Left,
        });
}

/// Resolves the id of the currently active named workspace by looking it up
/// by name in the on-disk list. `None` if no named workspace is active, or
/// it can no longer be found.
fn current_workspace_id(state: &AppState) -> Option<String> {
    let name = state.current_workspace.borrow().clone()?;
    workspace::list_named_workspaces(&paths::workspaces_dir())
        .into_iter()
        .find(|meta| meta.name == name)
        .map(|meta| meta.id)
}

/// Overwrites a named workspace with the live state and synchronizes, in this
/// order, the current identity, the single dirty snapshot, the session
/// workspace and the theme that identity carries.
/// Shared by the Update button, Ctrl+S, and the "save and…" safeguard.
///
/// The ⟳ of another row ends up here too, and that one does move the current
/// identity: the workspace it overwrites becomes the loaded one, so its own
/// theme takes the screen. Applying it here rather than at each call site
/// keeps the theme tied to the identity instead of to three callers.
fn overwrite_named_from_live(
    window: &MainWindow,
    state: &AppState,
    id: &str,
) -> favnyr_core::Result<()> {
    let ws = state.capture_workspace();
    workspace::overwrite_named_workspace(&paths::workspaces_dir(), id, &ws)?;
    let metas = workspace::list_named_workspaces(&paths::workspaces_dir());
    if let Some(meta) = metas.iter().find(|meta| meta.id == id) {
        *state.current_workspace.borrow_mut() = Some(meta.name.clone());
    }
    state.remember_workspace_saved();
    state.persist_workspace();
    apply_workspace_theme_from_listing(window, state, &metas);
    Ok(())
}

/// Loads the named workspace `id` (replaces the layout, repopulates, refreshes,
/// persists, updates the title). All workspace loading paths converge here.
fn load_named_into(window: &MainWindow, state: &AppState, id: &str) {
    match workspace::load_named_workspace(&paths::workspaces_dir(), id) {
        Ok((name, ws)) => {
            info!(id = %id, name, "workspace loaded");
            state.replace_with_workspace(ws);
            *state.current_workspace.borrow_mut() = Some(name.clone());
            state.remember_workspace_saved();
            // The theme of the workspace that is now loaded, or the global one
            // when it imposes none. Asked for before the panels are refreshed
            // so a built-in family, which needs no reading, is already in
            // place when they are. A theme file is read on another thread and
            // lands a moment later, which costs nothing: resolved colours are
            // never carried by the row models, so they follow the repaint.
            apply_workspace_theme(window, state);
            push_sidebar_sections_ui(window, state);
            window.set_closed_tabs_available(state.has_closed_tabs());
            refresh_all_panels(window, state);
            state.persist_workspace();
            update_window_title(window, state);
            // Every caller is a load the user asked for, from the list, the
            // guard dialog or quick launch: confirmed the way a save is, with
            // the same short success notice.
            let msg = window
                .global::<crate::Strings>()
                .get_ws_notice_loaded()
                .replace("{name}", &name);
            notice_for(window, msg, NoticeKind::Success, 2_000);
        }
        Err(err) => {
            error!(error = %err, id = %id, "load named workspace failed");
            notice(
                window,
                i18n::tr(state.config.borrow().language, "ws_quicklaunch_load_failed"),
                NoticeKind::Error,
            );
        }
    }
}

/// Returns whether the requested load can proceed immediately.
fn prepare_workspace_load(
    window: &MainWindow,
    state: &AppState,
    policy: WorkspaceLoadPolicy,
    target: Option<&str>,
    shortcut: bool,
) -> bool {
    let Some((_, current)) = dirty_current_workspace(state) else {
        return true;
    };
    match policy {
        WorkspaceLoadPolicy::Ask => {
            open_workspace_load_warning(window, target, &current, shortcut);
            false
        }
        WorkspaceLoadPolicy::Save => save_before_workspace_switch(window, state),
        WorkspaceLoadPolicy::Discard => true,
    }
}

/// Shared confirmation for panel loading and quick launch.
fn open_workspace_load_warning(
    window: &MainWindow,
    target: Option<&str>,
    current: &str,
    shortcut: bool,
) {
    let strings = window.global::<crate::Strings>();
    window.set_ws_dirty_title_text(
        strings
            .get_ws_dirty_title()
            .replace("{name}", current)
            .into(),
    );
    let body = if let Some(target) = target {
        let target_name = workspace::list_named_workspaces(&paths::workspaces_dir())
            .into_iter()
            .find(|meta| meta.id == target)
            .map(|meta| meta.name)
            .unwrap_or_default();
        strings
            .get_ws_dirty_body()
            .replace("{name}", current)
            .replace("{target}", &target_name)
    } else {
        strings.get_ws_dirty_body_new().replace("{name}", current)
    };
    window.set_ws_dirty_body_text(body.into());
    window.set_ws_dirty_target_id(target.unwrap_or_default().into());
    window.set_ws_dirty_reset(target.is_none());
    window.set_ws_dirty_shortcut(shortcut);
    window.set_ws_dirty_remember(false);
    window.set_ws_dirty_warn_open(true);
}

fn remember_workspace_load_choice(
    window: &MainWindow,
    state: &AppState,
    policy: WorkspaceLoadPolicy,
) {
    if !window.get_ws_dirty_remember() {
        return;
    }
    if window.get_ws_dirty_shortcut() {
        state.persist_config(|config| config.workspace_shortcut_save = policy);
        window.set_ws_shortcut_save_index(policy.index());
    } else {
        state.persist_config(|config| config.workspace_panel_save = Some(policy));
        window.set_ws_panel_save_index(policy.index());
    }
}

/// A failed save must leave both the current workspace and its confirmation intact.
fn save_before_workspace_switch(window: &MainWindow, state: &AppState) -> bool {
    let Some((id, name)) = dirty_current_workspace(state) else {
        return true;
    };
    match overwrite_named_from_live(window, state, &id) {
        Ok(()) => {
            info!(id, "workspace saved before switching");
            let message = window
                .global::<crate::Strings>()
                .get_ws_notice_saved()
                .replace("{name}", &name);
            notice_for(window, message, NoticeKind::Success, 2_000);
            true
        }
        Err(err) => {
            error!(error = %err, id, "saving before workspace switch failed");
            let message = window
                .global::<crate::Strings>()
                .get_ws_notice_save_failed()
                .replace("{name}", &name);
            notice(window, message, NoticeKind::Error);
            false
        }
    }
}

/// Starts over with a BLANK workspace (1 panel, `$HOME`, no longer attached to any name).
/// Shared by guarded reset and the confirmation dialog's reset action.
fn reset_into(window: &MainWindow, state: &AppState) {
    state.reset_to_blank();
    // An unnamed session holds no theme of its own, so this hands the screen
    // back to the global theme.
    apply_workspace_theme(window, state);
    push_sidebar_sections_ui(window, state);
    window.set_closed_tabs_available(false);
    refresh_all_panels(window, state);
    state.persist_workspace();
    update_window_title(window, state);
    info!("workspace reset to blank");
}

/// "Content" signature of a workspace for "modified" detection.
///
/// We compare ONLY what matters to the user: **the tabs open per
/// view** (path + sort + per-tab display settings), each view's **tab bar
/// position**, group membership, names and colors, and the four **collapsible sections of the left
/// sidebar**. We deliberately IGNORE volatile fields or ones not faithful to a
/// capture∘load round-trip, which caused false positives: split
/// ratios (`stretch` — always 1.0 at capture time — and ratios carried by `layout`),
/// column widths, vertical bar width, as well as the ACTIVE
/// tab/panel and tab group collapse state (presentation, not content).
///
/// All the retained fields are captured DIRECTLY from the live state, written
/// as-is into the TOML, and faithfully reconstructed by `build_panels` → the
/// comparison is stable in both directions.
type TabSig = (
    Option<String>,
    String,
    SortColumn,
    SortOrder,
    Option<SecondarySort>,
    bool,
    bool,
    GroupMode,
    Option<i32>,
    ItemArrangement,
    Option<i32>,
);
type GroupSig = (String, String, u8);
type ViewSig = (Vec<TabSig>, u8, Vec<GroupSig>);
type WorkspaceSig = (Vec<ViewSig>, SidebarSectionsState);
fn workspace_signature(ws: &WorkspaceState) -> WorkspaceSig {
    let panels = ws
        .panels
        .iter()
        .map(|p| {
            let tabs: Vec<TabSig> = p
                .tabs
                .iter()
                .map(|t| {
                    (
                        t.tab_group_id.clone(),
                        t.path.clone(),
                        t.sort_column,
                        t.sort_order,
                        t.secondary_sort,
                        t.preview,
                        t.show_hidden,
                        t.group_mode,
                        t.zoom,
                        t.item_arrangement,
                        t.grid_zoom,
                    )
                })
                .collect();
            let groups = p
                .tab_groups
                .entries()
                .iter()
                .map(|g| (g.id.clone(), g.name.clone(), g.color_slot))
                .collect();
            (tabs, p.tab_bar_mode, groups)
        })
        .collect();
    (panels, ws.sidebar_sections)
}

/// Do two workspaces differ in their relevant CONTENT (tabs per view +
/// display settings)? We ignore `workspace_name`, the ratios, and the focus.
fn workspaces_differ(a: &WorkspaceState, b: &WorkspaceState) -> bool {
    workspace_signature(a) != workspace_signature(b)
}

/// The SINGLE source of truth for the "modified workspace" state.
///
/// The saved snapshot is kept in memory; this function never touches
/// disk. The window title AND the `WorkspaceEntry.is_dirty` flag go
/// exclusively through here, so any future change to the criteria stays confined
/// to `workspace_signature` above.
fn current_workspace_is_dirty(state: &AppState) -> bool {
    if state.current_workspace.borrow().is_none() {
        return false;
    }
    let saved = state.saved_workspace.borrow();
    let Some(saved) = saved.as_ref() else {
        return false;
    };
    let live = state.capture_workspace().sanitized();
    workspaces_differ(&live, saved)
}

/// Is the CURRENT named workspace "dirty" (live state ≠ state saved on
/// disk)? Returns `Some((id, name))` if YES, `None` otherwise — ad-hoc current
/// (never named), not found on disk, or identical to the saved one.
fn dirty_current_workspace(state: &AppState) -> Option<(String, String)> {
    let name = state.current_workspace.borrow().clone()?;
    if !current_workspace_is_dirty(state) {
        return None;
    }
    let dir = paths::workspaces_dir();
    let meta = workspace::list_named_workspaces(&dir)
        .into_iter()
        .find(|m| m.name == name)?;
    Some((meta.id, name))
}

/// Reloads the list of named workspaces from disk and pushes it to the UI.
/// The core sorts by recency (most recent first); we reverse it here if
/// the user has switched the sort to "oldest first".
fn refresh_workspaces_ui(window: &MainWindow, state: &AppState) {
    publish_workspaces_ui(
        window,
        state,
        workspace::list_named_workspaces(&paths::workspaces_dir()),
    );
}

/// Publishes rows and keyboard slots from the same disk snapshot.
fn publish_workspaces_ui(
    window: &MainWindow,
    state: &AppState,
    mut metas: Vec<workspace::NamedWorkspaceMeta>,
) {
    let lang = state.config.borrow().language;
    push_workspace_slots_ui(window, state, &metas);
    workspace_quicklaunch::publish(window, state, &metas);
    let cur_name = state.current_workspace.borrow().clone();
    // Same source of truth as the title's asterisk — no second comparison
    // logic should appear here.
    let dirty_id: Option<String> = current_workspace_is_dirty(state)
        .then(|| {
            cur_name
                .as_ref()
                .and_then(|name| metas.iter().find(|m| &m.name == name))
                .map(|m| m.id.clone())
        })
        .flatten();
    if !window.get_ws_sort_newest_first() {
        metas.reverse();
    }
    let entries: Vec<WorkspaceEntry> = metas
        .into_iter()
        .map(|m| {
            let is_current = cur_name.as_deref() == Some(m.name.as_str());
            let is_dirty = dirty_id.as_deref() == Some(m.id.as_str());
            WorkspaceEntry {
                id: m.id.into(),
                name: m.name.into(),
                panels: m.views as i32,
                tabs: m.tabs as i32,
                is_current,
                is_dirty,
                slot: i32::from(m.slot.unwrap_or(0)),
                pinned: m.pinned,
                theme: workspace_theme_label(m.theme.as_deref(), lang).into(),
                theme_id: m.theme.unwrap_or_default().into(),
            }
        })
        .collect();
    window.set_workspaces(ModelRc::new(VecModel::from(entries)));
}

// : Theme of a workspace -----
//
// A workspace imposes a theme while it is loaded. The choice lives in the
// workspace's own file, beside its keyboard slot, so it is not part of the
// arrangement of views and tabs: setting one is therefore not a change to
// save, and never makes the workspace read as modified.

/// Longest theme name a row shows. Past this the name is cut rather than
/// allowed to squeeze the workspace's own name, which matters more and is
/// elided from the same line. The longest built-in family name is exactly
/// this long, so the cut only ever falls on a personal theme, whose file name
/// has no bound at all; a test holds that property as families are added. The
/// row also caps the width of the whole line, which keeps a wide script within
/// the same budget as a narrow one.
const MAX_WORKSPACE_THEME_NAME: usize = 20;

/// How a stored theme identifier reads on a row: the translated name of a
/// built-in family, or the file name of a personal theme without its
/// extension. Empty when the workspace imposes nothing.
///
/// Derived from the identifier rather than looked up in the theme list, so a
/// row reads correctly before the themes folder has ever been scanned, and
/// still names a theme whose file has since been deleted.
fn workspace_theme_label(id: Option<&str>, lang: Lang) -> String {
    let Some(id) = id else {
        return String::new();
    };
    let name = match favnyr_core::theme::BuiltinTheme::from_id(Some(id)) {
        Some(family) => i18n::tr(lang, family.label_key()),
        None => favnyr_core::theme::user_file_name(id)
            .map(|name| name.strip_suffix(".toml").unwrap_or(name).to_owned())
            .unwrap_or_default(),
    };
    if name.chars().count() <= MAX_WORKSPACE_THEME_NAME {
        return name;
    }
    name.chars()
        .take(MAX_WORKSPACE_THEME_NAME)
        .chain(std::iter::once('…'))
        .collect()
}

/// The theme the loaded workspace imposes, and its name for the message that
/// explains why the theme settings show something else.
///
/// Reuses a caller's listing without reading or caching workspace files.
fn loaded_workspace_theme(
    name: Option<&str>,
    metas: &[workspace::NamedWorkspaceMeta],
) -> (Option<String>, String) {
    let Some(name) = name else {
        // An unnamed session has no file to hold a theme, which is why
        // starting a new workspace hands the screen back to the global theme.
        return (None, String::new());
    };
    let theme = metas
        .iter()
        .find(|meta| meta.name == name)
        .and_then(|meta| meta.theme.clone());
    match theme {
        Some(theme) => (Some(theme), name.to_owned()),
        None => (None, String::new()),
    }
}

/// Applies whatever the loaded workspace imposes, or hands the screen back to
/// the global theme. Called wherever the loaded workspace changes, including
/// when it becomes the unnamed session.
fn apply_workspace_theme(window: &MainWindow, state: &AppState) {
    let metas = if state.current_workspace.borrow().is_some() {
        workspace::list_named_workspaces(&paths::workspaces_dir())
    } else {
        Vec::new()
    };
    apply_workspace_theme_from_listing(window, state, &metas);
}

fn apply_workspace_theme_from_listing(
    window: &MainWindow,
    state: &AppState,
    metas: &[workspace::NamedWorkspaceMeta],
) {
    let (theme, name) = loaded_workspace_theme(state.current_workspace.borrow().as_deref(), metas);
    let lang = state.config.borrow().language;
    let name = SharedString::from(name);
    // Set before applying: the theme settings compose their sentence from
    // these while the theme controller relabels them.
    let moved = window.get_theme_imposed_by() != name;
    window.set_theme_imposed_by(name);
    window.set_theme_imposed_label(workspace_theme_label(theme.as_deref(), lang).into());
    window.invoke_apply_workspace_theme(theme.unwrap_or_default().into());
    // Applying the same theme as before relabels nothing, which would leave
    // the sentence naming the workspace it named a moment ago. Recomposed here
    // when the workspace moved under an unchanged theme, which is what
    // renaming it does, and what overwriting another one with the live state
    // does when both impose the same theme.
    if moved {
        window.invoke_refresh_theme_labels();
    }
}

/// Publishes, for each keyboard slot, who holds it and what fires it.
///
/// Both are finished sentences rather than raw values: the view has no way to
/// fill a template, and every other message of the application is composed
/// here. An empty holder sentence therefore means the slot is free.
///
/// The combination is read from the keymap rather than written as `Ctrl+N`:
/// the nine actions are rebindable like every other, and a tooltip that
/// insisted on Ctrl after the user moved the binding would simply be wrong. It
/// is also rendered with the keyboard's own key names, so it reads `Strg+1` in
/// German.
fn push_workspace_slots_ui(
    window: &MainWindow,
    state: &AppState,
    metas: &[workspace::NamedWorkspaceMeta],
) {
    let lang = state.config.borrow().language;
    let km = state.keymap.borrow();
    let mut taken: Vec<SharedString> = Vec::with_capacity(workspace::MAX_WORKSPACE_SLOT as usize);
    let mut owners: Vec<SharedString> = Vec::with_capacity(workspace::MAX_WORKSPACE_SLOT as usize);
    let mut tips: Vec<SharedString> = Vec::with_capacity(workspace::MAX_WORKSPACE_SLOT as usize);
    for slot in 1..=workspace::MAX_WORKSPACE_SLOT {
        owners.push(
            metas
                .iter()
                .find(|meta| meta.slot == Some(slot))
                .map(|meta| SharedString::from(meta.id.as_str()))
                .unwrap_or_default(),
        );
        taken.push(
            metas
                .iter()
                .find(|meta| meta.slot == Some(slot))
                .map(|meta| {
                    let mut text = i18n::tr(lang, "ws_slot_taken").replace("{name}", &meta.name);
                    if meta.pinned {
                        text.push(' ');
                        text.push_str(&i18n::tr(lang, "ws_quicklaunch_unpin_previous"));
                    }
                    SharedString::from(text)
                })
                .unwrap_or_default(),
        );
        // Interpolated here, like every other message of the application: the
        // view receives a finished sentence rather than a template to fill.
        let chord = chord_display(lang, km.chord_of(&format!("load-workspace-{slot}")));
        tips.push(if chord.is_empty() {
            SharedString::new()
        } else {
            SharedString::from(i18n::tr(lang, "ws_slot_tooltip").replace("{key}", &chord))
        });
    }
    window.set_ws_slot_taken(ModelRc::new(VecModel::from(taken)));
    window.set_ws_slot_owners(ModelRc::new(VecModel::from(owners)));
    window.set_ws_slot_tips(ModelRc::new(VecModel::from(tips)));
}

fn normalized_workspace_name(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Does a workspace already have this name? File ids remain unique,
/// but the UI treats the name as the visible identity; rejecting duplicate names also
/// avoids any ambiguity when tracking the current workspace.
fn workspace_name_exists(name: &str) -> bool {
    let wanted = normalized_workspace_name(name);
    !wanted.is_empty()
        && workspace::list_named_workspaces(&paths::workspaces_dir())
            .iter()
            .any(|meta| normalized_workspace_name(&meta.name) == wanted)
}

/// Kind of a "notice" toast: determines its tone and its icon.
#[derive(Clone, Copy)]
enum NoticeKind {
    /// Danger + closed padlock: access denied, eject failure.
    Error,
    /// Success + open padlock: successful removal/disconnection.
    EjectOk,
    /// Generic success + checkmark: save, validation, etc.
    Success,
    /// Success + bookmark: successfully added to favorites.
    FavAdded,
    /// Info (accent) + bookmark: already present in favorites (neither error nor success).
    FavExists,
    /// Danger + bookmark: favorite whose target cannot be found.
    FavMissing,
    /// Info + eye: a preview is already visible for this view.
    Preview,
    /// Info + gear: something the user can settle in Settings.
    Settings,
    /// Info + closed padlock: a volume that cannot be entered as things
    /// stand — not mounted, or still encrypted. Neither a failure nor a
    /// success, so it borrows the danger tone from neither.
    Unavailable,
}

impl NoticeKind {
    /// `(tone, icon)` — MUST match the Slint codes: tone 0 danger /
    /// 1 success / 2 info; icon 0 padlock / 1 open padlock / 2 checkmark /
    /// 3 bookmark / 4 gear.
    fn codes(self) -> (i32, i32) {
        match self {
            NoticeKind::Error => (0, 0),
            NoticeKind::Unavailable => (2, 0),
            NoticeKind::Settings => (2, 4),
            NoticeKind::EjectOk => (1, 1),
            NoticeKind::Success => (1, 2),
            NoticeKind::FavAdded => (1, 3),
            NoticeKind::FavExists => (2, 3),
            NoticeKind::FavMissing => (0, 3),
            NoticeKind::Preview => (2, 5),
        }
    }
}

/// Displays a "notice" toast with a reading duration **adaptive to the
/// message's length**: ~2.6 s + 55 ms/character, clamped to [2.8 s; 8 s]. A
/// long message (e.g. "Removal failed: 'service X' is using the device")
/// thus stays displayed long enough to be read.
fn show_notice(w: &MainWindow, text: impl Into<SharedString>) {
    notice(w, text, NoticeKind::Error);
}

fn path_notice_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Keeps typed error categories through core and native API context wrappers.
fn file_error_kind(error: &(dyn std::error::Error + 'static)) -> Option<std::io::ErrorKind> {
    let mut current = Some(error);
    while let Some(cause) = current {
        if let Some(error) = cause.downcast_ref::<favnyr_core::error::Error>()
            && let Some(kind) = error.io_kind()
        {
            return Some(kind);
        }
        if let Some(error) = cause.downcast_ref::<std::io::Error>() {
            return Some(error.kind());
        }
        #[cfg(windows)]
        if let Some(error) = cause.downcast_ref::<windows::core::Error>()
            && let Some(kind) = favnyr_core::error::windows_hresult_kind(error.code().0)
        {
            return Some(kind);
        }
        current = cause.source();
    }
    None
}

fn show_file_failure(
    window: &MainWindow,
    lang: Lang,
    key: &str,
    path: &Path,
    error: &(dyn std::error::Error + 'static),
) {
    show_notice(
        window,
        i18n::file_operation_failed(
            lang,
            key,
            &path_notice_name(path),
            &i18n::file_error_reason(lang, file_error_kind(error)),
        ),
    );
}

/// Shell trash failures can omit their error code. Only a failed DELETE-rights
/// probe justifies an access-denied explanation in that otherwise unknown case.
fn delete_failure_kind(
    path: &Path,
    kind: Option<std::io::ErrorKind>,
) -> Option<std::io::ErrorKind> {
    #[cfg(windows)]
    if kind.is_none() && favnyr_core::process_lock::delete_access_denied(path) {
        return Some(std::io::ErrorKind::PermissionDenied);
    }
    #[cfg(not(windows))]
    let _ = path;
    kind
}

/// Folder a terminal should open in so the user can finish by hand what a
/// refused permission stopped, and `None` for every other reason: the card then
/// offers nothing, since the application never raises its own rights.
///
/// The PARENT, not the item itself. A terminal opened inside a folder cannot
/// delete that folder, and the opener keeps a directory as its own working
/// directory rather than stepping up.
fn permission_fix_dir(path: &Path, kind: Option<std::io::ErrorKind>) -> Option<PathBuf> {
    if kind != Some(std::io::ErrorKind::PermissionDenied) {
        return None;
    }
    path.parent().map(Path::to_path_buf)
}

/// Describes one item, wherever the request came from: a selection in a view or
/// an entry of the sidebar, which has no selection to read.
///
/// The desktop's own dialog first: it knows the session, its themes and whatever
/// the user already configured there. The internal panel answers when the
/// desktop has no dialog it can be trusted to show.
fn open_properties_for(window: &MainWindow, state: &AppState, path: &Path) {
    let lang = state.snapshot_config().language;
    // Under Linux, finding the file manager may mean starting it, and its reply
    // may wait for its dialog to close: neither may hold the interface.
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let weak = window.as_weak();
        let target = path.to_path_buf();
        let spawned = std::thread::Builder::new()
            .name("favnyr-properties".into())
            .spawn(move || {
                if let Err(err) = actions::show_native_properties(&target) {
                    debug!(error = %err, path = %target.display(),
                        "no native properties dialog, falling back to the panel");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = weak.upgrade() {
                            open_properties_panel(&window, &target, lang);
                        }
                    });
                }
            });
        if let Err(err) = spawned {
            error!(error = %err, "cannot start the properties worker");
            open_properties_panel(window, path, lang);
        }
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    if let Err(err) = actions::show_native_properties(path) {
        debug!(error = %err, path = %path.display(),
            "no native properties dialog, falling back to the panel");
        open_properties_panel(window, path, lang);
    }
}

/// Favnyr's own properties panel, or a notice when even it cannot describe
/// the item.
fn open_properties_panel(window: &MainWindow, path: &Path, lang: Lang) {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let icon = self_icon(path, &ext, true);
    if !properties::open(window, path, lang, mtime_offset(), icon) {
        error!(path = %path.display(), "neither dialog could describe the item");
        notice(
            window,
            i18n::tr(lang, "prop_native_failed"),
            NoticeKind::Error,
        );
    }
}

fn delete_failure_notice(path: &Path, lang: Lang, kind: Option<std::io::ErrorKind>) -> String {
    locked_item_notice(path, lang).unwrap_or_else(|| {
        i18n::file_operation_failed(
            lang,
            "delete_failed",
            &path_notice_name(path),
            &i18n::file_error_reason(lang, delete_failure_kind(path, kind)),
        )
    })
}

/// Shared source of truth for deletions and renames refused by a
/// Windows lock. The diagnostic is only triggered AFTER the actual failure.
fn locked_item_notice(path: &Path, lang: Lang) -> Option<String> {
    let lock = favnyr_core::process_lock::diagnose(path)?;
    Some(i18n::item_in_use(
        lang,
        &path_notice_name(path),
        &lock.processes,
        lock.truncated,
    ))
}

/// Opens the menu to the keyboard, with nothing highlighted yet.
///
/// Rows declare whether they belong to the main menu or its submenu. Arming
/// only activates the main level and clears the previous highlights.
fn arm_context_menu_navigation(window: &MainWindow) {
    let nav = window.global::<CtxNav>();
    nav.set_menu_y(-1.0);
    nav.set_sub_y(-1.0);
    nav.set_level(1);
}

/// Message for an entry an operation stepped over. Names the program holding
/// it when Windows attributes the conflict, which helps explain the failure,
/// since the user then knows what to close. Other failures use a translated
/// filesystem category and keep their full technical details in the log.
fn skipped_entry_notice(path: &Path, lang: Lang, kind: Option<std::io::ErrorKind>) -> String {
    locked_item_notice(path, lang).unwrap_or_else(|| {
        i18n::item_skipped(
            lang,
            &path_notice_name(path),
            &i18n::file_error_reason(lang, kind),
        )
    })
}

/// Message for a move that copied its item but could not remove the original.
/// Runs the same lock diagnostic as a refused deletion, only after an actual
/// failure and always from a worker thread, so the program
/// holding the file can be named when Windows attributes it. Other failures
/// use the translated category of the refused deletion.
fn move_source_kept_notice(path: &Path, lang: Lang, kind: Option<std::io::ErrorKind>) -> String {
    i18n::move_source_kept(
        lang,
        &path_notice_name(path),
        &lock_reason(path, lang, delete_failure_kind(path, kind)),
    )
}

/// Why an entry resisted: the program holding it where Windows attributes the
/// conflict, the translated failure category everywhere else. Only reached
/// after an actual failure, and always from a worker thread, the diagnostic can probe
/// a folder's children and must never run on the UI thread.
fn lock_reason(path: &Path, lang: Lang, kind: Option<std::io::ErrorKind>) -> String {
    favnyr_core::process_lock::diagnose(path)
        .map(|lock| i18n::process_list(lang, &lock.processes, lock.truncated))
        .filter(|processes| !processes.is_empty())
        .unwrap_or_else(|| i18n::file_error_reason(lang, kind))
}

/// A locked folder may require a bounded probe of its children: never
/// perform this diagnostic on the Slint thread. `candidates` contains the
/// source then, for "Force replace", the target which can also be locked.
fn report_rename_failure(
    weak: slint::Weak<MainWindow>,
    candidates: Vec<PathBuf>,
    lang: Lang,
    kind: Option<std::io::ErrorKind>,
) {
    let item = candidates
        .first()
        .map(|path| path_notice_name(path))
        .unwrap_or_default();
    let fallback = i18n::rename_failed(lang, &item, &i18n::file_error_reason(lang, kind));

    // Restart Manager doesn't exist outside Windows: don't create a thread that
    // could only immediately return the generic message already prepared.
    #[cfg(not(windows))]
    {
        if let Some(window) = weak.upgrade() {
            show_notice(&window, fallback);
        }
    }

    #[cfg(windows)]
    let fallback = Arc::new(fallback);
    #[cfg(windows)]
    let fallback_worker = fallback.clone();
    #[cfg(windows)]
    let weak_worker = weak.clone();
    #[cfg(windows)]
    let spawn = std::thread::Builder::new()
        .name("favnyr-lock-diagnose".to_owned())
        .spawn(move || {
            let message = candidates
                .iter()
                .find_map(|path| locked_item_notice(path, lang))
                .unwrap_or_else(|| (*fallback_worker).clone());
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak_worker.upgrade() {
                    show_notice(&window, message);
                }
            });
        });
    #[cfg(windows)]
    if let Err(error) = spawn {
        error!(error = %error, "rename lock diagnostic worker unavailable");
        if let Some(window) = weak.upgrade() {
            show_notice(&window, (*fallback).clone());
        }
    }
}

/// "Success" variant (green, open padlock) — e.g. successful safe removal.
fn show_notice_ok(w: &MainWindow, text: impl Into<SharedString>) {
    notice(w, text, NoticeKind::EjectOk);
}
fn show_notice_unavailable(w: &MainWindow, text: impl Into<SharedString>) {
    notice(w, text, NoticeKind::Unavailable);
}

/// Points at the layout setting the first time a letter shortcut is pressed
/// on a keyboard this build cannot read, then never again: the hint is there
/// to be discovered once, not repeated at every keystroke.
fn offer_a_letter_layout(window: &slint::Weak<MainWindow>, state: &AppState) {
    if state.config.borrow().letter_layout_notice_seen {
        return;
    }
    state.persist_config(|c| c.letter_layout_notice_seen = true);
    let lang = state.config.borrow().language;
    if let Some(w) = window.upgrade() {
        notice(
            &w,
            i18n::tr(lang, "notice_letter_layout"),
            NoticeKind::Settings,
        );
    }
}

fn notice(w: &MainWindow, text: impl Into<SharedString>, kind: NoticeKind) {
    let text = text.into();
    let chars = text.chars().count() as f32;
    let ms = (2600.0 + 55.0 * chars).clamp(2800.0, 8000.0) as i64;
    notice_for(w, text, kind, ms);
}

/// Variant with an explicit duration for very short confirmations. The visual
/// route remains strictly the same as for other notices.
fn notice_for(w: &MainWindow, text: impl Into<SharedString>, kind: NoticeKind, duration_ms: i64) {
    let (tone, icon) = kind.codes();
    w.set_notice_tone(tone);
    w.set_notice_icon(icon);
    w.set_notice_duration(duration_ms);
    w.set_notice_text(text.into());
}

/// Uses the global notice route when a startup argument cannot name a folder.
/// Says, in the view the window opened on, that the address it was started
/// with belongs to the desktop rather than to a filesystem.
pub fn show_startup_foreign_uri(window: &MainWindow, state: &AppState, uri: &str) {
    show_foreign_uri(window, state, uri);
}

pub fn show_invalid_startup_location_notice(window: &MainWindow, state: &AppState, location: &str) {
    let lang = state.config.borrow().language;
    show_notice(
        window,
        i18n::tr(lang, "startup_location_invalid").replace("{location}", location),
    );
}

/// Warns ONCE (state persisted in the config) that `ffmpeg` is missing
/// → no video thumbnails. No-op if already shown, or if `ffmpeg` is present —
/// always the case on Windows, where video goes through the native shell, so no
/// warning there. Called when the user turns on Previews (the moment when
/// thumbnails become relevant). Reuses the global toast route.
fn maybe_warn_ffmpeg_missing(window: &MainWindow, state: &AppState) {
    if state.config.borrow().ffmpeg_hint_shown || actions::ffmpeg_available() {
        return;
    }
    let lang = state.config.borrow().language;
    notice(window, i18n::tr(lang, "ffmpeg_missing"), NoticeKind::Error);
    state.persist_config(|c| c.ffmpeg_hint_shown = true);
}

// ---------- UI zoom (global setting) ----------

/// Proposed UI zoom factors (× the screen scale). `1.0` = the OS's
/// native scale. Startup default = the index of `1.0`.
const UI_SCALE_PRESETS: [f32; 6] = [0.8, 0.9, 1.0, 1.1, 1.25, 1.5];

/// Picker labels ("80%", "100%", …) — language-independent.
fn ui_scale_labels() -> Vec<SharedString> {
    UI_SCALE_PRESETS
        .iter()
        .map(|f| format!("{}%", (f * 100.0).round() as i32).into())
        .collect()
}

/// Index of the preset closest to a stored factor (robust to a config
/// value outside the list).
fn ui_scale_nearest_index(factor: f32) -> i32 {
    UI_SCALE_PRESETS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| (**a - factor).abs().total_cmp(&(**b - factor).abs()))
        .map(|(i, _)| i as i32)
        .unwrap_or(2)
}

fn effective_ui_scale(native_scale: f32, factor: f32) -> f32 {
    (native_scale * factor).clamp(0.5, 4.0)
}

/// Applies the UI zoom: native screen scale multiplied by `factor`, clamped, via
/// the public `dispatch_event(ScaleFactorChanged)` API → Slint re-scales and
/// re-lays-out the whole UI (fonts, margins, icons). Doesn't redispatch if
/// the scale is already correct (avoids an unnecessary relayout). The raw OS
/// scale is kept separate from Favnyr's synthetic scale changes.
fn apply_ui_scale(window: &MainWindow, state: &AppState, factor: f32) {
    let base = state.ui_base_scale.get();
    let base = if base > 0.0 {
        base
    } else {
        let os = window.window().scale_factor().max(0.1);
        state.ui_base_scale.set(os);
        os
    };
    let target = effective_ui_scale(base, factor);
    let win = window.window();
    if (win.scale_factor() - target).abs() <= 0.001 {
        return;
    }
    win.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
        scale_factor: target,
    });
    // `ScaleFactorChanged` only SETS the factor: it realigns neither the
    // geometry nor the rendering. Outside fullscreen, a spontaneous `Resized` follows and
    // everything realigns; MAXIMIZED/fullscreen, the physical size is locked by
    // the OS → no `Resized` → the zoom used to only apply after un-maximizing.
    // So we force a `Resized` at the SAME physical size (logical = physical /
    // scale): Slint recomputes the layout and redraws at the new scale WITHOUT
    // resizing the OS window (the event only affects Slint's internal state).
    let phys = win.size();
    if phys.width > 0 && phys.height > 0 {
        win.dispatch_event(slint::platform::WindowEvent::Resized {
            size: slint::LogicalSize::new(
                (phys.width as f32 / target).max(1.0),
                (phys.height as f32 / target).max(1.0),
            ),
        });
    }
}

fn apply_optional_tools_info(window: &MainWindow) {
    let info = actions::optional_tools_info();
    window.set_ffmpeg_found(info.ffmpeg.available);
    window.set_ffmpeg_version(info.ffmpeg.version.into());
    window.set_poppler_found(info.poppler.available);
    window.set_poppler_version(info.poppler.version.into());
    window.set_seven_zip_found(info.seven_zip.available);
    window.set_seven_zip_version(info.seven_zip.version.into());
    window.set_optional_tools_flatpak(info.flatpak);
    window.set_optional_tools_checked(true);
}

/// Eject operation requested from the drive menu.
#[derive(Clone, Copy)]
enum EjectOp {
    /// Safe removal of a removable drive (USB/CD).
    SafeRemove,
    /// Disconnection of a mapped network drive.
    Disconnect,
}

/// Runs the eject/disconnect on a background thread (may block) then
/// comes back to the UI: result toast + sidebar re-scan on
/// success.
///
/// Before the removal, Favnyr releases its own handles on the volumes. The active
/// panel's `notify` watcher holds a directory handle that can block
/// the eject. It is therefore dropped unconditionally, then `invoke_refresh()`
/// re-lists the active panel and re-arms the watcher on return.
/// `hotplug` says whether the hardware can actually be unplugged. It is NOT
/// recomputed here: the sidebar already established it per platform — from the
/// sysfs bus on Linux, from a storage IOCTL on Windows — and deriving it a
/// second time from the device string alone would silently lose the Windows
/// answer, leaving the menu and the toast contradicting each other.
fn spawn_eject(window: &MainWindow, state: &AppState, device: String, op: EjectOp, hotplug: bool) {
    if shutdown::stopping(state) {
        return;
    }
    // First invalidate any watcher installation still in flight — otherwise
    // it could resurrect a handle on the volume being ejected.
    state.watcher_gen.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut w) = state.watcher.lock() {
        *w = None; // releases the OS handle (otherwise it self-vetoes)
    }
    // The previews' watches hold folder handles too; the refresh that ends
    // the eject lets them watch again.
    preview::release_watches(state);
    let weak = window.as_weak();
    let lang = state.snapshot_config().language;
    let lease = crate::background_work::acquire();
    std::thread::spawn(move || {
        let _lease = lease;
        let res = match op {
            EjectOp::SafeRemove => favnyr_core::eject::safe_remove(&device, hotplug),
            EjectOp::Disconnect => favnyr_core::eject::disconnect(&device),
        };
        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = weak.upgrade() else { return };
            let strings = w.global::<crate::Strings>();
            match res {
                Ok(()) => {
                    show_notice_ok(
                        &w,
                        match op {
                            EjectOp::SafeRemove if hotplug => strings.get_net_ejected(),
                            EjectOp::SafeRemove => strings.get_net_released(),
                            EjectOp::Disconnect => strings.get_net_disconnected(),
                        },
                    );
                    // This runs back on the UI thread but outside any state
                    // handle: the closure crossed a thread boundary, so it
                    // cannot carry one. The window's own refresh entry point
                    // is invoked instead — one implementation of the re-scan,
                    // not a second one that could drift.
                    w.invoke_sidebar_refresh(); // the drive is gone
                }
                Err(err) => {
                    let reason = i18n::eject_error_message(lang, &err);
                    show_notice(&w, format!("{}: {reason}", strings.get_net_eject_failed()));
                }
            }
            w.invoke_refresh(); // re-lists the active panel + re-arms the watcher
        });
    });
}

/// (Re)builds the "Places" sidebar model (drives, shortcuts,
/// network, trash) from `favnyr-core::places` and pushes it to the UI.
/// Fingerprint of what the capacity gauges currently DISPLAY.
///
/// Hashes the rendered figures and warning levels, never the raw byte counts:
/// a volume ticking over by a few kilobytes changes its bytes constantly while
/// the text stays "38.0 / 64.0 GB". Comparing what is drawn means the sidebar is
/// rebuilt only when the user would actually see a difference, which keeps the
/// existing "rebuild only if changed" contract intact — a rebuild replaces the
/// row models and would otherwise churn under an idle disk.
fn drives_space_signature(lang: Lang) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for place in favnyr_core::places::drives() {
        let space = drive_space_ui(&place, lang);
        place.path.hash(&mut hasher);
        space.level.hash(&mut hasher);
        space.text.hash(&mut hasher);
        space.text_short.hash(&mut hasher);
        space.hint.hash(&mut hasher);
    }
    hasher.finish()
}

/// Volumes seen but not mounted, re-read only when the block topology moved.
/// Listing them spawns a process, which is why the answer is kept: the sidebar
/// is rebuilt far more often than a disk is plugged in.
fn cached_unmounted_volumes(state: &AppState) -> Vec<favnyr_core::places::Place> {
    // Two independent facts invalidate the answer: a disk appearing or
    // leaving, which moves the block topology; and a volume of this very list
    // becoming mounted, which must drop it from the list — and mounting does
    // NOT touch `/sys/class/block`. Both reads are plain files.
    let signature = favnyr_core::places::block_signature()
        ^ favnyr_core::places::drives_signature().rotate_left(32);
    let mut cache = state.volumes_cache.borrow_mut();
    if cache.0 != signature {
        *cache = (signature, favnyr_core::places::unmounted_volumes());
    }
    cache.1.clone()
}

fn refresh_sidebar(window: &MainWindow, state: &AppState) {
    use favnyr_core::places::{self, PlaceKind};
    let config = state.snapshot_config();
    let lang = config.language;
    let place_item = |place| crate::sidebar::place_item(place, lang);
    let shortcuts = crate::sidebar::shortcut_entries(&config.sidebar_shortcut_redirects)
        .into_iter()
        .map(|(origin, place)| (origin, place_item(place)))
        .collect::<Vec<_>>();
    // Keep sections strictly grouped: local, Windows portable
    // devices, then network. An MTP isn't a core `Place`/`PathBuf`.
    let filesystem = places::drives();
    let mut filesystem_drives = filesystem
        .iter()
        .filter(|p| p.kind != PlaceKind::Network)
        .cloned()
        .map(place_item)
        .collect::<Vec<_>>();
    // Volumes present but not mounted come after the mounted ones: what is
    // reachable now reads first.
    filesystem_drives.extend(cached_unmounted_volumes(state).into_iter().map(place_item));
    #[cfg(any(windows, target_os = "linux"))]
    let drives = {
        let mut drives = filesystem_drives;
        for (label, handle) in portable_devices() {
            drives.push(SidebarPlace {
                label: label.into(),
                path: handle.into(),
                kind: 5,
                removable: false,
                // A phone is unplugged by hand, but it offers no release entry
                // — Favnyr never mounted it.
                hotplug: true,
                device: SharedString::new(),
                // A phone is addressed through an opaque handle, not a path a
                // filesystem call can measure; asking its capacity would be a
                // device query on the UI thread.
                space_level: -1,
                space_used_ratio: 0.0,
                space_text: SharedString::new(),
                space_text_short: SharedString::new(),
                space_hint: SharedString::new(),
                root: SharedString::new(),
                depth: 0,
                expandable: false,
                expanded: false,
                loading: false,
            });
        }
        drives
    };
    #[cfg(not(any(windows, target_os = "linux")))]
    let drives = filesystem_drives;
    let network = filesystem
        .into_iter()
        .filter(|p| p.kind == PlaceKind::Network)
        .map(place_item)
        .collect::<Vec<_>>();
    let trash = vec![place_item(places::trash_place())];

    // Entries the user hid leave their section for its restore list. The
    // trash is never hidden: it has no header to bring it back from.
    let hidden = &config.sidebar_hidden_places;
    let (drives, hidden_drives) = sidebar_hidden::partition(
        hidden.section(SidebarSection::Drives),
        sidebar_hidden::keyed_by_path(drives),
    );
    let (shortcuts, hidden_shortcuts) =
        sidebar_hidden::partition(hidden.section(SidebarSection::Shortcuts), shortcuts);
    let (network, hidden_network) = sidebar_hidden::partition(
        hidden.section(SidebarSection::Network),
        sidebar_hidden::keyed_by_path(network),
    );
    window.set_sidebar_hidden_drives(ModelRc::new(VecModel::from(hidden_drives)));
    window.set_sidebar_hidden_shortcuts(ModelRc::new(VecModel::from(hidden_shortcuts)));
    window.set_sidebar_hidden_network(ModelRc::new(VecModel::from(hidden_network)));

    // The four models remain semantic and stable; only their Slint rank
    // varies with the global preference. Trash stays outside this ordering.
    // The three sections that unfold carry their open subfolders as rows.
    window.set_sidebar_places_drives(ModelRc::new(VecModel::from(sidebar_tree::rows_with_trees(
        state, 0, drives,
    ))));
    window.set_sidebar_places_shortcuts(ModelRc::new(VecModel::from(
        sidebar_tree::rows_with_trees(state, 1, shortcuts),
    )));
    window.set_sidebar_places_network(ModelRc::new(VecModel::from(sidebar_tree::rows_with_trees(
        state, 3, network,
    ))));
    window.set_sidebar_places_trash(ModelRc::new(VecModel::from(trash)));
    // A place nobody has looked at yet is probed off the UI thread, so one
    // without a subfolder shows no chevron.
    sidebar_tree::probe_unprobed(window, state);
}

/// Pushes the workspace-specific collapse state and the global config order to Slint.
/// Called at startup, when loading a workspace, and on reset; no
/// parallel visual logic decides default values.
fn push_sidebar_sections_ui(window: &MainWindow, state: &AppState) {
    let sections = state.sidebar_sections.get();
    window.set_sidebar_shortcuts_collapsed(sections.shortcuts_collapsed);
    window.set_fav_section_collapsed(sections.favorites_collapsed);
    window.set_sidebar_drives_collapsed(sections.drives_collapsed);
    window.set_sidebar_network_collapsed(sections.network_collapsed);
    window.set_sidebar_section_order(ModelRc::new(VecModel::from(
        state
            .snapshot_config()
            .sidebar_section_order
            .into_iter()
            .map(|section| section.index() as i32)
            .collect::<Vec<_>>(),
    )));
}

/// Portable devices (phones, cameras) listed next to the drives. They carry no
/// filesystem path, so each platform resolves them through its own backend and
/// returns `(label, handle)` — the handle is opaque, and only the backend that
/// produced it knows how to open it.
#[cfg(any(windows, target_os = "linux"))]
fn portable_devices() -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        crate::winportable::devices()
            .into_iter()
            .map(|device| (device.name, device.shell_path))
            .collect()
    }
    #[cfg(target_os = "linux")]
    {
        crate::linportable::devices()
            .into_iter()
            .map(|device| (device.name, device.uri))
            .collect()
    }
}

/// Opens a portable device through the backend that produced its handle.
#[cfg(any(windows, target_os = "linux"))]
fn open_portable_device(handle: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        crate::winportable::open(handle)
    }
    #[cfg(target_os = "linux")]
    {
        crate::linportable::open(handle)
    }
}

/// Combined sidebar signature: core drive letters/mounts + the portable-device
/// list. The read is instant and never touches COM.
fn sidebar_drives_signature() -> u64 {
    let filesystem = favnyr_core::places::drives_signature();
    #[cfg(windows)]
    {
        filesystem ^ crate::winportable::signature().rotate_left(32)
    }
    #[cfg(target_os = "linux")]
    {
        // Mounts, portable devices and block topology are three independent
        // sources: a disk plugged in but never mounted moves only the last.
        filesystem
            ^ crate::linportable::signature().rotate_left(32)
            ^ favnyr_core::places::block_signature().rotate_left(16)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        filesystem
    }
}

// Tree-structured favorites ----------

/// Persists the favorites tree (logs on failure; never fatal).
/// Fingerprint of a shared store file as it currently sits on disk.
///
/// Modified time AND length: on a filesystem whose timestamps are coarse, two
/// edits within the same tick would otherwise look identical, and a length
/// change is free to read alongside.
///
/// Every store shared between instances uses this: reading it is a `stat` —
/// microseconds — while parsing is not, so the cheap check gates the expensive
/// one.
fn file_stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn annotations_stamp() -> Option<(std::time::SystemTime, u64)> {
    file_stamp(&paths::annotations_path())
}

fn folder_state_stamp() -> Option<(std::time::SystemTime, u64)> {
    file_stamp(&paths::folder_state_path())
}

fn favorites_stamp() -> Option<(std::time::SystemTime, u64)> {
    file_stamp(&paths::favorites_path())
}

/// Re-reads the annotation store when the file changed under us.
///
/// One file is shared by every running instance, so a colour assigned in one
/// window must show up in the next listing of another. Reading the fingerprint
/// is a `stat` — microseconds — while parsing is not, so the cheap check gates
/// the expensive one. Same shape as the block signature gating the volume
/// inventory.
fn sync_annotations(state: &AppState) {
    let stamp = annotations_stamp();
    if *state.annotations_stamp.borrow() == stamp {
        return;
    }
    *state.annotations.borrow_mut() =
        favnyr_core::annotations::AnnotationStore::load(&paths::annotations_path());
    *state.annotations_stamp.borrow_mut() = stamp;
    state.annotations_dirty.set(true);
}

/// The store, for reading a listing.
fn annotations_now(
    state: &AppState,
) -> std::cell::Ref<'_, favnyr_core::annotations::AnnotationStore> {
    sync_annotations(state);
    state.annotations.borrow()
}

/// The store, for changing it. The re-read happens FIRST, so a change made
/// meanwhile by another instance is merged rather than overwritten.
fn annotations_for_update(
    state: &AppState,
) -> std::cell::RefMut<'_, favnyr_core::annotations::AnnotationStore> {
    sync_annotations(state);
    state.annotations.borrow_mut()
}

/// Writes the store and records the fingerprint it produced, so the next check
/// does not re-read what this instance just wrote.
///
/// Cosmetic data: a failure is logged and never interrupts the operation that
/// asked for it.
fn save_annotations(state: &AppState, annotations: &favnyr_core::annotations::AnnotationStore) {
    state.annotations_dirty.set(true);
    if let Err(err) = annotations.save(&paths::annotations_path()) {
        error!(error = %err, "save annotations failed");
        return;
    }
    *state.annotations_stamp.borrow_mut() = annotations_stamp();
}

/// Re-reads directory-owned state when another process changed it. The return
/// value lets the polling path re-list visible folders only when needed.
fn sync_folder_state(state: &AppState) -> bool {
    let stamp = folder_state_stamp();
    if *state.folder_state_stamp.borrow() == stamp {
        return false;
    }
    *state.folder_state.borrow_mut() = FolderStateStore::load(&paths::folder_state_path());
    *state.folder_state_stamp.borrow_mut() = stamp;
    true
}

fn folder_state_now(state: &AppState) -> std::cell::Ref<'_, FolderStateStore> {
    sync_folder_state(state);
    state.folder_state.borrow()
}

fn folder_state_for_update(state: &AppState) -> std::cell::RefMut<'_, FolderStateStore> {
    sync_folder_state(state);
    state.folder_state.borrow_mut()
}

fn save_folder_state(state: &AppState, folder_state: &FolderStateStore) {
    if let Err(err) = folder_state.save(&paths::folder_state_path()) {
        error!(error = %err, "save folder state failed");
        return;
    }
    *state.folder_state_stamp.borrow_mut() = folder_state_stamp();
}

/// Resolves the item addressed by the shared "Colour & note" flyout.
///
/// Tabs remain valid annotation targets while their drive is temporarily
/// unavailable. Favorites are rechecked because their stored target can change
/// while the menu is open. Only view selections need filtering by operation:
/// notes accept any single item, while colours apply to directories only.
fn annotation_target_paths(
    window: &MainWindow,
    state: &AppState,
    selection_folders_only: bool,
) -> Vec<PathBuf> {
    match window.get_mark_target_kind() {
        1 => {
            let panels = state.panels.borrow();
            panels
                .get(window.get_tab_menu_panel().max(0) as usize)
                .and_then(|panel| {
                    panel
                        .tabs
                        .tabs
                        .get(window.get_tab_menu_tab().max(0) as usize)
                        .map(|tab| tab.current_path.clone())
                })
                .into_iter()
                .collect()
        }
        2 => favorites_now(state)
            .path_of(window.get_fav_menu_id().as_str())
            .map(PathBuf::from)
            .filter(|path| favorite_path_is_directory(path))
            .into_iter()
            .collect(),
        _ if selection_folders_only => selected_paths(state)
            .into_iter()
            .filter(|path| acts_as_dir(path))
            .collect(),
        _ => selected_paths(state),
    }
}

/// Carries every path-owned reference after a successful in-app rename.
/// Annotations, favorites and sidebar redirects are persisted immediately;
/// tabs and their histories remain workspace state and follow the normal
/// workspace save lifecycle.
/// Opens the rename dialog for `source`, named `name`, which is also the
/// starting text: the current name is no conflict with itself.
fn open_rename_popup(
    window: &MainWindow,
    state: &AppState,
    source: PathBuf,
    name: SharedString,
    is_dir: bool,
) {
    *state.rename_source.borrow_mut() = Some(source);
    window.set_rename_current_name(name.clone());
    window.set_rename_current_is_dir(is_dir);
    window.set_rename_conflict(false);
    window.set_rename_replace_available(false);
    window.set_rename_name_error(SharedString::new());
    window.set_rename_new_name(name);
    window.set_rename_popup_open(true);
}

fn track_renamed_path(window: &MainWindow, state: &AppState, from: &Path, to: &Path) {
    track_renamed_paths(window, state, &[(from.to_owned(), to.to_owned())]);
}

/// Apply chronological moves before saving each store once. Intermediate names
/// preserve ownership when two entries exchange their final names.
fn track_renamed_paths(window: &MainWindow, state: &AppState, steps: &[(PathBuf, PathBuf)]) {
    {
        let mut annotations = annotations_for_update(state);
        for (from, to) in steps {
            annotations.rename(from, to);
        }
        save_annotations(state, &annotations);
    }

    let favorites_changed = {
        let mut favorites = favorites_for_update(state);
        let mut changed = false;
        for (from, to) in steps {
            changed |= favorites.relocate_paths(from, to);
        }
        changed
    };
    if favorites_changed {
        save_favorites(state);
        push_favorites_ui(window, state);
    }

    let visible_shortcuts: Vec<PathBuf> = window
        .get_sidebar_places_shortcuts()
        .iter()
        .map(|place| PathBuf::from(place.path.as_str()))
        .collect();
    if visible_shortcuts
        .iter()
        .any(|path| bulk_rename::relocated(path, steps) != *path)
    {
        state.persist_config(|config| {
            if let [(from, to)] = steps {
                redirect_shortcuts_after_rename(
                    &mut config.sidebar_shortcut_redirects,
                    &visible_shortcuts,
                    from,
                    to,
                );
            } else {
                bulk_rename::redirect_shortcuts(
                    &mut config.sidebar_shortcut_redirects,
                    &visible_shortcuts,
                    steps,
                );
            }
        });
        refresh_sidebar(window, state);
    }

    // A previewed file keeps its preview under its new name.
    preview::follow_renames(window, state, steps);

    {
        let mut folder_state = folder_state_for_update(state);
        let mut changed = false;
        for (from, to) in steps {
            changed |= folder_state.relocate(from, to);
        }
        if changed {
            save_folder_state(state, &folder_state);
        }
    }

    let workspace_changed = {
        let mut panels = state.panels.borrow_mut();
        let mut closed_tabs = state.closed_tabs.borrow_mut();
        let mut changed = false;
        for (from, to) in steps {
            changed |= relocate_open_paths(&mut panels, &mut closed_tabs, from, to);
        }
        changed
    };
    if workspace_changed {
        state.persist_workspace();
    }
}

fn update_folder_state(
    state: &AppState,
    mutate: impl FnOnce(&mut FolderStateStore) -> bool,
) -> bool {
    let mut folder_state = folder_state_for_update(state);
    let changed = mutate(&mut folder_state);
    if changed {
        save_folder_state(state, &folder_state);
    }
    changed
}

fn append_paths_to_manual_order(state: &AppState, paths: &[PathBuf]) -> bool {
    update_folder_state(state, |folder_state| folder_state.append_paths(paths))
}

/// Folder of the active tab of `panel_index`, whatever its view shows.
fn panel_folder(state: &AppState, panel_index: usize) -> Option<PathBuf> {
    let panels = state.panels.borrow();
    let panel = panels.get(panel_index)?;
    Some(panel.tabs.tabs.get(panel.tabs.active)?.current_path.clone())
}

/// Turns the manual order of `directory` on or off, makes `panel_index` the
/// active view and redraws every view, since the mode belongs to the folder
/// and not to the tab showing it. Turning it off discards the stored order.
fn set_manual_order(
    window: &MainWindow,
    state: &AppState,
    panel_index: usize,
    directory: &Path,
    on: bool,
) {
    update_folder_state(state, |folder_state| {
        if on {
            folder_state.enable(directory, Vec::new())
        } else {
            folder_state.disable(directory)
        }
    });
    *state.active_panel.borrow_mut() = panel_index;
    if !directory.as_os_str().is_empty() {
        refresh_all_panels(window, state);
    }
}

/// Folder shown by `panel_index` when a reorder drop may act on it, with
/// whether it is already in manual order.
///
/// A folder in manual order always accepts one. Any other does only when the
/// setting lets a reorder switch it on, and while its listing is flat: split
/// into sections it would be redrawn without them at the drop, which would
/// then not land where it was shown. Search results come from several
/// folders and are never reordered.
fn reorder_target(state: &AppState, panel_index: usize) -> Option<(PathBuf, bool)> {
    let (directory, sectioned) = {
        let panels = state.panels.borrow();
        let panel = panels.get(panel_index)?;
        if panel.search.is_some() || !panel.tabs.shows_listing() {
            return None;
        }
        let tab = panel.tabs.tabs.get(panel.tabs.active)?;
        (tab.current_path.clone(), tab.group.by.is_some())
    };
    if folder_state_now(state).is_manual(&directory) {
        return Some((directory, true));
    }
    (state.config.borrow().reorder_enables_manual_order && !sectioned).then_some((directory, false))
}

/// Puts the folder shown by `panel_index` in manual order when a reorder
/// drop is about to act on it and may (see [`reorder_target`]), starting
/// from the order on screen so the drop lands where it was shown. `None`
/// when no reorder may act there, otherwise whether the folder was switched
/// just now.
fn ensure_manual_order(state: &AppState, panel_index: usize) -> Option<bool> {
    let (directory, manual) = reorder_target(state, panel_index)?;
    if manual {
        return Some(false);
    }
    // A filter shows part of the listing only: an order started from it
    // would rank what is hidden after everything else.
    if state.panel_filter_active(panel_index) {
        return None;
    }
    let names: Vec<String> = state
        .panels
        .borrow()
        .get(panel_index)?
        .rows_model
        .iter()
        .map(|row| row.name.to_string())
        .collect();
    info!(dir = %directory.display(), "folder switched to manual order by a reorder");
    update_folder_state(state, |folder_state| folder_state.enable(&directory, names));
    Some(true)
}

fn manual_order_insertion_for_panel(
    state: &AppState,
    panel_index: usize,
    gap: usize,
) -> Option<ManualOrderInsertion> {
    let (directory, names) = {
        let panels = state.panels.borrow();
        let panel = panels.get(panel_index)?;
        if panel.search.is_some() {
            return None;
        }
        let tab = panel.tabs.tabs.get(panel.tabs.active)?;
        (
            tab.current_path.clone(),
            panel
                .rows_model
                .iter()
                .map(|row| row.name.to_string())
                .collect::<Vec<_>>(),
        )
    };
    if !folder_state_now(state).is_manual(&directory) {
        return None;
    }
    let gap = gap.min(names.len());
    Some(ManualOrderInsertion {
        directory,
        before: names.get(gap).cloned(),
        after: gap
            .checked_sub(1)
            .and_then(|index| names.get(index))
            .cloned(),
        fallback_gap: gap,
    })
}

fn insert_manual_order_names(
    order: &mut Vec<String>,
    insertion: &ManualOrderInsertion,
    names: &[String],
) -> bool {
    let mut seen = HashSet::new();
    let names: Vec<&String> = names
        .iter()
        .filter(|name| seen.insert(name.as_str()))
        .collect();
    if names.is_empty() {
        return false;
    }
    let previous = order.clone();
    order.retain(|candidate| !seen.contains(candidate.as_str()));
    let insert_at = insertion
        .before
        .as_ref()
        .and_then(|before| order.iter().position(|name| name == before))
        .or_else(|| {
            insertion.after.as_ref().and_then(|after| {
                order
                    .iter()
                    .position(|name| name == after)
                    .map(|index| index + 1)
            })
        })
        .unwrap_or_else(|| insertion.fallback_gap.min(order.len()));
    order.splice(insert_at..insert_at, names.into_iter().cloned());
    *order != previous
}

fn apply_manual_order_insertion(
    state: &AppState,
    insertion: &ManualOrderInsertion,
    targets: &[PathBuf],
) -> bool {
    let names: Vec<String> = targets
        .iter()
        .filter(|target| {
            target
                .parent()
                .is_some_and(|parent| ops::paths_equal(parent, &insertion.directory))
        })
        .filter_map(|target| {
            target
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
        })
        .collect();
    update_folder_state(state, |folder_state| {
        let Some(order) = folder_state.order_mut(&insertion.directory) else {
            return false;
        };
        insert_manual_order_names(order, insertion, &names)
    })
}

fn redirect_shortcuts_after_rename(
    redirects: &mut std::collections::BTreeMap<String, String>,
    visible_shortcuts: &[PathBuf],
    from: &Path,
    to: &Path,
) -> bool {
    let mut changed = false;
    for destination in redirects.values_mut() {
        if let Some(relocated) = ops::relocated_path(Path::new(destination), from, to) {
            *destination = relocated.to_string_lossy().into_owned();
            changed = true;
        }
    }
    for path in visible_shortcuts {
        if let Some(relocated) = ops::relocated_path(path, from, to) {
            let key = path.to_string_lossy().into_owned();
            let value = relocated.to_string_lossy().into_owned();
            if redirects.get(&key) != Some(&value) {
                redirects.insert(key, value);
                changed = true;
            }
        }
    }
    changed
}

fn relocate_open_paths(
    panels: &mut [Panel],
    closed_tabs: &mut [TabState],
    from: &Path,
    to: &Path,
) -> bool {
    let mut changed = false;
    for panel in panels {
        if let Some(relocated) = ops::relocated_path(&panel.displayed_path, from, to) {
            panel.displayed_path = relocated;
            changed = true;
        }
        for tab in &mut panel.tabs.tabs {
            if let Some(relocated) = ops::relocated_path(&tab.current_path, from, to) {
                tab.current_path = relocated;
                changed = true;
            }
            changed |= tab.history.relocate(from, to);
        }
    }
    for tab in closed_tabs {
        let path = Path::new(&tab.path);
        if let Some(relocated) = ops::relocated_path(path, from, to) {
            tab.path = relocated.to_string_lossy().into_owned();
            changed = true;
        }
    }
    changed
}

/// Updates cosmetic fields in place: no directory scan, model replacement,
/// selection reset or drag interruption. Unchanged stores cost only a stat.
fn refresh_annotations_ui(window: &MainWindow, state: &AppState) {
    let annotations = annotations_now(state);
    if !state.annotations_dirty.replace(false) {
        return;
    }
    refresh_annotation_models(&annotations, &window.get_panels(), &window.get_fav_nodes());
    drop(annotations);
    if regroup_colored_folder_panels(state) {
        update_panels_ui(window, state);
        // Background deliveries carry their original row index and verify the
        // full path before writing. Rebuild their queues with the new indices
        // so a safe rejection cannot leave a moved row without pending data.
        request_thumbnails(state);
        request_folder_stats(window, state);
        request_imgmeta(state);
    }
}

/// Replaces a reordered model while keeping its cursor and range anchor tied
/// to paths. Shared by asynchronous date sorting and folder-colour grouping.
/// Lays the rows the panel holds out again, sections kept, after their
/// visuals or heights changed. Their order is already settled, so no colour
/// subdivision is applied again and the cursor and anchor stay where they
/// are.
fn relayout_arranged(
    panel: &Panel,
    listing: Listing,
    zoom: i32,
    compact_icon_rows: bool,
    item_spacing: i32,
) -> Vec<FileRow> {
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let arranged = arrange(
        listing,
        tab,
        zoom,
        compact_icon_rows,
        item_spacing,
        (-1, -1),
        panel.arranged_grid(),
    );
    let shown = arranged.shown.clone();
    panel.install_arranged(arranged);
    shown
}

/// Re-arranges rows the panel already holds, after their order, their
/// sections or the collapse state changed without a new listing. Rows keep
/// their selection, thumbnails and computed data. Nothing is republished when
/// the rows shown end up as they were, so the render window and the scroll
/// position stay put. Cursor and range-selection anchor continue to designate
/// the same entries, or none once theirs is hidden.
fn replace_reordered_rows(
    panel: &mut Panel,
    listing: Listing,
    compact_icon_rows: bool,
    item_spacing: i32,
) -> bool {
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let cursor = position_in(
        &listing.rows,
        row_path_at_model(&*panel.rows_model, tab.cursor),
    );
    let anchor = position_in(
        &listing.rows,
        row_path_at_model(&*panel.rows_model, tab.selection_anchor),
    );
    let arranged = arrange(
        listing,
        tab,
        tab.zoom,
        compact_icon_rows,
        item_spacing,
        (cursor, anchor),
        panel.arranged_grid(),
    );
    let same_shown = panel
        .rows_model
        .iter()
        .map(|row| row_path(&row))
        .eq(arranged.shown.iter().map(row_path));
    let same_stashed = panel
        .stashed_rows
        .borrow()
        .iter()
        .map(row_path)
        .eq(arranged.stashed.iter().map(row_path));
    if same_shown && same_stashed {
        return false;
    }
    let (cursor, anchor) = (arranged.cursor, arranged.anchor);
    panel.install_arranged(arranged);
    let tab = &mut panel.tabs.tabs[panel.tabs.active];
    tab.cursor = cursor;
    tab.selection_anchor = anchor;
    true
}

/// Reorders only panels using the colour grouping after an annotation update.
/// Rows keep their selection, thumbnails and computed data; only their order
/// and vertical geometry change. Cursor and range-selection anchors continue
/// to designate the same entries after the move.
fn regroup_colored_folder_panels(state: &AppState) -> bool {
    let (compact_icon_rows, item_spacing) = {
        let config = state.config.borrow();
        (
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    let folder_state = folder_state_now(state);
    let mut regrouped = false;
    let mut panels = state.panels.borrow_mut();
    for panel in panels.iter_mut() {
        let active = panel.tabs.active;
        let tab = &panel.tabs.tabs[active];
        if folder_state.is_manual(&tab.current_path)
            || tab.group_mode != GroupMode::ColoredFoldersFirst
        {
            continue;
        }

        let listing = panel.listing(true);
        regrouped |= replace_reordered_rows(panel, listing, compact_icon_rows, item_spacing);
    }
    regrouped
}

fn refresh_annotation_models(
    annotations: &favnyr_core::annotations::AnnotationStore,
    panels: &ModelRc<PanelView>,
    favorites: &ModelRc<FavNode>,
) {
    for panel in panels.iter() {
        for (index, mut row) in panel.rows.iter().enumerate() {
            // Each row retains its displayed parent, including during an
            // asynchronous navigation whose new listing has not arrived yet.
            let path = row_path(&row);
            let slot = i32::from(annotations.color_of(&path));
            let note = annotations.note_of(&path);
            if row.folder_slot != slot || row.comment != note {
                row.folder_slot = slot;
                row.comment = note.into();
                panel.rows.set_row_data(index, row);
            }
        }
        for (index, mut tab) in panel.tabs.iter().enumerate() {
            if tab.is_group {
                continue;
            }
            let slot = i32::from(annotations.color_of(Path::new(tab.path.as_str())));
            if tab.folder_slot != slot {
                tab.folder_slot = slot;
                panel.tabs.set_row_data(index, tab);
            }
        }
    }
    for (index, mut favorite) in favorites.iter().enumerate() {
        let slot = favorite_folder_slot(&favorite, annotations);
        if favorite.folder_slot != slot {
            favorite.folder_slot = slot;
            favorites.set_row_data(index, favorite);
        }
    }
}

/// Virtual containers and legacy file bookmarks do not carry folder colours.
fn favorite_folder_slot(
    favorite: &FavNode,
    annotations: &favnyr_core::annotations::AnnotationStore,
) -> i32 {
    if !favorite.is_container && favorite.is_dir {
        i32::from(annotations.color_of(Path::new(favorite.path.as_str())))
    } else {
        0
    }
}

/// Re-reads the favorites tree when the file changed under us. Same shape, and
/// the same reason, as `sync_annotations`: one file is shared by every running
/// instance, so a tree saved from this window must start from what the others
/// have written rather than from the view loaded at launch — which would drop
/// their additions without a trace.
fn sync_favorites(state: &AppState) {
    let stamp = favorites_stamp();
    if *state.favorites_stamp.borrow() == stamp {
        return;
    }
    *state.favorites.borrow_mut() = favorites::FavStore::load(&paths::favorites_path());
    *state.favorites_stamp.borrow_mut() = stamp;
}

/// The tree, for reading.
fn favorites_now(state: &AppState) -> std::cell::Ref<'_, favorites::FavStore> {
    sync_favorites(state);
    state.favorites.borrow()
}

/// The tree, for changing it. The re-read happens FIRST, so a change made
/// meanwhile by another instance is kept rather than overwritten.
fn favorites_for_update(state: &AppState) -> std::cell::RefMut<'_, favorites::FavStore> {
    sync_favorites(state);
    state.favorites.borrow_mut()
}

/// Writes the tree and records the fingerprint it produced, so the next check
/// does not re-read what this instance just wrote.
fn save_favorites(state: &AppState) {
    if let Err(err) = state.favorites.borrow().save(&paths::favorites_path()) {
        error!(error = %err, "save favorites failed");
        return;
    }
    *state.favorites_stamp.borrow_mut() = favorites_stamp();
}

/// Converts a flattened core node into a Slint struct (existence checked for
/// favorites → grayed out if the path is missing).
fn flat_to_favnode(
    f: &FlatFav,
    annotations: &favnyr_core::annotations::AnnotationStore,
) -> FavNode {
    // A network server root has no metadata of its own, yet Favnyr lists its
    // shares like a folder. Recognised from the text alone, it is shown as a
    // folder without waiting on the network at every refresh of the tree.
    let server = cfg!(windows) && rfs::unc_server_root(Path::new(f.path.as_str())).is_some();
    // One metadata read answers both questions and follows directory symlinks,
    // matching navigation. Containers carry no filesystem path.
    let metadata = (!f.is_container && !f.path.is_empty() && !server)
        .then(|| std::fs::metadata(&f.path).ok())
        .flatten();
    let available = f.is_container || f.path.is_empty() || server || metadata.is_some();
    let is_dir = server || metadata.is_some_and(|entry| entry.is_dir());
    // A file favorite is drawn with its own icon, resolved the way the views
    // resolve one and cached by path, so a tree of them costs one extraction
    // each per session. An empty image leaves the row on its document glyph.
    let icon = if !f.is_container && available && !is_dir {
        let path = Path::new(f.path.as_str());
        self_icon(path, &ext_of(path), false)
    } else {
        Image::default()
    };
    let mut node = crate::favorites_view::row(f, available, is_dir, icon);
    node.folder_slot = favorite_folder_slot(&node, annotations);
    node
}

// "Open with" openers ----------

/// Persists the openers store (logs on failure; never fatal).
fn save_openers(state: &AppState) {
    if let Err(err) = state.openers.borrow().save(&paths::openers_path()) {
        error!(error = %err, "save openers failed");
    }
}

/// Clamped position of the context menu so it doesn't overflow the window.
/// The dimensions follow the Slint template (`width: 240px`; height 402 px
/// for the full menu, 220 px for the "empty area" menu, see `ctx-on-empty`).
/// Is the selection an executable (→ "Use as application")?
fn is_executable_path(p: &Path) -> bool {
    #[cfg(windows)]
    {
        matches!(
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("exe") | Some("com")
        )
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        p.is_file()
            && p.metadata()
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
}

/// "Launchable by drop" target: broader than `is_executable_path` —
/// includes batch SCRIPTS, which are launched with the dropped files as arguments.
/// Windows: exe/com/cmd/bat. Other OSes: executable bit AND a type plausibly a
/// program (`FileKind::can_be_program`) → an "executable" image/doc (mode
/// 0777) is NOT a target. MUST stay consistent with the rows' `drop_runnable`
/// field (same hover feedback as the actual action).
fn is_drop_runnable(p: &Path) -> bool {
    #[cfg(windows)]
    {
        matches!(
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .as_deref(),
            Some("exe") | Some("com") | Some("cmd") | Some("bat")
        )
    }
    #[cfg(not(windows))]
    {
        is_executable_path(p)
            && rfs::classify_kind(p.extension().and_then(|e| e.to_str()), false)
                .can_be_program_with_extension(p.extension().and_then(|e| e.to_str()))
    }
}

/// Builds a `slint::Image` from the exe's icon (empty if unavailable).
fn opener_icon(path: &str) -> Image {
    let expanded = actions::expand_program_path(path);
    match openwith::icon_rgba(&expanded.to_string_lossy()) {
        Some((rgba, w, h)) => Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &rgba, w, h,
        )),
        None => Image::default(),
    }
}

/// Filters the already-built picker rows. Images are shared when cloned, so
/// typing never re-enumerates the OS or extracts executable icons again.
fn filtered_ow_picker_items(items: &[OpenerItem], filter: &str) -> Vec<OpenerItem> {
    let needle = filter.trim().to_lowercase();
    items
        .iter()
        .filter(|item| needle.is_empty() || item.label.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

fn opener_matches_filter(opener: &openers::Opener, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let haystack = format!(
        "{} {} {} {} {} {}",
        opener.label,
        opener.program,
        opener.assoc.as_deref().unwrap_or_default(),
        opener.args.join(" "),
        opener.default_exts.join(" "),
        opener.used_exts.join(" ")
    )
    .to_lowercase();
    haystack.contains(needle)
}

/// Returns the persisted recipe icon, with a lightweight fallback for commands
/// created by Favnyr versions that predate the `icon` field. Matching the
/// executable leaf also gives manually written commands for these well-known
/// tools the unsurprising icon, without probing the filesystem.
fn effective_opener_icon(opener: &openers::Opener) -> openers::OpenerIcon {
    if opener.icon != openers::OpenerIcon::None {
        return opener.icon;
    }
    let program = opener.program.trim().to_ascii_lowercase();
    let leaf = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program.as_str());
    let leaf = leaf.strip_suffix(".exe").unwrap_or(leaf);
    match leaf {
        "7z" | "7zz" | "7za" => openers::OpenerIcon::SevenZip,
        "tar" => openers::OpenerIcon::Archive,
        "xdg-email" => openers::OpenerIcon::Email,
        "kdeconnect-handler" | "bluetooth-sendto" | "blueman-sendto" => openers::OpenerIcon::Device,
        _ => openers::OpenerIcon::None,
    }
}

/// Builds the shared Slint row for Settings, the Open-with flyout and pinned
/// context-menu commands. Built-in SVGs need no executable-icon extraction.
fn opener_to_item(opener: &openers::Opener) -> OpenerItem {
    let icon = effective_opener_icon(opener);
    OpenerItem {
        id: opener.id.clone().into(),
        label: opener.label.clone().into(),
        available: opener.assoc.is_some() || actions::program_is_valid(&opener.program),
        icon: if icon == openers::OpenerIcon::None {
            opener_icon(&opener.program)
        } else {
            Image::default()
        },
        icon_kind: icon.as_i32(),
    }
}

/// Applies the filter to the cache of already-built items. Cloning a Slint `Image`
/// is a resource share; no Shell extraction or `Path::is_file` happens here.
fn push_filtered_openers_ui(window: &MainWindow, state: &AppState) {
    let needle = state.opener_filter.borrow().trim().to_lowercase();
    let store = state.openers.borrow();
    let cache = state.opener_settings_cache.borrow();
    let visible: Vec<OpenerItem> = cache
        .iter()
        .filter(|item| {
            store
                .get(item.id.as_str())
                .is_some_and(|opener| opener_matches_filter(opener, &needle))
        })
        .cloned()
        .collect();
    window.set_openers_all(ModelRc::new(VecModel::from(visible)));
}

/// Pushes the opener lists to the GUI (suggested submenu + Settings list).
/// The "Open with" flyout is filtered by the selected file's EXTENSION
/// → only suited programs, no more mixing. The Settings
/// list is built once, cached, then filtered in memory.
fn push_openers_ui(window: &MainWindow, state: &AppState) {
    // Extension of the 1st selected file (empty → falls back to global MRU).
    let ext = selected_paths(state)
        .first()
        .and_then(|p| {
            p.extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase())
        })
        .unwrap_or_default();
    let (suggested, all) = {
        let st = state.openers.borrow();
        let suggested: Vec<OpenerItem> = st
            .suggested_for_ext(&ext, 8)
            .into_iter()
            .map(opener_to_item)
            .collect();
        let all: Vec<OpenerItem> = st.openers.iter().map(opener_to_item).collect();
        (suggested, all)
    };
    window.set_openers_suggested(ModelRc::new(VecModel::from(suggested)));
    *state.opener_settings_cache.borrow_mut() = all;
    push_filtered_openers_ui(window, state);
}

/// Applies `edit` to whichever filter the active view is typing into, then
/// republishes the listing. The two filters are mutually exclusive and share
/// one keyboard stream, so the choice between them is made here once. A view
/// in manual order filters too: hiding entries never reaches the stored order,
/// which is reconciled on the complete listing before any filtering.
fn edit_active_filter(window: &MainWindow, state: &AppState, edit: impl FnOnce(&mut String)) {
    if state.active_ext_filter_on() {
        state.with_tabs_mut(|b| {
            let a = b.active;
            edit(&mut b.tabs[a].ext_filter);
        });
    } else {
        edit(&mut state.filter.borrow_mut());
    }
    let current = state.current_path();
    refresh_listing(window, state, &current);
    window.set_active_filter(state.filter.borrow().clone().into());
}

/// Pushes into `ctx-custom-entries` the commands pinned for context
/// `bit` (CTX_FILE / CTX_DIR / CTX_BACKGROUND). Called on every context menu
/// OPENING.
fn push_ctx_custom_entries(window: &MainWindow, state: &AppState, bit: u8, targets: &[PathBuf]) {
    let store = state.openers.borrow();
    let items: Vec<OpenerItem> = store
        .for_context(bit)
        .into_iter()
        .filter(|o| ctx_entry_applies(o, bit, targets))
        .map(opener_to_item)
        .collect();
    window.set_ctx_custom_entries(ModelRc::new(VecModel::from(items)));
}

/// Does a pinned command belong in the menu for `targets`?
///
/// Only the FILE entry is filtered — folders and the view background have no
/// extension. EVERY selected file must match: the command runs on all of them,
/// so offering it when some would fail is a trap. A single selection, the
/// common case, is unaffected either way.
fn ctx_entry_applies(opener: &openers::Opener, bit: u8, targets: &[PathBuf]) -> bool {
    if bit != openers::CTX_FILE || opener.ctx_exts.is_empty() {
        return true;
    }
    targets.iter().all(|p| {
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        opener.matches_ctx_ext(&ext)
    })
}

/// (Re)builds the Windows SHELL context menu for `targets` (selection, or
/// [current folder] for the dead zone — queried "as an item",
/// the item-context approach) and pushes the entries to the UI. The `IContextMenu`
/// session is kept in the state (the ids are only valid for it). Disabled /
/// failed / non-Windows leaves the list empty.
fn refresh_shell_menu(window: &MainWindow, state: &AppState, targets: &[PathBuf]) {
    window.set_ctx_shell_sub_open(false); // resets the flyout from a previous opening
    let enabled = state.config.borrow().shell_ctx_menu;
    if !enabled || targets.is_empty() {
        *state.shell_menu.borrow_mut() = None;
        window.set_ctx_shell_entries(ModelRc::new(VecModel::from(Vec::<ShellCtxEntry>::new())));
        return;
    }
    let work_dir = state.current_path();
    // Entries the user turned off are left out by the build itself, before
    // a submenu of theirs is filled.
    let disabled = state.config.borrow().shell_menu_disabled.clone();
    match crate::shellmenu::build_for_paths(targets, &work_dir, &disabled) {
        Some((session, entries)) => {
            // Feeds the settings' "detected entries" list.
            {
                let mut known = state.shell_known.borrow_mut();
                let mut grew = false;
                for e in &entries {
                    if !known.iter().any(|k| k == &e.label) {
                        known.push(e.label.clone());
                        grew = true;
                    }
                }
                drop(known);
                if grew {
                    refresh_shell_ext_rows(window, state);
                }
            }
            let mut items: Vec<ShellCtxEntry> = Vec::new();
            let mut subs: Vec<Vec<ShellCtxEntry>> = Vec::new();
            for e in &entries {
                let (has_sub, sub) = if e.children.is_empty() {
                    (false, -1)
                } else {
                    subs.push(
                        e.children
                            .iter()
                            .map(|c| ShellCtxEntry {
                                id: c.id as i32,
                                label: c.label.clone().into(),
                                icon: shell_icon(&c.icon),
                                monochrome: shell_icon_monochrome(&c.icon),
                                has_sub: false,
                                sub: -1,
                            })
                            .collect(),
                    );
                    (true, subs.len() as i32 - 1)
                };
                items.push(ShellCtxEntry {
                    id: e.id as i32,
                    label: e.label.clone().into(),
                    icon: shell_icon(&e.icon),
                    monochrome: shell_icon_monochrome(&e.icon),
                    has_sub,
                    sub,
                });
            }
            *state.shell_menu.borrow_mut() = Some(session);
            *state.shell_subs.borrow_mut() = subs;
            window.set_ctx_shell_entries(ModelRc::new(VecModel::from(items)));
        }
        None => {
            *state.shell_menu.borrow_mut() = None;
            *state.shell_subs.borrow_mut() = Vec::new();
            window.set_ctx_shell_entries(ModelRc::new(VecModel::from(Vec::<ShellCtxEntry>::new())));
        }
    }
}

/// RGBA bitmap of a shell menu item → `slint::Image` (empty if absent).
fn shell_icon(raw: &Option<(Vec<u8>, u32, u32)>) -> Image {
    match raw {
        Some((rgba, w, h)) => Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            rgba, *w, *h,
        )),
        None => Image::default(),
    }
}

/// A shell menu bitmap is "monochrome" when every OPAQUE pixel is effectively
/// grayscale (R≈G≈B). Windows system glyphs (e.g. the Win11 "Share" icon) are a
/// near-black single hue → unreadable on a dark menu; such icons are re-tinted to
/// the theme foreground via Slint `colorize`. COLOUR app icons (7-Zip, Git…) fail
/// the test and are left untouched.
fn shell_icon_monochrome(raw: &Option<(Vec<u8>, u32, u32)>) -> bool {
    let Some((rgba, _, _)) = raw else {
        return false;
    };
    let mut seen_opaque = false;
    for px in rgba.chunks_exact(4) {
        if px[3] < 24 {
            continue; // near-transparent → ignored (antialiasing edges)
        }
        seen_opaque = true;
        let (r, g, b) = (px[0] as i32, px[1] as i32, px[2] as i32);
        if r.max(g).max(b) - r.min(g).min(b) > 24 {
            return false; // a coloured pixel → not a monochrome glyph
        }
    }
    seen_opaque // only if the icon has at least one opaque pixel (not empty)
}

/// First FILE (non-folder) of the active view, from the listing ALREADY in
/// memory — no disk I/O. Serves as a probe target for the "file context".
fn first_file_in_active_panel(state: &AppState) -> Option<PathBuf> {
    let active = *state.active_panel.borrow();
    let panels = state.panels.borrow();
    let p = panels.get(active)?;
    (0..p.rows_model.row_count())
        .filter_map(|i| p.rows_model.row_data(i))
        .find(|r| !r.is_dir)
        .map(|r| row_path(&r))
}

/// LAZY probe of the shell menu — called when the "Detected Windows
/// entries" sub-tab opens, never at startup (the in-process COM scan
/// cost a wait cursor for a rarely-consulted list).
///
/// Probes BOTH registry contexts, which do NOT expose the same handlers
/// (`Directory\shell` vs `*\shell`, same on the COM side) — hence "file" entries
/// (Convert to PDF, Select left file…) missing from a "folder" probe:
///   - the current FOLDER;
///   - the first FILE of the active view, taken from the listing ALREADY loaded
///     (no I/O, and above all NO temporary file to create).
///
/// Only once per session; right-clicks keep enriching the list
/// (handlers specific to a file type only appear this way — see the
/// note displayed in the panel).
fn scan_shell_ext(window: &MainWindow, state: &AppState) {
    if !cfg!(windows) || state.shell_scanned.get() || !state.config.borrow().shell_ctx_menu {
        return;
    }
    state.shell_scanned.set(true);
    let dir = state.current_path();
    let mut targets: Vec<PathBuf> = vec![dir.clone()];
    if let Some(f) = first_file_in_active_panel(state) {
        targets.push(f);
    }
    let mut grew = false;
    let disabled = state.config.borrow().shell_menu_disabled.clone();
    for t in &targets {
        // The session (IContextMenu + HMENU) is discarded immediately: here we only want
        // the LABELS, not something to invoke.
        if let Some((_session, entries)) =
            crate::shellmenu::build_for_paths(std::slice::from_ref(t), &dir, &disabled)
        {
            let mut known = state.shell_known.borrow_mut();
            for e in entries {
                if !known.iter().any(|k| k == &e.label) {
                    known.push(e.label);
                    grew = true;
                }
            }
        }
    }
    if grew {
        refresh_shell_ext_rows(window, state);
    }
    info!(targets = targets.len(), "shell context menu probed (lazy)");
}

/// Pushes the "detected Windows entries" settings panel (labels seen, sorted,
/// checked unless hidden by the user).
fn refresh_shell_ext_rows(window: &MainWindow, state: &AppState) {
    let disabled = state.config.borrow().shell_menu_disabled.clone();
    let mut labels = state.shell_known.borrow().clone();
    // An entry turned off is no longer read from the Shell, so it is listed
    // from the settings themselves, where it can be turned back on.
    for label in &disabled {
        if !labels.contains(label) {
            labels.push(label.clone());
        }
    }
    labels.sort_by_key(|l| l.to_lowercase());
    let rows: Vec<ShellExtRow> = labels
        .into_iter()
        .map(|l| ShellExtRow {
            enabled: !disabled.iter().any(|d| d == &l),
            label: l.into(),
        })
        .collect();
    window.set_shell_ext_rows(ModelRc::new(VecModel::from(rows)));
}

/// Splits the "arguments" field (a single line) into individual arguments.
///
/// Spaces separate arguments, and quotes — single or double — group a run into
/// ONE argument, the shell convention every user already knows. Without them a
/// literal containing a space, such as an archive named `My Archive.7z`, could
/// not be expressed at all: the quotes would reach the program verbatim and it
/// would create two mangled files.
///
/// Quotes may open mid-argument (`-o{dir}/"My Folder"`), and an unclosed quote
/// simply runs to the end of the line rather than being reported as an error —
/// the field is edited live, so it is briefly unbalanced on almost every
/// keystroke.
///
/// TAGS are substituted AFTER this split, so a path containing spaces stays one
/// argument without any quoting from the user.
fn split_args(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut started = false; // distinguishes "" (an empty quoted argument) from no argument
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                started = true;
            }
            None if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            None => {
                current.push(c);
                started = true;
            }
        }
    }
    if started {
        args.push(current);
    }
    args
}

/// Renders ONE argument so that [`split_args`] hands it back unchanged.
///
/// Needed because an argument list is stored split, and putting it back in
/// front of the user means writing a command line again: joining with plain
/// spaces would lose exactly what made a path with spaces a single argument,
/// and the next save would tear it into pieces.
///
/// `split_args` has no escape character, so an argument is protected by the
/// quote it does not itself contain.
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if !arg
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\'')
    {
        return arg.to_string();
    }
    if !arg.contains('"') {
        return format!("\"{arg}\"");
    }
    if !arg.contains('\'') {
        return format!("'{arg}'");
    }
    // Both quote characters: neither can wrap the whole argument. A quote may
    // open anywhere inside a token, though, so each awkward character is
    // wrapped in the other quote and the pieces are written with nothing
    // between them — `split_args` rejoins them into one argument.
    let mut out = String::with_capacity(arg.len() + 2);
    for c in arg.chars() {
        match c {
            '"' => out.push_str("'\"'"),
            '\'' => out.push_str("\"'\""),
            c if c.is_whitespace() => {
                out.push('"');
                out.push(c);
                out.push('"');
            }
            c => out.push(c),
        }
    }
    out
}

/// Writes an argument list back as an editable command line. Inverse of
/// [`split_args`]: what this produces, that one splits back identically.
fn join_args(args: &[String]) -> String {
    args.iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Renders an `argv` for display, quoting whatever contains a space so that
/// argument boundaries stay readable. A plain join would show a single path
/// containing spaces exactly like two separate arguments.
fn display_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.contains(char::is_whitespace) {
                format!("\"{a}\"")
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses a list of extensions "png, jpg ; .gif" → `["png","jpg","gif"]`.
fn parse_exts(s: &str) -> Vec<String> {
    s.split([',', ';', ' '])
        .map(|x| {
            let x = x.trim();
            // `*.zip` is the shell spelling everyone reaches for, and it used to
            // be stored verbatim — matching nothing, with the entry silently
            // vanishing from the menu. A lone `*` is left alone: it IS the
            // wildcard (see `openers::CTX_EXT_ALL`).
            x.strip_prefix("*.")
                .unwrap_or(x)
                .trim_start_matches('.')
                .to_ascii_lowercase()
        })
        .filter(|x| !x.is_empty())
        .collect()
}

/// A ready-made command the user can install in one click.
struct Recipe {
    /// Tool the command drives, used to report unavailable recipe families.
    /// Never translated because it is a program name. It is deliberately not
    /// included in the visible label: the built-in icon already identifies the
    /// family without repeating "7z —" or "tar —" before every action.
    tool: &'static str,
    /// i18n key of the ACTION, e.g. "extract here". Deliberately shared between
    /// tools that do the same thing, so one translation serves all of them.
    label_key: &'static str,
    /// Program candidates, first launchable one wins — see
    /// [`actions::resolve_program`]. Entries that make no sense on the running
    /// platform are simply skipped, so one list covers Linux and Windows.
    programs: &'static [&'static str],
    args: &'static str,
    /// Menus the command is pinned to by default (see `openers::CTX_*`).
    ctx: u8,
    /// Extensions the FILE entry is restricted to; a lone [`openers::CTX_EXT_ALL`]
    /// means every file. The extract recipes narrow it to archives — offering
    /// "Extract here" on a text file is noise in the right-click menu.
    ctx_exts: &'static [&'static str],
    /// Visual family persisted with commands created from this template.
    icon: openers::OpenerIcon,
    archive_dialog: bool,
}

impl Recipe {
    /// Label shown on the row and used as the created command's name.
    fn label(&self, lang: Lang) -> String {
        i18n::tr(lang, self.label_key)
    }
}

/// Ready-made commands.
///
/// Archiving and sharing are the two jobs the custom-command system gets asked
/// to do most, and hand-writing the command line is precisely what these spare
/// the user. They stay editable templates: picking one opens the editor
/// prefilled instead of saving anything silently, so they double as a worked
/// example of what the tags can express.
///
/// Order matters — it is the display order: archivers first, grouped by tool,
/// then sharing.
///
/// The interactive compression recipe opens Favnyr's options dialog. Legacy
/// extraction templates are supervised when their executable and arguments
/// still match; other templates remain ordinary editable commands.
const RECIPES: &[Recipe] = &[
    Recipe {
        tool: "7z",
        label_key: "archive_compress_to",
        programs: thumbnail::SEVEN_ZIP_PROGRAMS,
        args: "a {dir}/{setname}.zip {files}",
        ctx_exts: &[openers::CTX_EXT_ALL],
        ctx: openers::CTX_FILE | openers::CTX_DIR,
        icon: openers::OpenerIcon::SevenZip,
        archive_dialog: true,
    },
    // ----- 7-Zip -----
    Recipe {
        tool: "7z",
        label_key: "ow_recipe_extract_here",
        programs: thumbnail::SEVEN_ZIP_PROGRAMS,
        args: "x -o{dir} {file}",
        ctx_exts: rfs::ARCHIVE_EXTENSIONS,
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::SevenZip,
        archive_dialog: false,
    },
    // Into a subfolder named after the archive, so a messy archive does not
    // scatter its contents over the current folder. 7-Zip creates the folder.
    Recipe {
        tool: "7z",
        label_key: "ow_recipe_extract_folder",
        programs: thumbnail::SEVEN_ZIP_PROGRAMS,
        args: "x -o{dir}/{stem} {file}",
        ctx_exts: rfs::ARCHIVE_EXTENSIONS,
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::SevenZip,
        archive_dialog: false,
    },
    // ----- tar -----
    // `-C {dir}` plus bare names: handed absolute paths, tar strips the leading
    // "/" and stores the whole tree leading to each file, so the archive held
    // `home/user/Docs/a.txt` instead of `a.txt`.
    Recipe {
        tool: "tar",
        label_key: "ow_recipe_compress_targz",
        programs: &["tar"],
        args: "-czf {dir}/{setname}.tar.gz -C {dir} {names}",
        ctx_exts: &[openers::CTX_EXT_ALL],
        ctx: openers::CTX_FILE | openers::CTX_DIR,
        icon: openers::OpenerIcon::Archive,
        archive_dialog: false,
    },
    // Own label key rather than the one 7z's identical-looking recipe uses:
    // this family carries a "Tar - " prefix in its wording, on top of the icon,
    // so its own args do not accidentally inherit changes made for 7z.
    // `-xf` alone detects gzip/bzip2/xz; `-C` needs the folder to exist, hence
    // the current one rather than a new subfolder.
    Recipe {
        tool: "tar",
        label_key: "ow_recipe_extract_here_tar",
        programs: &["tar"],
        args: "-xf {file} -C {dir}",
        ctx_exts: rfs::ARCHIVE_EXTENSIONS,
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::Archive,
        archive_dialog: false,
    },
    // `--one-top-level` (bare) both creates the destination folder — unlike
    // `-C`, which needs it to exist — and derives its name from the archive.
    // That derivation is why this reads `{file}` rather than a manufactured
    // path: Rust's `{stem}` strips only the LAST extension, turning
    // "archive.tar.gz" into "archive.tar"; tar's own suffix stripping gets the
    // compound ".tar.gz" right. Verified against a real archive, including a
    // name with extra dots in it, not assumed from the option's description.
    Recipe {
        tool: "tar",
        label_key: "ow_recipe_extract_folder_tar",
        programs: &["tar"],
        args: "-C {dir} --one-top-level -xf {file}",
        ctx_exts: rfs::ARCHIVE_EXTENSIONS,
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::Archive,
        archive_dialog: false,
    },
    // ----- Sharing -----
    // No cross-desktop standard exists on Linux: the entry Dolphin offers comes
    // from KDE's Purpose framework, a library with no command-line entry point.
    // These call the usual tools directly and read as actions, like the archive
    // recipes whose icon now carries the tool identity.
    //
    // One mail composer per item: `--attach` takes a single file, so a multiple
    // selection opens several windows — the run count shown under the preview
    // says so before anything is saved.
    Recipe {
        tool: "",
        label_key: "ow_recipe_share_email",
        programs: &["xdg-email"],
        args: "--attach {file}",
        ctx_exts: &[openers::CTX_EXT_ALL],
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::Email,
        archive_dialog: false,
    },
    // The GUI handler, not `kdeconnect-cli`: it opens a picker limited to
    // paired, reachable devices, whereas the CLI demands a device id up front.
    Recipe {
        tool: "",
        label_key: "ow_recipe_share_kdeconnect",
        programs: &["kdeconnect-handler"],
        args: "{file}",
        ctx_exts: &[openers::CTX_EXT_ALL],
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::Device,
        archive_dialog: false,
    },
    // Both take the files last and show a device chooser when none is given,
    // so the whole selection goes in one run.
    Recipe {
        tool: "",
        label_key: "ow_recipe_share_bluetooth",
        programs: &["bluetooth-sendto", "blueman-sendto"],
        args: "{files}",
        ctx_exts: &[openers::CTX_EXT_ALL],
        ctx: openers::CTX_FILE,
        icon: openers::OpenerIcon::Device,
        archive_dialog: false,
    },
];

/// Publishes the recipes whose tool is actually installed. The others are left
/// out entirely rather than shown as unusable, and the block disappears when
/// none remains. Each row carries its index in [`RECIPES`], since filtering
/// makes the displayed order no longer match the table's.
///
/// Rows are dealt into two balanced COLUMNS, filled top to bottom so a tool's
/// recipes stay adjacent. The split lives here because Slint's `for` cannot
/// carry an inline slice.
///
/// Also words the tools that resolved to nothing. Naming them is what answers
/// "why is my archiver missing?", and deriving the list from the table keeps it
/// correct on both platforms — outside Windows a bare command resolves through
/// PATH, on Windows it never can, so a hard-coded list would promise tools that
/// are structurally unreachable there.
fn push_recipes_ui(window: &MainWindow, state: &AppState) {
    let lang = state.snapshot_config().language;
    let mut rows: Vec<OwRecipe> = Vec::new();
    let mut missing: Vec<&str> = Vec::new();
    for (index, r) in RECIPES.iter().enumerate() {
        if actions::resolve_program(r.programs).is_some() {
            rows.push(OwRecipe {
                label: r.label(lang).into(),
                index: index as i32,
                icon_kind: r.icon.as_i32(),
            });
        } else if !r.tool.is_empty() && !missing.contains(&r.tool) {
            missing.push(r.tool);
        }
    }
    let mid = rows.len().div_ceil(2);
    let (col1, col2) = rows.split_at(mid);
    window.set_ow_recipes_col1(ModelRc::new(VecModel::from(col1.to_vec())));
    window.set_ow_recipes_col2(ModelRc::new(VecModel::from(col2.to_vec())));
    let hint = if missing.is_empty() {
        String::new()
    } else {
        i18n::tr(lang, "ow_recipes_missing")
            .replace("{tools}", &i18n::process_list(lang, &missing, false))
    };
    window.set_ow_recipes_missing(hint.into());
}

/// Recomputes the command's live preview + the program's validity (popup).
fn recompute_ow_preview(window: &MainWindow, state: &AppState) {
    let program = window.get_ow_popup_program().to_string();
    let args = split_args(&window.get_ow_popup_args());
    // An OS association app (Windows UWP/Store, Linux `.desktop`) has no exe
    // to validate; otherwise the program must exist (path) OR be a PATH
    // command on Linux — see `program_is_valid`.
    window
        .set_ow_popup_valid(window.get_ow_popup_is_store() || actions::program_is_valid(&program));
    if window.get_ow_popup_archive_dialog() {
        let lang = state.config.borrow().language;
        window.set_ow_popup_preview(i18n::tr(lang, "archive_compress_to").into());
        window.set_ow_popup_runs(i18n::tr(lang, "ow_runs_once").into());
        return;
    }
    let selection = selected_paths(state);
    // Sample used to resolve the tags. A bare "example.txt" would leave `{dir}`
    // empty, so an argument like `{dir}/out.7z` would render as "/out.7z" and
    // suggest the file lands at the filesystem root. The stand-in is therefore
    // built inside the current folder, which is what the command will really see.
    let sample = selection.first().cloned().unwrap_or_else(|| {
        let dir = state.current_path();
        if dir.as_os_str().is_empty() {
            PathBuf::from("example.txt")
        } else {
            dir.join("example.txt")
        }
    });
    let temp = openers::Opener {
        id: String::new(),
        label: String::new(),
        program: program.clone(),
        assoc: None,
        icon: openers::OpenerIcon::None,
        archive_dialog: false,
        args,
        default_exts: Vec::new(),
        default_no_ext: false,
        used_exts: Vec::new(),
        use_count: 0,
        last_used: 0,
        elevated: false, // has no effect on the preview (renders the argv only)
        ctx_menu: 0,
        ctx_exts: Vec::new(),
    };
    let ctx = openers::TagContext::from_path(&sample);
    // `{files}` runs once over the whole selection, so the preview must show
    // the expanded list rather than a single file — otherwise it would suggest
    // the wrong mode entirely.
    let argv = if temp.expands_list() {
        let refs: Vec<&Path> = if selection.is_empty() {
            vec![sample.as_path()]
        } else {
            selection.iter().map(PathBuf::as_path).collect()
        };
        temp.render_for_batch(&ctx, &refs)
    } else {
        temp.render_for_file(&ctx)
    };
    let prog_name = Path::new(&program)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.clone());
    window.set_ow_popup_preview(format!("{prog_name} {}", display_argv(&argv)).into());
    window.set_ow_popup_runs(run_count_text(
        state.snapshot_config().language,
        temp.has_tag() && !temp.expands_list(),
        selection.len(),
    ));
}

/// Sentence telling how many processes the command will start.
///
/// The count is not a detail: an argument template that mentions a tag runs
/// ONCE PER SELECTED FILE, otherwise a single process receives them all. That
/// rule was previously invisible — the preview always rendered one file, so a
/// command about to start twenty processes looked exactly like one starting a
/// single process.
fn run_count_text(lang: Lang, per_file: bool, selected: usize) -> SharedString {
    if !per_file {
        return i18n::tr(lang, "ow_runs_once").into();
    }
    match selected {
        // Nothing selected (typically from Settings): state the rule instead of
        // a count that would only be true right now.
        0 => i18n::tr(lang, "ow_runs_per_file"),
        1 => i18n::tr(lang, "ow_runs_once"),
        n => i18n::tr(lang, "ow_runs_n_times").replace("{n}", &n.to_string()),
    }
    .into()
}

/// Replaces an opener's list of "Favnyr default" extensions.
fn apply_default_exts(state: &AppState, id: &str, exts: &[String]) {
    let mut s = state.openers.borrow_mut();
    if let Some(o) = s.openers.iter_mut().find(|o| o.id == id) {
        o.default_exts.clear();
    }
    for e in exts {
        s.set_default_ext(id, e, true);
    }
}

/// Creates a Windows `<name>.lnk` shortcut in `cur` pointing to `target`.
/// Empty `name` → derived from the target's name. Adds the `.lnk` extension if
/// missing; refuses an invalid name or an already-existing target/`.lnk`. Returns the
/// created file name (for the cursor), or `None` on failure.
fn create_shortcut_entry(
    window: &MainWindow,
    lang: Lang,
    cur: &Path,
    name: &str,
    target: &str,
) -> Option<String> {
    if target.is_empty() {
        return None;
    }
    let target_path = PathBuf::from(target);
    // Entered name, otherwise the target's name (without extension).
    let base = if name.is_empty() {
        target_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        name.to_string()
    };
    if base.is_empty() || !ops::is_valid_entry_name(&base) {
        error!(name = base, "invalid shortcut name");
        return None;
    }
    let file_name = if base.to_ascii_lowercase().ends_with(".lnk") {
        base
    } else {
        format!("{base}.lnk")
    };
    let lnk_path = cur.join(&file_name);
    if lnk_path.exists() {
        error!(path = %lnk_path.display(), "shortcut already exists");
        return None;
    }
    match openwith::create_shortcut(&lnk_path, &target_path) {
        Ok(()) => {
            info!(lnk = %lnk_path.display(), target, "created shortcut");
            Some(file_name)
        }
        Err(err) => {
            error!(error = %err, "create shortcut failed");
            show_file_failure(window, lang, "create_failed", &lnk_path, err.as_ref());
            None
        }
    }
}

/// "Create shortcut" (file context menu): creates in `cur` a
/// link named `name` to `target`. Symlink tab → `ops::link_as` (Unix symlink
/// / Windows junction|hardlink, like "Link here"); Shortcut tab → `.lnk`
/// (reuses `create_shortcut_entry`). Returns the created name (for the cursor).
fn create_link_entry(
    window: &MainWindow,
    lang: Lang,
    cur: &Path,
    name: &str,
    target: &str,
) -> Option<String> {
    // Defensive only: the confirm button already requires both fields, so
    // there is nothing to explain here that the disabled button has not said.
    if name.is_empty() || target.is_empty() {
        return None;
    }
    // Symlink tab checked → direct link with the exact name; otherwise .lnk shortcut.
    if window.get_create_link_symlink() {
        if !ops::is_valid_entry_name(name) {
            // The field is checked as it is typed, so reaching this means it
            // changed under the click. Say why rather than doing nothing: the
            // popup stays open carrying the reason, as a creation does.
            error!(name, "invalid link name");
            push_create_name_status(window, lang, name, EntryNameAvailability::Invalid);
            return None;
        }
        let dst = cur.join(name);
        match ops::link_as(&PathBuf::from(target), &dst) {
            Ok(()) => {
                info!(link = %dst.display(), target, "created symlink");
                Some(name.to_string())
            }
            Err(err) => {
                // Give visible feedback instead of failing silently. The full
                // reason (cross-volume, privilege, filesystem) goes to the log;
                // the toast stays concise.
                error!(error = %err, "create symlink failed");
                show_file_failure(window, lang, "link_failed", &dst, &err);
                None
            }
        }
    } else {
        create_shortcut_entry(window, lang, cur, name, target)
    }
}

/// Opens a directory after the active tab using the configured display defaults.
fn open_dir_in_new_tab(window: &MainWindow, state: &AppState, dir: &Path) {
    let dir = dir.to_path_buf();
    open_dirs_in_new_tabs(window, state, std::slice::from_ref(&dir));
}

/// Opens one tab per directory, each after the previous one, and lands on the
/// first: the tabs then read in the order they were given, and a single
/// directory behaves exactly as it did before several became possible. The
/// others load the first time they are shown, like tabs restored at startup.
fn open_dirs_in_new_tabs(window: &MainWindow, state: &AppState, dirs: &[PathBuf]) {
    let default_display = TabDisplayDefaults::from(&*state.config.borrow());
    let opened = state.with_tabs_mut(|book| {
        let at = book.open_all_after_active(dirs, default_display)?;
        Some(book.tabs[at].current_path.clone())
    });
    if let Some(dir) = opened {
        load_directory(window, state, &dir, false);
    }
}

/// The folders a "new tab" request names, in view order and without repeats:
/// a folder is itself, a file is the folder holding it. Shared by the menu
/// entry, which words itself from how many there are, and by the action that
/// opens them, so the count can never promise more than the opening delivers.
/// An empty selection keeps the folder in view, the only target left.
fn new_tab_targets(state: &AppState, selection: &[PathBuf]) -> Vec<PathBuf> {
    let current = state.current_path();
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for path in selection {
        let dir = directory_target(path).unwrap_or_else(|| {
            path.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| current.clone())
        });
        if seen.insert(reservation_key(&dir)) {
            targets.push(dir);
        }
    }
    if targets.is_empty() {
        targets.push(current);
    }
    targets
}

/// If `path` is a Windows `.lnk` shortcut pointing to a FOLDER, opens it
/// in a new tab of the active view and returns `true` (the caller stops
/// there); otherwise `false` (default opening). A `.lnk` to a FILE/app
/// falls back to normal opening (the shell launches the target). Always `false`
/// outside Windows: symbolic links there are followed natively by the listing
/// (a folder symlink is navigated like a folder).
fn open_shortcut_as_tab(window: &MainWindow, state: &AppState, path: &Path) -> bool {
    #[cfg(windows)]
    {
        let is_lnk = path
            .extension()
            .map(|e| e.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false);
        if is_lnk
            && let Some(target) = crate::openwith::resolve_shortcut(path)
            && target.is_dir()
        {
            info!(lnk = %path.display(), target = %target.display(), "open .lnk folder in new tab");
            open_dir_in_new_tab(window, state, &target);
            return true;
        }
        false
    }
    #[cfg(not(windows))]
    {
        let _ = (window, state, path);
        false
    }
}

/// Resolves a path that should be treated as a folder: a real
/// directory, a folder symlink/junction (already followed by `Path::is_dir`), or
/// a Windows `.lnk` whose target is a directory. The `.lnk` case is a COM
/// resolution, so the cheap extension test gates it. Callers resolve selected
/// items when an action or drag starts, never during pointer movement.
fn directory_target(p: &Path) -> Option<PathBuf> {
    if p.is_dir() {
        return Some(p.to_path_buf());
    }
    #[cfg(windows)]
    {
        if p.extension()
            .map(|e| e.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false)
        {
            return crate::openwith::resolve_shortcut(p).filter(|target| target.is_dir());
        }
    }
    None
}

fn acts_as_dir(p: &Path) -> bool {
    directory_target(p).is_some()
}

fn single_directory_target(paths: &[PathBuf]) -> Option<PathBuf> {
    match paths {
        [path] => directory_target(path),
        _ => None,
    }
}

/// Lowercase extension of `path`, empty when it carries none.
fn ext_of(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// One launch: the files handed to a single application in one go.
#[derive(Debug, PartialEq)]
enum Launch {
    /// Files sharing a Favnyr opener travel together, so an editor opens one
    /// window holding all of them rather than one window each.
    Opener { id: String, paths: Vec<PathBuf> },
    /// No opener of its own: handed to the system, one launch per file — what
    /// the desktop file manager does.
    System(PathBuf),
}

/// Splits a selection into the launches that will open it, each file resolved
/// by ITS OWN extension: a text file and a picture chosen together each reach
/// their own application instead of both reaching the first one's.
///
/// Order is kept — a group appears where its first file did — so what opens
/// first is what the user sees first in the list.
fn plan_open(paths: &[PathBuf], opener_for: impl Fn(&str) -> Option<String>) -> Vec<Launch> {
    let mut out: Vec<Launch> = Vec::new();
    for path in paths {
        let Some(id) = opener_for(&ext_of(path)) else {
            out.push(Launch::System(path.clone()));
            continue;
        };
        let group = out.iter_mut().find_map(|launch| match launch {
            Launch::Opener { id: other, paths } if *other == id => Some(paths),
            _ => None,
        });
        match group {
            Some(group) => group.push(path.clone()),
            None => out.push(Launch::Opener {
                id,
                paths: vec![path.clone()],
            }),
        }
    }
    out
}

/// Runs one opener over the files it was chosen for, and records the use so the
/// "Open with" list keeps its order of preference.
fn run_default_opener(
    window: &MainWindow,
    state: &AppState,
    op: &openers::Opener,
    paths: &[PathBuf],
    ext: &str,
) {
    if let Err(err) = archive::run_opener(window, state, op, paths) {
        error!(error = %err, "run default opener failed");
        notice(
            window,
            i18n::tr(state.config.borrow().language, "ow_run_failed").replace("{name}", &op.label),
            NoticeKind::Error,
        );
        return;
    }
    state.openers.borrow_mut().record_use(&op.id, Some(ext));
    save_openers(state);
}

/// Opens ONE file (never a folder): the Favnyr default for its extension if
/// there is one, otherwise the OS default.
fn open_one_file_default(window: &MainWindow, state: &AppState, path: &PathBuf) {
    let ext = ext_of(path);
    // Bound BEFORE the branch, and it must stay that way. The `Ref` a scrutinee
    // produces lives for the WHOLE body of an `if let`, and running the opener
    // takes the same cell mutably to record the use. Inlining this reads fine
    // and compiles fine; it panics at run time.
    let opener = state.openers.borrow().default_for(&ext).cloned();
    if let Some(op) = opener {
        run_default_opener(window, state, &op, std::slice::from_ref(path), &ext);
        return;
    }
    #[cfg(windows)]
    if should_try_image_gallery(&ext) {
        match actions::try_open_image_gallery(path, &ext) {
            Ok(true) => return,
            Ok(false) => {}
            Err(err) => {
                // Unreadable association, incompatible URI, or Photos protocol
                // unavailable: the standard OS opening below still
                // preserves access to the file, possibly without the gallery.
                debug!(error = %err, path = %path.display(), "Photos gallery activation unavailable");
            }
        }
    }
    match actions::open_path(path) {
        Err(err) => error!(error = %err, path = %path.display(), "open file failed"),
        // A program Favnyr started itself: its outcome is worth waiting for.
        // Anything the desktop launched returns nothing to watch.
        Ok(Some(watch)) => watch_launch(window, state, path, watch),
        Ok(None) => {}
    }
}

/// Waits for a program to finish and raises a banner only if it failed almost
/// at once.
///
/// The wait is a blocking read on the program's standard error, so it runs on
/// its own thread. That thread is parked in a system call for as long as the
/// program lives, which costs no processor time: it is also what keeps a
/// chatty program from being frozen by a pipe nobody empties.
///
/// A failure arriving later than the watch window is written to the log and
/// nowhere else. An editor closed with an error two hours after being started
/// has nothing to do with the double-click that opened it, and a banner then
/// would be noise.
fn watch_launch(window: &MainWindow, state: &AppState, path: &Path, watch: actions::WatchedLaunch) {
    let lang = state.snapshot_config().language;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let weak = window.as_weak();

    std::thread::spawn(move || {
        let Some(failure) = watch.wait_for_early_failure() else {
            return;
        };
        let message = launch_failure_message(lang, &name, &failure);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                notice(&w, message, NoticeKind::Error);
            }
        });
    });
}

#[cfg(test)]
mod launch_failure_tests {
    use super::launch_failure_message;
    use crate::actions::EarlyFailure;
    use favnyr_core::i18n::Lang;

    #[test]
    fn what_the_program_printed_is_what_the_banner_says() {
        let failure = EarlyFailure {
            code: Some(1),
            message: "run with sudo".into(),
        };
        let shown = launch_failure_message(Lang::En, "my_script.sh", &failure);
        assert!(shown.contains("my_script.sh"), "{shown}");
        assert!(shown.contains("run with sudo"), "{shown}");
        // The reason replaces the code, which on its own teaches nothing.
        assert!(!shown.contains('1'), "{shown}");
    }

    #[test]
    fn a_silent_program_still_reports_its_code() {
        let failure = EarlyFailure {
            code: Some(127),
            message: String::new(),
        };
        let shown = launch_failure_message(Lang::En, "my_script.sh", &failure);
        assert!(shown.contains("127"), "{shown}");
    }

    #[test]
    fn a_program_ended_by_a_signal_reports_neither() {
        let failure = EarlyFailure {
            code: None,
            message: String::new(),
        };
        let shown = launch_failure_message(Lang::En, "my_script.sh", &failure);
        assert!(shown.contains("my_script.sh"), "{shown}");
    }

    #[test]
    fn a_verbose_program_is_cut_to_its_last_lines() {
        // The reason sits at the end, and a banner cannot hold a build log.
        let mut message = String::new();
        for i in 0..40 {
            message.push_str(&format!("line {i}\n"));
        }
        message.push_str("fatal: no such file");
        let failure = EarlyFailure {
            code: Some(2),
            message,
        };
        let shown = launch_failure_message(Lang::En, "my_script.sh", &failure);
        assert!(shown.contains("fatal: no such file"), "{shown}");
        assert!(!shown.contains("line 0"), "{shown}");
        assert!(shown.len() < 200, "banner too long: {shown}");
    }

    #[test]
    fn the_three_sentences_are_translated() {
        for key in [
            "run_failed_with_message",
            "run_failed_code",
            "run_failed_unknown",
        ] {
            assert_ne!(crate::i18n::tr(Lang::En, key), key, "{key}");
        }
    }
}

/// The sentence shown for a failed launch.
///
/// What the program printed comes first when there is any: it is the reason,
/// and the exit code alone rarely helps. Without it the code is still worth
/// saying, and a program killed by a signal reports neither.
fn launch_failure_message(lang: Lang, name: &str, failure: &actions::EarlyFailure) -> String {
    if !failure.message.is_empty() {
        // A program can be verbose on its way out; the banner takes the last
        // lines, which is where the reason sits.
        let reason: String = failure
            .message
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" ");
        return i18n::tr(lang, "run_failed_with_message")
            .replace("{name}", name)
            .replace("{reason}", reason.trim());
    }
    match failure.code {
        Some(code) => i18n::tr(lang, "run_failed_code")
            .replace("{name}", name)
            .replace("{code}", &code.to_string()),
        None => i18n::tr(lang, "run_failed_unknown").replace("{name}", name),
    }
}

/// Whether the destination manifestly cannot hold what the scan measured,
/// with the sentence that says so.
///
/// `None` lets the operation start. The check refuses only what is certain:
/// the measured size is what the sources occupy, which is an estimate of what
/// will be written and never the exact figure. A sparse file or a volume that
/// compresses writes less, many small files on a volume with large blocks
/// write more, so nothing is added to the comparison and nothing is shaved
/// off it.
///
/// A replaced target is not counted as space regained, because it is not: the
/// existing file goes to the trash, which sits on that same volume and gives
/// nothing back.
fn destination_too_small(
    volumes: &[favnyr_core::places::Place],
    items: &[(PathBuf, PathBuf, Placement)],
    sizes: &[u64],
    copying: bool,
    lang: Lang,
) -> Option<String> {
    let destination = items.first()?.1.parent()?;
    let target = favnyr_core::places::volume_holding(volumes, destination)?;
    // A volume reporting nothing free is a volume nobody measured, a share
    // among them. There is then nothing to compare against.
    let free = (target.free_bytes > 0).then_some(target.free_bytes)?;
    // Only what crosses a volume boundary has to be written. A move inside
    // one volume renames its entries and writes nothing.
    let needed: u64 = items
        .iter()
        .zip(sizes)
        .filter(|((source, _, _), _)| {
            copying
                || favnyr_core::places::volume_holding(volumes, source).map(|volume| &volume.path)
                    != Some(&target.path)
        })
        .map(|(_, size)| *size)
        .sum();
    if needed <= free {
        return None;
    }
    let units = i18n::size_units(lang);
    Some(
        i18n::tr(lang, "op_destination_too_small")
            .replace("{needed}", &rfs::format_size(needed, units))
            .replace("{free}", &rfs::format_size(free, units)),
    )
}

/// Above this many files, opening them all is put to the user first. Each one
/// starts an application, so a selection made with Ctrl+A and an Enter pressed
/// out of habit would otherwise start a few hundred at once. The figure is the
/// one the Windows file manager has long used for the same guard.
const OPEN_MANY_PROMPT_AT: usize = 15;

/// Opens a whole selection of files, asking first when there are enough of them
/// for the answer to matter.
fn open_selected_files(window: &MainWindow, state: &AppState, paths: Vec<PathBuf>) {
    if paths.len() <= OPEN_MANY_PROMPT_AT {
        open_file_default(window, state, &paths);
        return;
    }
    let lang = state.config.borrow().language;
    window.set_open_many_body(
        i18n::tr(lang, "open_many_body")
            .replace("{count}", &paths.len().to_string())
            .into(),
    );
    *state.pending_open.borrow_mut() = paths;
    window.set_open_many_open(true);
}

/// Opens FILE(s), never a folder. Shared by the double-click AND by
/// Enter / the "Open" menu entry → identical behaviour.
///
/// Several files open together, each getting exactly the treatment it would
/// get alone — one rule to predict rather than two. Files that share a Favnyr
/// opener are the one exception, handed over in a single go so an editor opens
/// one window instead of several.
fn open_file_default(window: &MainWindow, state: &AppState, paths: &[PathBuf]) {
    if let [only] = paths {
        open_one_file_default(window, state, only);
        return;
    }
    let plan = plan_open(paths, |ext| {
        state
            .openers
            .borrow()
            .default_for(ext)
            .map(|o| o.id.clone())
    });
    for launch in plan {
        match launch {
            Launch::Opener { id, paths } => {
                let Some(op) = state.openers.borrow().get(&id).cloned() else {
                    continue;
                };
                let ext = paths.first().map(|p| ext_of(p)).unwrap_or_default();
                run_default_opener(window, state, &op, &paths, &ext);
            }
            Launch::System(path) => open_one_file_default(window, state, &path),
        }
    }
}

/// The Photos gallery attempt is strictly a Windows enhancement for
/// images opened via the OS association. Favnyr openers are processed before
/// this predicate, so Linux keeps its historical `xdg-open` path.
#[cfg(windows)]
fn should_try_image_gallery(extension: &str) -> bool {
    rfs::classify_kind(Some(extension), false) == FileKind::Image
}

/// Opens the "Custom command" popup in CREATE mode (optional
/// pre-filling of program/name). Shared by "Custom command", "Use as
/// application", and the promotion toast.
fn open_ow_create(window: &MainWindow, state: &AppState, program: &str, name: &str) {
    window.set_ow_popup_id(SharedString::new());
    window.set_ow_popup_name(name.into());
    window.set_ow_popup_program(program.into());
    window.set_ow_popup_icon_kind(openers::OpenerIcon::None.as_i32());
    window.set_ow_popup_archive_dialog(false);
    window.set_ow_popup_is_store(false); // creation = command with an executable
    window.set_ow_popup_args(SharedString::new());
    window.set_ow_popup_default_ext(SharedString::new());
    window.set_ow_popup_default_no_ext(false);
    window.set_ow_popup_used_ext(SharedString::new());
    window.set_ow_popup_elevated(false); // unchecked by default
    window.set_ow_popup_ctx_file(false); // not pinned by default
    // Every file, so ticking "Files" changes nothing about who sees the entry
    // until the user narrows it down deliberately.
    window.set_ow_popup_ctx_ext(openers::CTX_EXT_ALL.into());
    window.set_ow_popup_ctx_dir(false);
    window.set_ow_popup_ctx_bg(false);
    recompute_ow_preview(window, state);
    window.set_ow_popup_open(true);
    window.set_ow_popup_focus_armed(true);
}

/// Pushes the flattened tree + the container dropdown to the GUI.
fn push_favorites_ui(window: &MainWindow, state: &AppState) {
    let fav = favorites_now(state);
    let annotations = annotations_now(state);
    let rows: Vec<FavNode> = fav
        .flatten()
        .iter()
        .map(|row| flat_to_favnode(row, &annotations))
        .collect();
    window.set_fav_nodes(ModelRc::new(VecModel::from(rows)));
    // Toggles "Collapse all" (if ≥1 container is expanded) / "Expand all".
    window.set_fav_can_collapse(fav.any_expanded());

    // Popup dropdown: "Root" + all indented containers.
    let (ids, labels) = crate::favorites_view::containers(&fav, state.config.borrow().language);
    window.set_fav_container_labels(ModelRc::new(VecModel::from(labels)));
    *state.fav_container_ids.borrow_mut() = ids;
}

/// Confirms that a favorite directory is still there, with the "not found"
/// notice when it is not. Only directories reach this: a favorite pointing at a
/// file is launched instead of being navigated, and never stands in for the
/// folder around it.
fn resolve_fav_dir(window: &MainWindow, p: &Path, lang: Lang) -> Option<PathBuf> {
    // A network server root counts, as Favnyr lists its shares.
    if rfs::is_listable(p) {
        return Some(p.to_path_buf());
    }
    notice(
        window,
        i18n::tr(lang, "fav_toast_missing"),
        NoticeKind::FavMissing,
    );
    None
}

/// Returns a sidebar place only when Favnyr can navigate it without a
/// potentially blocking local probe. Network paths are validated by listing.
fn resolve_sidebar_place_dir(path: &str) -> Option<PathBuf> {
    let path = PathBuf::from(path);
    if path.as_os_str().is_empty() {
        return None;
    }
    (favnyr_core::places::is_network_path(&path) || path.is_dir()).then_some(path)
}

/// The folder a place dragged out of the side panel stands for. Only folders,
/// the home folder, drives and network places can be dragged; the trash,
/// portable devices and unmounted volumes have no path to open or bookmark.
fn dragged_place_dir(path: &str, kind: i32) -> Option<PathBuf> {
    if matches!(kind, 0 | 1 | 2 | 4) {
        resolve_sidebar_place_dir(path)
    } else {
        None
    }
}

/// Address of the toolkit the interface is built with, credited on the About
/// page of the settings.
const SLINT_ADDRESS: &str = "https://slint.dev";

/// Web addresses of the About page, in the order it lists them: the latest
/// release, the issue tracker, then the interface toolkit. The first two
/// derive from the repository declared in the package manifest, so they
/// follow it if the project moves.
fn about_links() -> [String; 3] {
    let repository = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
    [
        format!("{repository}/releases/latest"),
        format!("{repository}/issues"),
        SLINT_ADDRESS.to_owned(),
    ]
}

/// Opens a new default tab at an exact gap in any existing view.
fn open_path_in_tab_at(
    window: &MainWindow,
    state: &AppState,
    path: PathBuf,
    panel: i32,
    gap: i32,
    group: &str,
) -> bool {
    let Some(panel) = usize::try_from(panel).ok() else {
        return false;
    };
    let default_display = TabDisplayDefaults::from(&*state.config.borrow());
    {
        let mut panels = state.panels.borrow_mut();
        let Some(target) = panels.get_mut(panel) else {
            return false;
        };
        let destination = tabs::batch::Destination {
            gap: gap.max(0) as usize,
            group: (!group.is_empty()).then(|| group.to_owned()),
        };
        if tabs::batch::insert(
            &mut target.tabs,
            Tab::new(path.clone(), default_display),
            &destination,
        )
        .is_err()
        {
            return false;
        }
    }
    *state.active_panel.borrow_mut() = panel;
    load_directory(window, state, &path, false);
    true
}

/// Shared navigation drop for directories from views and the sidebar.
/// An exact tab gap wins over the panel center or its split edges.
fn open_directory_at_drop(
    window: &MainWindow,
    state: &AppState,
    path: PathBuf,
    panel: i32,
    gap: i32,
    zone: i32,
    group: &str,
) -> bool {
    if gap >= 0 || zone == 1 {
        let insert_at = if gap >= 0 { gap } else { i32::MAX };
        return open_path_in_tab_at(window, state, path, panel, insert_at, group);
    }
    let Ok(panel) = usize::try_from(panel) else {
        return false;
    };
    if !(2..=5).contains(&zone) {
        return false;
    }
    let dir = if zone == 4 || zone == 5 {
        SplitDir::Column
    } else {
        SplitDir::Row
    };
    if !split_with_path(state, path, panel, dir, zone == 2 || zone == 4) {
        return false;
    }
    refresh_all_panels(window, state);
    true
}

/// Opens a favorite path in a NEW tab of the active view: folder →
/// tab on the folder; file → tab on its parent (we locate it, we
/// don't execute it). Path not found → "notice" toast.
fn fav_open_path_new_tab(window: &MainWindow, state: &AppState, p: PathBuf) {
    let lang = state.config.borrow().language;
    let Some(target) = resolve_fav_dir(window, &p, lang) else {
        return;
    };
    let default_display = TabDisplayDefaults::from(&*state.config.borrow());
    let opened = state.with_tabs_mut(|book| {
        let a = book.open_after_active(target, default_display);
        book.tabs[a].current_path.clone()
    });
    load_directory(window, state, &opened, false);
}

/// What acting on a favorite leaf means, decided by what its target is.
enum FavAction {
    /// A directory, which the sidebar navigates to.
    Enter(PathBuf),
    /// A file, which is launched the way the views launch one.
    Launch(PathBuf),
}

/// Classifies a favorite target by what it is. `None` once it is gone, which
/// includes a path that exists as neither, such as a dangling symlink.
fn fav_action_for(path: PathBuf) -> Option<FavAction> {
    // A network server root is entered like a folder, its shares listed.
    if rfs::is_listable(&path) {
        return Some(FavAction::Enter(path));
    }
    if path.is_file() {
        return Some(FavAction::Launch(path));
    }
    None
}

/// Resolves a favorite leaf into the action its target calls for. `None` when
/// the favorite is unknown, or its target gone, the notice already shown.
fn fav_action(window: &MainWindow, state: &AppState, id: &str) -> Option<FavAction> {
    let path = PathBuf::from(favorites_now(state).path_of(id)?);
    let action = fav_action_for(path);
    if action.is_none() {
        notice(
            window,
            i18n::tr(state.config.borrow().language, "fav_toast_missing"),
            NoticeKind::FavMissing,
        );
    }
    action
}

/// Launches a favorite file: the Favnyr opener set as the default for its
/// extension when there is one, otherwise the system's. The same single entry
/// point the views use, so a file behaves identically wherever it is opened
/// from.
fn fav_launch(window: &MainWindow, state: &AppState, path: &PathBuf) {
    open_one_file_default(window, state, path);
}

/// Acts on a favorite IN the active tab: a directory replaces what the view
/// shows, where a file is launched.
///
/// Both buttons launch a file. A directory has two destinations worth telling
/// apart, this view or a new tab, but a file has only itself: offering it twice
/// would be offering the same thing twice.
fn fav_open_here(window: &MainWindow, state: &AppState, id: &str) {
    match fav_action(window, state, id) {
        Some(FavAction::Enter(dir)) => load_directory(window, state, &dir, true),
        Some(FavAction::Launch(file)) => fav_launch(window, state, &file),
        None => {}
    }
}

/// Acts on a favorite in a NEW tab, or launches it when it is a file (no-op if
/// container / unknown).
fn fav_open(window: &MainWindow, state: &AppState, id: &str) {
    match fav_action(window, state, id) {
        Some(FavAction::Enter(dir)) => fav_open_path_new_tab(window, state, dir),
        Some(FavAction::Launch(file)) => fav_launch(window, state, &file),
        None => {}
    }
}

/// Default alias of a path = its last component (otherwise the path).
fn default_alias(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

/// Folder colours and notes apply to directories only, so the shared flyout
/// filters its favorite target through this. Unrelated to what may be added to
/// Favorites, which accepts files as well.
fn favorite_path_is_directory(path: &Path) -> bool {
    path.is_dir()
}

/// Only an existing target may be newly added to Favorites, a file as readily
/// as a directory. The two behave differently once there, a directory being
/// navigated where a file is launched, but both are worth bookmarking.
/// Loading and manipulating older entries stays independent of this gate.
///
/// A network server root (`\\HOST`) counts as an existing folder: Favnyr lists
/// its shares, although the file system knows it as no directory at all.
fn favorite_target_exists(path: &Path) -> bool {
    rfs::is_listable(path) || path.exists()
}

/// Inserts validated targets in order, ignoring paths already in the container.
fn add_favorite_entries<'a>(
    store: &mut favorites::FavStore,
    paths: impl IntoIterator<Item = &'a PathBuf>,
    container: &str,
) -> usize {
    let mut added = 0;
    for path in paths {
        let path_str = path.display().to_string();
        if !store.container_has_path(container, &path_str)
            && store
                .add_favorite(container, &default_alias(path), &path_str)
                .is_some()
        {
            added += 1;
        }
    }
    added
}

/// Saves `paths` into the `container` favorites folder: deduplication
/// (already-present path ignored) + default alias, then saves + refreshes
/// the UI + appropriate toast (added / already present). SHARED core for drag
/// drops onto a favorites folder — intra/inter-instance tab and
/// a view's file selection — and aligned with `on_fav_save_commit`.
fn add_paths_to_favorite(
    window: &MainWindow,
    state: &AppState,
    paths: &[PathBuf],
    container: &str,
) -> bool {
    // EMPTY `container` = root (""): drop on the "no favorites" zone / favorites
    // dead zone. The model handles "" as the root container; the boundary here
    // only keeps out what no longer exists.
    let paths: Vec<&PathBuf> = paths
        .iter()
        .filter(|path| favorite_target_exists(path))
        .collect();
    if paths.is_empty() {
        return false;
    }
    let added = {
        let mut fav = favorites_for_update(state);
        add_favorite_entries(&mut fav, paths, container)
    };
    let lang = state.config.borrow().language;
    if added > 0 {
        save_favorites(state);
        push_favorites_ui(window, state);
        notice(
            window,
            i18n::tr(lang, "fav_toast_added"),
            NoticeKind::FavAdded,
        );
    } else {
        // Nothing added = everything already existed (the container is guaranteed valid on
        // hover) → neutral info, not an error.
        notice(
            window,
            i18n::tr(lang, "fav_toast_exists"),
            NoticeKind::FavExists,
        );
    }
    true
}

/// Opens the "Save as favorite" popup for a set of paths.
fn open_fav_save_popup(window: &MainWindow, state: &AppState, mut paths: Vec<PathBuf>) {
    paths.retain(|path| favorite_target_exists(path));
    if paths.is_empty() {
        return;
    }
    let multi = paths.len() > 1;
    let target = if multi {
        i18n::footer_items_text(state.snapshot_config().language, paths.len())
    } else {
        paths[0].display().to_string()
    };
    let alias = if multi {
        String::new()
    } else {
        default_alias(&paths[0])
    };
    *state.fav_save_pending.borrow_mut() = paths;
    push_favorites_ui(window, state); // refreshes the container dropdown
    window.set_fav_save_multi(multi);
    window.set_fav_save_target(target.into());
    window.set_fav_save_alias(alias.into());
    window.set_fav_container_index(0);
    window.set_fav_save_open(true);
}

/// A release outside the visible favorites tree has no reorder target. The
/// geometric helper clamps by design for edge scrolling, so this semantic gate
/// must run before its result is allowed to mutate the tree.
fn fav_drop_target(
    commit_reorder: bool,
    cur_y: f32,
    row_top: f32,
    row_idx: i32,
    count: i32,
) -> Option<(i32, i32)> {
    commit_reorder.then(|| fav_drag_target(cur_y, row_top, row_idx, count))
}

/// Applies a node move based on the computed target/zone. Returns
/// `true` if the tree changed.
fn fav_perform_move(state: &AppState, src_id: &str, target_index: i32, zone: i32) -> bool {
    crate::favorites_view::perform_move(
        &mut favorites_for_update(state),
        src_id,
        target_index,
        zone,
    )
}

/// ASYNCHRONOUS initial population of the panels. The window is displayed
/// immediately (empty panels); ONE background thread lists the current folder
/// of each panel (the ACTIVE one first — perceived priority) and delivers the
/// results to the UI thread via a channel + `invoke_from_event_loop` (the drain
/// callback has captured the non-Send `AppState`). Each delivery is applied
/// only if it's still FRESH (`Panel.pending_initial`, turned off by any
/// synchronous listing that occurred in the meantime: navigation, F5, watcher…).
fn initial_populate_async(window: &MainWindow, state: &AppState) {
    // Jobs frozen on the UI thread (path + view settings of the active tab).
    let active = *state.active_panel.borrow();
    let mut jobs: Vec<InitialListingJob> = Vec::new();
    let mut previews: Vec<usize> = Vec::new();
    {
        let folder_state = folder_state_now(state);
        let mut panels = state.panels.borrow_mut();
        for (i, p) in panels.iter_mut().enumerate() {
            if !p.tabs.shows_listing() {
                p.pending_initial = false;
                if p.tabs.active_preview().is_some() {
                    previews.push(i);
                }
                continue;
            }
            p.pending_initial = true;
            let t = &p.tabs.tabs[p.tabs.active];
            let manual_order = folder_state.is_manual(&t.current_path);
            jobs.push(InitialListingJob {
                panel: i,
                path: t.current_path.clone(),
                show_hidden: t.show_hidden,
                sort: t.sort,
                group_mode: t.group_mode,
                sections: effective_sections(t.group, manual_order),
                manual_order,
            });
        }
    }
    if let Some(index) = jobs.iter().position(|job| job.panel == active) {
        let a = jobs.remove(index);
        jobs.insert(0, a);
    }
    // Views reopened on a preview read their file instead of a folder.
    for panel in previews {
        preview::show(window, state, panel);
    }
    // Empty panels pushed right away → the display no longer waits on the network.
    update_panels_ui(window, state);
    if jobs.is_empty() {
        return;
    }

    // Delivery: the worker PUSHES (idx, path, sorted result, denied?) then
    // wakes the UI thread. The (pure) sort is done on the worker; the conversion
    // to rows (`entry_to_row`: Slint images + icon cache) stays on the UI side.
    type Delivery = (
        usize,
        PathBuf,
        std::result::Result<(Vec<Entry>, usize), bool>,
    );
    let (tx, rx) = mpsc::channel::<Delivery>();
    {
        let st = state.clone();
        let weak = window.as_weak();
        let rx = Rc::new(RefCell::new(rx));
        window.on_initial_listing_drain(move || {
            let Some(w) = weak.upgrade() else { return };
            while let Ok((idx, path, res)) = rx.borrow().try_recv() {
                apply_initial_listing(&w, &st, idx, &path, res);
            }
        });
    }
    let weak = window.as_weak();
    std::thread::spawn(move || {
        for InitialListingJob {
            panel: idx,
            path,
            show_hidden,
            sort,
            group_mode,
            sections,
            manual_order,
        } in jobs
        {
            let res = match rfs::list_dir_counted(&path, show_hidden || manual_order) {
                Ok((mut entries, hidden)) => {
                    sort_entries(&mut entries, sort, group_mode, sections);
                    Ok((entries, hidden))
                }
                Err(err) => {
                    error!(error = %err, path = %path.display(), "initial list_dir failed");
                    // Same distinction as refresh_listing: access denied → toast;
                    // otherwise → "unavailable" tab (banner + re-check).
                    Err(matches!(
                        &err,
                        favnyr_core::Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied
                    ))
                }
            };
            if tx.send((idx, path, res)).is_err() {
                return; // receiver gone (window closed)
            }
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.invoke_initial_listing_drain();
                }
            });
        }
    });
}

/// Applies (UI thread) an initial listing delivered by the startup thread —
/// ONLY if the panel is still waiting for it (`pending_initial`) and its
/// active tab still points to the listed path.
fn apply_initial_listing(
    window: &MainWindow,
    state: &AppState,
    idx: usize,
    path: &Path,
    res: std::result::Result<(Vec<Entry>, usize), bool>,
) {
    let (lang, compact_icon_rows, item_spacing) = {
        let config = state.config.borrow();
        (
            config.language,
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    let is_active = idx == *state.active_panel.borrow();
    let manual_order = folder_state_now(state).is_manual(path);
    {
        let mut panels = state.panels.borrow_mut();
        let Some(p) = panels.get_mut(idx) else { return };
        let tab = &p.tabs.tabs[p.tabs.active];
        if !p.pending_initial || tab.current_path != path {
            return; // stale delivery (the user has already navigated / listed)
        }
        let big_icon = tab.preview;
        let grid = tab.item_arrangement == ItemArrangement::Grid;
        let group_mode = tab.group_mode;
        let sections = effective_sections(tab.group, manual_order);
        let show_hidden = tab.show_hidden;
        p.pending_initial = false;
        p.listing_failed = res.is_err();
        match res {
            Ok((mut entries, hidden_count)) => {
                if manual_order {
                    apply_manual_order(state, path, &mut entries, show_hidden);
                }
                let parent_display = path.display().to_string();
                let now = now_unix();
                let listing = entries_to_rows(
                    &entries,
                    &parent_display,
                    &RowContext {
                        lang,
                        now_unix: now,
                        big_icon,
                        grid,
                        compact_icon_rows,
                        colored_folders: effective_group_mode(group_mode, manual_order)
                            == GroupMode::ColoredFoldersFirst,
                        sections,
                        annotations: &annotations_now(state),
                        thumb_cache: Some(&state.thumb_cache),
                    },
                );
                folder_stats::remember_entries(state, p, &entries);
                arrange_rows(p, listing, -1, -1, compact_icon_rows, item_spacing);
                p.hidden_count = hidden_count;
                p.unavailable = false;
                p.last_recovery = None;
            }
            Err(denied) => {
                p.replace_rows(Vec::new());
                p.hidden_count = 0;
                p.unavailable = !denied;
                if denied && is_active {
                    show_notice(window, i18n::access_denied(lang));
                }
            }
        }
        p.displayed_path = path.to_path_buf();
    }
    update_panels_ui(window, state);
    // Any delivery may belong to a simultaneously visible view: the
    // global preview request must therefore be rebuilt even if this panel
    // isn't active (its listing may have arrived after the active panel's).
    request_thumbnails(state);
    // ACTIVE panel: watcher + other background work tied to navigation.
    request_folder_stats(window, state);
    if is_active {
        install_watcher(state, window, path);
        request_imgmeta(state);
    }
}

/// Refreshes each panel after a potentially multi-view operation.
/// Local folders are re-read directly; any network path, even in
/// a non-active split, goes through the async worker. The active panel keeps the
/// full route (`refresh_listing`) for its filter and its watcher.
fn refresh_all_panels(window: &MainWindow, state: &AppState) {
    let active_idx = *state.active_panel.borrow();
    let paths: Vec<PathBuf> = state
        .panels
        .borrow()
        .iter()
        .map(|panel| panel.tabs.tabs[panel.tabs.active].current_path.clone())
        .collect();

    let searching: Vec<usize> = state
        .panels
        .borrow()
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.search.is_some().then_some(i))
        .collect();
    let searching: HashSet<usize> = searching
        .into_iter()
        .filter(|&index| search::restart(window, state, index))
        .collect();
    // First re-read the local panels without publishing the UI between each one.
    for (index, path) in paths.iter().enumerate() {
        if index != active_idx
            && !searching.contains(&index)
            && !favnyr_core::places::is_network_path(path)
            && !rfs::is_unc_path(path)
        {
            relist_panel(state, index);
        }
    }

    // The network panels then start independently. The function publishes
    // their "in progress" state but performs no I/O on the UI thread.
    for (index, path) in paths.iter().enumerate() {
        if index != active_idx
            && !searching.contains(&index)
            && (favnyr_core::places::is_network_path(path) || rfs::is_unc_path(path))
        {
            request_async_panel_listing(window, state, index, path, String::new(), false);
        }
    }

    let active = paths.get(active_idx).cloned().unwrap_or_default();
    if searching.contains(&active_idx) {
        update_panels_ui(window, state);
        request_thumbnails(state);
        request_folder_stats(window, state);
        request_imgmeta(state);
        return;
    }
    if active.as_os_str().is_empty() {
        update_panels_ui(window, state);
        request_thumbnails(state);
        request_folder_stats(window, state);
        request_imgmeta(state);
    } else {
        let active_is_network =
            favnyr_core::places::is_network_path(&active) || rfs::is_unc_path(&active);
        refresh_listing(window, state, &active);
        if active_is_network {
            // The active listing will arrive later; the local panels already
            // re-read shouldn't wait on this network share for their visual work.
            request_thumbnails(state);
            request_folder_stats(window, state);
            request_imgmeta(state);
        }
    }
}

/// Re-lists ONE panel (its active tab) — used when an "unavailable"
/// folder becomes accessible again. Does NOT touch the watcher or the
/// thumbnails (the caller handles that for the active panel). Leaves the panel
/// unavailable if the listing still fails.
fn relist_panel(state: &AppState, i: usize) {
    let (lang, compact_icon_rows, item_spacing) = {
        let config = state.config.borrow();
        (
            config.language,
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    let mut panels = state.panels.borrow_mut();
    let Some(panel) = panels.get_mut(i) else {
        return;
    };
    if panel.search.is_some() || !panel.tabs.shows_listing() {
        return;
    }
    panel.pending_initial = false; // fresher than the initial population
    panel.pending_listing = false;
    panel.pending_select = None;
    panel.listing_failed = false;
    let path = panel.tabs.tabs[panel.tabs.active].current_path.clone();
    let sort = panel.tabs.tabs[panel.tabs.active].sort;
    let show_hidden = panel.tabs.tabs[panel.tabs.active].show_hidden;
    let group_mode = panel.tabs.tabs[panel.tabs.active].group_mode;
    let manual_order = folder_state_now(state).is_manual(&path);
    let big_icon = panel.tabs.tabs[panel.tabs.active].preview;
    let grid = panel.tabs.tabs[panel.tabs.active].item_arrangement == ItemArrangement::Grid;
    let sections = effective_sections(panel.tabs.tabs[panel.tabs.active].group, manual_order);
    let ext_on = panel.tabs.tabs[panel.tabs.active].ext_filter_on;
    let ext_txt = panel.tabs.tabs[panel.tabs.active].ext_filter.clone();
    let same_dir = panel.displayed_path == path;
    if !same_dir {
        panel.reset_rows_viewport();
    }
    let selected: std::collections::HashSet<String> = if same_dir {
        (0..panel.rows_model.row_count())
            .filter_map(|index| panel.rows_model.row_data(index))
            .filter(|row| row.selected)
            .map(|row| row.name.to_string())
            .collect()
    } else {
        std::collections::HashSet::new()
    };
    let anchor_name = if same_dir {
        let anchor = panel.tabs.tabs[panel.tabs.active].selection_anchor;
        usize::try_from(anchor)
            .ok()
            .and_then(|index| panel.rows_model.row_data(index))
            .map(|row| row.name.to_string())
    } else {
        None
    };
    match rfs::list_dir_counted(&path, show_hidden || manual_order) {
        Ok((mut entries, hidden_count)) => {
            sort_entries(&mut entries, sort, group_mode, sections);
            if manual_order {
                apply_manual_order(state, &path, &mut entries, show_hidden);
            }
            // After the manual order, which needs the complete listing to
            // reconcile: filtering first would drop the hidden names from the
            // stored order.
            apply_ext_filter(&mut entries, ext_on, &ext_txt);
            let parent_display = path.display().to_string();
            let now = now_unix();
            let Listing {
                mut rows,
                sections: runs,
                colored_folders: colored,
            } = entries_to_rows(
                &entries,
                &parent_display,
                &RowContext {
                    lang,
                    now_unix: now,
                    big_icon,
                    grid,
                    compact_icon_rows,
                    colored_folders: effective_group_mode(group_mode, manual_order)
                        == GroupMode::ColoredFoldersFirst,
                    sections,
                    annotations: &annotations_now(state),
                    thumb_cache: Some(&state.thumb_cache),
                },
            );
            for row in &mut rows {
                row.selected = selected.contains(row.name.as_str());
            }
            {
                let clipboard = state.clipboard.borrow();
                if matches!(clipboard.op, Some(ClipOp::Cut)) {
                    let cut_names: std::collections::HashSet<&str> = clipboard
                        .paths
                        .iter()
                        .filter(|candidate| candidate.parent() == Some(path.as_path()))
                        .filter_map(|candidate| {
                            candidate.file_name().and_then(|name| name.to_str())
                        })
                        .collect();
                    for row in &mut rows {
                        row.cut = cut_names.contains(row.name.as_str());
                    }
                }
            }
            let anchor = anchor_name
                .as_deref()
                .and_then(|name| rows.iter().position(|row| row.name.as_str() == name))
                .map(|index| index as i32)
                .unwrap_or(-1);
            folder_stats::remember_entries(state, panel, &entries);
            let (anchor, _) = arrange_rows(
                panel,
                Listing {
                    rows,
                    sections: runs,
                    colored_folders: colored,
                },
                anchor,
                anchor,
                compact_icon_rows,
                item_spacing,
            );
            let active = panel.tabs.active;
            panel.tabs.tabs[active].selection_anchor = anchor;
            panel.tabs.tabs[active].cursor = anchor;
            panel.hidden_count = hidden_count;
            panel.unavailable = false;
            panel.last_recovery = None;
            panel.displayed_path = path;
        }
        Err(err) => {
            let denied = matches!(
                &err,
                favnyr_core::Error::Io(io)
                    if io.kind() == std::io::ErrorKind::PermissionDenied
            );
            error!(error = %err, path = %path.display(), "panel relist failed");
            panel.replace_rows(Vec::new());
            let active = panel.tabs.active;
            panel.tabs.tabs[active].selection_anchor = -1;
            panel.tabs.tabs[active].cursor = -1;
            panel.hidden_count = 0;
            panel.unavailable = !denied;
            panel.listing_failed = true;
            panel.displayed_path = path;
        }
    }
}

/// Retry unavailable paths after a mount change, without probing the network
/// or showing credentials dialogs on the UI thread.
fn recheck_unavailable_panels(window: &MainWindow, state: &AppState) {
    let unavailable: Vec<usize> = {
        let panels = state.panels.borrow();
        panels
            .iter()
            .enumerate()
            .filter(|(_, p)| p.unavailable && p.tabs.group_page().is_none())
            .map(|(i, _)| i)
            .collect()
    };
    for index in unavailable {
        recovery::retry_view(window, state, index, false);
    }
}

/// Called when the active panel changes: refreshes the view on the new
/// active panel's current path (the model rebinding is implicit,
/// via update_panels_ui which pushes the updated PanelViews).
fn switch_active_panel(window: &MainWindow, state: &AppState) {
    if !state.with_tabs(TabBook::shows_listing) {
        state.watcher_gen.fetch_add(1, Ordering::SeqCst);
        preview::show(window, state, *state.active_panel.borrow());
        update_panels_ui(window, state);
        return;
    }
    let path = state.with_tabs(|book| book.tabs[book.active].current_path.clone());
    let query = state.panels.borrow()[*state.active_panel.borrow()]
        .search
        .as_ref()
        .filter(|session| session.root == path)
        .map(|session| session.query.clone());
    if let Some(query) = query {
        // A watcher belonging to the previously active folder must not restart
        // this view's search when that other folder changes.
        state.watcher_gen.fetch_add(1, Ordering::SeqCst);
        *state.filter.borrow_mut() = query.clone();
        window.set_active_filter(query.into());
    }
    refresh_listing(window, state, &path);
}

#[derive(Clone, Copy)]
enum NavAction {
    Back,
    Forward,
    Parent,
    Home,
    Refresh,
}

fn install_nav_callback(window: &MainWindow, state: &AppState, action: NavAction) {
    let st = state.clone();
    let weak = window.as_weak();
    let cb = move || {
        let Some(w) = weak.upgrade() else { return };
        match action {
            NavAction::Back => {
                // Back from a preview leaves it, like the key that opened it.
                if st.with_tabs(|book| book.active_preview().is_some()) {
                    preview::dismiss_active(&w, &st);
                    return;
                }
                // Folder we're LEAVING: if it's a direct child of the target, we
                // re-select it there ("where we came from", like Explorer).
                let left = st.current_path();
                let target = st.with_tabs_mut(|book| {
                    let a = book.active;
                    book.tabs[a].history.back()
                });
                if let Some(p) = target {
                    load_directory(&w, &st, &p, false);
                    select_child_from(&w, &st, &p, &left);
                }
            }
            NavAction::Forward => {
                let target = st.with_tabs_mut(|book| {
                    let a = book.active;
                    book.tabs[a].history.forward()
                });
                if let Some(p) = target {
                    load_directory(&w, &st, &p, false);
                }
            }
            NavAction::Parent => {
                // Up from a previewed file is the folder that holds it.
                if st.with_tabs(|book| book.active_preview().is_some()) {
                    preview::show_in_folder(&w, &st);
                    return;
                }
                let cur = st.current_path();
                // `Path::parent()`, or server root for a share root
                // `\\HOST\share`, for which `Path::parent()` returns `None`.
                let target = cur
                    .parent()
                    .map(Path::to_path_buf)
                    .or_else(|| rfs::unc_share_parent(&cur));
                if let Some(target) = target {
                    load_directory(&w, &st, &target, true);
                    // We select there the folder we just left.
                    select_child_from(&w, &st, &target, &cur);
                }
            }
            NavAction::Home => {
                let home = home_dir();
                load_directory(&w, &st, &home, true);
            }
            NavAction::Refresh => {
                // A refresh re-arms every watcher, those of the previews
                // included, which an eject had released.
                preview::resume_watches(&st);
                // F5 on a preview reads its file again.
                if st.with_tabs(|book| book.active_preview().is_some()) {
                    preview::reload(&w, &st, *st.active_panel.borrow());
                    return;
                }
                // F5 = force a refresh: clears the recursive mtime + size caches
                // → recompute. Navigation, on the other hand, keeps them (no flicker).
                if !drain_thumbnail_invalidations(&st) {
                    // A manual F5 has no watcher paths to target. Treat it as
                    // an explicit request to refresh content textures in the
                    // active view while leaving every other cached folder hot.
                    let paths = active_thumbnail_paths(&st);
                    invalidate_thumbnail_paths(&st, &paths);
                }
                st.rmtime_cache.borrow_mut().clear();
                st.size_cache.borrow_mut().clear();
                if search::restart(&w, &st, *st.active_panel.borrow()) {
                    return;
                }
                let cur = st.current_path();
                if !cur.as_os_str().is_empty() {
                    refresh_listing(&w, &st, &cur);
                }
            }
        }
    };
    match action {
        NavAction::Back => window.on_go_back(cb),
        NavAction::Forward => window.on_go_forward(cb),
        NavAction::Parent => window.on_go_parent(cb),
        NavAction::Home => window.on_go_home(cb),
        NavAction::Refresh => window.on_refresh(cb),
    }
}

// ---------- Navigation and listing ----------

/// Shows, in the view that asked for it, an address no filesystem call can
/// reach. The view keeps its folder: a tab holding anything but a path would
/// leave its trail, its parent folder and its saved session describing a place
/// that does not exist.
fn show_foreign_uri(window: &MainWindow, state: &AppState, uri: &str) {
    window.set_foreign_uri(uri.into());
    window.set_foreign_uri_panel(*state.active_panel.borrow() as i32);
}

/// Takes that message away, which every navigation does.
fn clear_foreign_uri(window: &MainWindow) {
    if !window.get_foreign_uri().is_empty() {
        window.set_foreign_uri(SharedString::new());
        window.set_foreign_uri_panel(-1);
    }
}

fn load_directory(window: &MainWindow, state: &AppState, target: &Path, push_history: bool) {
    clear_foreign_uri(window);
    let display = TabDisplayDefaults::from(&*state.config.borrow());
    state.with_tabs_mut(|book| {
        if book.group_page().is_some() {
            // An explicit location opens a new tab instead of overwriting a
            // retained folder that is not currently visible.
            book.open(target.to_path_buf(), display);
        } else {
            book.select(book.active);
            // Going anywhere from a preview turns it back into a folder tab.
            // Showing the tab again, which loads its own folder without
            // history, keeps it a preview.
            let tab = &mut book.tabs[book.active];
            if tab.preview_file.is_some() && (push_history || tab.current_path != target) {
                tab.stop_previewing();
            }
        }
    });
    search::clear(state, *state.active_panel.borrow());
    // Any navigation resets the active view's "type-ahead" filter.
    state.filter.borrow_mut().clear();
    window.set_active_filter(SharedString::new());
    // The exact Flickable isn't recreated on every listing: we therefore explicitly
    // request scrolling back to top for any new navigation context,
    // including two distinct tabs pointing to the same folder.
    let active_panel = *state.active_panel.borrow();
    if let Some(panel) = state.panels.borrow().get(active_panel) {
        panel.reset_rows_viewport();
    }
    if push_history {
        state.with_tabs_mut(|book| {
            let a = book.active;
            book.tabs[a].history.push(target.to_path_buf());
        });
    }
    refresh_listing(window, state, target);
}

/// Moves the `from` tab of panel `src` to panel `target` (at
/// position `insert_at`). If `src` becomes empty, it is **closed** (panel removed
/// and its area reclaimed by its sibling). Returns the new panel index to
/// activate, or `None` if the operation is invalid. `src` ≠ `target` required.
/// Removes view `idx` from the layout tree AND from `panels`, re-indexing the
/// active view.
///
/// Returns what was there, or `None` when there is nothing to take: the last
/// view, an index out of range, or a tree that refuses — and the `Vec` is then
/// left untouched, so the two never fall out of step.
///
/// Shared by closing a view and by tearing one off. What differs between the
/// two is what the caller does with the view it gets back, not how it leaves.
fn take_view(state: &AppState, idx: usize) -> Option<Panel> {
    let mut panels = state.panels.borrow_mut();
    if panels.len() <= 1 || idx >= panels.len() {
        return None;
    }
    if !state.layout.borrow_mut().remove_view(idx) {
        return None;
    }
    let taken = panels.remove(idx);
    let mut active = state.active_panel.borrow_mut();
    if *active >= panels.len() {
        *active = panels.len() - 1;
    } else if idx < *active {
        *active -= 1;
    }
    Some(taken)
}

/// Whether a drop at these WINDOW coordinates landed outside the window.
///
/// The 24px margin keeps a plain overshoot of an edge from counting as a
/// tear-off, and covers most of the title bar so going a little too far up is
/// not one either.
fn dropped_outside(window: &MainWindow, x: f32, y: f32) -> bool {
    let size = window.window().size();
    let scale = window.window().scale_factor().max(0.1);
    const MARGIN: f32 = 24.0;
    x < -MARGIN
        || y < -MARGIN
        || x > size.width as f32 / scale + MARGIN
        || y > size.height as f32 / scale + MARGIN
}

/// VIEW tear-off: the whole view leaves for a window of its own, with ALL its
/// tabs.
///
/// The new instance is launched BEFORE anything is removed here, and it carries
/// every tab in a single launch: the operation therefore succeeds whole or
/// fails whole, and no tab is ever left stranded between two windows.
///
/// Works on BOTH systems, like the tab tear-off it is modelled on: starting an
/// instance needs no cross-instance messaging, which is the part still missing
/// outside Windows. Only the placement of the new window degrades where the
/// compositor decides it.
///
/// Refused for the only view of a window, which would empty itself just to
/// reopen identical — the same guard the tab tear-off already carries.
fn tear_off_view(state: &AppState, src: usize, at: (i32, i32)) -> bool {
    let (dirs, saved) = {
        let panels = state.panels.borrow();
        if src >= panels.len() || panels.len() <= 1 {
            return false;
        }
        let view = &panels[src];
        let dirs: Vec<_> = view.tabs.tabs.iter().map(tabs::native_location).collect();
        (dirs, panel_to_state(view))
    };
    if actions::spawn_detached_view(&saved, &dirs, Some(at)).is_err() {
        return false;
    }
    // Taken, not "closed": the view did not disappear, it moved. Offering to
    // reopen it here would put a copy of it beside the window it just left.
    take_view(state, src).is_some()
}

// Cross-INSTANCE tab transfer (Windows) ----------

static SUPPRESS_WORKSPACE_PERSIST: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// True if the workspace persistence on close must be SKIPPED: instance
/// emptied by transferring ALL its tabs to another instance → otherwise we'd
/// overwrite the shared workspace with an empty state.
pub fn suppress_workspace_persist() -> bool {
    SUPPRESS_WORKSPACE_PERSIST.load(std::sync::atomic::Ordering::SeqCst)
}

/// Serializes a tab for cross-instance transfer: path + view state +
/// drop point (screen), separated by `\t` (invalid in a Windows
/// file name → unambiguous).
fn serialize_tab(tab: &Tab, drop: (i32, i32)) -> String {
    format!(
        // Optional fields are appended after the drop point, so the two
        // directions stay compatible between instances of different versions:
        // an older receiver ignores fields it does not know, while a newer
        // receiver falls back when one is absent.
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        tab.current_path.display(),
        tab.sort.column.code(),
        u8::from(matches!(tab.sort.order, SortOrder::Asc)),
        u8::from(tab.preview),
        u8::from(tab.show_hidden),
        tab.group_mode.code(),
        drop.0,
        drop.1,
        tab.zoom,
        tab.item_arrangement.code(),
        tab.grid_zoom
            .map(|zoom| zoom.to_string())
            .unwrap_or_default(),
        tab.sort
            .secondary
            .map(|s| s.column.code())
            .unwrap_or_default(),
        u8::from(
            tab.sort
                .secondary
                .is_none_or(|s| matches!(s.order, SortOrder::Asc))
        ),
        u8::from(tab.sort.secondary.is_some_and(|s| s.group_dates_by_day)),
        // The previewed file, by name in the folder above: Windows names,
        // the only ones sent this way, hold no tab.
        tab.preview_file
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy())
            .unwrap_or_default(),
    )
}

/// Rebuilds a tab from a serialized payload, with the (physical) SCREEN
/// drop point if present. `None` if malformed.
fn deserialize_tab(payload: &str) -> Option<(Tab, Option<(i32, i32)>)> {
    let p: Vec<&str> = payload.split('\t').collect();
    if p.len() < 6 || p[0].is_empty() {
        return None;
    }
    let column = SortColumn::from_code(p[1]).unwrap_or(SortColumn::Name);
    let order = if p[2] == "1" {
        SortOrder::Asc
    } else {
        SortOrder::Desc
    };
    let tab = Tab::restored(
        PathBuf::from(p[0]),
        &TabState {
            tab_group_id: None,
            path: p[0].into(),
            sort_column: column,
            sort_order: order,
            secondary_sort: p
                .get(11)
                .and_then(|s| SortColumn::from_code(s))
                .map(|column| SecondarySort {
                    column,
                    order: if p.get(12) == Some(&"0") {
                        SortOrder::Desc
                    } else {
                        SortOrder::Asc
                    },
                    group_dates_by_day: p.get(13) == Some(&"1"),
                }),
            preview: p[3] == "1",
            zoom: p.get(8).and_then(|z| z.parse().ok()),
            show_hidden: p[4] == "1",
            group_mode: GroupMode::from_code(p[5]).unwrap_or(GroupMode::FoldersFirst),
            // The legacy transfer payload predates sections; a tab received
            // this way starts flat.
            group: favnyr_core::fs::GroupSettings::default(),
            item_arrangement: p
                .get(9)
                .map_or(ItemArrangement::List, |s| ItemArrangement::from_code(s)),
            grid_zoom: p.get(10).and_then(|z| z.parse().ok()),
            // A previewed file, by name in the folder; absent from a sender
            // that predates previews. The name is checked as a workspace's.
            preview_file: p
                .get(14)
                .filter(|name| !name.is_empty())
                .map(|name| (*name).to_owned()),
        },
    );
    let drop = match (p.get(6), p.get(7)) {
        (Some(x), Some(y)) => x.parse().ok().zip(y.parse().ok()),
        _ => None,
    };
    Some((tab, drop))
}

/// Retains the last book until window closure; an empty live book is invalid.
fn remove_tab_pruning(state: &AppState, src: usize, from: usize) -> bool {
    let mut panels = state.panels.borrow_mut();
    let Some(batch) = panels
        .get(src)
        .and_then(|p| tabs::batch::Batch::single(&p.tabs, from))
    else {
        return false;
    };
    tabs::transfer::remove_batch(
        &mut panels,
        &mut state.layout.borrow_mut(),
        &mut state.active_panel.borrow_mut(),
        &batch,
    ) == Some(tabs::transfer::Removal::LastView)
}

/// Outcome of a cross-instance tab transfer attempt.
enum Transfer {
    /// Transferred; the instance stays open → the caller refreshes the UI.
    Moved,
    /// Transferred; the instance has EMPTIED and is closing → refresh nothing.
    Emptied,
    /// Failed (invalid target) → the caller falls back to tear-off.
    Failed,
    /// The last tab must remain available while file work is protected.
    Blocked,
}

/// Transfers the `from` tab of panel `src` to the Favnyr instance `target_hwnd`
/// (window under the cursor), then removes it from here. If the instance empties out,
/// it quits (without overwriting the shared workspace).
fn transfer_tab_to(
    window: &MainWindow,
    state: &AppState,
    src: usize,
    from: usize,
    target_hwnd: isize,
    drop: (i32, i32),
) -> Transfer {
    let payload = {
        let panels = state.panels.borrow();
        if src >= panels.len() || from >= panels[src].tabs.tabs.len() {
            return Transfer::Failed;
        }
        if panels.len() == 1 && panels[src].tabs.tabs.len() == 1 && shutdown::pending(state) {
            std::mem::drop(panels);
            shutdown::request(window, state);
            return Transfer::Blocked;
        }
        serialize_tab(&panels[src].tabs.tabs[from], drop)
    };
    if !crate::winmsg::send(target_hwnd, &payload) {
        return Transfer::Failed;
    }
    if remove_tab_pruning(state, src, from) {
        SUPPRESS_WORKSPACE_PERSIST.store(true, std::sync::atomic::Ordering::SeqCst);
        // Recheck after the native send, which may dispatch nested messages.
        window.invoke_request_close();
        Transfer::Emptied
    } else {
        // The target now owns the tab: persist the source immediately so
        // an unexpected shutdown doesn't restore it on the next launch.
        state.persist_workspace();
        Transfer::Moved
    }
}

/// Slint coordinates (logical client) → physical screen. On Windows we
/// must go through `ClientToScreen`: `Window::position()` describes the outer
/// window, and therefore introduces the border thickness + the title bar.
fn window_logical_to_screen(window: &MainWindow, x: f32, y: f32) -> (i32, i32) {
    let scale = window.window().scale_factor().max(0.1);
    let client = ((x * scale).round() as i32, (y * scale).round() as i32);
    #[cfg(windows)]
    if let Some(screen) = crate::winmsg::client_to_screen(client.0, client.1) {
        return screen;
    }
    let outer = window.window().position();
    (outer.x + client.0, outer.y + client.1)
}

/// Physical screen → logical Slint client coordinates. The fallback is only used
/// before HWND initialization or outside Windows.
fn screen_to_window_logical(window: &MainWindow, x: i32, y: i32) -> (f32, f32) {
    let scale = window.window().scale_factor().max(0.1);
    #[cfg(windows)]
    if let Some((client_x, client_y)) = crate::winmsg::screen_to_client(x, y) {
        return (client_x as f32 / scale, client_y as f32 / scale);
    }
    let outer = window.window().position();
    ((x - outer.x) as f32 / scale, (y - outer.y) as f32 / scale)
}

/// Insertion point (panel, gap) for a received tab, from the screen
/// drop point `(sx, sy)` in physical pixels. The geometry relies solely on the
/// container exported by Slint, the fractional rectangles (`panel_rects`),
/// the tab widths of the bar's projection, and the scroll reported by
/// `panel-tabs-scrolled`. `gap = None` denotes an insertion at the end of the bar.
fn locate_tab_drop(
    window: &MainWindow,
    state: &AppState,
    sx: i32,
    sy: i32,
) -> (usize, Option<usize>) {
    let active = *state.active_panel.borrow();
    // Physical screen → logical window → panel container frame of reference.
    let (wx, wy) = screen_to_window_logical(window, sx, sy);
    let cx = wx - window.get_panels_cont_x();
    let cy = wy - window.get_panels_cont_y();
    let (cw, ch) = (window.get_panels_cont_w(), window.get_panels_cont_h());
    if cw <= 0.0 || ch <= 0.0 || !(0.0..cw).contains(&cx) || !(0.0..ch).contains(&cy) {
        return (active, None); // outside the panels area → active panel, at the end
    }
    let panels = state.panels.borrow();
    let rects = panel_rects(&current_geom(state), panels.len());
    let Some(p) = rects.iter().position(|r| {
        cx >= r.x * cw && cx < (r.x + r.w) * cw && cy >= r.y * ch && cy < (r.y + r.h) * ch
    }) else {
        return (active, None);
    };
    // Position local to the panel's RECT (the PanelComponent is inset by
    // +panel-gap=4px within its rect; the bands below absorb that).
    let lx = cx - rects[p].x * cw;
    let ly = cy - rects[p].y * ch;
    let mode = panels[p].tab_bar_mode;
    // Does the drop target the panel's TAB BAR (→ precise gap) or its
    // body (→ predictable insertion at the end)? The band depends on the mode.
    let in_bar = match mode {
        3 => false,
        // Horizontal: gap 4 + panel padding 7 + toolbar padding 6 + strip 26,
        // + tolerance → 44 px below the TOP of the panel.
        0 => ly <= 44.0,
        // Vertical: bar column — gap 4 + panel padding 7 + clamped
        // width (shared `vbar_width` formula), + 4 px tolerance.
        _ => {
            let rect_w = rects[p].w * cw;
            let bw = vbar_width(
                rect_w - 2.0 * 4.0, /* panel-gap */
                panels[p].vbar_user_w,
            );
            match mode {
                1 => lx <= 4.0 + 7.0 + bw + 4.0,
                _ => lx >= rect_w - 4.0 - 7.0 - bw - 4.0,
            }
        }
    };
    if !in_bar {
        return (p, None);
    }
    // Gap in the bar: coordinate along the MAIN AXIS, local to the
    // start of the tab list (insets below), converted to the Flickable's
    // CONTENT frame of reference (viewport ≤ 0, reported by the view). Same rule as
    // reordering: first half of a tab → before it, second half →
    // after. Insets: horizontal = 13 px (padding 7 + toolbar 6, see
    // `tabs-row-x`); vertical = gap 4 + padding 7 + bar padding 4 + "+"
    // head 24 + spacing 4 + rule 1 + spacing 4 = 48 px (MUST == `vtabs-col-y`
    // on the Slint side, 44 px excluding panel-gap).
    let strip_pos = match mode {
        0 => lx - 13.0 - panels[p].tabs_viewport_x,
        _ => ly - 48.0 - panels[p].tabs_viewport_x,
    };
    let gap = panels[p]
        .tab_presentation
        .gap(&panels[p].tabs, strip_pos, None);
    (p, Some(gap.index.max(0) as usize))
}

/// Cross-instance hover: simulates a LOCAL tab drag at the SCREEN point
/// `(sx, sy)` received from the other instance → the existing insertion preview
/// machinery (identical to the intra-instance drag) lights up in the targeted panel.
/// `drag-source-panel` stays -1 (EXTERNAL drag, no source tab here).
fn set_external_hover(window: &MainWindow, sx: i32, sy: i32) {
    // Physical screen → logical window (`drag-abs-x/y`'s frame of reference, see tab-drag-progress).
    let (wx, wy) = screen_to_window_logical(window, sx, sy);
    window.set_external_tab_legacy(true);
    window.set_tab_drag_count(1);
    window.set_tab_drag_external_blocked(false);
    window.set_drag_source_panel(-1);
    window.set_drag_abs_x(wx);
    window.set_drag_abs_y(wy);
    window.set_drag_active(true);
}

/// End of cross-instance hover / drop: turns off the simulated drag → clears the
/// insertion preview.
fn clear_external_hover(window: &MainWindow) {
    if window.get_drag_active() && window.get_drag_source_panel() < 0 {
        window.set_drag_active(false);
        window.set_external_tab_legacy(false);
    }
}

/// OLE hover for files coming from another Windows instance/application.
/// OLE coordinates are in physical screen space; we convert them into the same
/// logical frame of reference as the internal Slint drag, so we can reuse without divergence
/// the panel/row hit-test, the hover, and the action ghost.
#[cfg(windows)]
fn set_external_file_hover(
    window: &MainWindow,
    screen_x: i32,
    screen_y: i32,
    action: crate::file_drag::DropAction,
) {
    let (wx, wy) = screen_to_window_logical(window, screen_x, screen_y);
    window.set_file_drag_source_panel(-1);
    // The OLE hover message carries no paths, so it cannot prove that the
    // payload contains a directory eligible for Favorites.
    window.set_file_drag_selection_can_favorite(false);
    window.set_file_drag_can_open(false);
    window.set_folder_open_drag_active(false);
    window.set_file_drag_action(action as i32);
    window.set_file_drag_abs_x(wx);
    window.set_file_drag_abs_y(wy);
    window.set_file_drag_active(true);
    // The cursor position is all this has to publish. Which viewport holds it,
    // which row it lands on and whether that target is refused are decided by
    // the UI, from the viewport rectangles it owns, exactly as for a drag that
    // starts inside the window. Deciding it a second time here would mean
    // mirroring those rectangles across the boundary, and a mirror that falls
    // out of step contradicts the UI instead of agreeing with it.
    //
    // OLE enters outside Slint's input dispatch. Explicitly wake the renderer
    // even when the target window was idle or inactive before the drag.
    window.window().request_redraw();
}

#[cfg(windows)]
fn clear_external_file_hover(window: &MainWindow) {
    if window.get_file_drag_active() && window.get_file_drag_source_panel() < 0 {
        window.set_file_drag_active(false);
        window.set_file_drag_selection_can_favorite(false);
        window.set_file_drag_target_panel(-1);
        window.set_file_drag_target_row(-1);
        window.set_file_drag_target_tab(-1);
        window.set_file_drag_target_folder(false);
        window.set_file_drag_target_exec(false);
        window.set_file_drag_target_invalid(false);
        window.set_file_drag_action(-1);
    }
}

/// Finishes an OLE drop received by Favnyr. The target is the one the hover
/// settled on: executables use ShellExecute, Ctrl copies, Shift moves, and other
/// drops use the Move/Copy/Link menu shared between views.
///
/// Reading the target rather than recomputing it is what makes the pill a
/// promise: the drop lands where the indicator said it would, because both read
/// the same answer. This runs one tick after OLE released its capture, so the
/// hover that set that answer has already been applied.
#[cfg(windows)]
fn on_external_file_drop(
    window: &MainWindow,
    state: &AppState,
    paths: Vec<PathBuf>,
    screen_x: i32,
    screen_y: i32,
    action: crate::file_drag::DropAction,
    staging: Option<IncomingDropStaging>,
) {
    if paths.is_empty() || window.get_exit_warning_open() {
        clear_external_file_hover(window);
        return;
    }
    set_external_file_hover(window, screen_x, screen_y, action);
    let target_panel = window.get_file_drag_target_panel();
    if target_panel < 0 {
        debug!(screen_x, screen_y, "OLE drop outside a file viewport");
        clear_external_file_hover(window);
        return;
    }
    // A search listing shows items from many folders at once, so only a folder
    // row names a destination. The indicator refuses the rest, and so does this.
    if window.get_file_drag_target_invalid() {
        debug!(target_panel, "OLE drop on a target the indicator refuses");
        clear_external_file_hover(window);
        return;
    }
    let target_row = window.get_file_drag_target_row();
    let target_tab = window.get_file_drag_target_tab();
    let target = target_panel as usize;
    let target_info = if target_tab >= 0 {
        panel_tab_dir(state, target, target_tab as usize).map(|path| (path, true))
    } else if target_row >= 0 {
        panel_path_at_row(state, target, target_row as usize).map(|path| {
            let is_dir = panel_folder_at_row(state, target, target_row as usize).is_some();
            (path, is_dir)
        })
    } else {
        Some((panel_dir(state, target), true))
    };
    if let Some(staging) = staging {
        // Favnyr already owns this staging tree before the OLE call returns.
        // Favnyr-owned data goes directly through the normal paste pipeline,
        // name conflicts included. No Move/Copy/Link menu is shown because
        // virtual attachments and temporary application paths are copy-only.
        let dest = match &target_info {
            Some((path, true)) => path.clone(),
            _ if state.panels.borrow()[target].search.is_some() => {
                clear_external_file_hover(window);
                return;
            }
            _ => panel_dir(state, target),
        };
        clear_external_file_hover(window);
        begin_paste_with_cleanup(
            window,
            state,
            staging.op,
            dest,
            paths,
            Some(staging.cleanup),
            None,
        );
        return;
    }
    if let Some((target_path, target_is_dir)) = target_info
        && paths_conflict_with_drop_target(&paths, &target_path, target_is_dir)
    {
        clear_external_file_hover(window);
        return;
    }
    *state.external_drop_paths.borrow_mut() = paths;
    window.set_file_drop_src_panel(-1);
    window.set_file_drop_target_panel(target_panel);
    window.set_file_drop_target_row(target_row);
    window.set_file_drop_target_tab(target_tab);

    let (wx, wy) = screen_to_window_logical(window, screen_x, screen_y);
    window.set_file_drop_menu_open(false);
    if window.invoke_file_drop_onto_exec() {
        // The callback consumed `external_drop_paths`.
    } else if action != crate::file_drag::DropAction::Choose {
        window.invoke_file_drop_action(action as i32);
    } else {
        window.invoke_prepare_external_file_menu();
        window.set_file_drop_menu_x(wx);
        window.set_file_drop_menu_y(wy);
        window.set_file_drop_menu_open(true);
    }
    clear_external_file_hover(window);
}

/// Receives a tab transferred from ANOTHER instance: inserts it at the drop
/// point (panel + gap in the bar, see `locate_tab_drop`) and activates it. The
/// window has already been brought to the foreground by the sender.
fn on_tab_received(window: &MainWindow, state: &AppState, payload: &str) {
    let Some((tab, drop)) = deserialize_tab(payload) else {
        clear_external_hover(window);
        return;
    };
    // Case B: drop onto a FAVORITES folder of THIS instance. The async
    // hover may LAG BEHIND the final position → we REPLAY the
    // drop point (authoritative, carried in the payload) via
    // `set_external_hover`, then READ `fav-hover-container` PULL-BASED (the binding
    // is re-evaluated on read → reflects that exact point). Non-empty = we save it
    // as a favorite (the tab was already removed from the source by the transfer: it
    // "merges into" the favorites folder instead of attaching to a panel).
    let fav_container = match drop {
        Some((sx, sy)) => {
            set_external_hover(window, sx, sy);
            window.get_fav_hover_container().to_string()
        }
        None => String::new(),
    };
    clear_external_hover(window); // clears the insertion preview in all cases
    if !fav_container.is_empty()
        && add_paths_to_favorite(
            window,
            state,
            std::slice::from_ref(&tab.current_path),
            &fav_container,
        )
    {
        return;
    }
    let (panel, gap) = match drop {
        Some((sx, sy)) => locate_tab_drop(window, state, sx, sy),
        None => (*state.active_panel.borrow(), None),
    };
    let path = tab.current_path.clone();
    let panel = panel.min(state.panels.borrow().len().saturating_sub(1));
    {
        let mut panels = state.panels.borrow_mut();
        let book = &mut panels[panel].tabs;
        let at = gap.unwrap_or(book.tabs.len());
        book.insert_tab_at(at, tab);
    }
    *state.active_panel.borrow_mut() = panel;
    info!(path = %path.display(), panel, "tab received from another instance");
    load_directory(window, state, &path, false);
    state.persist_workspace();
}

/// Splits a target view with a newly opened directory. No source view is
/// consumed, and the new view inherits the target chrome.
fn split_with_path(
    state: &AppState,
    path: PathBuf,
    target_panel: usize,
    dir: SplitDir,
    new_first: bool,
) -> bool {
    let default_display = TabDisplayDefaults::from(&*state.config.borrow());
    split_with_tab(
        state,
        Tab::new(path, default_display),
        target_panel,
        dir,
        new_first,
    )
}

/// Splits a target view with a new view holding `tab`, which becomes the
/// active view. The new view inherits the target chrome.
fn split_with_tab(
    state: &AppState,
    tab: Tab,
    target_panel: usize,
    dir: SplitDir,
    new_first: bool,
) -> bool {
    let mut panels = state.panels.borrow_mut();
    if target_panel >= panels.len() || panels.len() >= MAX_PANELS {
        return false;
    }

    let new_idx = panels.len();
    let inherited_cols = panels[target_panel].columns.clone();
    let inherited_mode = panels[target_panel].tab_bar_mode;
    let inherited_vbar = panels[target_panel].vbar_user_w;
    let mut panel = Panel::from_tab(tab, inherited_cols, inherited_mode, inherited_vbar);
    panel.tab_bar_restore_mode = panels[target_panel].tab_bar_restore_mode;
    if !state
        .layout
        .borrow_mut()
        .split_leaf(target_panel, dir, new_idx, 0.5, new_first)
    {
        return false;
    }
    panels.push(panel);
    *state.active_panel.borrow_mut() = new_idx;
    true
}

/// True if `name` cannot be used as a copy name: empty,
/// a path separator, `.`/`..`, or already present in the target folder.
fn paste_name_invalid(state: &AppState, name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return true;
    }
    match state.paste_job.borrow().as_ref() {
        Some(job) => {
            let target = job.dst_dir.join(name);
            target_taken(state, &target) || job.claims(&target)
        }
        None => true,
    }
}

/// `true` if a destination is unavailable: already on disk, or claimed by an
/// operation still running. Both are needed — checking only the filesystem
/// would let two concurrent pastes resolve to the very same path.
fn target_taken(state: &AppState, path: &Path) -> bool {
    path.exists() || state.ops.is_reserved(path)
}

/// Distinct destinations for a whole batch, in order.
///
/// Each name is picked against `taken` AND against what earlier items of the
/// same batch already took. That last part matters: nothing is on disk yet
/// while the batch is being planned, so duplicating `x.txt` together with
/// `x - Copy01.txt` would otherwise hand both of them `x - Copy02.txt` and one
/// result would overwrite the other.
fn plan_unique_targets(sources: &[PathBuf], taken: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut planned: Vec<PathBuf> = Vec::with_capacity(sources.len());
    // Set rather than a scan of `planned`: picking a name already probes the
    // filesystem candidate by candidate, and a batch of same-named items would
    // make a linear lookup grow on top of that.
    let mut claimed: HashSet<PathBuf> = HashSet::with_capacity(sources.len());
    for src in sources {
        let dst = ops::unique_sibling_where(src, |p| taken(p) || claimed.contains(p));
        claimed.insert(dst.clone());
        planned.push(dst);
    }
    planned
}

/// State of a name proposed in the Rename dialog. The distinction between
/// `Conflict` and `ReplaceableFile` avoids displaying "Force replace"
/// for a syntactically invalid name or for a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameNameStatus {
    Valid,
    Invalid,
    Conflict,
    ReplaceableFile,
}

/// Availability of a name in a folder, shared by the Create and
/// Rename dialogs. `ExistingNonDirectory` includes files and links: a
/// directory entry, even a broken link, always occupies its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryNameAvailability {
    Available,
    Invalid,
    ExistingNonDirectory,
    ExistingDirectory,
    /// Nothing on disk yet, but a running operation will write there. Occupied
    /// for every purpose, and never replaceable: there is no entry to replace.
    Reserved,
}

/// `entry_name_availability` widened to the destinations of operations in
/// flight. A name a running copy is about to write is not free either, even
/// though nothing occupies it on disk yet — creating or renaming onto it would
/// have that entry overwritten as soon as the operation reaches it.
fn entry_name_availability_now(
    state: &AppState,
    parent: &Path,
    name: &str,
) -> EntryNameAvailability {
    let on_disk = entry_name_availability(parent, name);
    with_reservation(on_disk, state.ops.is_reserved(&parent.join(name)))
}

/// Folds a reservation into a filesystem-only verdict. Only a name that was
/// otherwise free becomes `Reserved`: a real entry keeps its own kind, which is
/// what the dialogs report on.
fn with_reservation(on_disk: EntryNameAvailability, reserved: bool) -> EntryNameAvailability {
    match on_disk {
        EntryNameAvailability::Available if reserved => EntryNameAvailability::Reserved,
        other => other,
    }
}

fn entry_name_availability(parent: &Path, name: &str) -> EntryNameAvailability {
    if ops::check_file_name(name).is_err() {
        return EntryNameAvailability::Invalid;
    }
    match std::fs::symlink_metadata(parent.join(name)) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => EntryNameAvailability::Available,
        // A name the OS refuses outright never reached the disk, so there is no
        // entry occupying it: reporting a conflict would send the user looking
        // for a duplicate that does not exist. `check_file_name` catches these
        // beforehand; this keeps the verdict honest for whatever it cannot know
        // in advance, such as a name a specific filesystem rejects on its own.
        Err(err) if err.kind() == std::io::ErrorKind::InvalidFilename => {
            EntryNameAvailability::Invalid
        }
        Err(_) => EntryNameAvailability::ExistingNonDirectory,
        Ok(meta) if meta.is_dir() => EntryNameAvailability::ExistingDirectory,
        Ok(_) => EntryNameAvailability::ExistingNonDirectory,
    }
}

/// Name offered for a new entry of `parent`: `{base}{extension}`, or the
/// first `{base} (N){extension}` that nothing uses yet, on disk or as the
/// destination of an operation in flight. The popup it pre-fills still
/// checks it live, so a folder that cannot be read keeps the plain name.
fn proposed_entry_name(state: &AppState, parent: &Path, base: &str, extension: &str) -> String {
    proposed_name(base, extension, |name| {
        match std::fs::symlink_metadata(parent.join(name)) {
            Ok(_) => Some(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Some(!state.ops.is_reserved(&parent.join(name)))
            }
            Err(_) => None,
        }
    })
}

/// Opens the New file popup to save clipboard text in `folder`, under a name
/// nothing uses yet. The text travels with the popup, which forgets it when
/// it closes, and is written by its confirmation like any other creation.
fn offer_text_file(window: &MainWindow, state: &AppState, folder: &Path, text: String) {
    let lang = state.snapshot_config().language;
    let name = proposed_entry_name(state, folder, &i18n::tr(lang, "paste_text_name"), ".txt");
    info!(len = text.len(), "clipboard text offered as a new file");
    window.set_create_kind(5);
    window.set_create_target(SharedString::new());
    window.set_create_preview(text_preview(&text).into());
    window.set_create_content(text.into());
    window.set_create_name(name.into());
    window.set_create_popup_open(true);
}

/// One line standing for a text in a popup: its start, line breaks and runs
/// of blanks shown as single spaces, cut with an ellipsis. Only the start is
/// read, so a long text costs no more than a short one.
fn text_preview(text: &str) -> String {
    const SHOWN: usize = 120;
    let start: String = text.chars().take(SHOWN * 4).collect();
    let flat = start.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(SHOWN) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        // Text left unread beyond the start, unless it is only blanks.
        None if !text[start.len()..].trim_start().is_empty() => format!("{flat}…"),
        None => flat,
    }
}

/// Rule behind [`proposed_entry_name`], isolated from the filesystem:
/// `available` answers `None` when it cannot tell.
fn proposed_name(
    base: &str,
    extension: &str,
    mut available: impl FnMut(&str) -> Option<bool>,
) -> String {
    let plain = format!("{base}{extension}");
    if ops::check_file_name(&plain).is_err() || available(&plain) != Some(false) {
        return plain;
    }
    // Keep probing bounded on unavailable folders. The normal live validation
    // still rejects the final proposal if no available name can be found.
    for index in 2..=1000 {
        let candidate = format!("{base} ({index}){extension}");
        match available(&candidate) {
            Some(true) => return candidate,
            Some(false) => {}
            None => return plain,
        }
    }
    plain
}

/// Publishes a verdict on the typed name to the Create popup: what the confirm
/// button may do, and what the user is told. Single point of truth for the
/// three places that judge the name — the live check on each keystroke and the
/// two safeguards on confirmation, which must not word the same verdict
/// differently.
fn push_create_name_status(
    window: &MainWindow,
    lang: Lang,
    name: &str,
    availability: EntryNameAvailability,
) {
    window.set_create_name_valid(availability != EntryNameAvailability::Invalid);
    window.set_create_conflict(matches!(
        availability,
        EntryNameAvailability::ExistingNonDirectory
            | EntryNameAvailability::ExistingDirectory
            | EntryNameAvailability::Reserved
    ));
    window.set_create_name_error(name_error_text(lang, name, availability).into());
}

/// Translated explanation of why a name cannot be used, or `""` when it can.
/// The interface shows this verbatim, so the reason reaches the user instead of
/// the catch-all "already taken".
fn name_error_text(lang: Lang, name: &str, availability: EntryNameAvailability) -> String {
    match availability {
        EntryNameAvailability::Available => String::new(),
        EntryNameAvailability::ExistingNonDirectory
        | EntryNameAvailability::ExistingDirectory
        | EntryNameAvailability::Reserved => i18n::tr(lang, "paste_conflict_taken"),
        EntryNameAvailability::Invalid => match ops::check_file_name(name) {
            // A field the user has not filled in yet: the disabled button says
            // enough, an error message would only scold them for typing nothing.
            Ok(()) | Err(ops::NameRejection::Empty) => String::new(),
            Err(ops::NameRejection::DotEntry) => i18n::tr(lang, "name_error_dot_entry"),
            Err(ops::NameRejection::ReservedDevice) => i18n::tr(lang, "name_error_reserved"),
            Err(ops::NameRejection::TrailingDotOrSpace) => i18n::tr(lang, "name_error_trailing"),
            Err(ops::NameRejection::ForbiddenChar) => {
                i18n::tr(lang, "name_error_chars").replace("{chars}", ops::FORBIDDEN_NAME_CHARS)
            }
        },
    }
}

/// Refuses a rename while a running operation reads, removes or writes the
/// item, a folder holding it or an item inside it, and tells why. Operations
/// working elsewhere never hold a rename back.
fn rename_blocked_by_operation(window: &MainWindow, state: &AppState, path: &Path) -> bool {
    if !state.ops.touches(&[path.to_path_buf()]) {
        return false;
    }
    warn!(path = %path.display(), "rename: item in use by a running operation");
    show_notice(
        window,
        i18n::tr(state.snapshot_config().language, "op_paths_busy"),
    );
    true
}

/// `rename_name_status` accounting for the operations in flight. Kept apart
/// from the pure form so the naming rules stay testable without app state.
fn rename_name_status_now(state: &AppState, source: &Path, name: &str) -> RenameNameStatus {
    let on_disk = rename_name_status(source, name);
    let reserved = source
        .parent()
        .is_some_and(|parent| state.ops.is_reserved(&parent.join(name)));
    rename_with_reservation(on_disk, reserved)
}

/// Folds a reservation into a filesystem-only rename verdict. A destination a
/// running operation will write offers no entry to replace, so it downgrades to
/// a plain conflict and "Force replace" is never proposed for it.
fn rename_with_reservation(on_disk: RenameNameStatus, reserved: bool) -> RenameNameStatus {
    match on_disk {
        RenameNameStatus::Valid if reserved => RenameNameStatus::Conflict,
        other => other,
    }
}

fn rename_name_status(source: &Path, name: &str) -> RenameNameStatus {
    let Some(parent) = source.parent() else {
        return RenameNameStatus::Invalid;
    };
    let old = source.file_name().map(|n| n.to_string_lossy());
    if old.as_deref() == Some(name) {
        return RenameNameStatus::Valid;
    }
    // Case change on Windows: the "target" is the entry itself,
    // this isn't a destructive replacement. Purely lexical comparison,
    // without `canonicalize`: this check runs on every keystroke and shouldn't
    // add a network round-trip. (The `target` computation is ONLY used here → it
    // stays inside the Windows block so it isn't "unused" on Linux.)
    #[cfg(windows)]
    {
        let target = parent.join(name);
        if source
            .to_string_lossy()
            .eq_ignore_ascii_case(&target.to_string_lossy())
        {
            return RenameNameStatus::Valid;
        }
    }

    match entry_name_availability(parent, name) {
        EntryNameAvailability::Available => RenameNameStatus::Valid,
        EntryNameAvailability::Invalid => RenameNameStatus::Invalid,
        EntryNameAvailability::ExistingDirectory => RenameNameStatus::Conflict,
        EntryNameAvailability::Reserved => RenameNameStatus::Conflict,
        EntryNameAvailability::ExistingNonDirectory => {
            let Ok(source_meta) = std::fs::symlink_metadata(source) else {
                return RenameNameStatus::Conflict;
            };
            if source_meta.is_dir() {
                RenameNameStatus::Conflict
            } else {
                RenameNameStatus::ReplaceableFile
            }
        }
    }
}

/// UTF-8 offset expected by `TextInput::set_selection_offsets`.
///
/// For a file, the caret is placed before the extension recognized by the same
/// rule as display and duplication (`fs::ops::split_name`). Dotfiles
/// and purely numeric suffixes therefore remain whole names. A
/// folder is never split, even if its name contains a period.
fn filename_caret_offset(name: &str, is_dir: bool) -> i32 {
    if is_dir {
        return byte_offset(name.len());
    }
    let (stem, extension) = ops::split_name(name);
    byte_offset(if extension.is_empty() {
        name.len()
    } else {
        stem.len()
    })
}

/// A byte length as a caret offset.
///
/// Slint counts selection offsets in bytes, not in characters, so every
/// offset handed to it is a `str::len` and goes through here. The clamp is
/// the only reason this is a function: a path long enough to overflow an
/// `i32` would otherwise wrap into a negative offset.
fn byte_offset(len: usize) -> i32 {
    len.min(i32::MAX as usize) as i32
}

/// What faces what when `src` is pasted at `target`, a name already taken.
fn conflict_kind(job: &PasteJob, src: &Path, target: &Path) -> ConflictKind {
    // Only another name makes sense when replacing or merging would act on
    // something else than what was in the folder: the source itself, copied
    // into its own folder (compared case-insensitively on Windows, since a
    // path from another application's clipboard is spelled as it likes); an
    // item this same paste already sends there; a destination a running
    // operation reserves without having written it; or a folder holding the
    // pasted one, which a merge would write while reading it.
    if src
        .parent()
        .is_some_and(|parent| ops::paths_equal(parent, &job.dst_dir))
        || job.claims(target)
        || ops::is_within(src, target)
    {
        return ConflictKind::RenameOnly;
    }
    let Ok(existing) = std::fs::symlink_metadata(target) else {
        return ConflictKind::RenameOnly;
    };
    // The pasted side follows a link (a link to a folder pastes like one);
    // the existing side does not, so nothing is ever merged through a link.
    match (src.is_dir(), existing.is_dir()) {
        (true, true) if matches!(ops::same_directory(src, target), Ok(false)) => {
            ConflictKind::Folders
        }
        (true, true) => ConflictKind::RenameOnly,
        (false, false) => ConflictKind::Files,
        _ => ConflictKind::Mixed,
    }
}

/// A free name for keeping `base` and the pasted item both: free on disk,
/// for the running operations and for the items this paste already placed.
fn free_target(state: &AppState, job: &PasteJob, base: &Path) -> PathBuf {
    ops::unique_sibling_where(base, |p| target_taken(state, p) || job.claims(p))
}

/// Settles the conflict of `src` with `choice`. `name` is the one typed to
/// keep both; without it, answering the rest at once, a free name is picked
/// as the popup would have suggested it.
fn resolve_conflict(
    state: &AppState,
    job: &mut PasteJob,
    src: PathBuf,
    choice: ConflictChoice,
    name: Option<String>,
) {
    let Some(file_name) = src.file_name() else {
        return;
    };
    let target = job.dst_dir.join(file_name);
    match choice {
        ConflictChoice::Skip => {}
        ConflictChoice::KeepBoth => {
            let target = match name {
                Some(name) => job.dst_dir.join(name),
                None => free_target(state, job, &target),
            };
            job.resolved.push((src, target, Placement::Free));
        }
        ConflictChoice::Primary => match conflict_kind(job, &src, &target) {
            ConflictKind::Folders => job.resolved.push((src, target, Placement::Merge)),
            ConflictKind::Files | ConflictKind::Mixed => {
                job.resolved.push((src, target, Placement::Replace));
            }
            // Never offered: it would destroy the source or another item of
            // this paste. Refused rather than honoured.
            ConflictKind::RenameOnly => {}
        },
    }
}

/// A conflict to put before the user.
struct Conflict {
    original: String,
    suggested: String,
    kind: ConflictKind,
    is_dir: bool,
    position: usize,
    total: usize,
    others: usize,
    no_trash: bool,
}

/// The next conflict to ask about. An answer given for the rest settles what
/// it can on the way: keeping both or skipping always, merging or replacing
/// where the two sides are alike. A file facing a folder, or an item only
/// another name suits, is still asked.
fn next_conflict(state: &AppState, job: &mut PasteJob) -> Option<Conflict> {
    while let Some(src) = job.pending.pop_front() {
        let name = src
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let target = job.dst_dir.join(&name);
        let kind = conflict_kind(job, &src, &target);
        if let Some(choice) = job.apply_to_rest {
            let settles = match choice {
                ConflictChoice::Primary => {
                    matches!(kind, ConflictKind::Files | ConflictKind::Folders)
                }
                ConflictChoice::KeepBoth | ConflictChoice::Skip => true,
            };
            if settles {
                resolve_conflict(state, job, src, choice, None);
                continue;
            }
        }
        let suggested = free_target(state, job, &target)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| name.clone());
        // Where nothing goes to a trash, a replaced item is deleted for good;
        // the popup says so. Windows network folders have no recycle bin, and
        // an item already in a trash cannot go to it again.
        let no_trash = (cfg!(windows) && favnyr_core::places::is_network_path(&job.dst_dir))
            || ops::is_in_trash(&target);
        let is_dir = src.is_dir();
        job.current = Some(src);
        return Some(Conflict {
            original: name,
            suggested,
            kind,
            is_dir,
            position: job.conflicts.saturating_sub(job.pending.len()),
            total: job.conflicts,
            others: job.pending.len(),
            no_trash,
        });
    }
    None
}

/// Keeps the space that touches the name of a split wording visible. A text
/// laid out on its own may be measured without the space at its edge, which
/// would glue the sentence to the name beside it; a non-breaking space is part
/// of the glyph run and always takes its width. Languages that write no space
/// there, Japanese and Chinese among them, are left untouched.
fn nbsp_towards_name(part: &str, trailing: bool) -> String {
    if trailing {
        match part.strip_suffix(' ') {
            Some(head) => format!("{head}\u{a0}"),
            None => part.to_string(),
        }
    } else {
        match part.strip_prefix(' ') {
            Some(tail) => format!("\u{a0}{tail}"),
            None => part.to_string(),
        }
    }
}

/// Advances the `PasteJob`: opens the popup for the next conflict, or
/// executes the operation once every conflict is settled.
fn advance_paste(window: &MainWindow, state: &AppState) {
    let conflict = {
        let mut guard = state.paste_job.borrow_mut();
        let Some(job) = guard.as_mut() else {
            return;
        };
        next_conflict(state, job)
    };
    let Some(conflict) = conflict else {
        window.set_paste_conflict_open(false);
        let job = state.paste_job.borrow_mut().take();
        if let Some(job) = job {
            execute_paste(window, state, job);
        }
        return;
    };
    let lang = state.config.borrow().language;
    let heading = if conflict.kind == ConflictKind::RenameOnly {
        "paste_conflict_paste_as"
    } else {
        "paste_conflict_exists"
    };
    // Cut at the placeholder instead of filling it: the name then carries its
    // own weight in the dialog, and each language keeps the name where its own
    // wording puts it, with the spaces it needs on either side.
    let wording = i18n::tr(lang, heading);
    let (before, after) = wording
        .split_once("{name}")
        .unwrap_or((wording.as_str(), ""));
    window.set_paste_conflict_before(nbsp_towards_name(before, true).into());
    window.set_paste_conflict_subject(conflict.original.clone().into());
    window.set_paste_conflict_after(nbsp_towards_name(after, false).into());
    window.set_paste_conflict_apply_label(
        match conflict.others {
            1 => i18n::tr(lang, "paste_conflict_apply_one"),
            n => i18n::tr(lang, "paste_conflict_apply_many").replace("{n}", &n.to_string()),
        }
        .into(),
    );
    window.set_paste_conflict_name(conflict.suggested.into());
    window.set_paste_conflict_name_taken(false);
    window.set_paste_conflict_kind(conflict.kind.to_ui());
    window.set_paste_conflict_is_dir(conflict.is_dir);
    window.set_paste_conflict_position(conflict.position as i32);
    window.set_paste_conflict_total(conflict.total as i32);
    window.set_paste_conflict_others(conflict.others as i32);
    window.set_paste_conflict_no_trash(conflict.no_trash);
    window.set_paste_conflict_choice(match conflict.kind.default_choice() {
        ConflictChoice::Primary => 0,
        ConflictChoice::KeepBoth => 1,
        ConflictChoice::Skip => 2,
    });
    // Most pastes answer every conflict the same way.
    window.set_paste_conflict_apply_to_rest(true);
    window.set_paste_conflict_open(true);
    window.set_paste_conflict_focus_gen(window.get_paste_conflict_focus_gen().wrapping_add(1));
}

/// Starts a paste operation (`op`) from `sources` to `dst_dir`:
/// splits into `resolved` (no conflict) / `pending` (conflict → popup), then
/// `advance_paste`. Shared by paste (clipboard) and drag'n'drop.
fn begin_paste(
    window: &MainWindow,
    state: &AppState,
    op: ClipOp,
    dst_dir: PathBuf,
    sources: Vec<PathBuf>,
    manual_insertion: Option<ManualOrderInsertion>,
) {
    begin_paste_with_cleanup(window, state, op, dst_dir, sources, None, manual_insertion);
}

fn begin_paste_with_cleanup(
    window: &MainWindow,
    state: &AppState,
    op: ClipOp,
    dst_dir: PathBuf,
    sources: Vec<PathBuf>,
    transient_cleanup: Option<TransientDropGuard>,
    manual_insertion: Option<ManualOrderInsertion>,
) {
    if shutdown::stopping(state) {
        return;
    }
    if dst_dir.as_os_str().is_empty() || sources.is_empty() {
        return;
    }
    // Refuses a second paste while one is still being resolved, and says so.
    // An OLE drop from another application reaches this point without the user
    // ever touching Favnyr's window, so a silent refusal looks exactly like a
    // drag that did nothing — and the staging tree holding the dropped bytes is
    // released on the way out, leaving no trace at all. The waiting dialog can
    // easily sit behind the application the drag came from.
    if state.paste_job.borrow().is_some() {
        warn!(
            destination = %dst_dir.display(),
            count = sources.len(),
            "a paste is still waiting on its name conflict: the new one is refused"
        );
        let lang = state.snapshot_config().language;
        notice(
            window,
            i18n::tr(lang, "paste_already_pending"),
            NoticeKind::Error,
        );
        return;
    }
    let source_order = sources.clone();
    let mut job = PasteJob {
        op,
        dst_dir: dst_dir.clone(),
        source_order,
        pending: std::collections::VecDeque::new(),
        resolved: Vec::new(),
        current: None,
        conflicts: 0,
        apply_to_rest: None,
        transient_cleanup,
        manual_insertion,
    };
    for src in sources {
        // Never write an item into itself or into one of its own descendants.
        // The walk would keep meeting the copy it has just created and recurse
        // until the path length or the disk gives out. The drag route refused
        // this on its own; the clipboard reached here unguarded, so the rule
        // now sits on the single funnel every route goes through.
        if ops::is_within(&dst_dir, &src) {
            continue;
        }
        // Ignores drops of an item onto itself / into its own folder.
        if matches!(op, ClipOp::Cut)
            && src
                .parent()
                .is_some_and(|parent| ops::paths_equal(parent, &dst_dir))
        {
            continue;
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        let target = dst_dir.join(name);
        // Occupied means: on disk, claimed by a running operation, or already
        // taken by an earlier item of this very paste. The last case happens
        // with same-named sources from different folders (OS clipboard, drop
        // from another app) — without it both would land on the same path.
        if target_taken(state, &target) || job.claims(&target) {
            job.pending.push_back(src);
        } else {
            job.resolved.push((src, target, Placement::Free));
        }
    }
    job.conflicts = job.pending.len();
    *state.paste_job.borrow_mut() = Some(job);
    advance_paste(window, state);
}

/// Executes the resolved copies/moves (targets guaranteed free) on a
/// background thread with a progress bar.
fn execute_paste(window: &MainWindow, state: &AppState, mut job: PasteJob) {
    if job.resolved.is_empty() {
        // Everything was skipped/cancelled: nothing to execute, just refresh.
        refresh_listing(window, state, &job.dst_dir);
        return;
    }
    sort_resolved_by_source_order(&mut job.resolved, &job.source_order);
    let lang = state.snapshot_config().language;
    // Items to select once the copy/move finishes: every target, in the order
    // of the original selection, so replacing several files answers for all of
    // them. Sorting often places the newcomers off-screen, and `op-finished`
    // brings the first one back into view.
    let pending_focus: Vec<PathBuf> = job.resolved.iter().map(|(_, dst, _)| dst.clone()).collect();
    let cut = matches!(job.op, ClipOp::Cut);
    let work = match job.op {
        ClipOp::Copy => Heavy::Copy(job.resolved),
        ClipOp::Cut => Heavy::Move(job.resolved),
    };
    start_heavy_op(
        window,
        state,
        work,
        lang,
        pending_focus,
        job.transient_cleanup,
        job.manual_insertion,
    );
    // The cut is consumed once the operation is under way, never before: its
    // paths are what the operation moves, and dropping them early would lose
    // the pending selection if the paste did not start.
    if cut {
        let mut clip = state.clipboard.borrow_mut();
        clip.paths.clear();
        clip.op = None;
    }
}

fn sort_resolved_by_source_order(
    resolved: &mut [(PathBuf, PathBuf, Placement)],
    source_order: &[PathBuf],
) {
    let ranks: HashMap<PathBuf, usize> = source_order
        .iter()
        .enumerate()
        .map(|(index, source)| (reservation_key(source), index))
        .collect();
    resolved.sort_by_key(|(source, _, _)| {
        ranks
            .get(&reservation_key(source))
            .copied()
            .unwrap_or(usize::MAX)
    });
}

// ---------- Long background operations (progress bar) ----------

const OP_RUNNING: i32 = 1;
const OP_SCAN: i32 = 2;
const OP_SUCCESS: i32 = 3;
const OP_ERROR: i32 = 4;
const OP_CANCELLED: i32 = 5;

/// Work handed to the background thread. For Copy/Move, each item is
/// `(source, target, placement)`: see `Placement`.
enum Heavy {
    Copy(Vec<(PathBuf, PathBuf, Placement)>),
    Move(Vec<(PathBuf, PathBuf, Placement)>),
    Trash(Vec<PathBuf>),
    PermanentDelete(Vec<PathBuf>),
    #[cfg(windows)]
    NativeMoveCleanup(Vec<crate::winddrag::NativeMoveSource>),
}

/// i18n labels captured (owned → Send) for the thread.
#[derive(Clone)]
struct OpLabels {
    /// Wording of the operation under way, with a `{name}` for the item being
    /// handled. Filled by `running_for` rather than stored ready: a batch
    /// names each item in turn, so the card says what is moving right now.
    running: String,
    scanning: String,
    done: String,
    cancelled: String,
    errors: String,
    items: String,
}

impl OpLabels {
    /// The running title naming `path`. A name that is not valid Unicode is
    /// shown as the display form, like everywhere else in the interface; the
    /// path itself is never rebuilt from it.
    fn running_for(&self, path: &Path) -> String {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        self.running.replace("{name}", &name)
    }
}

struct HeavyRuntime {
    op_id: i32,
    weak: slint::Weak<MainWindow>,
    cancel: Arc<AtomicBool>,
    lang: Lang,
    labels: OpLabels,
    op_deliveries: Arc<Mutex<VecDeque<OpDelivery>>>,
    completed_targets: Arc<Mutex<Vec<PathBuf>>>,
}

/// Toasts drawn in the stack; the rest are summarised by the "+N others" chip.
/// Mirrors the bound used by the `for` loop over `ops` in the .slint.
const MAX_VISIBLE_TOASTS: usize = 3;

/// Number of operation toasts the stack cannot display.
fn hidden_toast_count(total: usize) -> usize {
    total.saturating_sub(MAX_VISIBLE_TOASTS)
}

/// Pushes a toast update from a worker thread to the UI thread.
///
/// `visible` carries the deferred-appearance threshold: below it the operation
/// gets no row at all, so a quick copy never flashes a toast.
#[allow(clippy::too_many_arguments)]
fn push_op(
    weak: &slint::Weak<MainWindow>,
    op_id: i32,
    state_i: i32,
    visible: bool,
    progress: f32,
    title: String,
    detail: String,
    percent: String,
) {
    if !visible {
        return;
    }
    let row = OpProgress {
        id: op_id,
        state: state_i,
        progress,
        indeterminate: state_i == OP_SCAN,
        title: title.into(),
        detail: detail.into(),
        percent: percent.into(),
        // A running operation has nothing to hand over yet.
        fix_dir: SharedString::default(),
    };
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.invoke_op_progress(row);
        }
    });
}

/// Terminal cards keep their diagnostic independently of the transient notice.
///
/// `fix_dir` is the folder a terminal should open in when the operation stopped
/// on something the user can settle themselves, and empty otherwise. It is a
/// required argument rather than a default so every caller states which case it
/// is in.
fn terminal_op_progress(
    id: i32,
    state: i32,
    title: String,
    detail: String,
    fix_dir: String,
) -> OpProgress {
    OpProgress {
        id,
        state,
        progress: 1.0,
        indeterminate: false,
        title: title.into(),
        detail: detail.into(),
        percent: if state == OP_SUCCESS {
            "100 %".into()
        } else {
            SharedString::default()
        },
        fix_dir: fix_dir.into(),
    }
}

/// Inserts or refreshes one operation's toast row, keyed by its id.
fn upsert_op_row(model: &VecModel<OpProgress>, row: OpProgress) {
    let existing =
        (0..model.row_count()).find(|&i| model.row_data(i).map(|r| r.id) == Some(row.id));
    match existing {
        Some(i) => {
            // A polled archive result may precede an already queued progress
            // callback. Never replace its terminal diagnostic with that update.
            if model
                .row_data(i)
                .is_some_and(|previous| previous.state >= OP_SUCCESS)
                && row.state < OP_SUCCESS
            {
                return;
            }
            model.set_row_data(i, row);
        }
        None => model.push(row),
    }
}

/// Removes one operation's toast row, if it still has one.
fn remove_op_row(state: &AppState, op_id: i32) {
    let model = &state.ops_model;
    if let Some(i) =
        (0..model.row_count()).find(|&i| model.row_data(i).map(|r| r.id) == Some(op_id))
    {
        model.remove(i);
    }
}

/// Refreshes what depends on the toast set as a whole: the "+N others" chip.
fn refresh_ops_ui(window: &MainWindow, state: &AppState) {
    let hidden = hidden_toast_count(state.ops_model.row_count());
    let text = if hidden == 0 {
        String::new()
    } else {
        i18n::op_more_text(state.snapshot_config().language, hidden)
    };
    window.set_ops_more_text(text.into());
}

/// Publishes whether anything heavy is in flight. Drives the deferred
/// refreshes, which must not re-list while an operation is writing.
fn sync_op_busy(window: &MainWindow, state: &AppState) {
    window.set_op_busy(state.ops.in_flight());
}

/// Settling delay before re-listing once operations complete. Short enough to
/// read as instant, long enough to absorb a burst of completions.
const OP_REFRESH_DEBOUNCE_MS: u64 = 150;

thread_local! {
    static OP_REFRESH_DEBOUNCE: slint::Timer = slint::Timer::default();
}

/// Requests the re-listing that follows a completed operation.
///
/// `refresh_all_panels` re-reads every local panel synchronously, so running it
/// once per completion would be wasteful now that operations finish
/// independently. Restarting a single-shot timer collapses a burst into one
/// pass. A stream of completions closer together than the delay keeps pushing
/// it back, which is the intended trade: the views stay untouched while things
/// are still moving, then catch up in a single re-listing.
fn request_op_refresh(window: &MainWindow) {
    let weak = window.as_weak();
    OP_REFRESH_DEBOUNCE.with(|timer| {
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(OP_REFRESH_DEBOUNCE_MS),
            move || {
                if let Some(w) = weak.upgrade() {
                    w.invoke_refresh_all();
                }
            },
        );
    });
}

/// Selects what the last operation to finish left behind, once the views have
/// been re-listed. Only acts if the ACTIVE view is really showing the folder
/// they landed in: the user may have navigated elsewhere during a long copy,
/// and the selection of an unrelated folder is never moved.
fn apply_focus_after_refresh(window: &MainWindow, state: &AppState) {
    let targets = std::mem::take(&mut *state.focus_after_refresh.borrow_mut());
    let current = state.current_path();
    let here: Vec<PathBuf> = targets
        .into_iter()
        .filter(|target| target.parent() == Some(current.as_path()))
        .collect();
    focus_entries_by_paths(window, state, &here);
}

/// Deposits a trash result into the Send queue then wakes its single
/// Slint consumer. Recovering from a poisoned mutex avoids permanently
/// losing the ability to cancel a deletion.
fn deliver_op_event(
    weak: &slint::Weak<MainWindow>,
    deliveries: &Arc<std::sync::Mutex<VecDeque<OpDelivery>>>,
    event: OpDelivery,
) {
    deliveries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(event);
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.invoke_process_op_events();
        }
    });
}

/// Starts a long operation: registers it, prepares the cancellation flag + the
/// toast, then launches the background thread. Operations run concurrently —
/// each gets its own thread, its own toast and its own cancel button — so this
/// never turns work away.
fn start_heavy_op(
    window: &MainWindow,
    state: &AppState,
    work: Heavy,
    lang: Lang,
    pending_focus: Vec<PathBuf>,
    transient_cleanup: Option<TransientDropGuard>,
    manual_insertion: Option<ManualOrderInsertion>,
) {
    if shutdown::stopping(state) {
        return;
    }
    // Destinations are claimed for the whole run: a paste started meanwhile
    // must see these names as taken even though nothing exists on disk yet.
    // Deletions write nowhere, so they claim nothing.
    let targets = match &work {
        Heavy::Copy(items) | Heavy::Move(items) => {
            items.iter().map(|(_, dst, _)| dst.clone()).collect()
        }
        Heavy::Trash(_) | Heavy::PermanentDelete(_) => Vec::new(),
        #[cfg(windows)]
        Heavy::NativeMoveCleanup(_) => Vec::new(),
    };
    // What the worker reads or removes, held so that a rename leaves it alone.
    let sources = match &work {
        Heavy::Copy(items) | Heavy::Move(items) => {
            items.iter().map(|(src, _, _)| src.clone()).collect()
        }
        Heavy::Trash(paths) | Heavy::PermanentDelete(paths) => paths.clone(),
        #[cfg(windows)]
        Heavy::NativeMoveCleanup(sources) => {
            sources.iter().map(|source| source.path.clone()).collect()
        }
    };
    let thumbnail_invalidations = match &work {
        Heavy::Copy(items) => items.iter().map(|(_, dst, _)| dst.clone()).collect(),
        Heavy::Move(items) => items
            .iter()
            .flat_map(|(src, dst, _)| [src.clone(), dst.clone()])
            .collect(),
        Heavy::Trash(paths) | Heavy::PermanentDelete(paths) => paths.clone(),
        #[cfg(windows)]
        Heavy::NativeMoveCleanup(sources) => {
            sources.iter().map(|source| source.path.clone()).collect()
        }
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let completed_targets = Arc::new(Mutex::new(Vec::new()));
    let op_id = state.ops.register(OpHandle {
        cancel: Some(cancel.clone()),
        pending_focus,
        targets,
        sources,
        thumbnail_invalidations,
        transient_cleanup,
        manual_insertion,
        completed_targets: completed_targets.clone(),
    });

    let running = match work {
        Heavy::Copy(_) => i18n::tr(lang, "op_copying"),
        Heavy::Move(_) => i18n::tr(lang, "op_moving"),
        Heavy::Trash(_) => i18n::tr(lang, "op_deleting"),
        Heavy::PermanentDelete(_) => i18n::tr(lang, "op_deleting_permanently"),
        #[cfg(windows)]
        Heavy::NativeMoveCleanup(_) => i18n::tr(lang, "op_moving"),
    };
    let labels = OpLabels {
        running,
        scanning: i18n::tr(lang, "op_scanning"),
        done: i18n::tr(lang, "op_done"),
        cancelled: i18n::tr(lang, "op_cancelled"),
        errors: i18n::tr(lang, "op_errors"),
        items: i18n::tr(lang, "op_items"),
    };

    // No row until the deferred appearance threshold (400 ms) — `push_op`
    // creates it on the first update that passes it.
    sync_op_busy(window, state);

    let weak = window.as_weak();
    let op_deliveries = state.op_deliveries.clone();
    std::thread::spawn(move || {
        run_heavy(
            work,
            HeavyRuntime {
                op_id,
                weak,
                cancel,
                lang,
                labels,
                op_deliveries,
                completed_targets,
            },
        )
    });
}

fn run_heavy(work: Heavy, runtime: HeavyRuntime) {
    let HeavyRuntime {
        op_id,
        weak,
        cancel,
        lang,
        labels,
        op_deliveries,
        completed_targets,
    } = runtime;
    let start = Instant::now();
    let shown = || start.elapsed() >= Duration::from_millis(400);
    let is_cancelled = || cancel.load(Ordering::Relaxed);
    let mut last = Instant::now() - Duration::from_millis(500);
    let mut had_error = false;
    let mut cancelled = false;
    let mut failure_notice: Option<String> = None;
    // Folder handed to the terminal button of the error card, set only when a
    // refused permission is what stopped the operation. Follows the notice
    // above: the first refusal is the one the user has to act on.
    let mut fix_dir: Option<PathBuf> = None;
    // First entry the copy had to step over, kept with its failure category. Only
    // the first: a toast cannot list a folder's worth of refusals, and the file
    // that blocked first is the one the user has to act on.
    let mut first_skipped: Option<(PathBuf, Option<std::io::ErrorKind>)> = None;

    #[cfg(windows)]
    let native_sources = match &work {
        Heavy::NativeMoveCleanup(sources) => sources.clone(),
        _ => Vec::new(),
    };
    // Breaks down into (kind, copy/move items, delete paths).
    // kind 2 = trash; kind 3 = explicit deletion; kind 4 = native move cleanup.
    let (kind, items, delete_paths): (u8, Vec<(PathBuf, PathBuf, Placement)>, Vec<PathBuf>) =
        match work {
            Heavy::Copy(v) => (0, v, Vec::new()),
            Heavy::Move(v) => (1, v, Vec::new()),
            Heavy::Trash(v) => (2, Vec::new(), v),
            Heavy::PermanentDelete(v) => (3, Vec::new(), v),
            #[cfg(windows)]
            Heavy::NativeMoveCleanup(sources) => (
                4,
                Vec::new(),
                sources.into_iter().map(|source| source.path).collect(),
            ),
        };

    if kind >= 2 {
        // Trash, permanent deletion and native move cleanup progress in items.
        let total = delete_paths.len();
        let mut done = 0usize;
        for p in &delete_paths {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            let result = if kind >= 3 {
                #[cfg(windows)]
                let outcome = if kind == 4 {
                    native_sources[done].finish_move()
                } else {
                    ops::permanent_delete(p)
                };
                #[cfg(not(windows))]
                let outcome = ops::permanent_delete(p);
                if outcome.is_ok() {
                    deliver_op_event(
                        &weak,
                        &op_deliveries,
                        OpDelivery::PermanentlyDeleted(p.clone()),
                    );
                }
                outcome
            } else {
                match ops::trash_with_disposition(p) {
                    Ok(ops::TrashDisposition::Trashed) => {
                        deliver_op_event(&weak, &op_deliveries, OpDelivery::Trashed(p.clone()));
                        Ok(())
                    }
                    Ok(ops::TrashDisposition::PermanentlyDeleted) => {
                        // The trash was unavailable and the item went outright.
                        // Nothing brings it back, so its annotation goes too.
                        deliver_op_event(
                            &weak,
                            &op_deliveries,
                            OpDelivery::PermanentlyDeleted(p.clone()),
                        );
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            };
            if let Err(err) = result {
                had_error = true;
                error!(error = %err, path = %p.display(), permanent = kind >= 3, "delete failed");
                // Diagnostic triggered ONLY after the failure: no probe,
                // enumeration, or Restart Manager session on the normal path.
                // A single toast is enough even for a multi-selection.
                if failure_notice.is_none() {
                    // Resolved once: the probe that can turn an unknown Shell
                    // code into a refusal must not run twice, and the reason
                    // and the offered folder have to agree.
                    let reason = delete_failure_kind(p, file_error_kind(&err));
                    failure_notice = Some(if kind == 4 {
                        i18n::file_operation_failed(
                            lang,
                            "native_move_failed",
                            &path_notice_name(p),
                            &i18n::file_error_reason(lang, reason),
                        )
                    } else {
                        delete_failure_notice(p, lang, reason)
                    });
                    fix_dir = permission_fix_dir(p, reason);
                }
            }
            done += 1;
            if last.elapsed() >= Duration::from_millis(80) || done == total {
                last = Instant::now();
                let pct = (done * 100).checked_div(total).unwrap_or(100);
                push_op(
                    &weak,
                    op_id,
                    OP_RUNNING,
                    shown(),
                    if total > 0 {
                        done as f32 / total as f32
                    } else {
                        1.0
                    },
                    labels.running_for(p),
                    format!("{done} / {total} {}", labels.items),
                    format!("{pct} %"),
                );
            }
        }
    } else {
        // Copy / move — progress in bytes after a pre-scan.
        push_op(
            &weak,
            op_id,
            OP_SCAN,
            shown(),
            0.0,
            labels.scanning.clone(),
            String::new(),
            String::new(),
        );
        let mut sizes = Vec::with_capacity(items.len());
        let mut total = 0u64;
        for (src, _, _) in &items {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            let sz = ops::path_size(src);
            sizes.push(sz);
            total += sz;
            if last.elapsed() >= Duration::from_millis(80) {
                last = Instant::now();
                push_op(
                    &weak,
                    op_id,
                    OP_SCAN,
                    shown(),
                    0.0,
                    labels.scanning.clone(),
                    String::new(),
                    String::new(),
                );
            }
        }

        // The scan has measured everything; nothing is written when the
        // destination cannot hold it. Asked once, after a walk that already
        // visited every source, so the answer costs nothing next to it.
        let mut refused = false;
        if !cancelled
            && let Some(message) = destination_too_small(
                &favnyr_core::places::drives(),
                &items,
                &sizes,
                kind == 0,
                lang,
            )
        {
            warn!(detail = %message, "transfer refused before writing");
            had_error = true;
            failure_notice = Some(message);
            refused = true;
        }

        let mut done: u64 = 0;
        let transfer_start = Instant::now();
        let mut transfer = TransferMeter::new();
        if !cancelled && !refused {
            for (i, (src, target, placement)) in items.iter().enumerate() {
                if is_cancelled() {
                    cancelled = true;
                    break;
                }
                // Overwrite ("Replace" resolution) → remove the existing
                // target BEFORE the operation, otherwise `rename`/`create_dir`
                // fail on an occupied target. Trash (recoverable) with a
                // fallback to permanent deletion. Both failing → skip
                // the item (never copy over a target that wasn't removed).
                if *placement == Placement::Replace && target.exists() {
                    if let Err(err) = ops::trash(target).or_else(|_| ops::permanent_delete(target))
                    {
                        had_error = true;
                        error!(error = %err, target = %target.display(), "overwrite: remove existing failed");
                        if failure_notice.is_none() {
                            let reason = delete_failure_kind(target, file_error_kind(&err));
                            failure_notice = Some(delete_failure_notice(target, lang, reason));
                            fix_dir = permission_fix_dir(target, reason);
                        }
                        continue;
                    }
                    deliver_op_event(&weak, &op_deliveries, OpDelivery::Replaced(target.clone()));
                }
                let mut on_bytes = |delta: u64| {
                    done += delta;
                    transfer.add_bytes(delta);
                    if last.elapsed() >= Duration::from_millis(80) {
                        last = Instant::now();
                        let pct = (done.min(total) * 100).checked_div(total).unwrap_or(0) as u32;
                        let mut detail = format!(
                            "{} / {}",
                            rfs::format_size(done, i18n::size_units(lang)),
                            rfs::format_size(total, i18n::size_units(lang))
                        );
                        if let Some(estimate) =
                            transfer.estimate(transfer_start.elapsed(), total.saturating_sub(done))
                        {
                            detail.push('\n');
                            detail.push_str(&i18n::transfer_status(
                                lang,
                                estimate.bytes_per_second,
                                estimate.remaining_seconds,
                            ));
                        }
                        push_op(
                            &weak,
                            op_id,
                            OP_RUNNING,
                            shown(),
                            if total > 0 {
                                (done as f32 / total as f32).min(1.0)
                            } else {
                                0.0
                            },
                            labels.running_for(src),
                            detail,
                            format!("{pct} %"),
                        );
                    }
                };
                if *placement == Placement::Merge {
                    // A folder onto the folder of the same name: its content
                    // is added, a file present on both sides replaced, the old
                    // one to the trash as for a "Replace".
                    let moving = kind == 1;
                    let mut skipped_here = 0_usize;
                    let merged = ops::merge_tree_progress(
                        src,
                        target,
                        moving,
                        &mut on_bytes,
                        &mut |path, err| {
                            skipped_here += 1;
                            error!(error = %err, path = %path.display(), "merge: entry skipped");
                            if first_skipped.is_none() {
                                first_skipped = Some((path.to_path_buf(), file_error_kind(err)));
                            }
                        },
                        &mut |old| ops::trash(old).or_else(|_| ops::permanent_delete(old)),
                        &is_cancelled,
                    );
                    match merged {
                        Ok(ops::OpStatus::Cancelled) => cancelled = true,
                        Ok(ops::OpStatus::Done) => {
                            record_completed_target(&completed_targets, target);
                            if skipped_here > 0 {
                                // A move keeps its source whole then: removing
                                // it would destroy what could not be merged.
                                had_error = true;
                                if moving
                                    && failure_notice.is_none()
                                    && let Some((path, error)) = first_skipped.as_ref()
                                {
                                    failure_notice = Some(i18n::move_source_kept(
                                        lang,
                                        &path_notice_name(src),
                                        &lock_reason(path, lang, *error),
                                    ));
                                }
                            } else if moving
                                // What the move copied rather than renamed is
                                // still in the source, which now goes.
                                && let Err(err) = ops::permanent_delete(src)
                            {
                                had_error = true;
                                error!(error = %err, src = %src.display(), "merge: delete source failed");
                                if failure_notice.is_none() {
                                    failure_notice = Some(move_source_kept_notice(
                                        src,
                                        lang,
                                        file_error_kind(&err),
                                    ));
                                }
                            }
                        }
                        Err(err) => {
                            had_error = true;
                            error!(error = %err, src = %src.display(), "merge failed");
                            if first_skipped.is_none() {
                                first_skipped = Some((src.clone(), file_error_kind(&err)));
                            }
                        }
                    }
                    if cancelled {
                        break;
                    }
                    continue;
                }
                if kind == 1 {
                    // Move: fast rename, otherwise copy+delete.
                    match std::fs::rename(src, target) {
                        Ok(()) => {
                            done += sizes.get(i).copied().unwrap_or(0);
                            record_completed_target(&completed_targets, target);
                            deliver_op_event(
                                &weak,
                                &op_deliveries,
                                OpDelivery::Moved {
                                    from: src.clone(),
                                    to: target.clone(),
                                },
                            );
                        }
                        Err(_) => {
                            let mut skipped_here = 0_usize;
                            let copied = ops::copy_tree_progress(
                                src,
                                target,
                                &mut on_bytes,
                                &mut |path, err| {
                                    skipped_here += 1;
                                    error!(
                                        error = %err,
                                        path = %path.display(),
                                        "move: entry skipped"
                                    );
                                    if first_skipped.is_none() {
                                        first_skipped =
                                            Some((path.to_path_buf(), file_error_kind(err)));
                                    }
                                },
                                &is_cancelled,
                            );
                            match copied {
                                Ok(ops::OpStatus::Cancelled) => cancelled = true,
                                // Part of the tree stayed behind: removing the
                                // source would destroy exactly what could not be
                                // copied. The move then stops at a copy, which
                                // the final message says.
                                Ok(ops::OpStatus::Done) if skipped_here > 0 => {
                                    record_completed_target(&completed_targets, target);
                                    had_error = true;
                                    // The source is deliberately kept, so the
                                    // item now exists in both places. Saying so
                                    // matters: the generic "skipped" message
                                    // would let the user believe the rest of the
                                    // move went through, when nothing moved at
                                    // all — the target only holds a copy.
                                    if failure_notice.is_none()
                                        && let Some((path, error)) = first_skipped.as_ref()
                                    {
                                        failure_notice = Some(i18n::move_source_kept(
                                            lang,
                                            &path_notice_name(src),
                                            &lock_reason(path, lang, *error),
                                        ));
                                    }
                                }
                                Ok(ops::OpStatus::Done) => {
                                    record_completed_target(&completed_targets, target);
                                    if let Err(err) = ops::permanent_delete(src) {
                                        // The copy landed but the original stayed
                                        // behind: the move degenerated into a copy,
                                        // so the operation did NOT succeed. Reporting
                                        // it as done would leave two identical items
                                        // with no hint which one is authoritative.
                                        had_error = true;
                                        error!(
                                            error = %err,
                                            src = %src.display(),
                                            "move: delete source failed"
                                        );
                                        if failure_notice.is_none() {
                                            failure_notice = Some(move_source_kept_notice(
                                                src,
                                                lang,
                                                file_error_kind(&err),
                                            ));
                                        }
                                    } else {
                                        // Copied, then the original removed: the
                                        // move really happened.
                                        deliver_op_event(
                                            &weak,
                                            &op_deliveries,
                                            OpDelivery::Moved {
                                                from: src.clone(),
                                                to: target.clone(),
                                            },
                                        );
                                    }
                                }
                                Err(err) => {
                                    had_error = true;
                                    error!(error = %err, src = %src.display(), "move failed");
                                    if first_skipped.is_none() {
                                        first_skipped = Some((src.clone(), file_error_kind(&err)));
                                    }
                                }
                            }
                        }
                    }
                } else {
                    // Copy.
                    let mut skipped_here = 0_usize;
                    let copied = ops::copy_tree_progress(
                        src,
                        target,
                        &mut on_bytes,
                        &mut |path, err| {
                            skipped_here += 1;
                            error!(
                                error = %err,
                                path = %path.display(),
                                "copy: entry skipped"
                            );
                            if first_skipped.is_none() {
                                first_skipped = Some((path.to_path_buf(), file_error_kind(err)));
                            }
                        },
                        &is_cancelled,
                    );
                    match copied {
                        Ok(ops::OpStatus::Cancelled) => cancelled = true,
                        Ok(ops::OpStatus::Done) => {
                            record_completed_target(&completed_targets, target);
                        }
                        Err(err) => {
                            had_error = true;
                            error!(error = %err, src = %src.display(), "copy failed");
                            if first_skipped.is_none() {
                                first_skipped = Some((src.clone(), file_error_kind(&err)));
                            }
                        }
                    }
                    // Entries stepped over are failures too: the operation
                    // finishes, but it did not do everything it was asked.
                    if skipped_here > 0 {
                        had_error = true;
                    }
                }
                if cancelled {
                    break;
                }
            }
        }
    }

    // An entry stepped over is worth a message: the operation looks finished,
    // and only this says what did not make it through. A notice already set
    // (a move that kept its source) describes the same failure more precisely,
    // so it keeps the floor.
    if failure_notice.is_none()
        && let Some((path, error)) = first_skipped.as_ref()
    {
        failure_notice = Some(skipped_entry_notice(path, lang, *error));
        fix_dir = permission_fix_dir(path, *error);
    }

    // Final state.
    let final_state = if cancelled {
        OP_CANCELLED
    } else if had_error {
        OP_ERROR
    } else {
        OP_SUCCESS
    };
    let final_visible = final_state == OP_ERROR || shown();
    let title = match final_state {
        OP_CANCELLED => labels.cancelled.clone(),
        OP_ERROR => labels.errors.clone(),
        _ => labels.done.clone(),
    };
    // The card carries the way out, so it also carries the sentence that names
    // it. The transient notice keeps the plain reason: it vanishes before
    // anyone could act on an offer it cannot show.
    let card_detail = match (&failure_notice, &fix_dir) {
        (Some(notice), Some(_)) => {
            format!("{notice} {}", i18n::tr(lang, "op_permission_terminal_hint"))
        }
        _ => failure_notice.clone().unwrap_or_default(),
    };
    let fix_dir = fix_dir
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    let weak2 = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak2.upgrade() {
            if final_visible {
                w.invoke_op_progress(terminal_op_progress(
                    op_id,
                    final_state,
                    title,
                    card_detail,
                    fix_dir,
                ));
            } else {
                // Finished below the appearance threshold: make sure no row lingers.
                w.invoke_op_dismiss(op_id);
            }
            if let Some(message) = failure_notice {
                show_notice(&w, message);
            }
            // Releases the operation, which then schedules the re-listing of ALL
            // views (an op can involve 2 panels: drag-drop source+target, or the
            // same folder open in 2 views).
            w.invoke_op_finished(op_id);
        }
    });
}

fn record_completed_target(completed: &Arc<Mutex<Vec<PathBuf>>>, target: &Path) {
    completed
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(target.to_path_buf());
}

/// Connection target for the network credentials prompt: a
/// `\\HOST` server root authenticates via `\\HOST\IPC$`; otherwise the
/// resource is connected as-is (`\\HOST\share`).
fn net_connect_target(path: &Path) -> String {
    let s = path.to_string_lossy();
    if rfs::unc_server_root(path).is_some() {
        format!(r"{}\IPC$", s.trim_end_matches('\\'))
    } else {
        s.into_owned()
    }
}

/// Is a listing result an "access denied"? (→ attempt a network login.)
fn listing_denied(r: &Result<(Vec<Entry>, usize), favnyr_core::Error>) -> bool {
    matches!(
        r,
        Err(favnyr_core::Error::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied
    )
}

/// Routes network paths to a worker. Local listings keep the
/// proven synchronous path, limiting the behavior change to the only
/// I/O likely to block for a long time (SMB, mapped drive, UNC).
fn refresh_listing(window: &MainWindow, state: &AppState, path: &Path) {
    // A group page or a preview shows no listing; a preview reads its file.
    if !state.with_tabs(TabBook::shows_listing) {
        preview::show(window, state, *state.active_panel.borrow());
        update_panels_ui(window, state);
        return;
    }
    // The panel shows this folder's subfolders too, when it is unfolded there.
    sidebar_tree::folder_changed(window, state, path);
    if search::refresh(window, state, path) {
        return;
    }
    if favnyr_core::places::is_network_path(path) || rfs::is_unc_path(path) {
        let panel_idx = *state.active_panel.borrow();
        let name_filter = state.filter.borrow().clone();
        request_async_panel_listing(window, state, panel_idx, path, name_filter, true);
    } else {
        refresh_listing_sync(window, state, path);
    }
}

fn request_async_panel_listing(
    window: &MainWindow,
    state: &AppState,
    panel_idx: usize,
    path: &Path,
    name_filter: String,
    authenticate: bool,
) {
    if state
        .panels
        .borrow()
        .get(panel_idx)
        .is_some_and(|p| !p.tabs.shows_listing())
    {
        return;
    }
    let path = path.to_path_buf();
    let lang = state.snapshot_config().language;
    let manual_order = folder_state_now(state).is_manual(&path);

    let (
        same_dir,
        show_hidden,
        sort,
        group,
        sections,
        manual_order,
        ext_on,
        ext_text,
        preserved_selected,
        preserved_anchor,
        recover_favorites,
    ) = {
        let mut panels = state.panels.borrow_mut();
        let Some(panel) = panels.get_mut(panel_idx) else {
            return;
        };
        let active = panel.tabs.active;
        let tab = &mut panel.tabs.tabs[active];
        tab.current_path = path.clone();
        let same_dir = panel.displayed_path == path;
        let model = panel.rows_model.clone();
        let selected = if same_dir {
            (0..model.row_count())
                .filter_map(|i| model.row_data(i))
                .filter(|row| row.selected)
                .map(|row| row.name.to_string())
                .collect()
        } else {
            Vec::new()
        };
        let anchor = if same_dir && tab.selection_anchor >= 0 {
            model
                .row_data(tab.selection_anchor as usize)
                .map(|row| row.name.to_string())
        } else {
            None
        };
        (
            same_dir,
            tab.show_hidden,
            tab.sort,
            tab.group_mode,
            effective_sections(tab.group, manual_order),
            manual_order,
            tab.ext_filter_on,
            tab.ext_filter.clone(),
            selected,
            anchor,
            !same_dir || panel.listing_failed,
        )
    };

    let r#gen = state.listing_serial.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut panels = state.panels.borrow_mut();
        let Some(panel) = panels.get_mut(panel_idx) else {
            return;
        };
        panel.pending_initial = false;
        panel.pending_listing = true;
        panel.listing_gen = r#gen;
        panel.pending_select = None;
        panel.displayed_path = path.clone();
        panel.unavailable = false;
        let active = panel.tabs.active;
        panel.tabs.tabs[active].current_path = path.clone();
        if !same_dir {
            panel.last_recovery = None;
            panel.reset_rows_viewport();
            panel.replace_rows(Vec::new());
            panel.hidden_count = 0;
            panel.tabs.tabs[active].selection_anchor = -1;
        }
    }
    // Only the active panel has a watcher. Refreshing a non-active
    // split must not invalidate the one used by the active view.
    if panel_idx == *state.active_panel.borrow() {
        state.watcher_gen.fetch_add(1, Ordering::SeqCst);
    }
    update_panels_ui(window, state);

    let queue = state.async_listings.clone();
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let mut listing = rfs::list_dir_counted(&path, show_hidden || manual_order);
        if authenticate
            && listing_denied(&listing)
            && rfs::is_unc_path(&path)
            && favnyr_core::places::net_connect_prompt(&net_connect_target(&path))
        {
            listing = rfs::list_dir_counted(&path, show_hidden || manual_order);
        }
        let result = match listing {
            Ok((mut entries, hidden)) => {
                sort_entries(&mut entries, sort, group, sections);
                if !manual_order {
                    apply_name_filter(&mut entries, &name_filter);
                    apply_ext_filter(&mut entries, ext_on, &ext_text);
                }
                Ok((entries, hidden))
            }
            Err(err) => {
                let denied = matches!(
                    &err,
                    favnyr_core::Error::Io(e)
                        if e.kind() == std::io::ErrorKind::PermissionDenied
                );
                error!(error = %err, path = %path.display(), "async network list_dir failed");
                Err(denied)
            }
        };
        let delivery = AsyncListingDelivery {
            panel: panel_idx,
            r#gen,
            path,
            result,
            lang,
            preserved_selected,
            preserved_anchor,
            recover_favorites,
        };
        let queued = queue
            .lock()
            .map(|mut pending| pending.push_back(delivery))
            .is_ok();
        if queued {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.invoke_async_listing_drain();
                }
            });
        }
    });
}

fn apply_async_listing(window: &MainWindow, state: &AppState, delivery: AsyncListingDelivery) {
    let succeeded = delivery.result.is_ok();
    let is_active = delivery.panel == *state.active_panel.borrow();
    let (compact_icon_rows, item_spacing) = {
        let config = state.config.borrow();
        (
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    let manual_order = folder_state_now(state).is_manual(&delivery.path);
    let mut denied_notice = false;
    let mut count = 0usize;
    let pending_focus = {
        let mut panels = state.panels.borrow_mut();
        let Some(panel) = panels.get_mut(delivery.panel) else {
            return;
        };
        let active = panel.tabs.active;
        if !async_listing_is_current(panel, delivery.r#gen, &delivery.path) {
            return; // stale response: a more recent navigation has won
        }
        let group_mode = panel.tabs.tabs[active].group_mode;
        let show_hidden = panel.tabs.tabs[active].show_hidden;
        // Read from the borrow already held: the filters applied below cannot
        // reach for the panels a second time without tripping over it.
        let ext_on = panel.tabs.tabs[active].ext_filter_on;
        let ext_txt = panel.tabs.tabs[active].ext_filter.clone();
        panel.pending_listing = false;
        panel.listing_failed = !succeeded;
        if succeeded {
            panel.last_recovery = None;
        }
        let pending_select = panel.pending_select.take();
        let pending_focus = pending_select.clone();
        match delivery.result {
            Ok((mut entries, hidden_count)) => {
                if manual_order {
                    apply_manual_order(state, &delivery.path, &mut entries, show_hidden);
                    // The worker leaves a manual-order listing whole, so the
                    // reconciliation above sees every name, hidden ones
                    // included. Filtering therefore happens here instead, once
                    // the stored order is out of reach.
                    apply_name_filter(&mut entries, &state.filter.borrow());
                    apply_ext_filter(&mut entries, ext_on, &ext_txt);
                }
                let parent_display = delivery.path.display().to_string();
                let now = now_unix();
                let sections = effective_sections(panel.tabs.tabs[active].group, manual_order);
                let Listing {
                    mut rows,
                    sections: runs,
                    colored_folders: colored,
                } = entries_to_rows(
                    &entries,
                    &parent_display,
                    &RowContext {
                        lang: delivery.lang,
                        now_unix: now,
                        big_icon: panel.tabs.tabs[active].preview,
                        grid: panel.tabs.tabs[active].item_arrangement == ItemArrangement::Grid,
                        compact_icon_rows,
                        colored_folders: effective_group_mode(group_mode, manual_order)
                            == GroupMode::ColoredFoldersFirst,
                        sections,
                        annotations: &annotations_now(state),
                        thumb_cache: Some(&state.thumb_cache),
                    },
                );

                let selected: std::collections::HashSet<&str> = delivery
                    .preserved_selected
                    .iter()
                    .map(String::as_str)
                    .collect();
                for row in &mut rows {
                    if selected.contains(row.name.as_str()) {
                        row.selected = true;
                    }
                }
                let select_pending = pending_select.is_some();
                let anchor_name = pending_select.or(delivery.preserved_anchor);
                let anchor = anchor_name
                    .as_deref()
                    .and_then(|name| rows.iter().position(|row| row.name.as_str() == name))
                    .map(|idx| idx as i32)
                    .unwrap_or(-1);
                if select_pending {
                    for row in &mut rows {
                        row.selected = Some(row.name.as_str()) == anchor_name.as_deref();
                    }
                }

                let clip = state.clipboard.borrow();
                if matches!(clip.op, Some(ClipOp::Cut)) {
                    let cut_names: std::collections::HashSet<&str> = clip
                        .paths
                        .iter()
                        .filter(|p| p.parent() == Some(delivery.path.as_path()))
                        .filter_map(|p| p.file_name().and_then(|name| name.to_str()))
                        .collect();
                    for row in &mut rows {
                        if cut_names.contains(row.name.as_str()) {
                            row.cut = true;
                        }
                    }
                }
                count = rows.len();
                folder_stats::remember_entries(state, panel, &entries);
                let (anchor, _) = arrange_rows(
                    panel,
                    Listing {
                        rows,
                        sections: runs,
                        colored_folders: colored,
                    },
                    anchor,
                    anchor,
                    compact_icon_rows,
                    item_spacing,
                );
                panel.tabs.tabs[active].selection_anchor = anchor;
                panel.tabs.tabs[active].cursor = anchor;
                panel.hidden_count = hidden_count;
                panel.unavailable = false;
            }
            Err(denied) => {
                panel.replace_rows(Vec::new());
                panel.tabs.tabs[active].selection_anchor = -1;
                panel.tabs.tabs[active].cursor = -1;
                panel.hidden_count = 0;
                panel.unavailable = !denied;
                denied_notice = denied && is_active;
            }
        }
        panel.displayed_path = delivery.path.clone();
        pending_focus
    };
    if denied_notice {
        show_notice(window, i18n::access_denied(delivery.lang));
    }
    if succeeded && delivery.recover_favorites {
        recovery::request_favorites(window, state);
    }
    update_panels_ui(window, state);
    if let Some(name) = pending_focus {
        schedule_focus_entry_by_name(window, state, delivery.path.clone(), name);
    }
    // The panel may have become inactive during the network listing while
    // remaining visible in the split: its previews must still start.
    request_thumbnails(state);
    request_folder_stats(window, state);
    request_imgmeta(state);
    if is_active {
        install_watcher(state, window, &delivery.path);
    }
    debug!(path = %delivery.path.display(), count, "async network listing applied");
}

fn async_listing_is_current(panel: &Panel, r#gen: u64, path: &Path) -> bool {
    panel.pending_listing
        && panel.listing_gen == r#gen
        && panel
            .tabs
            .tabs
            .get(panel.tabs.active)
            .is_some_and(|tab| tab.current_path == path)
}

fn refresh_listing_sync(window: &MainWindow, state: &AppState, path: &Path) {
    let cfg = state.snapshot_config();
    let lang = cfg.language;

    // Same-dir = the active panel's `displayed_path` hasn't changed.
    let active_idx = *state.active_panel.borrow();
    let same_dir = {
        let mut panels = state.panels.borrow_mut();
        // Synchronous listing is fresher than the deferred initial population.
        panels[active_idx].pending_initial = false;
        panels[active_idx].pending_listing = false;
        panels[active_idx].pending_select = None;
        let active = panels[active_idx].tabs.active;
        panels[active_idx].tabs.tabs[active].current_path = path.to_path_buf();
        let same_dir = panels[active_idx].displayed_path == path;
        if !same_dir {
            panels[active_idx].reset_rows_viewport();
        }
        same_dir
    };

    // Preservation: we read from the active panel's model if same_dir.
    let model = state.active_rows_model();
    let (preserved_selected, preserved_anchor_name) = if same_dir {
        let preserved: Vec<String> = (0..model.row_count())
            .filter_map(|i| model.row_data(i))
            .filter(|r| r.selected)
            .map(|r| r.name.to_string())
            .collect();
        let anchor_name = state.with_tabs(|book| {
            let a = book.active;
            let anchor = book.tabs[a].selection_anchor;
            if anchor >= 0 {
                model.row_data(anchor as usize).map(|r| r.name.to_string())
            } else {
                None
            }
        });
        (preserved, anchor_name)
    } else {
        (Vec::new(), None)
    };

    let show_hidden = state.with_tabs(|book| {
        let tab = &book.tabs[book.active];
        tab.show_hidden
    });
    let manual_order = folder_state_now(state).is_manual(path);
    // Local listing only. `refresh_listing` routes every network path to the
    // asynchronous version, which is where the system credentials prompt and
    // its retry live — a copy of them here could never run, since the path is
    // local by construction, and a blocking prompt has no business on this
    // thread anyway.
    let (mut entries, hidden_count) = match rfs::list_dir_counted(path, show_hidden || manual_order)
    {
        Ok(ec) => ec,
        Err(err) => {
            error!(error = %err, path = %path.display(), "list_dir failed");
            // An access denial on a protected folder produces a notification
            // instead of being presented as an empty list. Detected via io::Error.
            let denied = matches!(
                &err,
                favnyr_core::Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied
            );
            // Everything that ISN'T an access denial (missing path, network drive
            // not started, mount gone) → "unavailable" tab: we keep the
            // path + a persistent banner + auto re-check.
            let unavailable = !denied;
            if denied {
                show_notice(window, i18n::access_denied(lang));
            }
            {
                let panels = state.panels.borrow();
                panels[active_idx].replace_rows(Vec::new());
            }
            state.with_tabs_mut(|book| {
                let a = book.active;
                book.tabs[a].selection_anchor = -1;
                book.tabs[a].current_path = path.to_path_buf();
            });
            {
                let mut panels = state.panels.borrow_mut();
                panels[active_idx].displayed_path = path.to_path_buf();
                panels[active_idx].hidden_count = 0;
                panels[active_idx].unavailable = unavailable;
                panels[active_idx].listing_failed = true;
            }
            install_watcher(state, window, path);
            update_panels_ui(window, state);
            return;
        }
    };

    let sort_state = state.with_tabs(|book| {
        let a = book.active;
        book.tabs[a].sort
    });
    let group_mode = state.with_tabs(|book| book.tabs[book.active].group_mode);
    let big_icon = state.with_tabs(|book| book.tabs[book.active].preview);
    let grid =
        state.with_tabs(|book| book.tabs[book.active].item_arrangement == ItemArrangement::Grid);
    let sections =
        state.with_tabs(|book| effective_sections(book.tabs[book.active].group, manual_order));
    sort_entries(&mut entries, sort_state, group_mode, sections);
    if manual_order {
        apply_manual_order(state, path, &mut entries, show_hidden);
    }

    // Active view's "type-ahead" filter: searches for the fragment anywhere
    // in the name (case-insensitive). It runs after the manual order has been
    // reconciled, so hiding entries never reaches the stored order.
    apply_name_filter(&mut entries, &state.filter.borrow());
    // Extension filter — orthogonal to type-ahead; doesn't touch
    // folders. Read from the active tab.
    {
        let (on, txt) = state.with_tabs(|book| {
            let a = book.active;
            (book.tabs[a].ext_filter_on, book.tabs[a].ext_filter.clone())
        });
        apply_ext_filter(&mut entries, on, &txt);
    }

    let parent_display = path.display().to_string();
    let now = now_unix();
    let Listing {
        mut rows,
        sections: runs,
        colored_folders: colored,
    } = entries_to_rows(
        &entries,
        &parent_display,
        &RowContext {
            lang,
            now_unix: now,
            big_icon,
            grid,
            compact_icon_rows: cfg.compact_icon_rows_in_preview,
            colored_folders: effective_group_mode(group_mode, manual_order)
                == GroupMode::ColoredFoldersFirst,
            sections,
            annotations: &annotations_now(state),
            thumb_cache: Some(&state.thumb_cache),
        },
    );

    if !preserved_selected.is_empty() {
        let set: std::collections::HashSet<&str> =
            preserved_selected.iter().map(|s| s.as_str()).collect();
        for r in rows.iter_mut() {
            if set.contains(r.name.as_str()) {
                r.selected = true;
            }
        }
    }
    {
        let clip = state.clipboard.borrow();
        if matches!(clip.op, Some(ClipOp::Cut)) {
            let cut_names: std::collections::HashSet<&str> = clip
                .paths
                .iter()
                .filter(|p| p.parent() == Some(path))
                .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
                .collect();
            for r in rows.iter_mut() {
                if cut_names.contains(r.name.as_str()) {
                    r.cut = true;
                }
            }
        }
    }

    let count = rows.len();
    let new_anchor: i32 = preserved_anchor_name
        .and_then(|n| rows.iter().position(|r| r.name.as_str() == n))
        .map(|p| p as i32)
        .unwrap_or(-1);

    state.with_tabs_mut(|book| {
        let a = book.active;
        book.tabs[a].current_path = path.to_path_buf();
    });
    {
        let mut panels = state.panels.borrow_mut();
        folder_stats::remember_entries(state, &mut panels[active_idx], &entries);
        let (new_anchor, _) = arrange_rows(
            &mut panels[active_idx],
            Listing {
                rows,
                sections: runs,
                colored_folders: colored,
            },
            new_anchor,
            new_anchor,
            cfg.compact_icon_rows_in_preview,
            cfg.view_item_spacing,
        );
        let active = panels[active_idx].tabs.active;
        panels[active_idx].tabs.tabs[active].selection_anchor = new_anchor;
        panels[active_idx].tabs.tabs[active].cursor = new_anchor;
        panels[active_idx].displayed_path = path.to_path_buf();
        panels[active_idx].hidden_count = hidden_count;
        panels[active_idx].unavailable = false; // listing OK → available again
        panels[active_idx].listing_failed = false;
        panels[active_idx].last_recovery = None;
    }

    install_watcher(state, window, path);
    update_panels_ui(window, state);
    request_thumbnails(state);
    request_folder_stats(window, state);
    request_imgmeta(state);
    debug!(path = %path.display(), count, "listing refreshed");
}

/// How many entries went, in the reader's own grammar.
///
/// The project already tells a singular from a plural for the footer; this
/// message had been left saying "1 entries removed".
fn annotations_cleaned_text(lang: favnyr_core::i18n::Lang, removed: usize) -> String {
    if removed == 1 {
        i18n::tr(lang, "settings_annotations_cleaned_one")
    } else {
        i18n::tr(lang, "settings_annotations_cleaned").replace("{count}", &removed.to_string())
    }
}

/// The badge beside the "Clean up" button, from the snapshot.
fn push_orphan_count(window: &MainWindow, state: &AppState) {
    window.set_annotation_orphans(i32::try_from(state.orphans.borrow().len()).unwrap_or(i32::MAX));
}

/// Splits a path into the folder that still exists and the name that does not.
///
/// The folder being there is the very rule that made this an orphan, so it is
/// context rather than the subject: the view shows it dimmed, ahead of the name.
fn orphan_parts(path: &str) -> (String, String) {
    let path = Path::new(path);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            let mut shown = parent.to_string_lossy().into_owned();
            if !shown.ends_with(std::path::MAIN_SEPARATOR) {
                shown.push(std::path::MAIN_SEPARATOR);
            }
            shown
        }
        _ => String::new(),
    };
    (parent, name)
}

/// Mirrors the snapshot and the tick set into the view, with the count already
/// interpolated into the confirming button — where the number sits in that
/// sentence differs from one language to the next.
fn push_orphan_rows(window: &MainWindow, state: &AppState) {
    let chosen = state.orphan_selection.borrow();
    let rows: Vec<OrphanRow> = state
        .orphans
        .borrow()
        .iter()
        .map(|orphan| {
            let (parent, name) = orphan_parts(&orphan.path);
            OrphanRow {
                key: orphan.path.as_str().into(),
                parent: parent.into(),
                name: name.into(),
                note: orphan.note.as_str().into(),
                slot: i32::from(orphan.color),
                checked: chosen.contains(&orphan.path),
            }
        })
        .collect();
    let picked = chosen.len();
    drop(chosen);
    window.set_orphan_rows(ModelRc::new(VecModel::from(rows)));
    window.set_orphans_checked(i32::try_from(picked).unwrap_or(i32::MAX));
    let lang = state.config.borrow().language;
    window.set_orphans_confirm_label(
        i18n::tr(lang, "annotations_cleanup_confirm")
            .replace("{count}", &picked.to_string())
            .into(),
    );
}

/// Where an equalize was applied, the ratios it replaced, and the ones it
/// wrote in their place.
type EqualizeUndo = (NodePath, Vec<f32>, Vec<f32>);

/// The whole container: the tree is flattened into fractions of it, so the
/// root of the layout governs exactly this.
const UNIT_AREA: Rect = Rect {
    x: 0.0,
    y: 0.0,
    w: 1.0,
    h: 1.0,
};

/// The layout tree reserves nothing for its separators: the panels touch and
/// the grips are overlays on the seams. The visible gutter is an inset drawn
/// by the view, not a hole in the tree.
const LAYOUT_GAP: f32 = 0.0;

/// Flattens the current tree into [0,1] fractions of the container.
fn current_geom(state: &AppState) -> Layout {
    state.layout.borrow().compute(UNIT_AREA, LAYOUT_GAP)
}

/// Resolve keyboard traversal from live geometry, then use normal activation.
/// No navigation model is published or updated while resizing separators.
fn install_panel_cycle(
    window: &MainWindow,
    layout: Rc<RefCell<LayoutNode>>,
    active: Rc<RefCell<usize>>,
) {
    let weak = window.as_weak();
    window.on_panel_cycle(move |previous| {
        let Some(window) = weak.upgrade() else { return };
        let geometry = layout.borrow().compute(UNIT_AREA, LAYOUT_GAP);
        let current = *active.borrow();
        if let Some(target) = geometry.adjacent_view(current, previous) {
            window.invoke_panel_clicked(target as i32);
        }
    });
}

/// The ratios to put back if the way out of the last equalize still applies at
/// `path`: it was taken there, and nothing has moved those ratios since.
///
/// Comparing against what the equalize WROTE is what makes the check
/// self-contained — a hand resize, a new view, a closed one or a workspace
/// swap all show up as a mismatch, with nothing to remember to call.
fn equalize_undo_for(state: &AppState, path: &[favnyr_core::layout::Side]) -> Option<Vec<f32>> {
    let slot = state.equalize_undo.borrow();
    let (taken_at, before, after) = slot.as_ref()?;
    if taken_at.as_slice() != path {
        return None;
    }
    let now = state.layout.borrow().ratios(path);
    let untouched = now.len() == after.len()
        && now
            .iter()
            .zip(after)
            .all(|(a, b)| (a - b).abs() < RATIO_MATCH);
    untouched.then(|| before.clone())
}

/// Two ratios closer than this came from the same write.
const RATIO_MATCH: f32 = 1e-4;

/// Tells the view whether there is anything to even out, and whether the way
/// back is currently on offer (the menu row then reads "restore" instead).
fn push_equalize_state(window: &MainWindow, state: &AppState) {
    window.set_equalize_available(state.panels.borrow().len() > 1);
    window.set_equalize_undone(equalize_undo_for(state, &[]).is_some());
}

/// The fractional rectangle of a view, as the GUI reads it.
fn panel_box(r: Rect) -> PanelBox {
    PanelBox {
        fx: r.x,
        fy: r.y,
        fw: r.w,
        fh: r.h,
    }
}

/// Fractional rectangle of each panel, indexed by panel index.
fn panel_rects(geom: &Layout, n: usize) -> Vec<Rect> {
    let full = Rect {
        x: 0.0,
        y: 0.0,
        w: 1.0,
        h: 1.0,
    };
    let mut rects = vec![full; n];
    for pg in &geom.views {
        if pg.view < n {
            rects[pg.view] = pg.rect;
        }
    }
    rects
}

/// Converts the flattened splitters into `SplitterView` for Slint. The `idx`
/// (position in `geom.splitters`) is used to find the node again on the resize side.
fn splitter_views(geom: &Layout) -> Vec<SplitterView> {
    geom.splitters
        .iter()
        .enumerate()
        .map(|(i, sp)| {
            let vertical = matches!(sp.dir, SplitDir::Row);
            let (pos, cross_start, cross_len) = if vertical {
                (sp.rect.x, sp.rect.y, sp.rect.h)
            } else {
                (sp.rect.y, sp.rect.x, sp.rect.w)
            };
            // Views under this separator: every separator sitting below it in
            // the tree, plus one. A subtree with n views holds n - 1 splits.
            let governs = geom
                .splitters
                .iter()
                .filter(|other| other.path.starts_with(&sp.path))
                .count()
                + 1;
            SplitterView {
                idx: i as i32,
                vertical,
                pos,
                cross_start,
                cross_len,
                area_x: sp.area.x,
                area_y: sp.area.y,
                area_w: sp.area.w,
                area_h: sp.area.h,
                governs: governs as i32,
            }
        })
        .collect()
}

/// Mutates the geometry **in place** (the views' boxes + the splitters'
/// pos/cross) without replacing any model. Crucial during a resize: a
/// `set_splitters(new model)` would recreate the `PanelSplitterAbs` element
/// currently being dragged (losing the `pressed` state → drag interrupted after a few
/// pixels). We therefore only replace the model if the **structure** changes
/// (different number of splitters) — which never happens mid-resize.
///
/// The boxes live in their own model, apart from `PanelView`: writing a
/// `PanelView` invalidates every binding that reads it, `rendered-rows`
/// included, so each frame of a drag would put the whole row repeater of the
/// two views concerned back to work. Same separation as the footers.
fn push_geometry_inplace(window: &MainWindow, state: &AppState) {
    let geom = current_geom(state);
    let boxes_model = window.get_panel_boxes();
    let rects = panel_rects(&geom, boxes_model.row_count());
    for (i, r) in rects.iter().enumerate() {
        if let Some(cur) = boxes_model.row_data(i)
            && ((cur.fx - r.x).abs() > 1e-5
                || (cur.fy - r.y).abs() > 1e-5
                || (cur.fw - r.w).abs() > 1e-5
                || (cur.fh - r.h).abs() > 1e-5)
        {
            boxes_model.set_row_data(i, panel_box(*r));
        }
    }

    let new_sv = splitter_views(&geom);
    let sp_model = window.get_splitters();
    if sp_model.row_count() == new_sv.len() {
        // In-place update: doesn't recreate the elements → the drag survives.
        for (i, v) in new_sv.iter().enumerate() {
            if let Some(cur) = sp_model.row_data(i)
                && (cur.vertical != v.vertical
                    || cur.governs != v.governs
                    || (cur.area_x - v.area_x).abs() > 1e-5
                    || (cur.area_y - v.area_y).abs() > 1e-5
                    || (cur.area_w - v.area_w).abs() > 1e-5
                    || (cur.area_h - v.area_h).abs() > 1e-5
                    || (cur.pos - v.pos).abs() > 1e-5
                    || (cur.cross_start - v.cross_start).abs() > 1e-5
                    || (cur.cross_len - v.cross_len).abs() > 1e-5)
            {
                sp_model.set_row_data(i, v.clone());
            }
        }
    } else {
        window.set_splitters(ModelRc::new(VecModel::from(new_sv)));
    }
}

/// Pushes the full list of panels to Slint as `[PanelView]`
/// (each panel carries its row model, its tabs, its current
/// path, its pre-formatted footer, etc.).
fn update_panels_ui(window: &MainWindow, state: &AppState) {
    let annotations = annotations_now(state);
    let folder_state = folder_state_now(state);
    let panels = state.panels.borrow();
    let lang = state.config.borrow().language;
    let prefix = i18n::tr(lang, "panel_prefix");
    let geom = current_geom(state);
    let rects = panel_rects(&geom, panels.len());
    // View footers DECOUPLED from `PanelView`: accumulated separately and pushed into
    // the parallel `panel-footers` model. Writing the selection counter
    // there (rather than into the panel struct) avoids rewriting the whole
    // `PanelView` on every rubber-band step, which would invalidate
    // `rendered-rows` and break the selection's incremental rendering.
    let (views, footers): (Vec<PanelView>, Vec<SharedString>) = panels
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let tab = &p.tabs.tabs[p.tabs.active];
            let leaf = tab_title(&tab.current_path);
            let total = p.rows_model.row_count();
            let selected = count_selected(&*p.rows_model) as usize;
            // "Hidden" reminder only when hidden items are NOT shown.
            let hidden = if tab.show_hidden { 0 } else { p.hidden_count };
            // Initial listing still in flight (async startup):
            // "…" rather than a misleading "Empty folder".
            // A preview has no rows to count: its footer describes the file.
            let footer: SharedString = if let Some(info) = preview::footer_of(state, p) {
                info
            } else if p.search.is_some() {
                search::footer(p, lang, selected).into()
            } else if p.pending_initial || p.pending_listing {
                "…".into()
            } else {
                i18n::footer_text(lang, total, selected, hidden).into()
            };
            p.tab_presentation
                .update(&p.tabs, p.tab_bar_mode, &annotations);
            // Total width of VISIBLE columns (px) — precise (accounts for
            // visibility AND the fixed resolution/depth columns). Drives the
            // horizontal scroll on the Slint side (`content-width`).
            let content_w: f32 = {
                const COL_GAP: f32 = 8.0; // MUST == Tokens.col-gap (slint)
                // Widths of visible columns and the gaps between them (n - 1),
                // with no gap after the last column.
                let widths: Vec<f32> = p
                    .columns
                    .iter()
                    .filter(|c| c.visible)
                    .map(|c| col_width(&p.columns, &c.id))
                    .collect();
                let gaps = COL_GAP * widths.len().saturating_sub(1) as f32;
                widths.iter().sum::<f32>() + gaps
            };
            publish_sections(p, lang);
            let view = PanelView {
                rows: ModelRc::from(p.rows_model.clone()),
                rendered_rows: p.rendered_rows_model.clone(),
                rows_revision: p.rows_revision.get(),
                viewport_reset_gen: p.viewport_reset_gen.get(),
                tabs: ModelRc::from(p.tab_presentation.model.clone()),
                current_path: tab.current_path.display().to_string().into(),
                total_count: total as i32,
                can_go_back: tab.history.can_back(),
                can_go_forward: tab.history.can_forward(),
                sort_column: tab.sort.column.code().into(),
                sort_asc: matches!(tab.sort.order, SortOrder::Asc),
                secondary_sort_column: tab.sort.secondary.map_or("", |s| s.column.code()).into(),
                secondary_sort_asc: tab
                    .sort
                    .secondary
                    .is_none_or(|s| matches!(s.order, SortOrder::Asc)),
                group_dates_by_day: tab.sort.secondary.is_some_and(|s| s.group_dates_by_day),
                title: format!("{prefix}{}{}{leaf}", i + 1, i18n::tr(lang, "separator_dot")).into(),
                crumbs: ModelRc::new(VecModel::from(breadcrumbs(&tab.current_path))),
                col_name_w: col_width(&p.columns, "name"),
                col_path_w: col_width(&p.columns, "path"),
                col_size_w: col_width(&p.columns, "size"),
                col_modified_w: col_width(&p.columns, "modified"),
                col_created_w: col_width(&p.columns, "created"),
                col_ext_w: col_width(&p.columns, "ext"),
                col_resolution_w: col_width(&p.columns, "resolution"),
                col_depth_w: col_width(&p.columns, "depth"),
                col_age_w: col_width(&p.columns, "age"),
                columns: ModelRc::new(VecModel::from({
                    // Cumulative offsets on VISIBLE columns (px), for the
                    // GUI-side drag target computation (without absolute-position).
                    // Includes the inter-column gap (= `Tokens.col-gap`) so that
                    // offset-space matches screen-space (otherwise the
                    // preview drifts by ~8px per column crossed).
                    const COL_GAP: f32 = 8.0; // MUST == Tokens.col-gap (slint)
                    let mut off = 0.0_f32;
                    let mut v = Vec::new();
                    for c in p.columns.iter().filter(|c| c.visible) {
                        v.push(column_info(lang, c, off));
                        off += col_width(&p.columns, &c.id) + COL_GAP;
                    }
                    v
                })),
                // The check/uncheck menu names the image-only columns in full,
                // like the Settings list: read as a bare list, "Depth" does not
                // say what it measures. The visible headers just above keep the
                // short form.
                columns_menu: ModelRc::new(VecModel::from(
                    p.columns
                        .iter()
                        .map(|c| column_info_explicit(lang, c, 0.0))
                        .collect::<Vec<_>>(),
                )),
                preview_mode: tab.preview,
                grid_mode: tab.item_arrangement == ItemArrangement::Grid,
                grid_zoom: tab.grid_zoom.unwrap_or(GRID_DEFAULT_ZOOM),
                content_width: content_w,
                show_hidden: tab.show_hidden,
                group_mode: tab.group_mode.code().into(),
                sections: ModelRc::from(p.sections_model.clone()),
                sections_open: p
                    .sections
                    .borrow()
                    .iter()
                    .filter(|section| !section.collapsed)
                    .count() as i32,
                group_by: tab.group.by.map_or("none", GroupBy::code).into(),
                group_single_open: tab.group.single_open,
                group_folders_apart: tab.group.folders_apart,
                manual_order: folder_state.is_manual(&tab.current_path),
                cursor_row: tab.cursor,
                scroll_gen: tab.scroll_gen,
                unavailable: p.unavailable, // folder unreachable → banner
                ext_filter_on: tab.ext_filter_on,
                ext_filter: tab.ext_filter.as_str().into(),
                search_recursive: p.search.is_some(),
                search_query: p.search.as_ref().map_or("", |s| s.query.as_str()).into(),
                tab_bar_mode: p.tab_bar_mode as i32, // 0 top, 1 left, 2 right, 3 hidden
                vbar_user_w: p.vbar_user_w,          // handle width, 0 = auto
            };
            (view, footer)
        })
        .unzip();
    let active = *state.active_panel.borrow() as i32;
    let can_add = panels.len() < MAX_PANELS;
    // Active panel's "extension filter" mode → drives the keyboard
    // routing (Backspace/Escape) on the Slint side, shared with type-ahead.
    let active_ext_on = panels
        .get(active as usize)
        .is_some_and(|p| p.tabs.tabs[p.tabs.active].ext_filter_on);
    let tab_bars: Vec<_> = panels
        .iter()
        .map(|p| p.tab_presentation.state(&p.tabs))
        .collect();
    let previews: Vec<PreviewView> = panels.iter().map(|p| preview::view_of(state, p)).collect();
    preview::track(window, state, &panels);
    drop(panels);
    let existing_bars = window.get_tab_bars();
    if existing_bars.row_count() == tab_bars.len() {
        for (index, bar) in tab_bars.into_iter().enumerate() {
            if existing_bars.row_data(index).as_ref() != Some(&bar) {
                existing_bars.set_row_data(index, bar);
            }
        }
    } else {
        window.set_tab_bars(ModelRc::new(VecModel::from(tab_bars)));
    }
    // IN-PLACE update if the number of panels is unchanged (active view
    // switch, refresh, sort, navigation…): each `PanelView` is mutated via
    // `set_row_data` instead of replacing the whole model. Otherwise `set_panels`
    // recreates ALL the `PanelComponent`s → an in-progress gesture (file drag,
    // middle-scroll, rubber-band) started in a NON-active view would die the
    // instant it becomes active. The model is only replaced for a
    // STRUCTURAL change (split/close → the number of panels changes).
    let existing = window.get_panels();
    if existing.row_count() == views.len() {
        for (i, v) in views.into_iter().enumerate() {
            existing.set_row_data(i, v);
        }
    } else {
        window.set_panels(ModelRc::new(VecModel::from(views)));
    }
    // View footers in their PARALLEL model. In-place update when the
    // panel count is unchanged → the model instance is preserved, so
    // `push_active_footer` keeps writing into the same live model.
    let existing_footers = window.get_panel_footers();
    if existing_footers.row_count() == footers.len() {
        for (i, f) in footers.into_iter().enumerate() {
            existing_footers.set_row_data(i, f);
        }
    } else {
        window.set_panel_footers(ModelRc::new(VecModel::from(footers)));
    }
    // Previews in their own PARALLEL model, written only where they changed:
    // replacing an image must not rewrite the views that show none.
    let existing_previews = window.get_panel_previews();
    if existing_previews.row_count() == previews.len() {
        for (i, view) in previews.into_iter().enumerate() {
            if existing_previews.row_data(i).as_ref() != Some(&view) {
                existing_previews.set_row_data(i, view);
            }
        }
    } else {
        window.set_panel_previews(ModelRc::new(VecModel::from(previews)));
    }
    // Where each view sits, in its own parallel model for the same reason.
    let boxes: Vec<PanelBox> = rects.iter().map(|r| panel_box(*r)).collect();
    let existing_boxes = window.get_panel_boxes();
    if existing_boxes.row_count() == boxes.len() {
        for (i, b) in boxes.into_iter().enumerate() {
            existing_boxes.set_row_data(i, b);
        }
    } else {
        window.set_panel_boxes(ModelRc::new(VecModel::from(boxes)));
    }
    window.set_splitters(ModelRc::new(VecModel::from(splitter_views(&geom))));
    push_equalize_state(window, state);
    window.set_active_panel_idx(active);
    window.set_active_ext_filter_on(active_ext_on);
    // Publish the same query the listing uses, including in manual mode.
    // Hiding only its UI value would leave an invisible filter accepting input.
    window.set_active_filter(state.filter.borrow().clone().into());
    window.set_can_add_panel(can_add);
    // Is there at least one "unavailable" panel? Drives the auto
    // re-check Timer on the Slint side.
    let any_unavail = state.panels.borrow().iter().any(|p| p.unavailable);
    window.set_any_unavailable(any_unavail);
    // This central path is taken by structural mutations and
    // tab state changes. The comparison is purely in-memory, so the
    // title stays reactive without hooking any I/O into UI interactions.
    update_window_title(window, state);
}

/// Updates the window's OS title (taskbar / Alt-Tab):.
/// "{workspace} — Favnyr[*]" (em dash U+2014) if the current state comes from
/// a named workspace, otherwise "Favnyr". The asterisk is fed by THE SAME
/// source of truth as the golden Update button (`current_workspace_is_dirty`).
/// The workspace name comes first so it survives taskbar label
/// truncation (from the end).
fn update_window_title(window: &MainWindow, state: &AppState) {
    workspace_quicklaunch::publish_current(window, state);
    let brand = i18n::tr(state.config.borrow().language, "app_title");
    let current = state.current_workspace.borrow().clone();
    let title = match current.as_deref() {
        Some(name) if !name.trim().is_empty() => {
            let marker = if current_workspace_is_dirty(state) {
                "*"
            } else {
                ""
            };
            format!("{name} — {brand}{marker}")
        }
        _ => brand,
    };
    window.set_window_title(title.into());
}

// Configurable shortcuts ----------

/// Display label of a canonical key (arrows handled separately via `kind`).
///
/// The canonical name is the STORAGE form and never changes; only what the
/// user reads does. It matters beyond politeness: a German keyboard prints
/// "Strg" where an English one prints "Ctrl", so a hardcoded label would name
/// a key that is not on the reader's keyboard.
fn cap_label(lang: Lang, key: &str) -> String {
    match key {
        // Glyphs printed identically on every keyboard.
        "Backslash" => "\\".to_string(),
        "Comma" => ",".to_string(),
        "PageUp" => i18n::tr(lang, "key_pageup"),
        "PageDown" => i18n::tr(lang, "key_pagedown"),
        other => other.to_string(),
    }
}

/// Display "caps" of a serialized chord (empty if unassigned/unreadable).
fn chord_to_caps(lang: Lang, chord: &str) -> Vec<ShortcutCap> {
    let mut caps = Vec::new();
    let Some(c) = Chord::parse(chord) else {
        return caps;
    };
    if c.ctrl {
        caps.push(ShortcutCap {
            label: i18n::tr(lang, "key_ctrl").into(),
            kind: 0,
        });
    }
    if c.alt {
        caps.push(ShortcutCap {
            label: i18n::tr(lang, "key_alt").into(),
            kind: 0,
        });
    }
    if c.shift {
        caps.push(ShortcutCap {
            label: i18n::tr(lang, "key_shift").into(),
            kind: 0,
        });
    }
    let (label, kind) = match c.key.as_str() {
        "ArrowUp" => (String::new(), 1),
        "ArrowDown" => (String::new(), 2),
        "ArrowLeft" => (String::new(), 3),
        "ArrowRight" => (String::new(), 4),
        k => (cap_label(lang, k), 0),
    };
    caps.push(ShortcutCap {
        label: label.into(),
        kind,
    });
    caps
}

/// Builds the shortcut groups (filtered by the current search) +
/// a boolean "at least one override exists" (enables "Reset all").
fn build_shortcut_groups(state: &AppState) -> (Vec<ShortcutGroup>, bool) {
    let lang = state.config.borrow().language;
    let overrides = state.config.borrow().shortcut_overrides.clone();
    let has_overrides = !overrides.is_empty();
    let km = state.keymap.borrow();
    let filter = state.shortcut_filter.borrow().to_lowercase();

    let mut groups: Vec<ShortcutGroup> = Vec::new();
    let mut cur_code: Option<&'static str> = None;
    let mut cur_name = String::new();
    let mut cur_rows: Vec<ShortcutRow> = Vec::new();
    for a in shortcuts::ACTIONS {
        let code = a.group.code();
        if cur_code != Some(code) {
            if !cur_rows.is_empty() {
                groups.push(ShortcutGroup {
                    name: cur_name.as_str().into(),
                    rows: ModelRc::new(VecModel::from(std::mem::take(&mut cur_rows))),
                });
            }
            cur_code = Some(code);
            cur_name = i18n::shortcut_group_name(lang, code);
        }
        let name = i18n::shortcut_action_name(lang, a.id);
        let chord = km.chord_of(a.id);
        if !filter.is_empty()
            && !name.to_lowercase().contains(&filter)
            && !chord.to_lowercase().contains(&filter)
        {
            continue;
        }
        cur_rows.push(ShortcutRow {
            action_id: a.id.into(),
            name: name.into(),
            caps: ModelRc::new(VecModel::from(chord_to_caps(lang, chord))),
            assigned: !chord.is_empty(),
            overridden: overrides.contains_key(a.id),
        });
    }
    if !cur_rows.is_empty() {
        groups.push(ShortcutGroup {
            name: cur_name.as_str().into(),
            rows: ModelRc::new(VecModel::from(cur_rows)),
        });
    }
    (groups, has_overrides)
}

/// Pushes the shortcut list + the overrides state to the UI.
fn push_shortcuts_ui(window: &MainWindow, state: &AppState) {
    let (groups, has_overrides) = build_shortcut_groups(state);
    window.set_shortcut_groups(ModelRc::new(VecModel::from(groups)));
    window.set_shortcut_has_overrides(has_overrides);
    // The double-click gestures offer actions of the same catalogue, under
    // the same translated names.
    let lang = state.snapshot_config().language;
    window.set_double_click_action_labels(ModelRc::new(VecModel::from(
        shortcuts::DOUBLE_CLICK_ACTIONS
            .iter()
            .map(|id| SharedString::from(i18n::shortcut_action_name(lang, id)))
            .collect::<Vec<_>>(),
    )));
    // Context menus reflect the SAME effective map (dynamic).
    push_menu_shortcuts(window, state);
}

/// Pushes both double-click gestures: their switch and chosen action to the
/// settings, and the action id the views run, empty while a switch is off.
fn push_double_click_ui(window: &MainWindow, config: &favnyr_core::Config) {
    use shortcuts::{
        DOUBLE_CLICK_ACTIONS, EMPTY_AREA_DOUBLE_CLICK_DEFAULT, GUTTER_DOUBLE_CLICK_DEFAULT,
        double_click_index,
    };
    let empty = double_click_index(
        &config.empty_double_click_action,
        EMPTY_AREA_DOUBLE_CLICK_DEFAULT,
    );
    let gutter = double_click_index(
        &config.gutter_double_click_action,
        GUTTER_DOUBLE_CLICK_DEFAULT,
    );
    let run = |on: bool, index: usize| {
        if on {
            SharedString::from(DOUBLE_CLICK_ACTIONS[index])
        } else {
            SharedString::new()
        }
    };
    window.set_empty_double_click_enabled(config.empty_double_click);
    window.set_empty_double_click_index(empty as i32);
    window.set_empty_double_click_action(run(config.empty_double_click, empty));
    window.set_gutter_double_click_enabled(config.gutter_double_click);
    window.set_gutter_double_click_index(gutter as i32);
    window.set_gutter_double_click_action(run(config.gutter_double_click, gutter));
}

/// Renders a serialized chord ("Ctrl+Shift+N") into a SHORT label for a context
/// menu. Empty if the chord is empty (unassigned action → no shortcut
/// displayed). The serialized form is the storage one and stays canonical;
/// what is rendered uses each keyboard's own key names, so the same chord
/// reads "Ctrl+Shift+N" in English and "Strg+Umschalt+N" in German.
fn chord_display(lang: Lang, chord: &str) -> String {
    let Some(c) = shortcuts::Chord::parse(chord) else {
        return String::new();
    };
    let mut s = String::new();
    if c.ctrl {
        s.push_str(&i18n::tr(lang, "key_ctrl"));
        s.push('+');
    }
    if c.alt {
        s.push_str(&i18n::tr(lang, "key_alt"));
        s.push('+');
    }
    if c.shift {
        s.push_str(&i18n::tr(lang, "key_shift"));
        s.push('+');
    }
    // Arrows and punctuation are drawn the same on every keyboard; the named
    // keys come from the catalogue.
    s.push_str(&match c.key.as_str() {
        "Delete" => i18n::tr(lang, "key_delete"),
        "Backslash" => "\\".to_string(),
        "Comma" => ",".to_string(),
        "ArrowUp" => "↑".to_string(),
        "ArrowDown" => "↓".to_string(),
        "ArrowLeft" => "←".to_string(),
        "ArrowRight" => "→".to_string(),
        "PageUp" => i18n::tr(lang, "key_pageup"),
        "PageDown" => i18n::tr(lang, "key_pagedown"),
        k => k.to_string(),
    });
    s
}

/// Pushes the EFFECTIVE shortcut labels displayed in the menus and the
/// rail tooltips — recomputed on every map change (rebind,
/// reset, unassignment) via `push_shortcuts_ui`.
fn push_menu_shortcuts(window: &MainWindow, state: &AppState) {
    let lang = state.snapshot_config().language;
    let km = state.keymap.borrow();
    let d = |id: &str| SharedString::from(chord_display(lang, km.chord_of(id)));
    let panel_key = chord_display(lang, km.chord_of("open-workspaces"));
    let panel_title = i18n::tr(lang, "settings_ws_panel_label");
    window.set_ws_panel_settings_title(if panel_key.is_empty() {
        panel_title.into()
    } else {
        format!("{panel_title} ({panel_key})").into()
    });
    let shortcut_title = i18n::tr(lang, "settings_ws_shortcut_label");
    let shortcut_keys = workspace_slot_shortcuts_label(lang, &km);
    window.set_ws_shortcut_settings_title(shortcut_title.into());
    window.set_ws_quicklaunch_settings_hint(if shortcut_keys.is_empty() {
        i18n::tr(lang, "settings_ws_shortcut_hint_no_keys").into()
    } else {
        i18n::tr(lang, "settings_ws_shortcut_hint")
            .replace("{shortcuts}", &shortcut_keys)
            .into()
    });
    workspace_quicklaunch::relabel(window, state);
    window.set_menu_shortcuts(MenuShortcuts {
        open: d("open"),
        terminal: d("terminal"),
        copy: d("copy"),
        cut: d("cut"),
        paste: d("paste"),
        copy_path: d("copy-path"),
        copy_name: d("copy-name"),
        rename: d("rename"),
        delete: d("delete"),
        properties: d("properties"),
        new_folder: d("new-folder"),
        new_file: d("new-file"),
        split_side: d("split-side"),
        split_stack: d("split-stack"),
        equalize: d("equalize-views"),
        tab_reopen_closed: d("tab-reopen-closed"),
        open_settings: d("open-settings"),
        open_workspaces: d("open-workspaces"),
        manual_order: d("toggle-manual-order"),
        preview: d("preview"),
        workspace_preview: d("workspace-preview"),
    });
    let nav_keys = window.global::<NavKeys>();
    nav_keys.set_back(d("nav-back"));
    nav_keys.set_forward(d("nav-forward"));
    nav_keys.set_parent(d("nav-parent"));
    nav_keys.set_refresh(d("refresh"));
    nav_keys.set_find(d("focus-search"));
    nav_keys.set_prev_file(d("preview-prev-file"));
    nav_keys.set_next_file(d("preview-next-file"));
    nav_keys.set_hidden(d("toggle-hidden"));
    nav_keys.set_new_tab(d("tab-new"));
    nav_keys.set_group(d("cycle-group"));
    nav_keys.set_page_up(i18n::tr(lang, "key_pageup").into());
    nav_keys.set_page_down(i18n::tr(lang, "key_pagedown").into());
}

fn workspace_slot_shortcuts_label(lang: Lang, km: &shortcuts::Keymap) -> String {
    let keys: Vec<_> = (1..=workspace::MAX_WORKSPACE_SLOT)
        .map(|slot| chord_display(lang, km.chord_of(&format!("load-workspace-{slot}"))))
        .filter(|key| !key.is_empty())
        .collect();
    match keys.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [first, second, ..] => i18n::tr(lang, "settings_ws_shortcut_preview")
            .replace("{first}", first)
            .replace("{second}", second),
    }
}

/// Applies an override (or removes it if it equals the default) + rebuilds the map.
fn apply_shortcut_override(state: &AppState, action_id: &str, chord: &str) {
    let default = shortcuts::ACTIONS
        .iter()
        .find(|a| a.id == action_id)
        .map(|a| a.default)
        .unwrap_or("");
    let id = action_id.to_string();
    let chord = chord.to_string();
    state.persist_config(|c| {
        if chord == default {
            c.shortcut_overrides.remove(&id);
        } else {
            c.shortcut_overrides.insert(id.clone(), chord.clone());
        }
    });
    state.rebuild_keymap();
}

/// Updates the active panel's footer ("N items · M selected") without
/// rebuilding the whole UI. The logical model and its rendered sub-model
/// remain the same `Rc`s, so no geometry or scroll position
/// is lost. `selected` is the counter already computed by the operation.
fn push_active_footer(window: &MainWindow, state: &AppState, selected: i32) {
    // Every change of the active view's selection comes through here: a
    // preview following it catches up.
    preview::selection_changed(window, state);
    let lang = state.config.borrow().language;
    let idx = *state.active_panel.borrow();
    let (total, hidden) = {
        let panels = state.panels.borrow();
        match panels.get(idx) {
            Some(p) => {
                let show_hidden = p.tabs.tabs[p.tabs.active].show_hidden;
                (
                    p.rows_model.row_count(),
                    if show_hidden { 0 } else { p.hidden_count },
                )
            }
            None => return,
        }
    };
    let footer = {
        let panels = state.panels.borrow();
        let panel = &panels[idx];
        if panel.search.is_some() {
            search::footer(panel, lang, selected.max(0) as usize)
        } else {
            i18n::footer_text(lang, total, selected.max(0) as usize, hidden)
        }
    };
    // We write ONLY into the parallel view-footers model: NEVER
    // touch the `panels` model here. Rewriting a `PanelView` (even just for the
    // label) would invalidate the Repeater's `rendered-rows` model property and,
    // on every rubber-band step, selection `row_changed`s would be
    // deferred until a re-list (scroll) — resulting in "skipped" entries.
    let footers = window.get_panel_footers();
    if let Some(cur) = footers.row_data(idx)
        && cur.as_str() != footer.as_str()
    {
        footers.set_row_data(idx, footer.into());
    }
}

// Previews / thumbnails ----------

/// Decoding job for a thumbnail, handed to the background worker.
struct ThumbJob {
    path: PathBuf,
    kind: FileKind,
    /// Resolved on the UI thread so thumbnail workers only check the target's
    /// availability and never initialize the shortcut resolver in MTA.
    #[cfg(windows)]
    link_target: Option<PathBuf>,
    /// SVGs are loaded by Slint (resvg) on the event loop; other
    /// formats go through `generate_thumb` on the worker.
    svg: bool,
    /// A bounded classification read, not a request to decode preview pixels.
    probe: Option<rfs::ambiguous::Rule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThumbLocation {
    panel: usize,
    row: usize,
    row_count: usize,
}

struct ThumbRequest {
    job: ThumbJob,
    locations: Vec<ThumbLocation>,
}

struct ScheduledThumb {
    job: ThumbJob,
    locations: Vec<ThumbLocation>,
    serial: i32,
}

struct InFlightThumb {
    locations: Vec<ThumbLocation>,
    serial: i32,
    /// A worker result waiting for the existing UI acknowledgment callback.
    probe_result: Option<ambiguous::Resolution>,
}

struct ThumbWork {
    job: ThumbJob,
    serial: i32,
}

impl std::ops::Deref for ThumbWork {
    type Target = ThumbJob;

    fn deref(&self) -> &Self::Target {
        &self.job
    }
}

/// Sort key of the queue. Visible rows come before the window's
/// neighborhood, which itself comes before the rest of the folder. `distance` stabilizes the order
/// around the visible zone; `panel` and `row` make ties deterministic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ThumbPriority {
    tier: u8,
    distance: usize,
    panel: usize,
    row: usize,
}

#[derive(Default)]
struct ThumbQueue {
    pending: HashMap<PathBuf, ScheduledThumb>,
    ready: BinaryHeap<Reverse<(ThumbPriority, i32, PathBuf)>>,
    /// Current locations of an in-progress decode. They can be enriched
    /// if another view displays the same path while the worker is working.
    in_flight: HashMap<PathBuf, InFlightThumb>,
    next_serial: i32,
}

/// Priority queue shared with the worker. Unlike a FIFO channel,
/// it can promote newly visible rows and remove paths
/// from a folder that was left before their decoding starts.
struct ThumbScheduler {
    queue: Mutex<ThumbQueue>,
    /// Small state independent of the heavy queue: the scroll callback can
    /// never afford to wait for a heap of thousands of entries to be rebuilt.
    viewports: Mutex<HashMap<usize, (usize, usize)>>,
    priorities_dirty: AtomicBool,
    wake: Condvar,
    started: AtomicBool,
}

impl ThumbScheduler {
    fn new() -> Self {
        Self {
            queue: Mutex::new(ThumbQueue::default()),
            viewports: Mutex::new(HashMap::new()),
            priorities_dirty: AtomicBool::new(false),
            wake: Condvar::new(),
            started: AtomicBool::new(false),
        }
    }

    fn start_once(&self) -> bool {
        self.started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn priority_for(
        scheduled: &ScheduledThumb,
        viewports: &HashMap<usize, (usize, usize)>,
    ) -> ThumbPriority {
        scheduled
            .locations
            .iter()
            .map(|loc| {
                let fallback = ThumbPriority {
                    tier: 2,
                    distance: loc.row,
                    panel: loc.panel,
                    row: loc.row,
                };
                let Some(&(raw_first, raw_last)) = viewports.get(&loc.panel) else {
                    return fallback;
                };
                if loc.row_count == 0 {
                    return fallback;
                }
                let first = raw_first.min(loc.row_count - 1);
                let last = raw_last.max(first).min(loc.row_count - 1);
                if loc.row >= first && loc.row <= last {
                    return ThumbPriority {
                        tier: 0,
                        distance: loc.row - first,
                        panel: loc.panel,
                        row: loc.row,
                    };
                }
                let distance = if loc.row < first {
                    first - loc.row
                } else {
                    loc.row - last
                };
                // Preloads one viewport height on each side. This
                // absorbs a normal scroll without delaying a far-away destination.
                let visible_len = last - first + 1;
                ThumbPriority {
                    tier: if distance <= visible_len { 1 } else { 2 },
                    distance,
                    panel: loc.panel,
                    row: loc.row,
                }
            })
            .min()
            .unwrap_or(ThumbPriority {
                tier: 2,
                distance: usize::MAX,
                panel: usize::MAX,
                row: usize::MAX,
            })
    }

    fn rebuild_ready(queue: &mut ThumbQueue, viewports: &HashMap<usize, (usize, usize)>) {
        queue.ready = queue
            .pending
            .iter()
            .map(|(path, scheduled)| {
                Reverse((
                    Self::priority_for(scheduled, viewports),
                    scheduled.serial,
                    path.clone(),
                ))
            })
            .collect();
    }

    fn ensure_ready(&self, queue: &mut ThumbQueue) {
        // An update can arrive during the rebuild. The loop then re-reads
        // the most recent viewport before letting the next job go.
        while self.priorities_dirty.swap(false, Ordering::AcqRel) {
            let viewports = self
                .viewports
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            Self::rebuild_ready(queue, &viewports);
        }
    }

    /// Replaces the full request with that of the panels currently in
    /// preview mode. Paths shared across several views are decoded
    /// only once, while keeping each of their positions for sorting.
    fn replace_pending(&self, requests: Vec<ThumbRequest>) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::take(&mut queue.pending);
        let mut next: HashMap<PathBuf, ScheduledThumb> = HashMap::new();

        for request in requests {
            let path = request.job.path.clone();
            if let Some(in_flight) = queue.in_flight.get_mut(&path) {
                for location in request.locations {
                    if !in_flight.locations.contains(&location) {
                        in_flight.locations.push(location);
                    }
                }
                continue;
            }
            if let Some(existing) = next.get_mut(&path) {
                existing.locations.extend(request.locations);
                continue;
            }
            let serial = old.get(&path).map(|s| s.serial).unwrap_or_else(|| {
                let serial = queue.next_serial;
                queue.next_serial = queue.next_serial.wrapping_add(1).max(1);
                serial
            });
            next.insert(
                path,
                ScheduledThumb {
                    job: request.job,
                    locations: request.locations,
                    serial,
                },
            );
        }

        queue.pending = next;
        queue.ready.clear();
        self.priorities_dirty.store(true, Ordering::Release);
        drop(queue);
        self.wake.notify_all();
    }

    /// Adds a few requests that became visible without re-scanning/rebuilding
    /// the whole gallery. Paths already pending/in-flight are simply
    /// enriched with their new location.
    fn merge_pending(&self, requests: Vec<ThumbRequest>) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut priorities_changed = false;
        for request in requests {
            let path = request.job.path.clone();
            if let Some(in_flight) = queue.in_flight.get_mut(&path) {
                for location in request.locations {
                    if !in_flight.locations.contains(&location) {
                        in_flight.locations.push(location);
                    }
                }
                continue;
            }
            if let Some(scheduled) = queue.pending.get_mut(&path) {
                for location in request.locations {
                    if !scheduled.locations.contains(&location) {
                        scheduled.locations.push(location);
                        priorities_changed = true;
                    }
                }
                continue;
            }
            let serial = queue.next_serial;
            queue.next_serial = queue.next_serial.wrapping_add(1).max(1);
            queue.pending.insert(
                path,
                ScheduledThumb {
                    job: request.job,
                    locations: request.locations,
                    serial,
                },
            );
            priorities_changed = true;
        }
        if priorities_changed {
            queue.ready.clear();
            self.priorities_dirty.store(true, Ordering::Release);
        }
        drop(queue);
        if priorities_changed {
            self.wake.notify_all();
        }
    }

    /// Updates the only piece of information that varies during a scroll. No
    /// filesystem access or Slint model access happens here.
    fn update_viewport(&self, panel: usize, first: i32, last: i32) {
        let mut viewports = self.viewports.lock().unwrap_or_else(|e| e.into_inner());
        let changed = if first < 0 || last < first {
            viewports.remove(&panel).is_some()
        } else {
            let range = (first as usize, last as usize);
            if viewports.get(&panel).copied() == Some(range) {
                false
            } else {
                viewports.insert(panel, range);
                true
            }
        };
        drop(viewports);
        if changed {
            // The O(n) recomputation is deliberately deferred to the worker: the
            // scroll callback stays O(1), regardless of the folder's size.
            self.priorities_dirty.store(true, Ordering::Release);
            self.wake.notify_all();
        }
    }

    fn take_next(&self) -> ThumbWork {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            self.ensure_ready(&mut queue);
            while let Some(Reverse((_, _, path))) = queue.ready.pop() {
                if let Some(scheduled) = queue.pending.remove(&path) {
                    let serial = scheduled.serial;
                    queue.in_flight.insert(
                        path,
                        InFlightThumb {
                            locations: scheduled.locations,
                            serial,
                            probe_result: None,
                        },
                    );
                    return ThumbWork {
                        job: scheduled.job,
                        serial,
                    };
                }
            }
            queue = self.wake.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    fn try_take_next(&self) -> Option<ThumbWork> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_ready(&mut queue);
        while let Some(Reverse((_, _, path))) = queue.ready.pop() {
            if let Some(scheduled) = queue.pending.remove(&path) {
                let serial = scheduled.serial;
                queue.in_flight.insert(
                    path,
                    InFlightThumb {
                        locations: scheduled.locations,
                        serial,
                        probe_result: None,
                    },
                );
                return Some(ThumbWork {
                    job: scheduled.job,
                    serial,
                });
            }
        }
        None
    }

    /// Acknowledges a UI success or a decode failure, then frees the worker.
    fn complete(&self, path: &Path, serial: i32) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue
            .in_flight
            .get(path)
            .is_some_and(|in_flight| in_flight.serial == serial)
        {
            queue.in_flight.remove(path);
        }
        drop(queue);
        self.wake.notify_all();
    }

    fn wait_until_complete(&self, path: &Path, serial: i32) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        while queue
            .in_flight
            .get(path)
            .is_some_and(|in_flight| in_flight.serial == serial)
        {
            queue = self.wake.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn in_flight_locations(&self, path: &Path, serial: i32) -> Vec<ThumbLocation> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
            .get(path)
            .filter(|in_flight| in_flight.serial == serial)
            .map(|in_flight| in_flight.locations.clone())
            .unwrap_or_default()
    }

    fn set_probe_result(&self, path: &Path, serial: i32, result: ambiguous::Resolution) -> bool {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = queue
            .in_flight
            .get_mut(path)
            .filter(|work| work.serial == serial)
        else {
            return false;
        };
        work.probe_result = Some(result);
        true
    }

    fn take_probe_result(&self, path: &Path, serial: i32) -> Option<ambiguous::Resolution> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
            .get_mut(path)
            .filter(|work| work.serial == serial)?
            .probe_result
            .take()
    }

    /// Drops queued/in-flight generations for paths whose contents changed.
    /// A worker may still finish an old decode, but its serial can no longer
    /// match a later request for the same path, so the UI safely discards it.
    fn invalidate_paths(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for path in paths {
            changed |= queue.pending.remove(path).is_some();
            changed |= queue.in_flight.remove(path).is_some();
        }
        if changed {
            queue.ready.clear();
            self.priorities_dirty.store(true, Ordering::Release);
        }
        drop(queue);
        if changed {
            self.wake.notify_all();
        }
    }
}

/// **In-memory** LRU cache (full path → image), bounded by entry count.
/// Session only: nothing is written to disk (privacy constraint).
// Paths whose contents may have changed are evicted explicitly, while
// unrelated folders stay hot.
struct ThumbLru {
    map: HashMap<String, Image>,
    order: VecDeque<String>,
    // Failed decodes have a separate budget so they cannot evict textures.
    failed: HashSet<String>,
    failed_order: VecDeque<String>,
    cap: usize,
    kinds: ambiguous::Cache,
}

impl ThumbLru {
    fn new(cap: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            failed: HashSet::new(),
            failed_order: VecDeque::new(),
            cap,
            kinds: ambiguous::Cache::new(cap),
        }
    }
    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_string());
    }
    fn get(&mut self, key: &str) -> Option<Image> {
        let img = self.map.get(key).cloned()?;
        self.touch(key);
        Some(img)
    }
    /// Test without cloning or promoting the image. Global scans can thus
    /// skip off-screen rows already in cache without skewing LRU recency:
    /// only textures actually reused on screen call `get`.
    fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }
    fn put(&mut self, key: String, img: Image) {
        self.remove_failure(&key);
        if !self.map.contains_key(&key)
            && self.map.len() >= self.cap
            && let Some(old) = self.order.pop_front()
        {
            self.map.remove(&old);
        }
        self.map.insert(key.clone(), img);
        self.touch(&key);
    }

    fn mark_failed(&mut self, key: String) {
        if self.failed.contains(&key) || self.map.contains_key(&key) || self.cap == 0 {
            return;
        }
        if self.failed.len() >= self.cap
            && let Some(old) = self.failed_order.pop_front()
        {
            self.failed.remove(&old);
        }
        self.failed.insert(key.clone());
        self.failed_order.push_back(key);
    }

    fn remove_failure(&mut self, key: &str) {
        if self.failed.remove(key)
            && let Some(position) = self.failed_order.iter().position(|item| item == key)
        {
            self.failed_order.remove(position);
        }
    }

    fn remove_path(&mut self, path: &Path) {
        self.kinds.remove(path);
        let key = path.to_string_lossy();
        self.remove_failure(key.as_ref());
        self.map.remove(key.as_ref());
        if let Some(position) = self.order.iter().position(|item| item == key.as_ref()) {
            self.order.remove(position);
        }
    }
}

/// Invalidates only the content paths touched by an operation or watcher
/// event. Untouched thumbnails stay hot in the bounded LRU. The scheduler is
/// invalidated at the same time so an older asynchronous decode cannot restore
/// a stale texture after a path has been renamed or replaced.
fn invalidate_thumbnail_paths(state: &AppState, paths: &[PathBuf]) {
    if paths.is_empty() {
        return;
    }
    let unique: HashSet<PathBuf> = paths.iter().cloned().collect();
    {
        let mut cache = state.thumb_cache.borrow_mut();
        for path in &unique {
            cache.remove_path(path);
        }
    }
    let paths: Vec<PathBuf> = unique.into_iter().collect();
    state.thumb_scheduler.invalidate_paths(&paths);
}

fn drain_thumbnail_invalidations(state: &AppState) -> bool {
    let paths: Vec<PathBuf> = state
        .thumb_invalidations
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .drain()
        .collect();
    let changed = !paths.is_empty();
    invalidate_thumbnail_paths(state, &paths);
    changed
}

fn active_thumbnail_paths(state: &AppState) -> Vec<PathBuf> {
    let active = *state.active_panel.borrow();
    let panels = state.panels.borrow();
    let Some(panel) = panels.get(active) else {
        return Vec::new();
    };
    (0..panel.rows_model.row_count())
        .filter_map(|index| panel.rows_model.row_data(index))
        // `.lnk` rows can preview an image/audio/video/PDF target even though the
        // shortcut itself is not classified as preview-capable.
        .filter(|row| {
            thumbnail_kind_for_row(row.kind, row.ext.as_str()).is_some()
                || row.ext.eq_ignore_ascii_case("lnk")
                || ambiguous::rule(row).is_some()
        })
        .map(|row| row_path(&row))
        .collect()
}

/// Selects the thumbnail source based on the platform and type. On
/// **Windows**, audio/video/PDF fallbacks go through native APIs
/// (`winthumb`): OS providers → standalone (no ffmpeg/poppler) and
/// **no console window**. Images remain decoded in Rust (`image`), while model
/// previews use embedded images, optional 7-Zip decompression, or CPU mesh rendering.
/// On **Linux**, everything goes through `thumbnail::generate` (images and
/// MP3/FLAC covers are in-process; video/PDF use their best-effort CLIs).
fn generate_thumb(
    path: &Path,
    kind: FileKind,
    max_px: u32,
    link_target: Option<&Path>,
) -> Option<Thumbnail> {
    #[cfg(not(windows))]
    let _ = link_target;
    #[cfg(windows)]
    {
        // A `.lnk` shortcut → the shell thumbnail API on the link itself: the
        // shell resolves the target and returns ITS thumbnail (an image shortcut
        // previews the image) or its icon, exactly like Explorer.
        if path
            .extension()
            .map(|e| e.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false)
        {
            let target = link_target?;
            if !crate::cloud_content_guard::may_read_automatically(target) {
                return None;
            }
            if let Some(format) = target
                .extension()
                .and_then(|extension| extension.to_str())
                .and_then(rfs::ambiguous::rule_for_extension)
                && ambiguous::probe(target, format).kind() != FileKind::Video
            {
                return None;
            }
            return crate::winthumb::shell_thumbnail(path, max_px);
        }
        match kind {
            // MP3/FLAC: embedded cover first; the shell can supply artwork for
            // tags/providers outside Favnyr's deliberately small parsers.
            FileKind::Audio => {
                return thumbnail::generate(path, kind, max_px)
                    .or_else(|| crate::winthumb::shell_thumbnail(path, max_px));
            }
            // Video: shell thumbnail API (frame via OS providers).
            FileKind::Video => return crate::winthumb::shell_thumbnail(path, max_px),
            // PDF: Windows's built-in PDF engine (WinRT) → no external binary.
            FileKind::Document => return crate::winthumb::pdf_thumbnail(path, max_px),
            // Image: Rust decoding first (common formats plus bounded embedded
            // PSD/Affinity previews); on failure, fall back to the shell API.
            FileKind::Image => {
                return thumbnail::generate(path, kind, max_px)
                    .or_else(|| crate::winthumb::shell_thumbnail(path, max_px));
            }
            FileKind::File => {
                return thumbnail::generate(path, kind, max_px)
                    .or_else(|| crate::winthumb::shell_thumbnail(path, max_px));
            }
            _ => {}
        }
    }
    thumbnail::generate(path, kind, max_px)
}

/// Size of the thumbnail worker pool. The dominant cost (image decoding, or
/// launching ffmpeg/shell) is CPU-bound and parallelizable per file. Capped at
/// **4**: beyond that, applying the textures (single UI thread), memory
/// bandwidth, and I/O cap the gain, a visible folder shows only
/// ~15 rows, and N simultaneous full-resolution decodes bound the peak
/// memory (~4x the peak of a single image). We also leave one core for the UI thread on
/// small machines (`- 1`). Safe fallback to 1 if introspection fails.
fn thumb_worker_count() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .saturating_sub(1)
        .clamp(1, 4)
}

/// Background worker: picks the best job at the moment it becomes available,
/// then waits for it to be applied by the event loop before picking the next one.
/// This way, a scroll that happens during decoding immediately influences that choice.
/// Several instances run in parallel (see `thumb_worker_count`): each
/// takes a DISTINCT job (the scheduler removes the path from `pending` under
/// the lock) and waits only for ITS OWN completion — the others keep decoding.
fn spawn_thumb_worker(scheduler: Arc<ThumbScheduler>, weak: slint::Weak<MainWindow>) {
    // 256 px: covers the tallest row height at max zoom (≈220 px) without blur.
    const MAX_PX: u32 = 256;
    std::thread::spawn(move || {
        loop {
            let work = scheduler.take_next();
            let serial = work.serial;
            let job = work.job;
            let wait_path = job.path.clone();
            let path_str = job.path.to_string_lossy().to_string();
            let weak_for_ui = weak.clone();
            let scheduler_for_ui = scheduler.clone();

            if let Some(format) = job.probe {
                let resolution = ambiguous::probe(&job.path, format);
                if !scheduler.set_probe_result(&wait_path, serial, resolution) {
                    continue;
                }
                let completion_path = wait_path.clone();
                let posted = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_for_ui.upgrade() {
                        w.invoke_thumb_ready(path_str.into(), serial, Image::default(), false);
                    } else {
                        scheduler_for_ui.complete(&completion_path, serial);
                    }
                });
                if posted.is_err() {
                    scheduler.complete(&wait_path, serial);
                } else {
                    scheduler.wait_until_complete(&wait_path, serial);
                }
                continue;
            }

            match crate::cloud_content_guard::automatic_content_status(&job.path) {
                #[cfg(windows)]
                crate::cloud_content_guard::ContentStatus::Remote => {
                    let completion_path = wait_path.clone();
                    let posted = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_for_ui.upgrade() {
                            w.invoke_thumb_ready(path_str.into(), serial, Image::default(), true);
                        } else {
                            scheduler_for_ui.complete(&completion_path, serial);
                        }
                    });
                    if posted.is_err() {
                        scheduler.complete(&wait_path, serial);
                    } else {
                        scheduler.wait_until_complete(&wait_path, serial);
                    }
                    continue;
                }
                #[cfg(windows)]
                crate::cloud_content_guard::ContentStatus::Unavailable => {
                    scheduler.complete(&wait_path, serial);
                    continue;
                }
                crate::cloud_content_guard::ContentStatus::Local => {}
            }

            if job.svg {
                let ui_path = job.path;
                let posted = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_for_ui.upgrade() {
                        match crate::cloud_content_guard::automatic_content_status(&ui_path) {
                            crate::cloud_content_guard::ContentStatus::Local => {
                                match Image::load_from_path(&ui_path) {
                                    Ok(img) => {
                                        w.invoke_thumb_ready(path_str.into(), serial, img, false)
                                    }
                                    Err(_) => w.invoke_thumb_ready(
                                        path_str.into(),
                                        serial,
                                        Image::default(),
                                        false,
                                    ),
                                }
                            }
                            #[cfg(windows)]
                            crate::cloud_content_guard::ContentStatus::Remote => {
                                w.invoke_thumb_ready(
                                    path_str.into(),
                                    serial,
                                    Image::default(),
                                    true,
                                );
                            }
                            #[cfg(windows)]
                            crate::cloud_content_guard::ContentStatus::Unavailable => {
                                scheduler_for_ui.complete(&ui_path, serial);
                            }
                        }
                    } else {
                        scheduler_for_ui.complete(&ui_path, serial);
                    }
                });
                if posted.is_err() {
                    scheduler.complete(&wait_path, serial);
                } else {
                    scheduler.wait_until_complete(&wait_path, serial);
                }
                continue;
            }

            #[cfg(windows)]
            let link_target = job.link_target.as_deref();
            #[cfg(not(windows))]
            let link_target = None;
            // A decoder fed a crafted or truncated file can panic. Without this
            // guard the panic unwinds out of the loop and the worker is gone for
            // the rest of the session, so a handful of such files in one folder
            // would leave the pool empty and stop every preview. Caught here, a
            // panic costs exactly what an unreadable file already costs: the
            // entry keeps its type icon, and the queue carries on.
            let thumb = std::panic::catch_unwind(|| {
                generate_thumb(&job.path, job.kind, MAX_PX, link_target)
            })
            .unwrap_or_else(|_| {
                warn!(path = %job.path.display(), "Preview generation panicked");
                None
            });
            let completion_path = wait_path.clone();
            let posted = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak_for_ui.upgrade() {
                    w.invoke_thumb_ready(
                        path_str.into(),
                        serial,
                        thumb.as_ref().map(image_from_thumb).unwrap_or_default(),
                        false,
                    );
                } else {
                    scheduler_for_ui.complete(&completion_path, serial);
                }
            });
            if posted.is_err() {
                scheduler.complete(&wait_path, serial);
            } else {
                scheduler.wait_until_complete(&wait_path, serial);
            }
        }
    });
}

/// Optional providers only enlarge rows after producing actual pixels. Batch
/// these rare changes and reuse the same bands for rendering and hit-testing.
fn promote_panel_previews(panel: &Panel, cache: &RefCell<ThumbLru>, config: &Config) {
    let promoted: Vec<usize> = {
        let cache = cache.borrow();
        panel
            .rows_model
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                !row.content_remote
                    && !row.preview_capable
                    && ambiguous::can_promote(row)
                    && cache.contains(row_path(row).to_string_lossy().as_ref())
            })
            .map(|(index, _)| index)
            .collect()
    };
    if promoted.is_empty() {
        return;
    }
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let relayout = tab.item_arrangement == ItemArrangement::List
        && tab.preview
        && config.compact_icon_rows_in_preview
        && tab.zoom >= THUMB_ZOOM;
    if !relayout {
        for index in promoted {
            if let Some(mut row) = panel.rows_model.row_data(index) {
                row.preview_capable = true;
                panel.rows_model.set_row_data(index, row);
            }
        }
        return;
    }
    let mut rows: Vec<_> = panel.rows_model.iter().collect();
    for index in promoted {
        rows[index].preview_capable = true;
    }
    relayout_preview_rows(panel, rows, config);
}

/// Preview promotions and conservative type demotions share the same anchor.
fn relayout_changed_previews(panel: &Panel, config: &Config) {
    let tab = &panel.tabs.tabs[panel.tabs.active];
    if tab.preview
        && tab.item_arrangement == ItemArrangement::List
        && config.compact_icon_rows_in_preview
        && tab.zoom >= THUMB_ZOOM
    {
        relayout_preview_rows(panel, panel.rows_model.iter().collect(), config);
    }
}

fn relayout_preview_rows(panel: &Panel, rows: Vec<FileRow>, config: &Config) {
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let old_top = panel
        .thumbnail_restore_top
        .get()
        .unwrap_or(panel.viewport_top.get());
    let height = panel.viewport_height.get();
    let anchor = slice_geometry(&rows).capture_anchor(old_top, height, 0.0, None);
    let listing = panel.listing_with(rows, false);
    let mut arranged = arrange(
        listing,
        tab,
        tab.zoom,
        true,
        config.view_item_spacing,
        (-1, -1),
        panel.arranged_grid(),
    );
    let top = restore_zoom_viewport_top(&arranged.shown, anchor, old_top, height);
    mark_render_window(&mut arranged.shown, top, height, None);
    for row in &mut arranged.shown {
        if !row.rendered {
            row.thumbnail = Image::default();
        }
    }
    panel.thumbnail_restore_top.set(Some(top));
    panel.viewport_top.set(top);
    panel.install_arranged(arranged);
}

fn promote_cached_previews(state: &AppState) {
    let panels = state.panels.borrow();
    for panel in panels.iter() {
        if panel.tabs.tabs[panel.tabs.active].preview {
            promote_panel_previews(panel, &state.thumb_cache, &state.config.borrow());
        }
    }
}

/// Merges a local request before touching the shared scheduler. The same
/// image can appear in several panels; all its locations are
/// kept, but the decoding stays unique.
fn push_thumbnail_request(
    requests: &mut HashMap<PathBuf, ThumbRequest>,
    path: PathBuf,
    kind: FileKind,
    svg: bool,
    link_target: Option<PathBuf>,
    location: ThumbLocation,
) {
    #[cfg(not(windows))]
    let _ = &link_target;
    if let Some(existing) = requests.get_mut(&path) {
        if !existing.locations.contains(&location) {
            existing.locations.push(location);
        }
    } else {
        requests.insert(
            path.clone(),
            ThumbRequest {
                job: ThumbJob {
                    path,
                    kind,
                    svg,
                    probe: None,
                    #[cfg(windows)]
                    link_target,
                },
                locations: vec![location],
            },
        );
    }
}

/// Reuses cached previews and replaces missing requests after rebuilding rows.
fn request_thumbnails(state: &AppState) {
    let mut requests: HashMap<PathBuf, ThumbRequest> = HashMap::new();
    let panels = state.panels.borrow();
    for (panel_idx, panel) in panels.iter().enumerate() {
        let tab = &panel.tabs.tabs[panel.tabs.active];
        if !tab.preview && !panel.has_ambiguous_files.get() {
            continue;
        }
        let model = &panel.rows_model;
        let range = if tab.preview {
            0..model.row_count()
        } else {
            panel.rendered_first.get()..panel.rendered_end.get().min(model.row_count())
        };
        let visible = arranged_model_geometry(&**model, panel.sectioned_grid()).visible_range(
            panel.viewport_top.get(),
            panel.viewport_top.get() + panel.viewport_height.get(),
        );
        let mut needs_layout = false;
        let mut changed_preview_height = false;
        for i in range {
            let Some(mut row) = model.row_data(i) else {
                continue;
            };
            if row.content_remote {
                let full = row_path(&row);
                state.thumb_cache.borrow_mut().remove_path(&full);
                if row.thumbnail.size().width > 0 {
                    row.thumbnail = Image::default();
                    model.set_row_data(i, row);
                }
                continue;
            }
            if panel.has_ambiguous_files.get() && ambiguous::rule(&row).is_some() {
                let previous_kind = row.kind;
                let previous_preview = row.preview_capable;
                let previous_thumbnail = row.thumbnail.size().width;
                let probing = ambiguous::prepare(
                    &state.thumb_cache,
                    &mut row,
                    visible.contains(&i),
                    ThumbLocation {
                        panel: panel_idx,
                        row: i,
                        row_count: model.row_count(),
                    },
                    &mut requests,
                );
                changed_preview_height |= row.preview_capable != previous_preview;
                if row.kind != previous_kind
                    || row.preview_capable != previous_preview
                    || row.thumbnail.size().width != previous_thumbnail
                {
                    model.set_row_data(i, row.clone());
                }
                if probing {
                    continue;
                }
            }
            if !tab.preview {
                continue;
            }
            // Search can return thousands of entries from a large tree. Decode
            // only its render window; viewport changes request newly seen rows.
            if panel.search.is_some() && !row.rendered {
                continue;
            }
            if row.thumbnail.size().width > 0 {
                if row.rendered {
                    continue; // texture already attached to a visible row
                }
                // A rebuilt geometry may have briefly kept a
                // an off-screen texture. We detach it, then actually check
                // the LRU instead of assuming it still lives there.
                row.thumbnail = Image::default();
                model.set_row_data(i, row.clone());
            }
            let full = row_path(&row);
            let key = full.to_string_lossy().to_string();
            if thumbnail_kind_for_row(row.kind, row.ext.as_str()).is_none()
                && !row.ext.eq_ignore_ascii_case("lnk")
            {
                continue;
            }
            if state.thumb_cache.borrow().failed.contains(&key) {
                continue;
            }
            if row.rendered {
                if let Some(img) = state.thumb_cache.borrow_mut().get(&key) {
                    needs_layout |= ambiguous::can_promote(&row) && !row.preview_capable;
                    row.thumbnail = img;
                    model.set_row_data(i, row);
                    continue;
                }
            } else if state.thumb_cache.borrow().contains(&key) {
                needs_layout |= ambiguous::can_promote(&row) && !row.preview_capable;
                // Don't clone/promote every off-screen image: they
                // remain available, but LRU recency reflects only the actually
                // visible usages. Above all, no unnecessary re-decoding.
                continue;
            }
            // Resolve a shortcut only when a new thumbnail is needed. A cached
            // texture does not need to touch the link or its target again.
            let (kind, svg, link_target) = match thumbnail_kind_for_row(row.kind, row.ext.as_str())
            {
                Some((kind, svg)) => (kind, svg, None),
                None if row.ext.eq_ignore_ascii_case("lnk") => match lnk_thumbnail_kind(&full) {
                    Some((kind, target)) => (kind, false, Some(target)),
                    None => continue,
                },
                None => continue,
            };
            push_thumbnail_request(
                &mut requests,
                full,
                kind,
                svg,
                link_target,
                ThumbLocation {
                    panel: panel_idx,
                    row: i,
                    row_count: model.row_count(),
                },
            );
        }
        if needs_layout {
            promote_panel_previews(panel, &state.thumb_cache, &state.config.borrow());
        }
        if changed_preview_height {
            relayout_changed_previews(panel, &state.config.borrow());
        }
    }
    drop(panels);
    state
        .thumb_scheduler
        .replace_pending(requests.into_values().collect());
}

/// Adjusts a panel's delegate window. The filtered model then automatically
/// relays selection, cut, metadata, and thumbnails of the admitted rows.
/// Returns the STRICTLY visible range for the worker's priority.
fn update_panel_render_window(
    state: &AppState,
    panel_idx: usize,
    top: f32,
    height: f32,
) -> (i32, i32) {
    let top = top.max(0.0);
    let height = height.max(0.0);
    let Some((model, preview, has_ambiguous, old_first, old_end, new_first, new_end, visible)) =
        state.panels.try_borrow().ok().and_then(|panels| {
            let panel = panels.get(panel_idx)?;
            panel.viewport_top.set(top);
            if height > 0.0 {
                panel.viewport_height.set(height);
            }
            let effective_height = panel.viewport_height.get().max(1.0);
            let render_range = arranged_model_geometry(&*panel.rows_model, panel.sectioned_grid())
                .render_range(top, effective_height);
            let (new_first, new_end) = (render_range.start, render_range.end);
            let visible = if height > 0.0 {
                let range = arranged_model_geometry(&*panel.rows_model, panel.sectioned_grid())
                    .visible_range(top, top + height);
                (range.start, range.end)
            } else {
                (0, 0)
            };
            let old_first = panel.rendered_first.replace(new_first);
            let old_end = panel.rendered_end.replace(new_end);
            Some((
                panel.rows_model.clone(),
                panel.tabs.tabs[panel.tabs.active].preview,
                panel.has_ambiguous_files.get(),
                old_first,
                old_end,
                new_first,
                new_end,
                visible,
            ))
        })
    else {
        return (-1, -1);
    };

    // The symmetric difference is enough to materialize/dematerialize the
    // delegates. We ALWAYS add to it the strictly visible range: after a
    // zoom relayout, `replace_rows` has already pre-marked the new window and
    // old == new on the next callback. Without this bounded reconciliation, a
    // missing texture (LRU evicted, request cancelled while switching to list mode)
    // could stay visible without being either pending or in-flight.
    let mut inspected = if (old_first, old_end) != (new_first, new_end) {
        render_window_changed_indices(old_first, old_end, new_first, new_end)
    } else {
        Vec::new()
    };
    inspected.extend(visible.0..visible.1);
    inspected.sort_unstable();
    inspected.dedup();

    let row_count = model.row_count();
    let mut requests: HashMap<PathBuf, ThumbRequest> = HashMap::new();
    let mut needs_layout = false;
    let mut changed_preview_height = false;
    for index in inspected {
        if index >= row_count {
            continue;
        }
        let should_render = index >= new_first && index < new_end;
        let Some(mut row) = model.row_data(index) else {
            continue;
        };
        let mut row_changed = false;
        if row.rendered != should_render {
            row.rendered = should_render;
            row_changed = true;
        }
        let mut probing = false;
        if should_render && has_ambiguous && ambiguous::rule(&row).is_some() {
            let previous_kind = row.kind;
            let previous_preview = row.preview_capable;
            let previous_thumbnail = row.thumbnail.size().width;
            probing = ambiguous::prepare(
                &state.thumb_cache,
                &mut row,
                index >= visible.0 && index < visible.1,
                ThumbLocation {
                    panel: panel_idx,
                    row: index,
                    row_count,
                },
                &mut requests,
            );
            changed_preview_height |= row.preview_capable != previous_preview;
            row_changed |= row.kind != previous_kind
                || row.preview_capable != previous_preview
                || row.thumbnail.size().width != previous_thumbnail;
        }

        if !should_render {
            // The texture stays in the LRU, not in the thousands of off-screen
            // rows. This makes the cache's memory bound actually effective.
            if row.thumbnail.size().width > 0 {
                row.thumbnail = Image::default();
                row_changed = true;
            }
        } else if preview
            && !probing
            && thumbnail_kind_for_row(row.kind, row.ext.as_str()).is_some()
            && !row.content_remote
            && row.thumbnail.size().width == 0
        {
            let full = row_path(&row);
            let key = full.to_string_lossy().to_string();
            if let Some(img) = state.thumb_cache.borrow_mut().get(&key) {
                needs_layout |= ambiguous::can_promote(&row) && !row.preview_capable;
                row.thumbnail = img;
                row_changed = true;
            } else if !state.thumb_cache.borrow().failed.contains(&key)
                && let Some((kind, svg)) = thumbnail_kind_for_row(row.kind, row.ext.as_str())
            {
                push_thumbnail_request(
                    &mut requests,
                    full,
                    kind,
                    svg,
                    None,
                    ThumbLocation {
                        panel: panel_idx,
                        row: index,
                        row_count,
                    },
                );
            }
        }
        if row_changed {
            model.set_row_data(index, row);
        }
    }
    if (needs_layout || changed_preview_height)
        && let Ok(panels) = state.panels.try_borrow()
        && let Some(panel) = panels.get(panel_idx)
    {
        promote_panel_previews(panel, &state.thumb_cache, &state.config.borrow());
        if changed_preview_height {
            relayout_changed_previews(panel, &state.config.borrow());
        }
    }
    if !requests.is_empty() {
        state
            .thumb_scheduler
            .merge_pending(requests.into_values().collect());
    }

    if visible.0 < visible.1 {
        (visible.0 as i32, visible.1 as i32 - 1)
    } else {
        (-1, -1)
    }
}

// Image metadata: resolution / depth ----------

struct ImgMetaJob {
    path: PathBuf,
    r#gen: u64,
    panel: usize,
    row: usize,
    /// Language of the REQUEST. The worker outlives any language change, so it
    /// cannot read the current one; carrying it per job keeps each result in
    /// the language that was active when the row asked for it.
    lang: Lang,
}

/// Formats metadata into a displayable (resolution, depth). Resolution
/// "LxH"; color depth "N-bit" (+ "+ alpha" if present). The
/// alpha channel's bits are not included in `bits`: RGBA8 is therefore displayed as
/// "24-bit + alpha", not the misleading "32-bit +A".
fn format_img_meta(w: u32, h: u32, bits: u16, alpha: bool, lang: Lang) -> (String, String) {
    let resolution = format!("{w}x{h}");
    let key = if alpha {
        "img_depth_bits_alpha"
    } else {
        "img_depth_bits"
    };
    let depth = i18n::tr(lang, key).replace("{bits}", &bits.to_string());
    (resolution, depth)
}

/// Unix mtime (seconds) of a file, or `None` if unreadable. Used to remember
/// an image's VERSION alongside its metadata (resolution/depth) and to detect
/// a later modification (new mtime → stale cache → recompute).
fn file_mtime_unix(path: &Path) -> Option<i64> {
    let mt = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(match mt.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        // File dated before 1970 (rare): negative mtime.
        Err(e) => -(e.duration().as_secs() as i64),
    })
}

/// Background worker: reads the image header (dimensions + color type) off the
/// UI thread and pushes `(path, resolution, depth, mtime)` via `imgmeta-ready`. The
/// mtime is read as close as possible to the header → it matches the measured version.
/// Ignores stale jobs (folder left).
fn spawn_imgmeta_worker(
    rx: mpsc::Receiver<ImgMetaJob>,
    r#gen: Arc<AtomicU64>,
    weak: slint::Weak<MainWindow>,
) {
    std::thread::spawn(move || {
        while let Ok(job) = rx.recv() {
            if job.r#gen != r#gen.load(Ordering::Relaxed) {
                continue;
            }
            if !crate::cloud_content_guard::may_read_automatically(&job.path) {
                continue;
            }
            let Some((w, h, bits, alpha)) = thumbnail::image_meta(&job.path) else {
                continue;
            };
            let (resolution, depth) = format_img_meta(w, h, bits, alpha, job.lang);
            let mtime = file_mtime_unix(&job.path).unwrap_or(0).to_string();
            let path_str = job.path.to_string_lossy().to_string();
            let panel = job.panel as i32;
            let row = job.row as i32;
            let weak = weak.clone();
            let generation = r#gen.clone();
            let expected_generation = job.r#gen;
            let _ = slint::invoke_from_event_loop(move || {
                if generation.load(Ordering::Relaxed) != expected_generation {
                    return;
                }
                if let Some(win) = weak.upgrade() {
                    win.invoke_imgmeta_ready(
                        panel,
                        row,
                        path_str.into(),
                        resolution.into(),
                        depth.into(),
                        mtime.into(),
                    );
                }
            });
        }
    });
}

fn panel_shows_imgmeta(panel: &Panel) -> bool {
    panel.tabs.tabs[panel.tabs.active].item_arrangement == ItemArrangement::List
        && panel
            .columns
            .iter()
            .any(|column| column.visible && (column.id == "resolution" || column.id == "depth"))
}

/// `true` if a list panel displays the `resolution` or `depth` column.
fn imgmeta_columns_active(state: &AppState) -> bool {
    state.panels.borrow().iter().any(panel_shows_imgmeta)
}

/// If a resolution/depth column is visible: applies the cached metadata
/// to IMAGE rows and queues the missing ones. To be called after any
/// (re)population of rows or column change. Increments the generation.
fn request_imgmeta(state: &AppState) {
    let r#gen = state.imgmeta_gen.fetch_add(1, Ordering::Relaxed) + 1;
    if !imgmeta_columns_active(state) {
        return; // no relevant column → no cost
    }
    let lang = state.snapshot_config().language;
    let panels = state.panels.borrow();
    for (panel_idx, panel) in panels.iter().enumerate() {
        if !panel_shows_imgmeta(panel) {
            continue;
        }
        let model = &panel.rows_model;
        for i in 0..model.row_count() {
            let Some(mut row) = model.row_data(i) else {
                continue;
            };
            if row.kind != 6 || !row.resolution.is_empty() {
                continue; // images only, and not already filled in
            }
            let full = row_path(&row);
            let key = full.to_string_lossy().to_string();
            let cached = state.imgmeta_cache.borrow().get(&key).cloned();
            // The cache is only valid if the mtime STILL matches the file
            // (the stat only happens on a hit). A retouched image has a
            // different mtime → stale → recompute → columns up to date without F5.
            let fresh =
                matches!(&cached, Some((mtime, _, _)) if file_mtime_unix(&full) == Some(*mtime));
            if let Some((_, res, depth)) = cached.filter(|_| fresh) {
                row.resolution = res.into();
                row.depth = depth.into();
                model.set_row_data(i, row);
            } else {
                let _ = state.imgmeta_tx.send(ImgMetaJob {
                    path: full,
                    r#gen,
                    panel: panel_idx,
                    row: i,
                    lang,
                });
            }
        }
    }
}

// ===== Entry zoom =====
// Zoom level (Ctrl+wheel) → row height. LIST mode is a floor
// at a single level (zoom 0): Ctrl+wheel down no longer zooms out from there. The FIRST notch
// upward (zoom == THUMB_ZOOM) switches DIRECTLY to thumbnails — we
// removed the old "smaller" (−1) and "larger without
// thumbnail" (+1) list levels, which added nothing and were confusing.
const THUMB_ZOOM: i32 = 1; // 1st notch above the list = thumbnails
const MIN_ZOOM: i32 = 0; // floor = list mode (no zooming out below)
const MAX_ZOOM: i32 = MAX_THUMBNAIL_ZOOM; // 220px ≤ MAX_PX (256) → sharp thumbnails
const LIST_DEFAULT_ZOOM: i32 = 0; // → 28px (list; coincides with the floor)
const THUMB_DEFAULT_ZOOM: i32 = DEFAULT_THUMBNAIL_ZOOM;
const MIN_GRID_ZOOM: i32 = 0;
const MAX_GRID_ZOOM: i32 = 8;
const GRID_DEFAULT_ZOOM: i32 = 2;

fn zoom_grid(
    panel: &mut Panel,
    config: &Config,
    delta: i32,
    top: f32,
    width: f32,
    height: f32,
    pointer: (f32, f32),
) -> f32 {
    let active = panel.tabs.active;
    let old_zoom = panel.tabs.tabs[active]
        .grid_zoom
        .unwrap_or(GRID_DEFAULT_ZOOM);
    let zoom = (old_zoom + delta).clamp(MIN_GRID_ZOOM, MAX_GRID_ZOOM);
    if zoom == old_zoom {
        return top;
    }
    panel.thumbnail_restore_top.set(None);
    let Some(old) = panel.sectioned_grid() else {
        return top;
    };
    panel.tabs.tabs[active].grid_zoom = Some(zoom);
    let count = panel.rows_model.row_count();
    let mut selected = (0..count).filter(|&index| {
        panel
            .rows_model
            .row_data(index)
            .is_some_and(|row| row.selected)
    });
    let first = selected.next();
    let single = first.filter(|_| selected.next().is_none());
    let anchor = old.capture_anchor(count, top, height, pointer, single);
    let font = if config.view_text_font_size_override {
        config.view_text_font_size
    } else {
        DEFAULT_VIEW_TEXT_FONT_SIZE
    };
    // Read the live width from the gesture: a resize that preserves the grid
    // is not published and must not leave zoom using a stale width.
    let layout = GridLayout::fit(
        width,
        grid_image_size(zoom),
        font as f32,
        config.view_item_spacing as f32,
        old.layout.left,
    );
    panel.item_grid.set(Some(layout));
    panel.relayout_sections();
    let top = panel.sectioned_grid().map_or(top, |grid| {
        grid.bands(count).restore_top(anchor, top, height)
    });
    panel.viewport_top.set(top);
    top
}
// Scale invariants verified at COMPILE TIME: the list is the
// single floor and the first notch above enters thumbnail mode.
const _: () = {
    assert!(MIN_ZOOM == LIST_DEFAULT_ZOOM); // no list level below the default
    assert!(LIST_DEFAULT_ZOOM + 1 == THUMB_ZOOM); // one notch = thumbnails (no enlarged list)
    assert!(THUMB_DEFAULT_ZOOM >= THUMB_ZOOM); // the "Previews" button is indeed in thumbnail mode
    assert!(MAX_ZOOM >= THUMB_DEFAULT_ZOOM);
};
/// Starting height used before Slint publishes the body's actual size.
/// A one-viewport margin is rendered on each side, so there's no cold screen.
const DEFAULT_RENDER_VIEWPORT_HEIGHT: f32 = 900.0;

/// Computes the full vertical geometry once. The same values are
/// then consumed by Slint and by all the Rust hit-tests: no parallel
/// formula can drift when the heights become heterogeneous.
fn layout_rows(rows: &mut [FileRow], zoom: i32, compact_icon_rows: bool, item_spacing: i32) {
    let item_spacing = item_spacing.clamp(MIN_VIEW_ITEM_SPACING, MAX_VIEW_ITEM_SPACING) as f32;
    let mut y = 0.0_f32;
    for (index, row) in rows.iter_mut().enumerate() {
        y = place_row(row, index, y, zoom, compact_icon_rows, item_spacing);
    }
}

/// Geometry of one row at `y`; returns the top of the next one.
fn place_row(
    row: &mut FileRow,
    index: usize,
    y: f32,
    zoom: i32,
    compact_icon_rows: bool,
    item_spacing: f32,
) -> f32 {
    row.model_index = index as i32;
    row.visual_y = y;
    row.visual_h =
        effective_row_height(row.preview_capable, zoom, compact_icon_rows) + item_spacing;
    row.rendered = false;
    y + row.visual_h
}

/// Vertical geometry of the rows shown, with a header band before the first
/// row of each section. Rows arrive ordered by section; a collapsed section
/// contributes its band alone. Without sections this is `layout_rows`.
fn layout_sections(
    rows: &mut [FileRow],
    sections: &mut [Section],
    zoom: i32,
    compact_icon_rows: bool,
    item_spacing: i32,
    grid: Option<GridLayout>,
) {
    let mut next = 0;
    for (index, section) in sections.iter_mut().enumerate() {
        section.first = next;
        while next < rows.len() && rows[next].section == index as i32 {
            next += 1;
        }
        section.shown = next - section.first;
    }
    if sections.is_empty() {
        layout_rows(rows, zoom, compact_icon_rows, item_spacing);
        return;
    }
    if let Some(layout) = grid {
        // Cells follow the lattice restarted under each header; only the
        // sections are placed here, and the rows keep their indices.
        let shown: Vec<usize> = sections.iter().map(|section| section.shown).collect();
        let placed = SectionedGrid::lay_out(layout, &shown, SECTION_HEADER_HEIGHT);
        for (section, span) in sections.iter_mut().zip(&placed.spans) {
            section.top = span.header_top;
            section.grid_top = span.top;
        }
        layout_rows(rows, zoom, compact_icon_rows, item_spacing);
        return;
    }
    let item_spacing = item_spacing.clamp(MIN_VIEW_ITEM_SPACING, MAX_VIEW_ITEM_SPACING) as f32;
    let mut y = 0.0_f32;
    let mut next = 0;
    for (index, section) in sections.iter_mut().enumerate() {
        section.top = y;
        y += SECTION_HEADER_HEIGHT;
        section.grid_top = y;
        while next < rows.len() && rows[next].section == index as i32 {
            y = place_row(
                &mut rows[next],
                next,
                y,
                zoom,
                compact_icon_rows,
                item_spacing,
            );
            next += 1;
        }
    }
    while next < rows.len() {
        y = place_row(
            &mut rows[next],
            next,
            y,
            zoom,
            compact_icon_rows,
            item_spacing,
        );
        next += 1;
    }
}

fn item_band(row: &FileRow) -> ItemBand {
    ItemBand {
        top: row.visual_y,
        height: row.visual_h,
    }
}

/// Read geometry directly from the live model without cloning the collection.
/// The model must remain dense and unchanged for the duration of a query.
fn model_geometry<M: Model<Data = FileRow>>(
    model: &M,
) -> ItemBands<impl Fn(usize) -> ItemBand + '_> {
    arranged_model_geometry(model, None)
}

fn arranged_model_geometry<M: Model<Data = FileRow>>(
    model: &M,
    grid: Option<SectionedGrid>,
) -> ItemBands<impl Fn(usize) -> ItemBand + '_> {
    ItemBands::new(model.row_count(), move |index| {
        grid.as_ref().map_or_else(
            || item_band(&model.row_data(index).expect("item geometry model is dense")),
            |grid| grid.rect(index).band(),
        )
    })
}

fn slice_geometry(rows: &[FileRow]) -> ItemBands<impl Fn(usize) -> ItemBand + '_> {
    ItemBands::new(rows.len(), |index| item_band(&rows[index]))
}

/// Half-open interval of items intersecting the viewport in content coordinates.
fn row_range_for_content_span<M: Model<Data = FileRow>>(
    model: &M,
    low_y: f32,
    high_y: f32,
) -> (usize, usize) {
    let range = model_geometry(model).visible_range(low_y, high_y);
    (range.start, range.end)
}

/// Marks a viewport + one overscan screen before/after. The number of delegates
/// stays proportional to what can actually be displayed, never to the folder.
fn mark_render_window(
    rows: &mut [FileRow],
    top: f32,
    height: f32,
    grid: Option<SectionedGrid>,
) -> (usize, usize) {
    let range = grid.map_or_else(
        || slice_geometry(rows).render_range(top, height),
        |grid| grid.bands(rows.len()).render_range(top, height),
    );
    for row in &mut rows[range.clone()] {
        row.rendered = true;
    }
    (range.start, range.end)
}

fn render_window_changed_indices(
    old_first: usize,
    old_end: usize,
    new_first: usize,
    new_end: usize,
) -> Vec<usize> {
    item_geometry::changed_indices(old_first..old_end, new_first..new_end)
}

#[derive(Debug, Clone, Copy)]
struct ZoomViewport {
    top: f32,
    height: f32,
    pointer_y: f32,
}

/// Chooses the zoom anchor without depending on virtualized rendering:
/// 1. the single selection if it is currently visible;
/// 2. the point under the pointer;
/// 3. the viewport's center.
///
/// A single off-screen selection deliberately causes no jump: the
/// zoom stays anchored to the context the user is actually
/// looking at.
fn capture_zoom_anchor(
    rows: &[FileRow],
    viewport_top: f32,
    viewport_height: f32,
    pointer_y: f32,
) -> Option<ItemAnchor> {
    let mut selected = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.selected)
        .map(|(index, _)| index);
    let first_selected = selected.next();
    let unique_selected = first_selected.filter(|_| selected.next().is_none());
    slice_geometry(rows).capture_anchor(viewport_top, viewport_height, pointer_y, unique_selected)
}

fn restore_zoom_viewport_top(
    rows: &[FileRow],
    anchor: Option<ItemAnchor>,
    fallback_top: f32,
    viewport_height: f32,
) -> f32 {
    slice_geometry(rows).restore_top(anchor, fallback_top, viewport_height)
}

/// Specialized relayout for Ctrl+wheel. The anchor capture, any
/// mode-change icons, and the new geometry share the same
/// vector: no second model clone, no listing, and no I/O added
/// to the hot path of notches staying within the same mode.
fn zoom_panel_visuals(
    panel: &Panel,
    preview: bool,
    zoom: i32,
    compact_icon_rows: bool,
    item_spacing: i32,
    crossed_mode: bool,
    viewport: ZoomViewport,
) -> f32 {
    panel.thumbnail_restore_top.set(None);
    let rows: Vec<FileRow> = (0..panel.rows_model.row_count())
        .filter_map(|index| panel.rows_model.row_data(index))
        .collect();
    let anchor = capture_zoom_anchor(&rows, viewport.top, viewport.height, viewport.pointer_y);
    let previous: Vec<(f32, f32)> = rows
        .iter()
        .map(|row| (row.visual_y, row.visual_h))
        .collect();

    // Stashed rows change visuals with the others, so they come back right
    // when their section expands.
    let mut listing = panel.listing_with(rows, false);
    if crossed_mode {
        refresh_rows_visuals(&mut listing.rows, preview, compact_icon_rows, false);
    }
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let arranged = arrange(
        listing,
        tab,
        zoom,
        compact_icon_rows,
        item_spacing,
        (-1, -1),
        panel.arranged_grid(),
    );
    let geometry_changed = arranged.shown.iter().zip(previous).any(|(row, (y, h))| {
        (row.visual_y - y).abs() > f32::EPSILON || (row.visual_h - h).abs() > f32::EPSILON
    });
    let anchored_top =
        restore_zoom_viewport_top(&arranged.shown, anchor, viewport.top, viewport.height);

    // The installation directly pre-marks the virtualized window around the
    // destination, not around the old, now-stale scroll.
    panel.viewport_top.set(anchored_top);
    panel.viewport_height.set(viewport.height.max(1.0));
    if crossed_mode || geometry_changed {
        panel.install_arranged(arranged);
    }
    anchored_top
}

fn refresh_rows_visuals(rows: &mut [FileRow], preview: bool, compact_icon_rows: bool, grid: bool) {
    for row in rows {
        let use_large_icon = grid || preview && (!compact_icon_rows || row.preview_capable);
        let (app_icon, link_folder) = row_app_icon(
            row.path.as_str(),
            row.name.as_str(),
            row.ext.as_str(),
            row.is_dir,
            row.content_remote,
            use_large_icon,
        );
        row.app_icon = app_icon;
        row.link_folder = link_folder;
        if !preview {
            row.thumbnail = Image::default();
        }
    }
}

fn refresh_panel_visuals(
    panel: &Panel,
    preview: bool,
    zoom: i32,
    compact_icon_rows: bool,
    item_spacing: i32,
) {
    panel.thumbnail_restore_top.set(None);
    let rows: Vec<FileRow> = (0..panel.rows_model.row_count())
        .filter_map(|index| panel.rows_model.row_data(index))
        .collect();
    let grid = panel.tabs.tabs[panel.tabs.active].item_arrangement == ItemArrangement::Grid;
    let mut listing = panel.listing_with(rows, false);
    refresh_rows_visuals(&mut listing.rows, preview, compact_icon_rows, grid);
    relayout_arranged(panel, listing, zoom, compact_icon_rows, item_spacing);
}

fn refresh_preview_panel_visuals(state: &AppState) {
    let (compact, item_spacing) = {
        let config = state.config.borrow();
        (
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    let panels = state.panels.borrow();
    for panel in panels.iter() {
        let tab = &panel.tabs.tabs[panel.tabs.active];
        if tab.preview && tab.item_arrangement == ItemArrangement::List {
            refresh_panel_visuals(panel, true, tab.zoom, compact, item_spacing);
        }
    }
}

/// Recomputes only row bands after the global spacing preference changes.
/// Existing metadata, selection, thumbnails and directory contents are kept.
fn refresh_view_item_spacing(window: &MainWindow, state: &AppState) {
    let (compact_icon_rows, item_spacing) = {
        let config = state.config.borrow();
        (
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    {
        let panels = state.panels.borrow();
        for panel in panels.iter() {
            if panel.tabs.tabs[panel.tabs.active].item_arrangement == ItemArrangement::Grid {
                continue;
            }
            let zoom = panel.tabs.tabs[panel.tabs.active].zoom;
            relayout_arranged(
                panel,
                panel.listing(false),
                zoom,
                compact_icon_rows,
                item_spacing,
            );
        }
    }
    update_panels_ui(window, state);
    request_thumbnails(state);
}

/// Exact index of the row containing `y` in the vertical content.
/// O(log n) binary search, used on every drag/hover move.
fn row_index_at_content_y<M: Model<Data = FileRow>>(model: &M, y: f32) -> i32 {
    model_geometry(model)
        .index_at(y)
        .map_or(-1, |index| index as i32)
}

/// Indices covered by a vertical content band. The ends outside the
/// content are naturally clamped, unlike the single-point hit-test.
fn row_band_for_content_range(model: &VecModel<FileRow>, y1: f32, y2: f32) -> (i32, i32) {
    let range = model_geometry(model).selection_range(y1, y2);
    (range.start as i32, range.end as i32 - 1)
}

/// Local<->UTC offset (seconds) applied to the "Modified" column. Set
/// by the GUI at startup and on every timezone setting change; read by
/// the row builders and the recursive folder-statistics worker.
/// `0` = UTC. Atomic global: the initial listing can build rows
/// from a background thread.
static MTIME_OFFSET_SECS: AtomicI64 = AtomicI64::new(0);

fn mtime_offset() -> i64 {
    MTIME_OFFSET_SECS.load(Ordering::Relaxed)
}

/// Recomputes the offset from `clock_utc`: `0` (UTC) or the current local offset.
fn refresh_mtime_offset(state: &AppState) {
    let off = if state.config.borrow().clock_utc {
        0
    } else {
        actions::local_utc_offset_secs()
    };
    MTIME_OFFSET_SECS.store(off, Ordering::Relaxed);
}

/// Unix seconds for "now" (0 if the clock precedes the epoch). Computed ONCE
/// per listing, then passed to `entry_to_row` for the "age" column.
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

thread_local! {
    /// Cache of OS app icons by `(lowercase extension, jumbo?)` → a single shell
    /// extraction per extension/size and per session, regardless of the
    /// folder's size. `None` is also memoized (no retry). Two sizes:
    /// 32 px (list) and 256 px (previews). UI thread only.
    static EXT_ICON_CACHE: RefCell<HashMap<(String, bool), Option<Image>>> =
        RefCell::new(HashMap::new());
}

/// Icon of the OS's default application for extension `ext` (without the dot),
/// cached by extension + size. `big` = preview mode → 256 px icon (sharp
/// even enlarged); otherwise 32 px (list mode). `None` (→ empty `Image`) if
/// unavailable: the view falls back to the SVG type icon. Windows (Linux stub).
fn ext_app_icon(ext: &str, big: bool) -> Image {
    if ext.is_empty() {
        return Image::default();
    }
    let key = (ext.to_ascii_lowercase(), big);
    EXT_ICON_CACHE.with(|c| {
        if let Some(v) = c.borrow().get(&key) {
            return v.clone().unwrap_or_default();
        }
        let img = openwith::icon_rgba_for_ext(&key.0, big).map(|(rgba, w, h)| {
            Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
                &rgba, w, h,
            ))
        });
        c.borrow_mut().insert(key, img.clone());
        img.unwrap_or_default()
    })
}

thread_local! {
    /// Cache of icons SPECIFIC to a path by `(path, jumbo?)` — a single
    /// shell extraction per file/size and per session. Essential:
    /// unlike the per-extension cache, this path does disk I/O (reading
    /// the binary's resources or Shell-resolving a `.lnk`) and `entry_to_row`
    /// is replayed on every sort/filter.
    static SELF_ICON_CACHE: RefCell<HashMap<(String, bool), Option<Image>>> =
        RefCell::new(HashMap::new());
}

/// Does this file type carry its OWN icon (≠ generic icon for its
/// extension)? Executables and related types generally embed their own
/// resource, which must be resolved by path rather than by extension.
fn has_own_icon(ext: &str) -> bool {
    matches!(ext, "exe" | "scr" | "cpl" | "ico")
}

/// Exact icon of path `path`, cached by path + size. Unlike
/// [`self_icon`], it doesn't replace a failure with the extension's generic icon:
/// a `.lnk` shortcut needs this to keep its own `IconLocation`.
fn cached_path_icon(path: &Path, big: bool) -> Option<Image> {
    let key = (path.display().to_string(), big);
    let cached = SELF_ICON_CACHE.with(|c| c.borrow().get(&key).cloned());
    if let Some(v) = cached {
        return v;
    }
    if !crate::cloud_content_guard::may_read_automatically(path) {
        return None;
    }
    let img = openwith::icon_rgba_for_path(&key.0, big).map(|(rgba, w, h)| {
        Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &rgba, w, h,
        ))
    });
    SELF_ICON_CACHE.with(|c| c.borrow_mut().insert(key, img.clone()));
    img
}

/// Icon specific to file `path`, cached by path + size. Falls back to
/// the extension icon if the shell returns nothing.
fn self_icon(path: &Path, ext: &str, big: bool) -> Image {
    cached_path_icon(path, big).unwrap_or_else(|| ext_app_icon(ext, big))
}

#[cfg(not(windows))]
thread_local! {
    /// Resolved launcher icons, by `.desktop` path. Finding one walks the icon
    /// theme and decoding it parses an image; a folder of launchers would pay
    /// both on every re-listing — a sort or a filter — without this.
    static DESKTOP_ICON_CACHE: RefCell<HashMap<String, Option<Image>>> =
        RefCell::new(HashMap::new());
}

/// Icon of a `.desktop` launcher, or `None` when it declares none or names one
/// the theme does not provide.
///
/// The file is handed to the renderer by PATH rather than decoded here: it
/// reads SVG as well as bitmaps, and launcher icons are very often vector —
/// decoding to fixed-size pixels would throw that away. Not split by size for
/// the same reason: one file serves every row height.
#[cfg(not(windows))]
fn cached_desktop_icon(path: &Path) -> Option<Image> {
    let key = path.display().to_string();
    if let Some(cached) = DESKTOP_ICON_CACHE.with(|c| c.borrow().get(&key).cloned()) {
        return cached;
    }
    let image = openwith::desktop_icon_path(path)
        .and_then(|icon| Image::load_from_path(&icon).ok())
        .filter(|image| image.size().width > 0);
    DESKTOP_ICON_CACHE.with(|c| c.borrow_mut().insert(key, image.clone()));
    image
}

#[cfg(windows)]
#[derive(Clone)]
struct LinkTarget {
    path: PathBuf,
    is_dir: bool,
    ext: String,
}

#[cfg(windows)]
struct CachedLinkTarget {
    len: u64,
    modified: std::time::SystemTime,
    target: Option<LinkTarget>,
}

#[cfg(windows)]
thread_local! {
    /// Cache of resolved shortcut targets by link path. The target path is kept
    /// so its current availability can be checked before Shell extraction.
    static LNK_TARGET_CACHE: RefCell<HashMap<PathBuf, CachedLinkTarget>> =
        RefCell::new(HashMap::new());
}

#[cfg(windows)]
fn cached_link_target(path: &Path) -> Option<LinkTarget> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata.modified().ok();
    let len = metadata.len();
    if let Some(cached) = modified.and_then(|modified| {
        LNK_TARGET_CACHE.with(|cache| {
            let cache = cache.borrow();
            cache.get(path).and_then(|entry| {
                (entry.len == len && entry.modified == modified).then(|| entry.target.clone())
            })
        })
    }) {
        return cached;
    }
    if !crate::cloud_content_guard::may_read_automatically(path) {
        return None;
    }
    let target = openwith::resolve_shortcut(path).map(|target_path| LinkTarget {
        is_dir: target_path.is_dir(),
        ext: target_path
            .extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default(),
        path: target_path,
    });
    if let Some(modified) = modified {
        LNK_TARGET_CACHE.with(|cache| {
            cache.borrow_mut().insert(
                path.to_path_buf(),
                CachedLinkTarget {
                    len,
                    modified,
                    target: target.clone(),
                },
            )
        });
    }
    target
}

/// Icon of a `.lnk` shortcut. For a file target (or an unresolved one), the LINK's
/// PATH is submitted to the Shell first: it's the one that knows the `IconLocation`
/// possibly stored in the shortcut and the target's own icon. Manual
/// resolution now only serves the historical "folder + arrow" rendering
/// and the extension fallback if the Shell renders nothing.
/// `None` = unresolved or unavailable link (generic `.lnk` icon), or non-Windows.
fn resolve_lnk_icon(parent_display: &str, name: &str, big: bool) -> Option<(Image, bool)> {
    #[cfg(windows)]
    {
        let path = std::path::PathBuf::from(parent_display).join(name);
        match cached_link_target(&path) {
            // Keeps the explicit historical "folder + arrow" rendering: a
            // non-empty Shell image would take priority over this SVG in Slint.
            Some(LinkTarget { is_dir: true, .. }) => Some((Image::default(), true)),
            Some(target) => Some((
                crate::cloud_content_guard::may_read_automatically(&target.path)
                    .then(|| cached_path_icon(&path, big))
                    .flatten()
                    .unwrap_or_else(|| ext_app_icon(&target.ext, big)),
                false,
            )),
            None => None,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (parent_display, name, big);
        None
    }
}

/// If `lnk_path` is a Windows `.lnk` pointing at a file Favnyr can preview
/// (image / audio / video / PDF), returns the TARGET's thumbnail kind — so an image
/// shortcut previews the image, like Explorer. Reuses the icon path's
/// `LNK_TARGET_CACHE`, so it adds no COM call the icon didn't already make.
/// `None` on non-Windows, for a folder target, or a non-previewable one.
fn lnk_thumbnail_kind(lnk_path: &Path) -> Option<(FileKind, PathBuf)> {
    #[cfg(windows)]
    {
        let target = cached_link_target(lnk_path)?;
        if target.is_dir || !crate::cloud_content_guard::may_read_automatically(&target.path) {
            return None;
        }
        if rfs::ambiguous::rule_for_extension(&target.ext).is_some() {
            return Some((FileKind::File, target.path));
        }
        thumbnail_kind_for_row(
            rfs::classify_kind(Some(&target.ext), false).as_i32(),
            &target.ext,
        )
        .map(|(kind, _)| (kind, target.path))
    }
    #[cfg(not(windows))]
    {
        let _ = lnk_path;
        None
    }
}

/// Resolves a row's OS icon from only the information already present
/// in the model. This route is shared by the initial listing and the
/// List/Previews toggle, which therefore no longer need to re-read the folder.
fn row_app_icon(
    parent_display: &str,
    name: &str,
    ext: &str,
    is_dir: bool,
    content_remote: bool,
    big: bool,
) -> (Image, bool) {
    if is_dir {
        return (Image::default(), false);
    }
    if content_remote {
        return (ext_app_icon(ext, big), false);
    }
    // A launcher shows the application it starts, like everywhere else on the
    // desktop — a row of identical generic icons says nothing about which game
    // or program each entry actually is.
    #[cfg(not(windows))]
    if ext == "desktop"
        && let Some(icon) = cached_desktop_icon(&Path::new(parent_display).join(name))
    {
        return (icon, false);
    }
    if ext == "lnk" {
        return resolve_lnk_icon(parent_display, name, big)
            .unwrap_or_else(|| (ext_app_icon(ext, big), false));
    }
    if has_own_icon(ext) {
        return (
            self_icon(&Path::new(parent_display).join(name), ext, big),
            false,
        );
    }
    (ext_app_icon(ext, big), false)
}

/// Parses the extension filter's free text into lowercase extensions
/// without a dot. FLEXIBLE syntax: comma AND/OR space separators
/// ("jpg, png", "jpg png", ".JPG,.PNG" → `["jpg","png"]`). Empty if nothing.
fn parse_ext_filter(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .map(|t| t.trim_start_matches('.').to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// Applies the extension filter to `entries` (in place): keeps only the
/// files whose extension is in the filter. FOLDERS remain visible
/// (navigation preserved). No-op if the filter is empty/disabled.
fn apply_ext_filter(entries: &mut Vec<Entry>, on: bool, filter: &str) {
    if !on {
        return;
    }
    let exts = parse_ext_filter(filter);
    if exts.is_empty() {
        return;
    }
    entries.retain(|e| {
        e.is_dir || {
            let ext = ops::ext_of(&e.name);
            !ext.is_empty() && exts.contains(&ext)
        }
    });
}

/// Reconciles and applies a directory's explicit order after the regular sort has
/// established a deterministic starting point. `entries` must be a complete
/// listing, including hidden items, so names missing from disk can be removed
/// without confusing them with entries hidden only from the current display.
fn apply_manual_order(
    state: &AppState,
    directory: &Path,
    entries: &mut Vec<Entry>,
    show_hidden: bool,
) -> bool {
    let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    let (order, changed) = {
        let mut folder_state = folder_state_for_update(state);
        let changed = folder_state.reconcile(directory, &names);
        let order = folder_state.order(directory).map(<[String]>::to_vec);
        if changed {
            save_folder_state(state, &folder_state);
        }
        (order, changed)
    };
    let Some(order) = order else {
        if !show_hidden {
            entries.retain(|entry| !entry.hidden);
        }
        return false;
    };
    let ranks: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    entries.sort_by_key(|entry| {
        ranks
            .get(entry.name.as_str())
            .copied()
            .unwrap_or(usize::MAX)
    });
    if !show_hidden {
        entries.retain(|entry| !entry.hidden);
    }
    changed
}

fn effective_group_mode(group_mode: GroupMode, manual_order: bool) -> GroupMode {
    if manual_order {
        GroupMode::Mixed
    } else {
        group_mode
    }
}

/// Whether a tab's rows subdivide folders by colour: its placement mode says
/// so, and the manual order overrides it.
fn colored_folders_of(tab: &Tab, folder_state: &FolderStateStore) -> bool {
    effective_group_mode(tab.group_mode, folder_state.is_manual(&tab.current_path))
        == GroupMode::ColoredFoldersFirst
}

/// Sections apply to an automatically ordered listing, in the list and in the
/// grid alike. The manual order suspends them as it suspends folder placement.
fn effective_sections(group: GroupSettings, manual_order: bool) -> Option<GroupSettings> {
    (!manual_order && group.by.is_some()).then_some(group)
}

/// Changes the criterion of the active tab of a panel. The entries are needed
/// again, hence a new listing; the collapse state of the previous criterion
/// has nothing in common with the new sections.
fn apply_group_by(window: &MainWindow, state: &AppState, idx: i32, by: Option<GroupBy>) {
    {
        let mut panels = state.panels.borrow_mut();
        let Some(p) = panels.get_mut(idx.max(0) as usize) else {
            return;
        };
        let a = p.tabs.active;
        let tab = &mut p.tabs.tabs[a];
        if tab.group.by == by {
            return;
        }
        tab.group.by = by;
        tab.collapsed_sections = None;
    }
    let cur = state.current_path();
    if !cur.as_os_str().is_empty() {
        refresh_listing(window, state, &cur);
    }
    state.persist_workspace();
}

/// Collapses `key` when it is open, expands it otherwise. With a single open
/// section, expanding one folds every other section of `keys`.
fn fold_section(
    collapsed: &mut HashSet<SectionKey>,
    keys: Vec<SectionKey>,
    key: SectionKey,
    single_open: bool,
) {
    if !collapsed.remove(&key) {
        collapsed.insert(key);
    } else if single_open {
        collapsed.extend(keys.into_iter().filter(|other| *other != key));
    }
}

/// Orders a listing the way the view shows it: the sort, then the sectioning
/// pass when sections are active. Every listing path goes through here, so
/// the two can never drift apart.
fn sort_entries(
    entries: &mut [Entry],
    sort: SortState,
    group_mode: GroupMode,
    sections: Option<GroupSettings>,
) {
    let offset = mtime_offset();
    rfs::sort_with_secondary(
        entries,
        sort.column,
        sort.order,
        group_mode,
        sort.secondary,
        offset,
    );
    if let Some(settings) = sections {
        rfs::group_sections(
            entries,
            &settings,
            sort.column,
            sort.order,
            group_mode,
            now_unix(),
            offset,
        );
    }
}

/// Height of the band a section header occupies above its first row.
/// MUST == `section-header-height` in `panel.slint`.
const SECTION_HEADER_HEIGHT: f32 = 26.0;

/// One section of a listing, kept by the panel between publications.
#[derive(Debug, Clone, PartialEq)]
struct Section {
    key: SectionKey,
    /// Members in listing order, whether shown or stashed by a collapse.
    count: usize,
    /// Index of the section's first shown row, and how many are shown; none
    /// while collapsed.
    first: usize,
    shown: usize,
    /// Top of the header band, in the content coordinates of `visual_y`.
    top: f32,
    /// Top of the section's first cell row in the grid.
    grid_top: f32,
    collapsed: bool,
}

/// The grid spans of a panel's sections, as `SectionedGrid` reads them.
fn grid_spans(sections: &[Section]) -> Vec<GridSpan> {
    sections
        .iter()
        .map(|section| GridSpan {
            first: section.first,
            end: section.first + section.shown,
            header_top: section.top,
            top: section.grid_top,
        })
        .collect()
}

/// The same spans from the headers a view holds, for the callbacks that must
/// not borrow the application state.
fn spans_from_rows<M: Model<Data = SectionRow>>(model: &M) -> Vec<GridSpan> {
    model
        .iter()
        .map(|section| GridSpan {
            first: section.first.max(0) as usize,
            end: section.end.max(0) as usize,
            header_top: section.top,
            top: section.grid_top,
        })
        .collect()
}

/// Rows converted from a listing, with the sections they fall into. The
/// `section` field of each row indexes `sections`, `-1` in a flat listing.
struct Listing {
    rows: Vec<FileRow>,
    sections: Vec<Section>,
    /// Whether the coloured-folder subdivision applies to these rows.
    colored_folders: bool,
}

/// Sections of a listing already ordered by `group_sections`, and the
/// section of each entry as an index into them.
fn section_runs(
    entries: &[Entry],
    settings: Option<&GroupSettings>,
    now_unix: i64,
    offset_secs: i64,
) -> (Vec<Section>, Vec<i32>) {
    let Some(settings) = settings else {
        return (Vec::new(), vec![-1; entries.len()]);
    };
    let mut sections: Vec<Section> = Vec::new();
    let mut tags = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(key) = rfs::section_key(entry, settings, now_unix, offset_secs) else {
            tags.push(-1);
            continue;
        };
        match sections.last_mut() {
            Some(last) if last.key == key => last.count += 1,
            _ => sections.push(Section {
                key,
                count: 1,
                first: 0,
                shown: 0,
                top: 0.0,
                grid_top: 0.0,
                collapsed: false,
            }),
        }
        tags.push(sections.len() as i32 - 1);
    }
    (sections, tags)
}

/// Rows laid out for display, with the ones a collapse hides set aside.
struct Arranged {
    shown: Vec<FileRow>,
    stashed: Vec<FileRow>,
    sections: Vec<Section>,
    cursor: i32,
    anchor: i32,
}

/// Rank of the stable subdivision applied to folders once their colours are
/// known: coloured folders, then plain folders, then files. The sort already
/// ordered folders and files; preserving the order of equal ranks keeps that
/// criterion intact inside every block, and the section comes first so the
/// subdivision never crosses a section.
fn colored_rank(row: &FileRow) -> u8 {
    if row.is_dir && row.folder_slot > 0 {
        0
    } else if row.is_dir {
        1
    } else {
        2
    }
}

fn row_path_at(rows: &[FileRow], index: i32) -> Option<PathBuf> {
    usize::try_from(index)
        .ok()
        .and_then(|i| rows.get(i))
        .map(row_path)
}

fn row_path_at_model<M: Model<Data = FileRow>>(model: &M, index: i32) -> Option<PathBuf> {
    usize::try_from(index)
        .ok()
        .and_then(|i| model.row_data(i))
        .map(|row| row_path(&row))
}

fn position_in(rows: &[FileRow], path: Option<PathBuf>) -> i32 {
    path.and_then(|p| rows.iter().position(|row| row_path(row) == p))
        .map_or(-1, |i| i as i32)
}

/// Orders, hides and lays out the rows of a listing without touching the
/// panel. `marks` holds the cursor and the selection anchor as indices into
/// `listing.rows`; the result carries their positions among the rows shown,
/// `-1` once hidden or absent.
fn arrange(
    listing: Listing,
    tab: &Tab,
    zoom: i32,
    compact_icon_rows: bool,
    item_spacing: i32,
    marks: (i32, i32),
    grid: Option<GridLayout>,
) -> Arranged {
    let Listing {
        mut rows,
        mut sections,
        colored_folders,
    } = listing;
    let (cursor, anchor) = marks;
    let cursor_path = row_path_at(&rows, cursor);
    let anchor_path = row_path_at(&rows, anchor);
    if colored_folders {
        rows.sort_by_key(|row| (row.section, colored_rank(row)));
    }
    let collapsed = tab.collapsed_sections();
    for section in &mut sections {
        section.collapsed = collapsed.is_some_and(|set| set.contains(&section.key));
    }
    let (mut shown, mut stashed): (Vec<FileRow>, Vec<FileRow>) =
        rows.into_iter().partition(|row| {
            usize::try_from(row.section)
                .ok()
                .and_then(|i| sections.get(i))
                .is_none_or(|section| !section.collapsed)
        });
    // A hidden row can neither be seen nor acted upon.
    for row in &mut stashed {
        row.selected = false;
        row.rendered = false;
    }
    layout_sections(
        &mut shown,
        &mut sections,
        zoom,
        compact_icon_rows,
        item_spacing,
        grid,
    );
    Arranged {
        cursor: position_in(&shown, cursor_path),
        anchor: position_in(&shown, anchor_path),
        shown,
        stashed,
        sections,
    }
}

/// Arranges a fresh listing into the panel. Returns `cursor` and `anchor`,
/// given as indices into the listing, as indices into the rows now shown.
/// The caller writes them back, since the listing paths resolve theirs after
/// this point.
fn arrange_rows(
    panel: &mut Panel,
    listing: Listing,
    cursor: i32,
    anchor: i32,
    compact_icon_rows: bool,
    item_spacing: i32,
) -> (i32, i32) {
    let tab = &panel.tabs.tabs[panel.tabs.active];
    let arranged = arrange(
        listing,
        tab,
        tab.zoom,
        compact_icon_rows,
        item_spacing,
        (cursor, anchor),
        panel.arranged_grid(),
    );
    let marks = (arranged.cursor, arranged.anchor);
    panel.install_arranged(arranged);
    marks
}

/// Title of a section, translated or taken from the value it stands for.
fn section_title(key: &SectionKey, lang: Lang) -> String {
    const SIZE_KEYS: [&str; 7] = [
        "size_empty",
        "size_tiny",
        "size_small",
        "size_medium",
        "size_large",
        "size_huge",
        "size_gigantic",
    ];
    const DATE_KEYS: [&str; 7] = [
        "date_today",
        "date_yesterday",
        "date_week",
        "date_month",
        "date_this_year",
        "date_last_year",
        "date_long_ago",
    ];
    let bucket = |keys: &[&'static str; 7], index: u8| {
        keys.get(usize::from(index))
            .copied()
            .unwrap_or("section_unknown")
    };
    match key {
        SectionKey::Folders => i18n::tr(lang, "section_folders"),
        SectionKey::Initial(Initial::Digits) => i18n::tr(lang, "section_digits"),
        SectionKey::Initial(Initial::Letter(letter)) => letter.to_string(),
        SectionKey::Initial(Initial::Other) => i18n::tr(lang, "section_other"),
        SectionKey::Kind(rank) => i18n::tr(lang, kind_title_key(rfs::kind_from_rank(*rank))),
        SectionKey::Extension(ExtensionKey::Named(ext)) => ext.to_uppercase(),
        SectionKey::Extension(ExtensionKey::Missing) => i18n::tr(lang, "section_no_extension"),
        SectionKey::Size(index) => i18n::tr(lang, bucket(&SIZE_KEYS, *index)),
        SectionKey::Date(index) => i18n::tr(lang, bucket(&DATE_KEYS, *index)),
        SectionKey::Unknown => i18n::tr(lang, "section_unknown"),
    }
}

fn kind_title_key(kind: FileKind) -> &'static str {
    match kind {
        FileKind::Folder => "section_folders",
        FileKind::File => "kind_file",
        FileKind::Application => "kind_application",
        FileKind::Archive => "kind_archive",
        FileKind::Audio => "kind_audio",
        FileKind::Document => "kind_document",
        FileKind::Image => "kind_image",
        FileKind::Video => "kind_video",
        FileKind::Config => "kind_config",
    }
}

/// Header whose band contains `y`, among the sections a view already holds.
fn section_at_content_y<M: Model<Data = SectionRow>>(model: &M, y: f32) -> i32 {
    model
        .iter()
        .position(|section| y >= section.top && y < section.top + SECTION_HEADER_HEIGHT)
        .map_or(-1, |index| index as i32)
}

/// Pushes the panel's sections to Slint, in place and only when they differ.
fn publish_sections(panel: &Panel, lang: Lang) {
    let rows: Vec<SectionRow> = panel
        .sections
        .borrow()
        .iter()
        .enumerate()
        .map(|(index, section)| SectionRow {
            index: index as i32,
            title: section_title(&section.key, lang).into(),
            count: section.count as i32,
            top: section.top,
            collapsed: section.collapsed,
            first: section.first as i32,
            end: (section.first + section.shown) as i32,
            grid_top: section.grid_top,
        })
        .collect();
    let current: Vec<SectionRow> = panel.sections_model.iter().collect();
    if current != rows {
        panel.sections_model.set_vec(rows);
    }
}

/// Everything turning an `Entry` into a displayable row needs beyond the entry
/// itself. Bundled because both builders below take the same set, and threading
/// it as loose parameters had grown past the point where a call site reads.
/// Every field is `Copy`, so the two functions destructure it back into the
/// plain names their bodies use.
struct RowContext<'a> {
    lang: Lang,
    now_unix: i64,
    big_icon: bool,
    grid: bool,
    compact_icon_rows: bool,
    /// Whether folders split into coloured and plain blocks once their
    /// annotations are known; never under the manual order.
    colored_folders: bool,
    /// Sections in force, already reduced by the manual order and the grid.
    sections: Option<GroupSettings>,
    annotations: &'a favnyr_core::annotations::AnnotationStore,
    thumb_cache: Option<&'a RefCell<ThumbLru>>,
}

fn entry_to_row(e: &Entry, parent_display: &str, ctx: &RowContext) -> FileRow {
    let actual_parent = e
        .path
        .parent()
        .filter(|path| *path != Path::new(parent_display))
        .map(|path| path.display().to_string());
    let parent_display = actual_parent.as_deref().unwrap_or(parent_display);
    let RowContext {
        lang,
        now_unix,
        big_icon,
        grid,
        compact_icon_rows,
        annotations,
        ..
    } = *ctx;
    let crate::row_labels::RowLabels {
        size,
        modified,
        created,
        age,
        age_bucket,
        name_base,
        name_ext,
        ext_raw,
    } = crate::row_labels::row_labels(e, lang, now_unix, mtime_offset());
    #[cfg(windows)]
    let drop_runnable = !e.is_dir && matches!(ext_raw.as_str(), "exe" | "com" | "cmd" | "bat");
    // The executable bit alone gives false positives (FAT/NTFS/exFAT mounts at
    // 0777, files copied from Windows): an image/video/document… is NOT
    // a program, so no "launch with these files" (see can_be_program).
    #[cfg(not(windows))]
    let drop_runnable =
        !e.is_dir && e.executable && e.kind.can_be_program_with_extension(Some(&ext_raw));
    // Rebuilt rows keep confirmed preview geometry while the pixels remain
    // cached. Release the borrow before any native application-icon lookup.
    let ambiguous_extension =
        e.kind == FileKind::File && rfs::ambiguous::rule_for_extension(&ext_raw).is_some();
    let kind = if ambiguous_extension {
        ctx.thumb_cache
            .map_or(e.kind, |cache| ambiguous::entry_kind(e, cache))
    } else {
        e.kind
    };
    let preview_capable = !ambiguous_extension && reserves_preview_space(kind.as_i32(), &ext_raw)
        || !e.content_remote
            && (kind == FileKind::Image || ambiguous_extension && kind == FileKind::Video)
            && ctx
                .thumb_cache
                .is_some_and(|cache| cache.borrow().contains(e.path.to_string_lossy().as_ref()));
    // Actual OS app icon for this extension — empty for a folder
    // or if unavailable (falls back to the view's type icon). Cached.
    // Resolution suited to the mode: 256 px in previews (enlarged), 32 px in list.
    // For `.lnk` shortcuts: we resolve the target → target app icon
    // (file) OR "folder + arrow" marker (folder) via `link_folder`.
    let use_large_icon = grid || big_icon && (!compact_icon_rows || preview_capable);
    let (app_icon, link_folder) = row_app_icon(
        parent_display,
        &e.name,
        &ext_raw,
        e.is_dir,
        e.content_remote,
        use_large_icon,
    );
    FileRow {
        name: e.name.clone().into(),
        name_base: name_base.into(),
        name_ext: name_ext.into(),
        ext: ext_raw.into(),
        path: parent_display.to_string().into(),
        size: size.into(),
        modified: modified.into(),
        created: created.into(),
        is_dir: e.is_dir,
        is_symlink: e.is_symlink,
        content_remote: e.content_remote,
        is_share: e.is_share,
        // Only consulted for folders, so a stray slot on a file costs nothing.
        folder_slot: i32::from(annotations.color_of(&e.path)),
        comment: annotations.note_of(&e.path).into(),
        drop_runnable,
        kind: kind.as_i32(),
        selected: false,
        cut: false,
        hidden: e.hidden,
        age: age.into(),
        age_bucket,
        // Image metadata: empty here; filled in place by the
        // imgmeta worker when the resolution/depth column is visible.
        resolution: SharedString::default(),
        depth: SharedString::default(),
        // Thumbnail: empty here; filled in place by the worker in
        // preview mode, or immediately from the cache in update_panels_ui.
        thumbnail: slint::Image::default(),
        app_icon,
        link_folder,
        preview_capable,
        visual_y: 0.0,
        visual_h: COMPACT_ICON_ROW_HEIGHT,
        model_index: 0,
        rendered: false,
        section: -1,
    }
}

/// Converts a sorted listing into rows tagged with their section. Colour
/// subdivision, hiding and layout happen in `arrange`, which needs the panel's
/// collapse state as well.
fn entries_to_rows(entries: &[Entry], parent_display: &str, ctx: &RowContext) -> Listing {
    let mut rows: Vec<FileRow> = entries
        .iter()
        .map(|entry| entry_to_row(entry, parent_display, ctx))
        .collect();
    let (sections, tags) =
        section_runs(entries, ctx.sections.as_ref(), ctx.now_unix, mtime_offset());
    for (row, tag) in rows.iter_mut().zip(tags) {
        row.section = tag;
    }
    Listing {
        rows,
        sections,
        colored_folders: ctx.colored_folders,
    }
}

// ---------- Selection helpers (Slint model manipulation) ----------
//
// Convention: all of them return the **number of selected items** after
// the operation, so the caller can publish it as the view's selection count
// without recomputing it.

/// Must this row be pushed back to the model?
///
/// Yes when its selection actually changed — and yes as well when the row is
/// RENDERED, even if nothing changed. A row reaches the screen only through the
/// filtered sub-model, which hears about a row only when it is written back.
/// Skipping an unchanged write is the right economy for the thousands of rows
/// nobody is looking at; for the few dozen on screen it removes the one chance
/// a delegate left out of step had of catching up, and nothing else would ever
/// correct it short of rebuilding the whole model.
///
/// Re-pushing them costs one notification per visible row, and makes the
/// display self-healing: whatever put a delegate out of step, the next cursor
/// move puts it back.
fn selection_needs_write(row: &FileRow, selected: bool) -> bool {
    row.selected != selected || row.rendered
}

/// Reduces the selection to `idx` alone. Returns `(count, was_already_alone)`.
///
/// The second value is what tells a plain click apart from a click that
/// COLLAPSES a wider selection. Both look identical on the row that was hit —
/// it was selected before and it is selected after — so only "did anything
/// else change" separates them, and the caller cannot see that from outside.
fn selection_set_only<M: slint::Model<Data = FileRow>>(model: &M, idx: i32) -> (i32, bool) {
    let mut count = 0i32;
    let mut changed = false;
    let n = model.row_count();
    for i in 0..n {
        if let Some(mut row) = model.row_data(i) {
            let should = i as i32 == idx;
            // Tracked apart from the write: a re-push that changes nothing must
            // not read as a selection that moved, or a click collapsing a wider
            // selection would stop being told from a plain one — which is what
            // arms the slow second click.
            let differs = row.selected != should;
            if selection_needs_write(&row, should) {
                row.selected = should;
                model.set_row_data(i, row);
            }
            if differs {
                changed = true;
            }
            if should {
                count += 1;
            }
        }
    }
    (count, !changed)
}

fn selection_toggle<M: slint::Model<Data = FileRow>>(model: &M, idx: i32) -> i32 {
    let n = model.row_count();
    if idx < 0 || (idx as usize) >= n {
        return count_selected(model);
    }
    if let Some(mut row) = model.row_data(idx as usize) {
        row.selected = !row.selected;
        model.set_row_data(idx as usize, row);
    }
    count_selected(model)
}

thread_local! {
    /// State of an additive/subtractive rubber-band, UI thread. `.0` = mode
    /// (0 = replace, 1 = add [Shift], 2 = subtract [Ctrl]); `.1` = snapshot
    /// of the selection AT THE START of the drag (base combined with the band on every update).
    static RB_STATE: RefCell<(i32, Vec<bool>)> = const { RefCell::new((0, Vec::new())) };
}

/// Boolean snapshot of the current selection (for the additive rubber-band).
fn snapshot_selection<M: slint::Model<Data = FileRow>>(model: &M) -> Vec<bool> {
    (0..model.row_count())
        .map(|i| model.row_data(i).map(|r| r.selected).unwrap_or(false))
        .collect()
}

/// Applies a rubber-band `[lo, hi]` combined with a `base` according to `mode`
/// (0 = replace, 1 = add, 2 = subtract). Returns the selected count.
#[cfg(test)]
fn selection_apply_band<M: slint::Model<Data = FileRow>>(
    model: &M,
    lo: i32,
    hi: i32,
    mode: i32,
    base: &[bool],
) -> i32 {
    selection_apply_membership(model, mode, base, |i| (i as i32) >= lo && (i as i32) <= hi)
}

fn selection_apply_membership<M: slint::Model<Data = FileRow>>(
    model: &M,
    mode: i32,
    base: &[bool],
    contains: impl Fn(usize) -> bool,
) -> i32 {
    let mut count = 0i32;
    let n = model.row_count();
    for i in 0..n {
        let in_band = contains(i);
        let based = base.get(i).copied().unwrap_or(false);
        let want = match mode {
            1 => based || in_band,  // Shift: add the band to the base selection
            2 => based && !in_band, // Ctrl: subtract the band from the base
            _ => in_band,           // replace
        };
        if let Some(mut row) = model.row_data(i)
            && row.selected != want
        {
            row.selected = want;
            model.set_row_data(i, row);
        }
        if want {
            count += 1;
        }
    }
    count
}

fn selection_set_range<M: slint::Model<Data = FileRow>>(model: &M, a: i32, b: i32) -> i32 {
    let lo = a.min(b);
    let hi = a.max(b);
    let mut count = 0i32;
    let n = model.row_count();
    for i in 0..n {
        if let Some(mut row) = model.row_data(i) {
            let in_range = (i as i32) >= lo && (i as i32) <= hi;
            if selection_needs_write(&row, in_range) {
                row.selected = in_range;
                model.set_row_data(i, row);
            }
            if in_range {
                count += 1;
            }
        }
    }
    count
}

fn selection_set_all<M: slint::Model<Data = FileRow>>(model: &M, value: bool) -> i32 {
    let n = model.row_count();
    for i in 0..n {
        if let Some(mut row) = model.row_data(i)
            && row.selected != value
        {
            row.selected = value;
            model.set_row_data(i, row);
        }
    }
    if value { n as i32 } else { 0 }
}

fn count_selected<M: slint::Model<Data = FileRow>>(model: &M) -> i32 {
    let mut c = 0i32;
    let n = model.row_count();
    for i in 0..n {
        if let Some(row) = model.row_data(i)
            && row.selected
        {
            c += 1;
        }
    }
    c
}

/// Targets entry `name` in the ACTIVE panel: single selection + keyboard cursor +
/// scroll-into-view. No-op if the name is absent from the current model. Used to
/// "follow" an entry that was just created. (Reusable for other
/// "reveal this entry" cases.)
fn focus_entry_by_name(window: &MainWindow, state: &AppState, name: &str) {
    focus_entries_by_paths(window, state, &[state.current_path().join(name)]);
}

/// Selects every listed row among `targets` and brings the first of them into
/// view. What an operation left behind is shown in full: pasting four items
/// over four others answers for the four, not for one of them. Targets no row
/// carries, because they were skipped or failed, are simply not selected.
fn focus_entries_by_paths(window: &MainWindow, state: &AppState, targets: &[PathBuf]) {
    if targets.is_empty() {
        return;
    }
    let wanted: HashSet<_> = targets.iter().map(|path| reservation_key(path)).collect();
    let model = state.active_rows_model();
    // Ascending by construction, so membership is a search rather than a
    // second set, and the first row found is the one to scroll to.
    let rows: Vec<usize> = (0..model.row_count())
        .filter(|&i| {
            model
                .row_data(i)
                .is_some_and(|row| wanted.contains(&reservation_key(&row_path(&row))))
        })
        .collect();
    let Some(&first) = rows.first() else {
        return;
    };
    let count = selection_apply_membership(&model, 0, &[], |i| rows.binary_search(&i).is_ok());
    let first = first as i32;
    state.with_tabs_mut(|b| {
        let a = b.active;
        let t = &mut b.tabs[a];
        t.cursor = first;
        t.selection_anchor = first;
        t.scroll_gen += 1; // scroll-into-view on the Slint side
    });
    update_panels_ui(window, state);
    push_active_footer(window, state, count);
}

/// All creation paths reveal the completed entry through the same listing,
/// selection and manual-order rules. Network listings apply selection later.
fn reveal_created_entry(window: &MainWindow, state: &AppState, parent: &Path, name: &str) {
    let current = || {
        state.with_tabs(|book| {
            book.shows_listing() && ops::paths_equal(&book.tabs[book.active].current_path, parent)
        })
    };
    if current() && name.starts_with('.') {
        state.with_tabs_mut(|book| book.tabs[book.active].show_hidden = true);
    }
    let path = parent.join(name);
    append_paths_to_manual_order(state, std::slice::from_ref(&path));
    invalidate_thumbnail_paths(state, &[path]);
    window.invoke_refresh_all();
    if current() && !defer_entry_focus(state, parent, name) {
        focus_entry_by_name(window, state, name);
    }
}

fn defer_entry_focus(state: &AppState, parent: &Path, name: &str) -> bool {
    let active = *state.active_panel.borrow();
    let mut panels = state.panels.borrow_mut();
    if let Some(panel) = panels.get_mut(active)
        && panel.pending_listing
        && panel.tabs.shows_listing()
        && ops::paths_equal(&panel.tabs.tabs[panel.tabs.active].current_path, parent)
    {
        panel.pending_select = Some(name.to_owned());
        return true;
    }
    false
}

/// Reveals an entry on the next UI turn. Navigation publishes both a viewport
/// reset and a new row model; deferring the reveal guarantees that the reset is
/// applied first instead of racing the `scroll-gen` update. The directory guard
/// prevents a late callback from changing a view the user has already left.
fn schedule_focus_entry_by_name(
    window: &MainWindow,
    state: &AppState,
    expected_dir: PathBuf,
    name: String,
) {
    let weak = window.as_weak();
    let state = state.clone();
    defer(move || {
        let Some(window) = weak.upgrade() else { return };
        if ops::paths_equal(&state.current_path(), &expected_dir) {
            focus_entry_by_name(&window, &state, &name);
        }
    });
}

/// Last "displayable" segment of a path: `file_name`, or the SHARE
/// name for a share root `\\HOST\share` (whose `file_name()` is `None`), as
/// it appears in the server's share list.
fn child_leaf(path: &Path) -> Option<String> {
    if let Some(n) = path.file_name() {
        return Some(n.to_string_lossy().into_owned());
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(p)) = path.components().next()
            && let Prefix::UNC(_, share) | Prefix::VerbatimUNC(_, share) = p.kind()
        {
            let s = share.to_string_lossy();
            if !s.is_empty() {
                return Some(s.into_owned());
            }
        }
    }
    None
}

fn upward_navigation_child_name(target: &Path, left: &Path) -> Option<String> {
    let direct_parent = left
        .parent()
        .is_some_and(|parent| ops::paths_equal(parent, target))
        || rfs::unc_share_parent(left)
            .as_deref()
            .is_some_and(|parent| ops::paths_equal(parent, target));
    direct_parent.then(|| child_leaf(left)).flatten()
}

/// After an UPWARD navigation (back / parent folder), selects
/// child `left` we came from in the TARGET folder, if it is its DIRECT
/// child → cursor + highlight + scroll-into-view. No-op otherwise (going back to a
/// folder with no parent-child relation).
fn select_child_from(window: &MainWindow, state: &AppState, target: &Path, left: &Path) {
    if let Some(name) = upward_navigation_child_name(target, left) {
        // On network, the listing is still on the worker: remember the target
        // and apply it atomically along with the delivered rows.
        if defer_entry_focus(state, target, &name) {
            return;
        }
        schedule_focus_entry_by_name(window, state, target.to_path_buf(), name);
    }
}

fn apply_name_filter(entries: &mut Vec<Entry>, filter: &str) {
    if filter.is_empty() {
        return;
    }
    let needle = filter.to_lowercase();
    entries.retain(|entry| name_contains_filter(&entry.name, &needle));
}

/// `needle` is already normalized to lowercase by the listing's caller, so as
/// not to redo this work for every entry of a large folder.
fn name_contains_filter(name: &str, needle: &str) -> bool {
    name.to_lowercase().contains(needle)
}

// Helpers ----------

/// Rows carry their own parent directory, including results from descendants.
fn row_path(row: &FileRow) -> PathBuf {
    Path::new(row.path.as_str()).join(row.name.as_str())
}

/// Absolute paths of the active panel's selected rows.
fn selected_paths(state: &AppState) -> Vec<PathBuf> {
    panel_selected_paths(state, *state.active_panel.borrow())
}

/// Current folder of a given panel (by index). Empty if the index is invalid.
fn panel_dir(state: &AppState, panel: usize) -> PathBuf {
    let panels = state.panels.borrow();
    panels
        .get(panel)
        .filter(|p| p.tabs.shows_listing())
        .map(|p| p.tabs.tabs[p.tabs.active].current_path.clone())
        .unwrap_or_default()
}

/// Folder shown by tab `tab` of panel `panel`, active or not. A tab names its
/// folder whatever its view currently shows, a group page or a search
/// included. `None` if either index is out of bounds.
fn panel_tab_dir(state: &AppState, panel: usize, tab: usize) -> Option<PathBuf> {
    let panels = state.panels.borrow();
    Some(panels.get(panel)?.tabs.tabs.get(tab)?.current_path.clone())
}

/// Path of the folder at row `row` of panel `panel`, if it is one — for
/// dropping a selection INTO a subfolder hovered during a drag.
/// `None` if the index is out of bounds or the row isn't a folder.
fn panel_folder_at_row(state: &AppState, panel: usize, row: usize) -> Option<PathBuf> {
    let panels = state.panels.borrow();
    let p = panels.get(panel)?;
    if !p.tabs.shows_listing() {
        return None;
    }
    let r = p.rows_model.row_data(row)?;
    if !r.is_dir {
        return None;
    }
    Some(row_path(&r))
}

/// Path of row `row` (file OR folder) of panel `panel`.
fn panel_path_at_row(state: &AppState, panel: usize, row: usize) -> Option<PathBuf> {
    let panels = state.panels.borrow();
    let p = panels.get(panel)?;
    if !p.tabs.shows_listing() {
        return None;
    }
    let r = p.rows_model.row_data(row)?;
    Some(row_path(&r))
}

/// Paths selected in a GIVEN panel (not necessarily the active one) — used
/// by cross-view drag'n'drop (the source may not be the active panel).
fn panel_selected_paths(state: &AppState, panel: usize) -> Vec<PathBuf> {
    let panels = state.panels.borrow();
    let Some(p) = panels.get(panel) else {
        return Vec::new();
    };
    // Rows left behind a group page or a preview are not on screen: nothing
    // is selected there, whatever their flags still say.
    if !p.tabs.shows_listing() {
        return Vec::new();
    }
    (0..p.rows_model.row_count())
        .filter_map(|i| p.rows_model.row_data(i))
        .filter(|r| r.selected)
        .map(|r| row_path(&r))
        .collect()
}

/// Keeps only sources that can be transferred to the destination without
/// recursively placing a directory inside itself. Shared by regular drops and
/// manual-order insertion drops so both routes enforce the same boundary.
fn filter_drop_sources(sources: Vec<PathBuf>, destination: &Path) -> Vec<PathBuf> {
    sources
        .into_iter()
        .filter(|source| !ops::is_within(destination, source))
        .collect()
}

/// A gap in another manual-order view has one unambiguous meaning: move the
/// selection to that view's directory, then place the successful results at
/// the claimed gap. Name conflicts and filesystem errors continue through the
/// regular paste pipeline.
fn begin_cross_view_manual_move(
    window: &MainWindow,
    state: &AppState,
    source_panel: usize,
    target_panel: usize,
    gap: usize,
) -> bool {
    let destination = panel_dir(state, target_panel);
    if destination.as_os_str().is_empty() {
        return false;
    }
    let sources = filter_drop_sources(panel_selected_paths(state, source_panel), &destination);
    if sources.is_empty() || paths_conflict_with_drop_target(&sources, &destination, true) {
        return false;
    }
    // The destination may not be in manual order yet: the drop then switches
    // it on, from the order its view shows, when the setting allows.
    let Some(switched) = ensure_manual_order(state, target_panel) else {
        return false;
    };
    // Read from the rows still on screen, before any refresh reorders them.
    let Some(insertion) = manual_order_insertion_for_panel(state, target_panel, gap)
        .filter(|insertion| ops::paths_equal(&insertion.directory, &destination))
    else {
        return false;
    };

    // Two views may show the same directory with independent manual orders. In
    // that case no filesystem move is needed; only the target tab's order changes.
    let already_there = sources.iter().all(|source| {
        source
            .parent()
            .is_some_and(|parent| ops::paths_equal(parent, &destination))
    });
    if already_there {
        let changed = apply_manual_order_insertion(state, &insertion, &sources);
        if changed || switched {
            window.invoke_refresh_all();
        }
        return changed;
    }
    // The views of that folder show its new mode at once, whatever becomes
    // of the move: a name conflict may still be cancelled.
    if switched {
        window.invoke_refresh_all();
    }

    begin_paste(
        window,
        state,
        ClipOp::Cut,
        destination,
        sources,
        Some(insertion),
    );
    true
}

/// Moves selected names to a visible insertion gap while preserving their
/// relative order. The gap is expressed before removal, like tab and column
/// reorder targets. `None` means the resulting order would be unchanged.
fn move_selected_names(
    names: &[String],
    selected: &HashSet<String>,
    gap: usize,
) -> Option<Vec<String>> {
    let indices: Vec<_> = names
        .iter()
        .enumerate()
        .filter_map(|(i, name)| selected.contains(name.as_str()).then_some(i))
        .collect();
    let plan = reorder::MovePlan::new(names.len(), &indices, gap)?;
    let reordered: Vec<_> = plan.sources().iter().map(|&i| names[i].clone()).collect();
    (reordered != names).then_some(reordered)
}

/// Writes the order now on screen into the stored one. Each stored name that
/// was on screen (`previous`) takes the next name of `next` in place, so the
/// names a view hides keep their slots. Names not stored yet go to the end.
/// Returns whether the stored order changed.
fn project_visible_order(order: &mut Vec<String>, previous: &[String], next: &[String]) -> bool {
    let visible: HashSet<&str> = previous.iter().map(String::as_str).collect();
    let before = order.clone();
    let mut replacement = next.iter();
    for name in order.iter_mut() {
        if visible.contains(name.as_str())
            && let Some(reordered) = replacement.next()
        {
            *name = reordered.clone();
        }
    }
    order.extend(replacement.cloned());
    *order != before
}

fn manual_reorder_would_be_noop(state: &AppState, panel: usize, gap: usize) -> bool {
    if reorder_target(state, panel).is_none() {
        return true;
    }
    let panels = state.panels.borrow();
    let Some(panel) = panels.get(panel) else {
        return true;
    };
    let names: Vec<String> = panel
        .rows_model
        .iter()
        .map(|row| row.name.to_string())
        .collect();
    let selected: HashSet<String> = panel
        .rows_model
        .iter()
        .filter(|row| row.selected)
        .map(|row| row.name.to_string())
        .collect();
    move_selected_names(&names, &selected, gap).is_none()
}

/// Reorders the live rows without re-reading the directory, then projects the
/// same visible order into the persisted list. Names currently hidden keep
/// their slots and reappear in a stable position when made visible again.
/// A folder not in manual order yet is switched to it here, when the setting
/// allows, starting from the order on screen.
fn perform_manual_reorder(
    window: &MainWindow,
    state: &AppState,
    panel_index: usize,
    gap: usize,
) -> bool {
    let (compact_icon_rows, item_spacing) = {
        let config = state.config.borrow();
        (
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    };
    let Some((directory, manual)) = reorder_target(state, panel_index) else {
        return false;
    };
    // Checked before the panels are borrowed for writing, and kept even though
    // the view stops offering the gesture: a stale drop must not rearrange the
    // part of the order the filter happens to show.
    if state.panel_filter_active(panel_index) {
        return false;
    }
    let changed = {
        let mut panels = state.panels.borrow_mut();
        let Some(panel) = panels.get_mut(panel_index) else {
            return false;
        };
        let active = panel.tabs.active;
        let mut rows: Vec<FileRow> = panel.rows_model.iter().collect();
        let previous: Vec<String> = rows.iter().map(|row| row.name.to_string()).collect();
        let selected: HashSet<String> = rows
            .iter()
            .filter(|row| row.selected)
            .map(|row| row.name.to_string())
            .collect();
        let Some(next) = move_selected_names(&previous, &selected, gap) else {
            return false;
        };
        let rank: HashMap<&str, usize> = next
            .iter()
            .enumerate()
            .map(|(index, name)| (name.as_str(), index))
            .collect();
        rows.sort_by_key(|row| rank.get(row.name.as_str()).copied().unwrap_or(usize::MAX));

        let anchor_name = usize::try_from(panel.tabs.tabs[active].selection_anchor)
            .ok()
            .and_then(|index| previous.get(index))
            .cloned();
        let cursor_name = usize::try_from(panel.tabs.tabs[active].cursor)
            .ok()
            .and_then(|index| previous.get(index))
            .cloned();
        let zoom = panel.tabs.tabs[active].zoom;
        layout_rows(&mut rows, zoom, compact_icon_rows, item_spacing);

        update_folder_state(state, |folder_state| {
            // Only now that the move is known to change something: a drop
            // that moves nothing must not switch the folder either.
            if !manual {
                info!(dir = %directory.display(), "folder switched to manual order by a reorder");
                folder_state.enable(&directory, previous.clone());
            }
            let Some(order) = folder_state.order_mut(&directory) else {
                return false;
            };
            project_visible_order(order, &previous, &next)
        });

        let tab = &mut panel.tabs.tabs[active];
        tab.selection_anchor = anchor_name
            .as_deref()
            .and_then(|name| next.iter().position(|candidate| candidate == name))
            .map_or(-1, |index| index as i32);
        tab.cursor = cursor_name
            .as_deref()
            .and_then(|name| next.iter().position(|candidate| candidate == name))
            .map_or(tab.selection_anchor, |index| index as i32);
        panel.replace_rows(rows);
        true
    };

    if changed {
        update_panels_ui(window, state);
        request_thumbnails(state);
        request_folder_stats(window, state);
        request_imgmeta(state);
        window.invoke_refresh_all();
    }
    changed
}

/// Is a row target the source itself, or a descendant into which
/// a source folder can't be dropped? Pure, no I/O or canonicalization.
fn paths_conflict_with_drop_target(
    sources: &[PathBuf],
    target: &Path,
    target_is_dir: bool,
) -> bool {
    sources.iter().any(|source| {
        ops::paths_equal(source, target) || (target_is_dir && ops::is_within(target, source))
    })
}

/// Lightweight validation called only when the hovered row or tab changes.
fn file_drop_target_invalid(
    state: &AppState,
    src_panel: i32,
    target_panel: i32,
    row: i32,
    tab: i32,
) -> bool {
    if let (Ok(target), Ok(tab)) = (usize::try_from(target_panel), usize::try_from(tab)) {
        return file_drop_tab_invalid(state, src_panel, target, tab);
    }
    if usize::try_from(target_panel)
        .ok()
        .and_then(|i| {
            state
                .panels
                .borrow()
                .get(i)
                .map(|p| !p.tabs.shows_listing())
        })
        .unwrap_or(false)
    {
        return true;
    }
    if let Ok(target) = usize::try_from(target_panel)
        && state
            .panels
            .borrow()
            .get(target)
            .is_some_and(|p| p.search.is_some())
        && usize::try_from(row)
            .ok()
            .and_then(|i| {
                state
                    .panels
                    .borrow()
                    .get(target)
                    .and_then(|p| p.rows_model.row_data(i))
            })
            .is_none_or(|r| !r.is_dir && !r.drop_runnable)
    {
        return true;
    }
    if src_panel < 0 || target_panel < 0 {
        return false; // external drag: paths validated on the native drop
    }
    let src = src_panel as usize;
    let target = target_panel as usize;

    // Hot path: within the same view, the target is exactly the source if its
    // row belongs to the selection. No list traversal needed.
    if src == target {
        if row < 0 {
            return false;
        }
        return state
            .panels
            .borrow()
            .get(target)
            .and_then(|panel| panel.rows_model.row_data(row as usize))
            .is_some_and(|entry| entry.selected);
    }

    let (target_path, target_is_dir) = if row >= 0 {
        let row = row as usize;
        let Some(path) = panel_path_at_row(state, target, row) else {
            return false;
        };
        (path, panel_folder_at_row(state, target, row).is_some())
    } else {
        (panel_dir(state, target), true)
    };
    if target_path.as_os_str().is_empty() {
        return false;
    }
    let sources = panel_selected_paths(state, src);
    paths_conflict_with_drop_target(&sources, &target_path, target_is_dir)
}

/// Would dropping on tab `tab` of `target_panel` do nothing, or recurse?
fn file_drop_tab_invalid(
    state: &AppState,
    src_panel: i32,
    target_panel: usize,
    tab: usize,
) -> bool {
    let Some(target) = panel_tab_dir(state, target_panel, tab) else {
        return true;
    };
    let Ok(src) = usize::try_from(src_panel) else {
        return false; // external drag: paths validated on the native drop
    };
    folder_drop_is_refused(&panel_selected_paths(state, src), &target)
}

/// A tab always names a folder, so a drop on it is refused only when every
/// dragged item already sits in that folder, as when releasing over the
/// source listing itself, or when the folder is a dragged one or lies inside
/// one. Pure, no I/O.
fn folder_drop_is_refused(sources: &[PathBuf], folder: &Path) -> bool {
    sources.is_empty()
        || sources.iter().all(|source| {
            source
                .parent()
                .is_some_and(|parent| ops::paths_equal(parent, folder))
        })
        || paths_conflict_with_drop_target(sources, folder, true)
}

/// Marks exact paths, including homonymous results from different folders.
fn apply_cut_marks<M: Model<Data = FileRow>>(model: &M, paths: &HashSet<PathBuf>) {
    let n = model.row_count();
    for i in 0..n {
        if let Some(mut row) = model.row_data(i) {
            let should = paths.contains(&row_path(&row));
            if row.cut != should {
                row.cut = should;
                model.set_row_data(i, row);
            }
        }
    }
}

/// Clears the `cut` flag on all rows (Ctrl+C after Ctrl+X, or navigation).
fn clear_cut_marks<M: Model<Data = FileRow>>(model: &M) {
    let n = model.row_count();
    for i in 0..n {
        if let Some(mut row) = model.row_data(i)
            && row.cut
        {
            row.cut = false;
            model.set_row_data(i, row);
        }
    }
}

#[cfg(test)]
mod workspace_theme_tests {
    #[test]
    fn a_shared_listing_resolves_only_the_loaded_workspaces_theme() {
        let mut metas = vec![favnyr_core::workspace::NamedWorkspaceMeta {
            id: "workspace01".into(),
            name: "Workspace 01".into(),
            views: 1,
            tabs: 1,
            saved_at: 0,
            slot: Some(1),
            pinned: false,
            theme: Some("user:theme01.toml".into()),
        }];
        let none = (None, String::new());
        assert_eq!(super::loaded_workspace_theme(None, &metas), none);
        assert_eq!(
            super::loaded_workspace_theme(Some("Workspace 02"), &metas),
            none
        );
        assert_eq!(
            super::loaded_workspace_theme(Some("Workspace 01"), &metas),
            (Some("user:theme01.toml".into()), "Workspace 01".into())
        );
        metas[0].theme = None;
        assert_eq!(
            super::loaded_workspace_theme(Some("Workspace 01"), &metas),
            none
        );
    }

    use super::{MAX_WORKSPACE_THEME_NAME, workspace_theme_label};
    use favnyr_core::i18n::Lang;
    use favnyr_core::theme::BuiltinTheme;

    /// What a row shows for the theme a workspace imposes. The identifier is
    /// read rather than looked up in the theme list, so the test also states
    /// that a row reads correctly before any scan of the themes folder.
    #[test]
    fn a_row_names_the_theme_it_imposes_within_a_bounded_width() {
        // No theme imposed, nothing shown: the row looks as it always did.
        assert_eq!(workspace_theme_label(None, Lang::En), "");

        // A built-in family reads under its translated name, the base family
        // included, whose identifier only exists as an alias. None of them is
        // ever cut, in any language: the cut exists for a file name, which has
        // no bound. A family added past this length would be caught here.
        for family in BuiltinTheme::ALL {
            for lang in Lang::all() {
                let shown = workspace_theme_label(Some(family.stored_id()), *lang);
                assert!(!shown.is_empty(), "{family:?} {lang:?}");
                assert!(!shown.ends_with('…'), "{shown}");
                assert!(shown.chars().count() <= MAX_WORKSPACE_THEME_NAME, "{shown}");
            }
        }
        assert_eq!(
            workspace_theme_label(Some(BuiltinTheme::Nord.stored_id()), Lang::En),
            "Nord"
        );
        // Translated, like every other name the interface shows.
        assert_ne!(
            workspace_theme_label(Some(BuiltinTheme::Nord.stored_id()), Lang::Ja),
            workspace_theme_label(Some(BuiltinTheme::CatppuccinMocha.stored_id()), Lang::Ja)
        );

        // A personal theme reads under its file name, without the extension.
        assert_eq!(
            workspace_theme_label(Some("user:theme01.toml"), Lang::En),
            "theme01"
        );

        // A name long enough to squeeze the workspace's own is cut, and says
        // so. Counted in characters, so a name written in a script where one
        // character is several bytes is cut where it reads, not mid-character.
        let long = format!("user:{}.toml", "o".repeat(MAX_WORKSPACE_THEME_NAME + 10));
        let shown = workspace_theme_label(Some(&long), Lang::En);
        assert_eq!(shown.chars().count(), MAX_WORKSPACE_THEME_NAME + 1);
        assert!(shown.ends_with('…'));
        let wide = format!("user:{}.toml", "あ".repeat(MAX_WORKSPACE_THEME_NAME + 10));
        let shown = workspace_theme_label(Some(&wide), Lang::Ja);
        assert_eq!(shown.chars().count(), MAX_WORKSPACE_THEME_NAME + 1);
        assert!(shown.starts_with('あ'));

        // An identifier naming nothing shows nothing rather than itself: the
        // stored value has already been filtered, this is the last guard.
        assert_eq!(workspace_theme_label(Some("builtin:unknown"), Lang::En), "");
    }
}

#[cfg(test)]
mod about_link_tests {
    use super::{SLINT_ADDRESS, about_links};

    #[test]
    fn about_links_follow_the_order_of_their_labels() {
        // A click names a link by its index, so the order is the contract
        // with the labels of the About page.
        let [release, issues, toolkit] = about_links();
        let repository = env!("CARGO_PKG_REPOSITORY").trim_end_matches('/');
        assert_eq!(release, format!("{repository}/releases/latest"));
        assert_eq!(issues, format!("{repository}/issues"));
        assert_eq!(toolkit, SLINT_ADDRESS);
        assert!(release.starts_with("https://") && issues.starts_with("https://"));
    }
}

// ---------- i18n helpers ----------

fn apply_language(window: &MainWindow, lang: Lang) {
    i18n::apply_strings(window, lang);
    // Use Windows' Simplified Chinese UI font directly instead of relying on
    // a fallback chosen for the system locale. No font data is bundled.
    window.set_interface_font_family(
        if cfg!(windows) && lang == Lang::Zh {
            "Microsoft YaHei UI"
        } else {
            ""
        }
        .into(),
    );

    let lang_labels: Vec<SharedString> = i18n::language_labels();
    let lang_idx = Lang::all().iter().position(|l| *l == lang).unwrap_or(0) as i32;
    window.set_language_labels(ModelRc::new(VecModel::from(lang_labels)));
    window.set_language_index(lang_idx);

    window.invoke_refresh_theme_labels();
    // The automatic and browse rows are translated, so the list is rebuilt
    // with them rather than left in the previous language.
    window.invoke_refresh_terminals();

    // "Default tab bar position" setting: short entries of its own, the row
    // title already naming the tab bar.
    let tabbar_labels: Vec<SharedString> = i18n::tabbar_position_labels(lang);
    window.set_tabbar_default_labels(ModelRc::new(VecModel::from(tabbar_labels)));

    // The per-panel footer is recomputed by update_panels_ui (called after
    // a language change from the on_language_changed callback).
}

// The cross-view insertion index comes from the exact gap claimed on the Slint side
// on the real geometry, then read via `drag-target-gap`.

fn home_dir() -> PathBuf {
    // Cross-platform: `$HOME` (Linux) / `%USERPROFILE%` (Windows).
    dirs::home_dir().unwrap_or_else(std::env::temp_dir)
}

/// Builds `(panels, layout, active_panel)` from a `WorkspaceState`.
/// Shared by `from_workspace` (creation) and `replace_with_workspace`
/// (in-place loading). Only empty paths fall back to the home directory.
fn build_panels(ws: WorkspaceState, group_name: &str) -> (Vec<Panel>, LayoutNode, usize) {
    let ws = ws.sanitized();
    // `sanitized()` guarantees a valid tree covering exactly the panels.
    let layout = ws.layout_tree();
    let mut panels = Vec::with_capacity(ws.panels.len());
    for ps in &ws.panels {
        let mut tabs = Vec::with_capacity(ps.tabs.len());
        for ts in &ps.tabs {
            let path = resolve_restored_path(&ts.path);
            tabs.push(Tab::restored(path, ts));
        }
        // `tabs` guaranteed non-empty (sanitized removes empty panels).
        let active = ps.active_tab.min(tabs.len() - 1);
        let mut panel = Panel::from_book(
            TabBook {
                identity: Default::default(),
                selection: Default::default(),
                focused_group: None,
                active_group: None,
                groups: ps.tab_groups.clone(),
                tabs,
                active,
            },
            ps.columns.clone(),
            ps.tab_bar_mode,
            ps.vbar_width,
        );
        panel.tab_bar_restore_mode = ps.tab_bar_restore_mode.min(2);
        panel.repair_group_names(group_name);
        panels.push(panel);
    }
    let active_panel = ws.active_panel.min(panels.len() - 1);
    (panels, layout, active_panel)
}

/// Resolves a path restored from the workspace: we KEEP the path as-is
/// (even if it isn't accessible — network drive not started, mount missing).
/// Only an empty path falls back to `$HOME`. The inaccessible tab shows a
/// "not found" banner via `refresh_listing` and refreshes automatically
/// as soon as the folder becomes accessible again.
fn resolve_restored_path(raw: &str) -> PathBuf {
    if raw.is_empty() {
        home_dir()
    } else {
        PathBuf::from(raw)
    }
}

/// Uses cached visible geometry to reveal a logical tab index. A negative
/// index steps toward the next hidden entry in the requested direction.
/// The viewport offset and extent come from the bar's Flickable.
fn tab_scroll_target(
    state: &AppState,
    panel: usize,
    idx: i32,
    forward: bool,
    viewport_x: f32,
    view_w: f32,
) -> f32 {
    let panels = state.panels.borrow();
    let Some(p) = panels.get(panel) else {
        return viewport_x;
    };
    p.tab_presentation.scroll(idx, forward, viewport_x, view_w)
}

/// Navigation destination over a panel's bar. A folded group uses its first
/// logical index as its header's address, without activating a member.
fn tab_step(state: &AppState, panel: usize, forward: bool) -> i32 {
    let panels = state.panels.borrow();
    let Some(p) = panels.get(panel) else {
        return 0;
    };
    p.tab_presentation.step(&p.tabs, forward)
}

/// Tab title from a path. Prefers the last segment; special-cased
/// for `$HOME` and the root (`/`).
///
/// $HOME → `~` on Unix (universal convention). On Windows, `~` isn't
/// a convention known to users → we let the folder's real name
/// ("firstname.lastname") show through `file_name` below.
fn tab_title(path: &Path) -> String {
    #[cfg(not(windows))]
    if let Some(home) = dirs::home_dir()
        && path == home
    {
        return "~".to_string();
    }
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        return name.to_string();
    }
    let s = path.display().to_string();
    if s.is_empty() { "/".to_string() } else { s }
}

// Tabs are embedded in each `PanelView` via `tabs: [TabInfo]`, which
// `update_panels_ui` fills in for each panel.

// ---------- Watcher notify ----------

/// Debouncing of watcher-triggered refreshes on the UI thread.
/// A single-shot timer is restarted on every event so that a
/// burst, for example during a copy or a multi-delete, produces
/// only a single listing. This coalescing is especially important over SMB.
const WATCH_DEBOUNCE_MS: u64 = 300;
thread_local! {
    static WATCH_DEBOUNCE: slint::Timer = slint::Timer::default();
}

/// Re-arms the displayed folder's watcher. Its creation and the call to `watch()`
/// run in the background, since opening a network handle can involve an
/// SMB reconnection. The `watcher_gen` generation invalidates in-flight installs:
/// only the most recent navigation can install its watcher, and an eject
/// prevents any handle from reappearing on the removed volume.
fn install_watcher(state: &AppState, window: &MainWindow, path: &Path) {
    let weak = window.as_weak();
    let path_owned = path.to_path_buf();
    let r#gen = state.watcher_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let gen_ref = state.watcher_gen.clone();
    let event_gen_ref = gen_ref.clone();
    let slot = state.watcher.clone();
    let thumb_invalidations = state.thumb_invalidations.clone();

    std::thread::spawn(move || {
        let result: notify::Result<RecommendedWatcher> = RecommendedWatcher::new(
            move |res: notify::Result<Event>| match res {
                Ok(ev) => {
                    if event_gen_ref.load(Ordering::SeqCst) != r#gen {
                        return;
                    }
                    if matches!(
                        ev.kind,
                        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_)
                    ) {
                        thumb_invalidations
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .extend(ev.paths);
                        let weak = weak.clone();
                        let event_gen_ref = event_gen_ref.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            WATCH_DEBOUNCE.with(|t| {
                                t.start(
                                    slint::TimerMode::SingleShot,
                                    Duration::from_millis(WATCH_DEBOUNCE_MS),
                                    move || {
                                        let Some(w) = weak.upgrade() else { return };
                                        if event_gen_ref.load(Ordering::SeqCst) != r#gen {
                                            return; // watcher for a folder already left
                                        }
                                        // Suspends refreshes during a tab
                                        // drag, since rebuilding the TabItems would cancel
                                        // their pointer capture. A long operation also
                                        // suspends them, to avoid re-listing on every write;
                                        // `run_heavy` calls `refresh_all` at its end.
                                        if w.get_file_drag_active() {
                                            w.set_file_drag_refresh_pending(true);
                                            return;
                                        }
                                        let busy = w.get_drag_active() || w.get_op_busy();
                                        if !busy {
                                            w.invoke_refresh();
                                        }
                                    },
                                );
                            });
                        });
                    }
                }
                Err(err) => warn!(error = %err, "watcher error"),
            },
            notify::Config::default(),
        );
        match result {
            Ok(mut w) => {
                if let Err(err) = w.watch(&path_owned, RecursiveMode::NonRecursive) {
                    warn!(error = %err, path = %path_owned.display(), "watcher watch() failed");
                } else if let Ok(mut guard) = slot.lock()
                    && gen_ref.load(Ordering::SeqCst) == r#gen
                {
                    // Replaces (and drops) the previous one HERE, on the
                    // background thread — its possible network handle doesn't block the UI.
                    *guard = Some(w);
                }
            }
            Err(err) => warn!(error = %err, "watcher creation failed"),
        }
    });
}

// ---------- Window geometry persistence ----------

fn should_persist_window_dimensions(maximized: bool, fullscreen: bool, minimized: bool) -> bool {
    !maximized && !fullscreen && !minimized
}

/// Converts the physical client size back to OS-logical units for persistence.
/// Favnyr's UI zoom changes Slint's effective scale factor, but it must not
/// change the window size saved in the global configuration.
fn persisted_logical_window_size(
    physical: (u32, u32),
    captured_os_scale: f32,
    effective_scale: f32,
) -> (u32, u32) {
    let scale = if captured_os_scale > 0.0 {
        captured_os_scale
    } else {
        // The fallback only applies if the window closes before UI zoom has
        // captured the native DPI scale during startup.
        effective_scale.max(0.01)
    };
    (
        (physical.0 as f32 / scale).round() as u32,
        (physical.1 as f32 / scale).round() as u32,
    )
}

pub fn persist_window_geometry(window: &MainWindow, state: &AppState) {
    let cfg = state.snapshot_config();
    let placement = if cfg.restore_window_position {
        state.window_placement.capture(window);
        state.window_placement.snapshot()
    } else {
        None
    };
    let native_window = window.window();
    let persist_dimensions = should_persist_window_dimensions(
        native_window.is_maximized(),
        native_window.is_fullscreen(),
        native_window.is_minimized(),
    );
    let logical_size = placement
        .as_ref()
        .map(|snapshot| snapshot.size)
        .or_else(|| {
            persist_dimensions.then(|| {
                let size = native_window.size();
                persisted_logical_window_size(
                    (size.width, size.height),
                    state.ui_base_scale.get(),
                    native_window.scale_factor(),
                )
            })
        });

    if logical_size.is_none() {
        debug!(
            maximized = native_window.is_maximized(),
            fullscreen = native_window.is_fullscreen(),
            minimized = native_window.is_minimized(),
            "preserving last normal window size"
        );
    }

    // Left panel: open state + width.
    let left_panel = window.get_left_panel();
    let sidebar_width = window.get_sidebar_width().round().max(0.0) as u32;

    let dimensions_changed = logical_size
        .map(|(w, h)| cfg.window_width != w || cfg.window_height != h)
        .unwrap_or(false);
    if dimensions_changed
        || placement
            .as_ref()
            .is_some_and(|snapshot| cfg.window_position.as_ref() != Some(&snapshot.position))
        || cfg.left_panel != left_panel
        || (sidebar_width > 0 && cfg.sidebar_width != sidebar_width)
    {
        state.persist_config(|c| {
            if let Some((w, h)) = logical_size {
                c.window_width = w;
                c.window_height = h;
            }
            if let Some(placement) = placement.as_ref() {
                c.window_position = Some(placement.position.clone());
            }
            c.left_panel = left_panel;
            if sidebar_width > 0 {
                c.sidebar_width = sidebar_width;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_failure_survives_late_progress_and_keeps_its_detail() {
        let model = VecModel::default();
        let failure = terminal_op_progress(
            1,
            OP_ERROR,
            "Failure".into(),
            "my_file.bin: access denied".into(),
            // Non-empty so the whole-row comparison below also covers the
            // folder a refused permission hands over.
            "folder01".into(),
        );
        upsert_op_row(&model, failure.clone());
        upsert_op_row(
            &model,
            OpProgress {
                id: 1,
                state: OP_RUNNING,
                detail: "50 %".into(),
                ..Default::default()
            },
        );
        assert_eq!(model.row_count(), 1);
        assert_eq!(model.row_data(0), Some(failure));
        upsert_op_row(
            &model,
            terminal_op_progress(2, OP_SUCCESS, "Done".into(), String::new(), String::new()),
        );
        assert_eq!(model.row_count(), 2);
        assert_eq!(model.row_data(1).unwrap().percent, "100 %");
    }

    #[test]
    fn view_navigation_shortcuts_share_activation_and_read_live_layout() {
        use slint::platform::{Key, WindowEvent};

        crate::test_support::run(|| {
            for rebound in [false, true] {
                let window = MainWindow::new().unwrap();
                let layout = Rc::new(RefCell::new(LayoutNode::Split {
                    dir: SplitDir::Row,
                    ratio: 0.5,
                    first: Box::new(LayoutNode::Split {
                        dir: SplitDir::Column,
                        ratio: 0.5,
                        first: Box::new(LayoutNode::Leaf { panel: 2 }),
                        second: Box::new(LayoutNode::Leaf { panel: 0 }),
                    }),
                    second: Box::new(LayoutNode::Leaf { panel: 1 }),
                }));
                let active = Rc::new(RefCell::new(2));
                install_panel_cycle(&window, layout.clone(), active.clone());
                let activations = Rc::new(Cell::new(0));
                let output = activations.clone();
                let target = active.clone();
                let weak = window.as_weak();
                window.on_panel_clicked(move |index| {
                    *target.borrow_mut() = index as usize;
                    output.set(output.get() + 1);
                    weak.upgrade().unwrap().set_active_panel_idx(index);
                });
                let overrides = if rebound {
                    [
                        ("view-next".into(), "F6".into()),
                        ("view-prev".into(), "F7".into()),
                    ]
                    .into_iter()
                    .collect()
                } else {
                    Default::default()
                };
                let keymap = shortcuts::Keymap::build(&overrides);
                window.on_match_action(move |key, control, alt, shift, _| {
                    Chord::from_event(&key, control, alt, shift)
                        .and_then(|chord| keymap.action_for(&chord))
                        .unwrap_or("")
                        .into()
                });
                window.set_active_panel_idx(2);
                window.show().unwrap();
                let press = |key: Key| {
                    let text: SharedString = key.into();
                    window
                        .window()
                        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
                    window
                        .window()
                        .dispatch_event(WindowEvent::KeyReleased { text });
                };
                let next = if rebound { Key::F6 } else { Key::Tab };
                let previous = if rebound { Key::F7 } else { Key::Backtab };
                press(next);
                assert_eq!(*active.borrow(), 1);
                press(next);
                assert_eq!(*active.borrow(), 0);
                press(next);
                assert_eq!(*active.borrow(), 2);
                press(previous);
                assert_eq!(*active.borrow(), 0);
                assert!(layout.borrow_mut().swap_views(1, 0));
                press(previous);
                assert_eq!(*active.borrow(), 2);
                press(next);
                assert_eq!(*active.borrow(), 0);
                assert_eq!(activations.get(), 6);
                window.set_exit_warning_open(true);
                press(next);
                assert_eq!(activations.get(), 6);
                window.set_exit_warning_open(false);
                *layout.borrow_mut() = LayoutNode::Leaf { panel: 0 };
                press(next);
                press(previous);
                assert_eq!(activations.get(), 6);
                window.hide().unwrap();
            }
        });
    }

    #[test]
    fn workspace_shortcut_settings_show_effective_bindings() {
        let defaults = shortcuts::Keymap::build(&Default::default());
        assert_eq!(
            workspace_slot_shortcuts_label(Lang::En, &defaults),
            "Ctrl+1, Ctrl+2..."
        );
        let overrides = [
            ("load-workspace-1".to_string(), "Alt+J".to_string()),
            ("load-workspace-2".to_string(), "Alt+K".to_string()),
            ("load-workspace-4".to_string(), String::new()),
        ]
        .into_iter()
        .collect();
        let custom = shortcuts::Keymap::build(&overrides);
        assert_eq!(
            workspace_slot_shortcuts_label(Lang::En, &custom),
            "Alt+J, Alt+K..."
        );
        let cleared = (1..=workspace::MAX_WORKSPACE_SLOT)
            .map(|slot| (format!("load-workspace-{slot}"), String::new()))
            .collect();
        let empty = shortcuts::Keymap::build(&cleared);
        assert_eq!(workspace_slot_shortcuts_label(Lang::En, &empty), "");
    }

    #[test]
    fn preference_thumbnail_zoom_preserves_restored_sizes() {
        let config = Config {
            default_thumbnail_zoom: 6,
            ..Config::default()
        };
        let tab = Tab::new(PathBuf::from("folder01"), TabDisplayDefaults::from(&config));
        assert_eq!(tab.zoom, 6);
        assert_eq!(tab.grid_zoom, Some(6));
        let mut saved = tab_to_state(&tab);
        saved.zoom = Some(3);
        saved.grid_zoom = Some(4);
        let restored = Tab::restored(PathBuf::from("folder01"), &saved);
        assert_eq!(restored.zoom, 3);
        assert_eq!(restored.grid_zoom, Some(4));
        saved.zoom = None;
        saved.grid_zoom = None;
        let legacy = Tab::restored(PathBuf::from("folder01"), &saved);
        assert_eq!(legacy.zoom, THUMB_DEFAULT_ZOOM);
        assert_eq!(legacy.grid_zoom, None);
    }

    #[test]
    fn hidden_default_applies_to_new_tabs_without_overriding_restored_tabs() {
        let config = Config {
            default_show_hidden: true,
            ..Config::default()
        };
        let tab = Tab::new(PathBuf::from("folder01"), TabDisplayDefaults::from(&config));
        assert!(tab.show_hidden);
        // A tab read back from a workspace carries its own choice, which the
        // preference for new tabs must not override.
        let saved = TabState {
            show_hidden: false,
            ..tab_to_state(&tab)
        };
        assert!(!Tab::restored(PathBuf::from("folder01"), &saved).show_hidden);
    }

    #[test]
    fn grid_default_applies_to_new_tabs_without_overriding_restored_tabs() {
        let config = Config {
            default_item_arrangement: ItemArrangement::Grid,
            default_preview_mode: false,
            ..Config::default()
        };
        let display = TabDisplayDefaults::from(&config);
        let tab = Tab::new(PathBuf::from("folder01"), display);
        assert_eq!(tab.item_arrangement, ItemArrangement::Grid);
        assert!(!tab.preview);
        assert_eq!(tab.grid_zoom, None);
        let saved = TabState {
            item_arrangement: ItemArrangement::List,
            ..tab_to_state(&tab)
        };
        assert_eq!(
            Tab::restored(PathBuf::from("folder01"), &saved).item_arrangement,
            ItemArrangement::List
        );
        let mut book = TabBook {
            identity: Default::default(),
            selection: Default::default(),
            focused_group: None,
            active_group: None,
            groups: Default::default(),
            tabs: vec![tab],
            active: 0,
        };
        let index = book.open_after_active(PathBuf::from("folder02"), display);
        assert_eq!(book.tabs[index].item_arrangement, ItemArrangement::Grid);
    }

    /// A transfer is stopped before it writes only when the destination
    /// certainly cannot hold what has to cross to it.
    #[test]
    fn a_transfer_is_refused_only_when_the_destination_cannot_hold_what_crosses() {
        let volume = |path: &str, free: u64| favnyr_core::places::Place {
            kind: favnyr_core::places::PlaceKind::Drive,
            path: PathBuf::from(path),
            name: String::new(),
            removable: false,
            hotplug: false,
            device: String::new(),
            total_bytes: free * 2,
            free_bytes: free,
        };
        let volumes = [
            volume("/", 1_000),
            volume("/media/folder01", 100),
            // Measured by nobody, a share among them.
            volume("/media/folder02", 0),
        ];
        let moved =
            |from: &str, to: &str| vec![(PathBuf::from(from), PathBuf::from(to), Placement::Free)];
        let refused = |items: &[(PathBuf, PathBuf, Placement)], sizes: &[u64], copying| {
            destination_too_small(&volumes, items, sizes, copying, Lang::En).is_some()
        };

        // A copy writes everything it carries, wherever it comes from.
        let onto_small = moved("/home/folder03/my_file.bin", "/media/folder01/my_file.bin");
        assert!(refused(&onto_small, &[500], true));
        assert!(!refused(&onto_small, &[50], true));
        // Exactly what is left still fits.
        assert!(!refused(&onto_small, &[100], true));

        // A move inside one volume renames and writes nothing.
        let inside = moved("/media/folder01/a.bin", "/media/folder01/sub/a.bin");
        assert!(!refused(&inside, &[500], false));
        // Crossing from another volume writes, so it is measured.
        assert!(refused(&onto_small, &[500], false));

        // An unmeasured destination decides nothing.
        let unmeasured = moved("/home/folder03/my_file.bin", "/media/folder02/my_file.bin");
        assert!(!refused(&unmeasured, &[u64::MAX / 2], true));

        // Only what crosses counts: the resident item is free to move.
        let mixed = vec![
            (
                PathBuf::from("/media/folder01/a.bin"),
                PathBuf::from("/media/folder01/sub/a.bin"),
                Placement::Free,
            ),
            (
                PathBuf::from("/home/folder03/b.bin"),
                PathBuf::from("/media/folder01/sub/b.bin"),
                Placement::Free,
            ),
        ];
        assert!(!refused(&mixed, &[500, 40], false));
        assert!(refused(&mixed, &[500, 140], false));
        // The same two copied write both.
        assert!(refused(&mixed, &[500, 40], true));
    }

    /// Each targeted item names the folder a tab would show: a folder is
    /// itself, a file is the folder holding it, and a folder named twice is
    /// opened once.
    #[test]
    fn a_new_tab_request_names_every_folder_of_the_selection_once() {
        let folder = crate::test_support::TestFolder::new();
        let root = folder.0.clone();
        let first = root.join("folder01");
        let second = root.join("folder02");
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
        }
        for file in [root.join("my_file.pdf"), first.join("other_file.pdf")] {
            std::fs::write(file, b"x").unwrap();
        }
        let state = AppState::new_at(Config::default(), root.clone(), 0);

        assert_eq!(
            new_tab_targets(&state, &[first.clone(), second.clone()]),
            [first.clone(), second]
        );
        assert_eq!(
            new_tab_targets(
                &state,
                &[root.join("my_file.pdf"), first.join("other_file.pdf")]
            ),
            [root.clone(), first.clone()]
        );
        assert_eq!(
            new_tab_targets(
                &state,
                &[first.clone(), root.join("my_file.pdf"), first.clone()]
            ),
            [first, root.clone()]
        );
        // Nothing targeted leaves the folder in view as the only answer.
        assert_eq!(new_tab_targets(&state, &[]), [root]);
    }

    #[test]
    fn grid_selection_reuses_replace_add_and_subtract_semantics() {
        let grid = GridLayout {
            columns: 3,
            cell_width: 80.0,
            cell_height: 120.0,
            gap: 10.0,
            left: 30.0,
            top: 5.0,
        };
        let model = VecModel::from(vec![FileRow::default(); 8]);
        let base: Vec<_> = (0..8).map(|index| index == 0 || index == 5).collect();
        let selection = grid.selection(8, 125.0, 10.0, 195.0, 380.0);
        for (mode, expected) in [
            (0, vec![1, 4, 7]),
            (1, vec![0, 1, 4, 5, 7]),
            (2, vec![0, 5]),
        ] {
            let count =
                selection_apply_membership(&model, mode, &base, |index| selection.contains(index));
            assert_eq!(count as usize, expected.len());
            assert_eq!(
                (0..8)
                    .filter(|&index| model.row_data(index).unwrap().selected)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn grid_manual_gaps_feed_the_same_stable_reorder_as_lists() {
        let grid = GridLayout {
            columns: 3,
            cell_width: 80.0,
            cell_height: 120.0,
            gap: 10.0,
            left: 30.0,
            top: 5.0,
        };
        let names: Vec<_> = (0..8).map(|index| format!("file{index:02}")).collect();
        let selected = HashSet::from([names[0].clone(), names[2].clone()]);
        let gap = grid.insertion_gap(8, 35.0, 140.0, false).unwrap();
        let moved = move_selected_names(&names, &selected, gap).unwrap();
        assert_eq!(
            moved,
            [1, 0, 2, 3, 4, 5, 6, 7].map(|index| names[index].clone())
        );
        let tail = grid.insertion_gap(8, 250.0, 300.0, false).unwrap();
        let moved = move_selected_names(&names, &selected, tail).unwrap();
        assert_eq!(
            moved,
            [1, 3, 4, 5, 6, 7, 0, 2].map(|index| names[index].clone())
        );
        assert!(move_selected_names(&names, &HashSet::from([names[3].clone()]), gap).is_none());
    }

    #[test]
    fn grid_zoom_preserves_preview_list_size_and_item_identity() {
        let config = Config {
            default_item_arrangement: ItemArrangement::Grid,
            default_preview_mode: false,
            ..Config::default()
        };
        let mut panel = Panel::with_mode(
            PathBuf::from("folder01"),
            columns::default_columns(),
            0,
            TabDisplayDefaults::from(&config),
        );
        let grid = GridLayout::fit(550.0, grid_image_size(GRID_DEFAULT_ZOOM), 13.0, 0.0, 30.0);
        // A width-only resize can preserve the current grid while changing
        // how many columns fit at the next zoom level.
        let width = 590.0;
        assert_eq!(
            grid,
            GridLayout::fit(width, grid_image_size(GRID_DEFAULT_ZOOM), 13.0, 0.0, 30.0)
        );
        panel.item_grid.set(Some(grid));
        panel.viewport_top.set(600.0);
        panel.viewport_height.set(400.0);
        let mut rows = vec![FileRow::default(); 300];
        layout_rows(&mut rows, 0, true, 0);
        panel.replace_rows(rows);
        let model = panel.rows_model.clone();
        let revision = panel.rows_revision.get();
        let pointer = (180.0, 30.0);
        let anchor = SectionedGrid::flat(grid)
            .capture_anchor(300, 600.0, 400.0, pointer, None)
            .unwrap();
        let top = zoom_grid(&mut panel, &config, 1, 600.0, width, 400.0, pointer);
        let tab = &panel.tabs.tabs[0];
        assert_eq!(tab.grid_zoom, Some(GRID_DEFAULT_ZOOM + 1));
        assert_eq!(tab.zoom, 0);
        assert!(!tab.preview);
        assert!(Rc::ptr_eq(&model, &panel.rows_model));
        assert_eq!(panel.rows_revision.get(), revision);
        assert_eq!(panel.item_grid.get().unwrap().columns, 4);
        let rect = panel.item_grid.get().unwrap().rect(anchor.index);
        assert!((rect.top + rect.height * anchor.fraction - top - anchor.viewport_y).abs() < 0.01);
    }

    #[test]
    fn grid_render_window_is_bounded_and_skips_invisible_image_columns() {
        let config = Config {
            default_item_arrangement: ItemArrangement::Grid,
            ..Config::default()
        };
        let mut panel = Panel::with_mode(
            PathBuf::from("folder01"),
            columns::default_columns(),
            0,
            TabDisplayDefaults::from(&config),
        );
        for column in &mut panel.columns {
            column.visible = true;
        }
        assert!(!panel_shows_imgmeta(&panel));
        panel
            .item_grid
            .set(Some(GridLayout::fit(600.0, 88.0, 13.0, 0.0, 30.0)));
        panel.viewport_top.set(25_000.0);
        panel.viewport_height.set(400.0);
        let mut rows = vec![FileRow::default(); 10_000];
        layout_rows(&mut rows, 2, true, 0);
        panel.replace_rows(rows);
        let expected = panel
            .item_grid
            .get()
            .unwrap()
            .bands(10_000)
            .render_range(25_000.0, 400.0);
        assert_eq!(panel.rendered_rows_model.row_count(), expected.len());
        assert!(expected.len() < 50);
        assert_eq!(
            panel.rendered_rows_model.row_data(0).unwrap().model_index,
            expected.start as i32
        );
        panel.tabs.tabs[0].item_arrangement = ItemArrangement::List;
        assert!(panel_shows_imgmeta(&panel));
    }

    #[test]
    fn file_error_categories_survive_context_without_inspecting_paths() {
        let error = anyhow::Error::new(favnyr_core::error::Error::Operation {
            message: "file operation failed".into(),
            source: Box::new(favnyr_core::error::Error::Io(
                std::io::ErrorKind::PermissionDenied.into(),
            )),
        })
        .context("copy failed");
        assert_eq!(
            file_error_kind(error.as_ref()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
        assert_eq!(
            file_error_kind(&std::io::Error::from(std::io::ErrorKind::StorageFull)),
            Some(std::io::ErrorKind::StorageFull)
        );
        assert_eq!(
            file_error_kind(anyhow::anyhow!("unclassified failure").as_ref()),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_shortcut_failure_keeps_its_hresult_through_context() {
        let error = anyhow::Error::new(windows::core::Error::from_hresult(windows::core::HRESULT(
            0x8007_0005_u32 as i32,
        )))
        .context("Save .lnk");
        assert_eq!(
            file_error_kind(error.as_ref()),
            Some(std::io::ErrorKind::PermissionDenied)
        );
    }

    /// Stand-in for the user's per-extension defaults.
    fn opener_for(ext: &str) -> Option<String> {
        match ext {
            "txt" | "md" => Some("editor".to_string()),
            "png" => Some("viewer".to_string()),
            _ => None,
        }
    }

    fn files(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| PathBuf::from("/somewhere").join(n))
            .collect()
    }

    /// Files sharing an application are handed over together, so an editor
    /// opens ONE window holding all of them.
    #[test]
    fn plan_open_groups_files_that_share_an_application() {
        let plan = plan_open(&files(&["a.txt", "b.txt", "c.md"]), opener_for);
        assert_eq!(
            plan,
            vec![Launch::Opener {
                id: "editor".to_string(),
                paths: files(&["a.txt", "b.txt", "c.md"]),
            }]
        );
    }

    /// Each file is resolved by ITS OWN extension: a text file and a picture
    /// chosen together reach two applications, not the first one's twice.
    #[test]
    fn plan_open_sends_each_kind_to_its_own_application() {
        let plan = plan_open(&files(&["a.txt", "b.png"]), opener_for);
        assert_eq!(
            plan,
            vec![
                Launch::Opener {
                    id: "editor".to_string(),
                    paths: files(&["a.txt"]),
                },
                Launch::Opener {
                    id: "viewer".to_string(),
                    paths: files(&["b.png"]),
                },
            ]
        );
    }

    /// No default of its own → the system opens it, one launch per file. This
    /// is what makes a selection of plain text files start as many editors.
    #[test]
    fn plan_open_hands_unclaimed_files_to_the_system_one_by_one() {
        let plan = plan_open(&files(&["a.log", "b.log"]), opener_for);
        assert_eq!(
            plan,
            vec![
                Launch::System(PathBuf::from("/somewhere/a.log")),
                Launch::System(PathBuf::from("/somewhere/b.log")),
            ]
        );
    }

    /// A group appears where its FIRST file did, so what opens first is what
    /// the user sees first in the list.
    #[test]
    fn plan_open_keeps_the_selection_order() {
        let plan = plan_open(&files(&["a.png", "b.log", "c.png"]), opener_for);
        assert_eq!(
            plan,
            vec![
                Launch::Opener {
                    id: "viewer".to_string(),
                    paths: files(&["a.png", "c.png"]),
                },
                Launch::System(PathBuf::from("/somewhere/b.log")),
            ]
        );
    }

    /// A file with no extension has no default to look up, and is opened the
    /// ordinary way rather than dropped.
    #[test]
    fn plan_open_covers_a_file_without_extension() {
        let plan = plan_open(&files(&["README"]), opener_for);
        assert_eq!(
            plan,
            vec![Launch::System(PathBuf::from("/somewhere/README"))]
        );
    }

    #[test]
    fn monochrome_shell_icon_detection() {
        // Monochrome glyph (grey, opaque) → should be re-tinted.
        let mono = vec![40, 40, 40, 255, 200, 200, 200, 255];
        assert!(shell_icon_monochrome(&Some((mono, 2, 1))));
        // Coloured icon (one saturated red pixel) → left intact.
        let color = vec![220, 20, 20, 255, 30, 30, 30, 255];
        assert!(!shell_icon_monochrome(&Some((color, 2, 1))));
        // Fully transparent / empty → no tint (nothing to colour).
        let empty = vec![10, 10, 10, 0, 200, 200, 200, 10];
        assert!(!shell_icon_monochrome(&Some((empty, 2, 1))));
        assert!(!shell_icon_monochrome(&None));
    }

    #[test]
    fn a_split_heading_keeps_the_space_that_touches_the_name() {
        // English puts the name at the start of one wording and in the middle
        // of the other: both edges have to hold their space.
        assert_eq!(nbsp_towards_name("Paste ", true), "Paste\u{a0}");
        assert_eq!(
            nbsp_towards_name(" already exists here", false),
            "\u{a0}already exists here"
        );
        // Nothing to hold: the name opens the sentence, or the language writes
        // no space beside it.
        assert_eq!(nbsp_towards_name("", true), "");
        assert_eq!(
            nbsp_towards_name("は既にここにあります", false),
            "は既にここにあります"
        );
        // A space that does not touch the name stays an ordinary one.
        assert_eq!(nbsp_towards_name("Coller sous ", true), "Coller sous\u{a0}");
    }

    #[test]
    fn the_running_title_names_the_item_being_handled() {
        let labels = OpLabels {
            running: "Copying {name}…".to_string(),
            scanning: String::new(),
            done: String::new(),
            cancelled: String::new(),
            errors: String::new(),
            items: String::new(),
        };
        assert_eq!(
            labels.running_for(Path::new("/dir/folder01")),
            "Copying folder01…"
        );
        // A root has no name of its own; the path itself still says something.
        assert_eq!(labels.running_for(Path::new("/")), "Copying /…");
        // A wording without the placeholder is left exactly as it is rather
        // than losing its own text.
        let plain = OpLabels {
            running: "Copying…".to_string(),
            ..labels
        };
        assert_eq!(plain.running_for(Path::new("/dir/my_file.pdf")), "Copying…");
    }

    fn op_handle(cancel: Option<Arc<AtomicBool>>) -> OpHandle {
        OpHandle {
            cancel,
            pending_focus: Vec::new(),
            targets: Vec::new(),
            sources: Vec::new(),
            thumbnail_invalidations: Vec::new(),
            transient_cleanup: None,
            manual_insertion: None,
            completed_targets: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn op_handle_writing(targets: &[&str]) -> OpHandle {
        OpHandle {
            cancel: None,
            pending_focus: Vec::new(),
            targets: targets.iter().map(PathBuf::from).collect(),
            sources: Vec::new(),
            thumbnail_invalidations: Vec::new(),
            transient_cleanup: None,
            manual_insertion: None,
            completed_targets: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[test]
    fn op_registry_tracks_each_operation_under_its_own_id() {
        let ops = OpRegistry::default();
        assert!(!ops.in_flight());

        let first = ops.register(op_handle(None));
        let second = ops.register(op_handle(None));
        assert_ne!(first, second, "ids must distinguish concurrent operations");
        assert!(ops.in_flight());

        // Finishing one leaves the other running.
        assert!(ops.finish(first).is_some());
        assert!(ops.in_flight());
        assert!(ops.finish(second).is_some());
        assert!(!ops.in_flight());
    }

    #[test]
    fn op_registry_ignores_a_completion_delivered_twice() {
        let ops = OpRegistry::default();
        let id = ops.register(op_handle(None));
        assert!(ops.finish(id).is_some());
        // A second delivery must not release an unrelated operation.
        let other = ops.register(op_handle(None));
        assert!(ops.finish(id).is_none());
        assert!(ops.in_flight());
        assert!(ops.finish(other).is_some());
    }

    #[test]
    fn op_registry_returns_the_focus_targets_of_that_operation_only() {
        let ops = OpRegistry::default();
        let pasted = ["/tmp/copied.txt", "/tmp/replaced.txt"];
        let with_focus = ops.register(OpHandle {
            cancel: None,
            pending_focus: pasted.iter().map(PathBuf::from).collect(),
            targets: Vec::new(),
            sources: Vec::new(),
            thumbnail_invalidations: Vec::new(),
            transient_cleanup: None,
            manual_insertion: None,
            completed_targets: Arc::new(Mutex::new(Vec::new())),
        });
        let without = ops.register(op_handle(None));

        assert_eq!(
            ops.finish(without).map(|h| h.pending_focus),
            Some(Vec::new())
        );
        // Every target comes back, in the order it was pasted: the first is
        // scrolled to and all of them are selected.
        assert_eq!(
            ops.finish(with_focus).map(|h| h.pending_focus),
            Some(pasted.iter().map(PathBuf::from).collect::<Vec<_>>())
        );
    }

    #[test]
    fn a_running_operation_holds_its_destinations_until_it_ends() {
        let ops = OpRegistry::default();
        let copying = ops.register(op_handle_writing(&["/dst/photo.jpg", "/dst/notes.txt"]));

        // Claimed from the start — well before the files exist on disk, which is
        // exactly when a second paste would otherwise pick the same name.
        assert!(ops.is_reserved(Path::new("/dst/photo.jpg")));
        assert!(ops.is_reserved(Path::new("/dst/notes.txt")));
        assert!(!ops.is_reserved(Path::new("/dst/other.jpg")));

        // Released together with the operation, so the names free up again.
        assert!(ops.finish(copying).is_some());
        assert!(!ops.is_reserved(Path::new("/dst/photo.jpg")));
        assert!(!ops.is_reserved(Path::new("/dst/notes.txt")));
    }

    #[test]
    fn concurrent_operations_release_only_their_own_destinations() {
        let ops = OpRegistry::default();
        let first = ops.register(op_handle_writing(&["/dst/a.txt"]));
        let _second = ops.register(op_handle_writing(&["/dst/b.txt"]));

        assert!(ops.finish(first).is_some());
        assert!(!ops.is_reserved(Path::new("/dst/a.txt")));
        // The operation still running keeps its own claim.
        assert!(ops.is_reserved(Path::new("/dst/b.txt")));
    }

    #[test]
    fn a_rename_waits_only_for_the_operations_working_where_it_would() {
        let ops = OpRegistry::default();
        assert!(!ops.touches(&[PathBuf::from("/folder01/my_file.pdf")]));
        let moving = ops.register(OpHandle {
            sources: vec![PathBuf::from("/folder01/folder02")],
            ..op_handle_writing(&["/folder03/folder02"])
        });
        let touches = |path: &str| ops.touches(&[PathBuf::from(path)]);
        // The item moved, an item inside it, the folder holding it, and the
        // destination with what lands inside it.
        assert!(touches("/folder01/folder02"));
        assert!(touches("/folder01/folder02/my_file.pdf"));
        assert!(touches("/folder01"));
        assert!(touches("/folder03/folder02/my_file.pdf"));
        assert!(touches("/folder03"));
        // A sibling or another folder is free, even in a long list.
        assert!(!touches("/folder01/folder04"));
        assert!(!touches("/folder05/my_file.pdf"));
        assert!(!ops.touches(&[
            PathBuf::from("/folder05/my_file.pdf"),
            PathBuf::from("/folder01/folder02-copy"),
        ]));
        assert!(ops.touches(&[
            PathBuf::from("/folder05/my_file.pdf"),
            PathBuf::from("/folder01/folder02/my_file.pdf"),
        ]));
        // Windows folds case, as it does for reservations.
        #[cfg(windows)]
        assert!(touches("/FOLDER01/Folder02"));
        assert!(ops.finish(moving).is_some());
        assert!(!touches("/folder01/folder02"));
    }

    #[test]
    fn a_deletion_claims_nothing_since_it_writes_nowhere() {
        let ops = OpRegistry::default();
        let deleting = ops.register(op_handle(None));
        assert!(ops.in_flight());
        assert!(!ops.is_reserved(Path::new("/dst/anything")));
        assert!(ops.finish(deleting).is_some());
    }

    #[test]
    fn a_free_name_steps_over_the_destination_of_a_running_operation() {
        let ops = OpRegistry::default();
        // Nothing exists on disk here, so only the reservation can push the
        // name forward — a plain `exists()` check would hand back the same path.
        let taken_path = std::env::temp_dir().join("favnyr-op-reservation-test.txt");
        ops.register(op_handle_writing(&[taken_path.to_str().unwrap()]));

        let picked = ops::unique_sibling_where(&taken_path, |p| p.exists() || ops.is_reserved(p));
        assert_ne!(picked, taken_path, "must not reuse a claimed destination");
        assert_eq!(picked.parent(), taken_path.parent());
    }

    #[test]
    fn the_extension_field_accepts_the_spellings_users_actually_type() {
        // Plain, dotted and shell-style all reach the same stored form. The
        // shell one used to be kept verbatim and matched nothing, so the entry
        // silently disappeared from the menu.
        assert_eq!(parse_exts("zip"), ["zip"]);
        assert_eq!(parse_exts(".zip"), ["zip"]);
        assert_eq!(parse_exts("*.zip"), ["zip"]);
        assert_eq!(parse_exts("ZIP"), ["zip"]);
        // A lone star is the wildcard and must survive untouched.
        assert_eq!(parse_exts("*"), [openers::CTX_EXT_ALL]);
        // Mixed list, separators and spacing.
        assert_eq!(parse_exts("*.zip, .rar ; 7z"), ["zip", "rar", "7z"]);
        assert!(parse_exts("   ").is_empty());
    }

    #[test]
    fn the_context_entry_filter_only_narrows_files_and_needs_every_one_to_match() {
        let archive_only = openers::Opener {
            id: "x".into(),
            label: "Extract".into(),
            program: "7z".into(),
            assoc: None,
            icon: openers::OpenerIcon::None,
            archive_dialog: false,
            args: vec![],
            default_exts: vec![],
            default_no_ext: false,
            used_exts: vec![],
            use_count: 0,
            last_used: 0,
            elevated: false,
            ctx_menu: openers::CTX_FILE,
            ctx_exts: vec!["zip".into(), "7z".into()],
        };
        let zip = PathBuf::from("/tmp/a.zip");
        let txt = PathBuf::from("/tmp/a.txt");

        assert!(ctx_entry_applies(
            &archive_only,
            openers::CTX_FILE,
            std::slice::from_ref(&zip)
        ));
        assert!(!ctx_entry_applies(
            &archive_only,
            openers::CTX_FILE,
            std::slice::from_ref(&txt)
        ));
        // A mixed selection hides it: the command would run on the odd one out
        // and fail there.
        assert!(!ctx_entry_applies(
            &archive_only,
            openers::CTX_FILE,
            &[zip.clone(), txt.clone()]
        ));

        // Folders and the view background have no extension — never filtered.
        assert!(ctx_entry_applies(
            &archive_only,
            openers::CTX_DIR,
            std::slice::from_ref(&txt)
        ));
        assert!(ctx_entry_applies(
            &archive_only,
            openers::CTX_BACKGROUND,
            &[]
        ));

        // An unrestricted command shows up on anything, as before.
        let anything = openers::Opener {
            ctx_exts: vec![],
            ..archive_only.clone()
        };
        assert!(ctx_entry_applies(&anything, openers::CTX_FILE, &[txt]));
    }

    #[test]
    fn extract_recipes_are_limited_to_archives_and_the_others_are_not() {
        for r in RECIPES {
            let extracts = r.label_key.starts_with("ow_recipe_extract");
            if extracts {
                assert_eq!(
                    r.ctx_exts,
                    rfs::ARCHIVE_EXTENSIONS,
                    "{} should only show on archives",
                    r.label_key
                );
            } else {
                assert_eq!(
                    r.ctx_exts,
                    [openers::CTX_EXT_ALL],
                    "{} should show on every file",
                    r.label_key
                );
            }
        }
        // The filter is only consulted for the FILE entry, so a recipe that
        // narrows extensions without claiming that menu would be inert.
        for r in RECIPES
            .iter()
            .filter(|r| r.ctx_exts != [openers::CTX_EXT_ALL])
        {
            assert!(
                r.ctx & openers::CTX_FILE != 0,
                "{} restricts extensions but is not pinned to files",
                r.label_key
            );
        }
    }

    #[test]
    fn every_recipe_has_one_of_the_four_builtin_icon_families() {
        let mut kinds = std::collections::BTreeSet::new();
        for recipe in RECIPES {
            assert_ne!(recipe.icon, openers::OpenerIcon::None);
            kinds.insert(recipe.icon.as_i32());
        }
        assert_eq!(kinds, [1, 2, 3, 4].into_iter().collect());
    }

    #[test]
    fn every_recipe_is_translated_and_expresses_its_intended_mode() {
        // Actions that must cover the whole selection in a single run; every
        // other one runs per selected item.
        const RUN_ONCE: &[&str] = &[
            "archive_compress_to",
            "ow_recipe_compress_targz",
            "ow_recipe_share_bluetooth",
        ];

        for r in RECIPES {
            // A recipe whose label falls back to its own key would show the raw
            // key in the settings. Its visible label must remain exactly the
            // translated action in every bundled language: the icon identifies
            // the tool, so adding a textual prefix would be redundant.
            // Driven by `Lang::all()`: a hardcoded list is how a newly
            // added language slips past this check.
            for &lang in Lang::all() {
                let action = i18n::tr(lang, r.label_key);
                assert_ne!(action, r.label_key, "missing translation: {}", r.label_key);
                assert_eq!(r.label(lang), action);
            }
            assert!(r.ctx != 0, "a recipe nobody can reach: {}", r.label_key);
            assert!(
                !r.programs.is_empty(),
                "a recipe with no program can never appear: {}",
                r.label_key
            );

            // Each recipe must land in the mode it was written for; the args
            // alone decide that, so a typo would silently flip it.
            let o = openers::Opener {
                id: String::new(),
                label: String::new(),
                program: r.programs[0].into(),
                assoc: None,
                // Simulates an opener saved before recipe icons were persisted.
                icon: openers::OpenerIcon::None,
                archive_dialog: false,
                args: split_args(r.args),
                default_exts: Vec::new(),
                default_no_ext: false,
                used_exts: Vec::new(),
                use_count: 0,
                last_used: 0,
                elevated: false,
                ctx_menu: r.ctx,
                ctx_exts: Vec::new(),
            };
            assert_eq!(effective_opener_icon(&o), r.icon);
            if RUN_ONCE.contains(&r.label_key) {
                assert!(o.expands_list(), "{} must run once", r.label_key);
            } else {
                assert!(
                    !o.expands_list() && o.has_tag(),
                    "{} must run once per selected item",
                    r.label_key
                );
            }
            // No recipe may fall through to the historical mode that silently
            // appends every path at the end — each states what it wants.
            assert!(
                o.expands_list() || o.has_tag(),
                "{} would fall back to appending paths blindly",
                r.label_key
            );
        }

        // One action key is shared by several tools ("Extract here" serves 7z
        // and tar). They must agree on the mode, otherwise the same wording
        // would behave differently depending on which chip was picked.
        for r in RECIPES {
            for other in RECIPES.iter().filter(|o| o.label_key == r.label_key) {
                assert_eq!(
                    split_args(r.args).iter().any(|a| a == openers::LIST_TAG),
                    split_args(other.args)
                        .iter()
                        .any(|a| a == openers::LIST_TAG),
                    "{} runs differently for {} and {}",
                    r.label_key,
                    r.tool,
                    other.tool
                );
            }
        }
    }

    #[test]
    fn the_preview_states_how_many_processes_will_start() {
        let en = Lang::En;
        // No tag: one process receives the whole selection, whatever its size.
        assert_eq!(run_count_text(en, false, 5), "Will run once");
        // A tag makes it one process per item — the rule this line exists to expose.
        assert!(run_count_text(en, true, 3).contains('3'));
        assert_eq!(run_count_text(en, true, 1), "Will run once");
        // Nothing selected (from Settings): state the rule, not a count of zero.
        assert_eq!(
            run_count_text(en, true, 0),
            "Runs once per selected item",
            "an empty selection must not read as 'will run 0 times'"
        );
    }

    #[test]
    fn quoted_arguments_survive_the_split_and_stay_one_argument() {
        // The plain case is unchanged.
        assert_eq!(
            split_args("a {dir}/x.7z {file}"),
            ["a", "{dir}/x.7z", "{file}"]
        );
        // Quotes group a run: without this, an archive name containing a space
        // reached the program as two mangled arguments.
        assert_eq!(
            split_args(r#"a "{dir}/My Archive.7z" {file}"#),
            ["a", "{dir}/My Archive.7z", "{file}"]
        );
        // Single quotes work too, and may open mid-argument.
        assert_eq!(split_args("-o'My Folder'"), ["-oMy Folder"]);
        assert_eq!(split_args(r#"--out="a b" c"#), ["--out=a b", "c"]);
        // A quote of the other kind inside a quoted run is literal.
        assert_eq!(split_args(r#""it's here""#), ["it's here"]);
        // Unbalanced input is tolerated: the field is unbalanced while typing.
        assert_eq!(split_args(r#"a "unterminated"#), ["a", "unterminated"]);
        // Runs of whitespace collapse, and an empty field yields no argument.
        assert_eq!(split_args("  a   b  "), ["a", "b"]);
        assert!(split_args("   ").is_empty());
        // An explicitly empty argument is preserved.
        assert_eq!(split_args(r#"a "" b"#), ["a", "", "b"]);
    }

    /// Reopening a saved command must not change what it runs. The arguments
    /// are stored split, so putting them back in the field means writing a
    /// command line again — and a plain join silently turned one quoted path
    /// into as many arguments as it had spaces.
    #[test]
    fn an_argument_list_survives_the_trip_through_the_field() {
        let cases: Vec<Vec<String>> = vec![
            // The case that broke: a wrapper taking a quoted path with spaces,
            // then the file.
            vec!["run".into(), "folder 01/my app.exe".into(), "{file}".into()],
            // A tag standing alone must stay alone, or the command stops
            // running once for the whole selection.
            vec!["a".into(), "{dir}/{dirname}.7z".into(), "{files}".into()],
            // Each quote character on its own, then both at once — the last
            // one cannot be wrapped and takes the piecewise path.
            vec!["it's here".into()],
            vec![r#"say "hi""#.into()],
            vec![r#"it's "quoted" here"#.into()],
            // An empty argument is a real argument.
            vec!["a".into(), String::new(), "b".into()],
            vec!["plain".into()],
        ];
        for args in cases {
            assert_eq!(
                split_args(&join_args(&args)),
                args,
                "round trip changed {args:?} (written as {:?})",
                join_args(&args)
            );
        }
    }

    /// The common cases stay readable: quoting only what needs it is what
    /// makes the field editable by hand afterwards.
    #[test]
    fn quoting_is_added_only_where_it_is_needed() {
        assert_eq!(join_args(&["a".into(), "b".into()]), "a b");
        assert_eq!(join_args(&["{file}".into()]), "{file}");
        assert_eq!(join_args(&["b c".into()]), r#""b c""#);
        assert_eq!(join_args(&["it's".into()]), r#""it's""#);
        assert_eq!(join_args(&[r#"say "hi""#.into()]), r#"'say "hi"'"#);
    }

    #[test]
    fn the_preview_keeps_argument_boundaries_visible() {
        // A single path containing spaces must not read as two arguments.
        let argv = vec![
            "a".to_string(),
            "/tmp/My Archive.7z".to_string(),
            "/tmp/x.txt".to_string(),
        ];
        assert_eq!(display_argv(&argv), r#"a "/tmp/My Archive.7z" /tmp/x.txt"#);
        // Nothing is quoted when nothing needs it.
        assert_eq!(display_argv(&["a".into(), "b".into()]), "a b");
    }

    #[test]
    fn a_batch_never_sends_two_items_to_the_same_destination() {
        // `x` and `x - Copy01` both reduce to the base `x`, so picking their
        // names independently hands both `x - Copy02` — one result would
        // overwrite the other. Nothing exists on disk here, so only the
        // batch's own bookkeeping can separate them.
        let dir = std::env::temp_dir().join("favnyr-batch-target-test");
        let sources = vec![dir.join("notes.txt"), dir.join("notes - Copy01.txt")];

        let picked = plan_unique_targets(&sources, |_| false);
        assert_eq!(picked.len(), 2);
        assert_ne!(
            picked[0], picked[1],
            "two items of one batch must not share a destination"
        );

        // Names already spoken for are stepped over as well.
        let blocked = plan_unique_targets(&sources[..1], |p| {
            p.file_name().is_some_and(|n| n == "notes.txt")
        });
        assert_ne!(blocked[0], sources[0]);
    }

    #[test]
    fn a_reservation_only_takes_a_name_that_was_otherwise_free() {
        use EntryNameAvailability as A;
        // Nothing on disk, but a running operation will write there.
        assert_eq!(with_reservation(A::Available, true), A::Reserved);
        assert_eq!(with_reservation(A::Available, false), A::Available);
        // A real entry keeps its own kind: it is what the dialogs report on,
        // and masking it would hide the "replace this file" choice.
        assert_eq!(
            with_reservation(A::ExistingNonDirectory, true),
            A::ExistingNonDirectory
        );
        assert_eq!(
            with_reservation(A::ExistingDirectory, true),
            A::ExistingDirectory
        );
        // A syntactically invalid name stays invalid whatever is reserved.
        assert_eq!(with_reservation(A::Invalid, true), A::Invalid);
    }

    #[test]
    fn renaming_onto_a_reserved_name_never_offers_force_replace() {
        use RenameNameStatus as R;
        // No entry exists there to replace, and the running operation would
        // overwrite the renamed item as soon as it reached that path.
        assert_eq!(rename_with_reservation(R::Valid, true), R::Conflict);
        assert_eq!(rename_with_reservation(R::Valid, false), R::Valid);
        // A real file conflict keeps offering the replace route.
        assert_eq!(
            rename_with_reservation(R::ReplaceableFile, false),
            R::ReplaceableFile
        );
        assert_eq!(rename_with_reservation(R::Invalid, true), R::Invalid);
    }

    #[test]
    fn toast_stack_summarises_only_what_it_cannot_show() {
        // Up to the cap every operation gets its own card, so no chip.
        assert_eq!(hidden_toast_count(0), 0);
        assert_eq!(hidden_toast_count(MAX_VISIBLE_TOASTS), 0);
        // Past it, the chip accounts for exactly the ones left out.
        assert_eq!(hidden_toast_count(MAX_VISIBLE_TOASTS + 1), 1);
        assert_eq!(hidden_toast_count(MAX_VISIBLE_TOASTS + 7), 7);
    }

    #[test]
    fn op_registry_cancels_only_the_targeted_operation() {
        let ops = OpRegistry::default();
        let first_flag = Arc::new(AtomicBool::new(false));
        let second_flag = Arc::new(AtomicBool::new(false));
        let first = ops.register(op_handle(Some(first_flag.clone())));
        let _second = ops.register(op_handle(Some(second_flag.clone())));

        ops.cancel(first);
        assert!(first_flag.load(Ordering::Relaxed));
        assert!(!second_flag.load(Ordering::Relaxed));

        // An unknown id, and an operation without a cancel flag, are no-ops.
        ops.cancel(first + 1000);
        let uninterruptible = ops.register(op_handle(None));
        ops.cancel(uninterruptible);
        assert!(!second_flag.load(Ordering::Relaxed));
    }

    #[test]
    fn cancelling_all_operations_keeps_them_registered_until_completion() {
        let ops = OpRegistry::default();
        let first_flag = Arc::new(AtomicBool::new(false));
        let second_flag = Arc::new(AtomicBool::new(false));
        let first = ops.register(op_handle(Some(first_flag.clone())));
        let second = ops.register(op_handle(Some(second_flag.clone())));
        let uninterruptible = ops.register(op_handle(None));
        ops.cancel_all();
        assert!(first_flag.load(Ordering::Relaxed));
        assert!(second_flag.load(Ordering::Relaxed));
        assert!(ops.in_flight());
        ops.finish(first);
        ops.finish(second);
        assert!(ops.in_flight());
        ops.finish(uninterruptible);
        assert!(!ops.in_flight());
    }

    #[test]
    #[cfg(windows)]
    fn image_gallery_is_windows_only_and_image_only() {
        assert!(should_try_image_gallery("jpg"));
        assert!(should_try_image_gallery("PNG"));
        assert!(!should_try_image_gallery("txt"));
        assert!(!should_try_image_gallery("mp4"));
    }

    #[test]
    fn contextual_open_and_duplicate_share_adjacent_tab_insertion() {
        let mut book = TabBook {
            identity: Default::default(),
            selection: Default::default(),
            focused_group: None,
            active_group: None,
            groups: Default::default(),
            tabs: vec![Tab::new(PathBuf::from("A"), false)],
            active: 0,
        };
        book.open(PathBuf::from("B"), false);
        book.open(PathBuf::from("C"), false);
        assert!(book.select(0));

        let opened = book.open_after_active(PathBuf::from("X"), false);
        assert_eq!(opened, 1);
        assert_eq!(book.active, 1);
        assert_eq!(
            book.tabs
                .iter()
                .map(|tab| tab.current_path.as_path())
                .collect::<Vec<_>>(),
            ["A", "X", "B", "C"].map(Path::new)
        );

        assert!(book.duplicate(2));
        assert_eq!(book.active, 3);
        assert_eq!(
            book.tabs
                .iter()
                .map(|tab| tab.current_path.as_path())
                .collect::<Vec<_>>(),
            ["A", "X", "B", "B", "C"].map(Path::new)
        );
    }

    #[test]
    fn an_external_location_is_inserted_at_the_claimed_tab_gap() {
        let mut book = TabBook {
            identity: Default::default(),
            selection: Default::default(),
            focused_group: None,
            active_group: None,
            groups: Default::default(),
            tabs: vec![Tab::new(PathBuf::from("A"), false)],
            active: 0,
        };
        book.open(PathBuf::from("C"), false);

        let inserted = book.insert_tab_at(1, Tab::new(PathBuf::from("B"), false));
        assert_eq!(inserted, 1);
        assert_eq!(book.active, 1);
        assert_eq!(
            book.tabs
                .iter()
                .map(|tab| tab.current_path.as_path())
                .collect::<Vec<_>>(),
            ["A", "B", "C"].map(Path::new)
        );

        let appended = book.insert_tab_at(usize::MAX, Tab::new(PathBuf::from("D"), false));
        assert_eq!(appended, 3);
        assert_eq!(book.active, 3);
    }

    #[test]
    fn new_tab_display_mode_uses_the_matching_default_zoom() {
        let list = Tab::new(PathBuf::from("folder01"), false);
        assert!(!list.preview);
        assert_eq!(list.zoom, LIST_DEFAULT_ZOOM);

        let previews = Tab::new(PathBuf::from("folder02"), true);
        assert!(previews.preview);
        assert_eq!(previews.zoom, THUMB_DEFAULT_ZOOM);
    }

    #[test]
    fn favorite_rows_distinguish_directories_files_and_missing_targets() {
        let root =
            std::env::temp_dir().join(format!("favnyr-favorite-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let folder = root.join("folder01");
        let file = root.join("file01.bin");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&file, b"data").unwrap();
        let row = |path: &Path| FlatFav {
            id: "favorite01".into(),
            name: "Favorite".into(),
            path: path.display().to_string(),
            is_container: false,
            depth: 0,
            expanded: false,
            has_children: false,
        };

        let mut annotations = favnyr_core::annotations::AnnotationStore::default();
        annotations.set_color(&folder, 3);
        annotations.set_color(&file, 4);
        let directory = flat_to_favnode(&row(&folder), &annotations);
        assert!(directory.available);
        assert!(directory.is_dir);
        assert_eq!(directory.folder_slot, 3);

        let regular_file = flat_to_favnode(&row(&file), &annotations);
        assert!(regular_file.available);
        assert!(!regular_file.is_dir);
        assert_eq!(regular_file.folder_slot, 0);
        assert!(!favorite_path_is_directory(&file));

        let missing = flat_to_favnode(&row(&root.join("missing")), &annotations);
        assert!(!missing.available);
        assert!(!missing.is_dir);
        assert_eq!(missing.folder_slot, 0);
        assert!(!favorite_path_is_directory(&root.join("missing")));

        assert!(favorite_path_is_directory(&folder));

        // What may ENTER Favorites accepts both kinds; what carries a folder
        // colour still accepts only directories. Two different questions, and
        // the second one above must not drift into answering the first.
        assert!(favorite_target_exists(&folder));
        assert!(favorite_target_exists(&file));
        assert!(!favorite_target_exists(&root.join("missing")));
        // A network server root is recognised from its text, never probed:
        // it enters Favorites, is shown as a folder and is navigated.
        #[cfg(windows)]
        {
            let server = PathBuf::from(r"\\server01");
            assert!(favorite_target_exists(&server));
            assert!(matches!(
                fav_action_for(server.clone()),
                Some(FavAction::Enter(_))
            ));
            let node = flat_to_favnode(&row(&server), &annotations);
            assert!(node.available && node.is_dir);
        }

        // Acting on a favorite follows its target: a directory is navigated,
        // a file is launched, and a vanished target is neither.
        assert!(matches!(
            fav_action_for(folder.clone()),
            Some(FavAction::Enter(ref p)) if p == &folder
        ));
        assert!(matches!(
            fav_action_for(file.clone()),
            Some(FavAction::Launch(ref p)) if p == &file
        ));
        assert!(fav_action_for(root.join("missing")).is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn annotations_refresh_all_views_tabs_and_favorites_in_place() {
        let parent = PathBuf::from("directory_a");
        let path = parent.join("directory_b");
        let path_text: SharedString = path.to_string_lossy().as_ref().into();
        let original_row = FileRow {
            name: "directory_b".into(),
            path: parent.to_string_lossy().as_ref().into(),
            is_dir: true,
            selected: true,
            cut: true,
            rendered: true,
            model_index: 4,
            visual_y: 128.0,
            visual_h: 32.0,
            ..FileRow::default()
        };
        let original_tab = TabInfo {
            title: "directory_b".into(),
            path: path_text.clone(),
            width: 120.0,
            offset: 122.0,
            ..TabInfo::default()
        };
        let panels: ModelRc<PanelView> = ModelRc::new(VecModel::from(
            (0..2)
                .map(|_| PanelView {
                    rows: ModelRc::new(VecModel::from(vec![original_row.clone()])),
                    tabs: ModelRc::new(VecModel::from(vec![
                        TabInfo::default(),
                        original_tab.clone(),
                    ])),
                    // The listing still displays the previous path during navigation.
                    current_path: "directory_c".into(),
                    rows_revision: 7,
                    viewport_reset_gen: 2,
                    ..PanelView::default()
                })
                .collect::<Vec<_>>(),
        ));
        let original_favorite = FavNode {
            id: "favorite_a".into(),
            label: "Saved directory".into(),
            path: path_text,
            available: true,
            is_dir: true,
            depth: 1,
            ..FavNode::default()
        };
        let favorites: ModelRc<FavNode> = ModelRc::new(VecModel::from(vec![
            original_favorite.clone(),
            FavNode {
                is_container: true,
                ..original_favorite.clone()
            },
            FavNode {
                is_dir: false,
                ..original_favorite.clone()
            },
        ]));
        let before: Vec<_> = panels.iter().collect();
        let mut annotations = favnyr_core::annotations::AnnotationStore::default();
        // Adding, changing and clearing share the same projection.
        for slot in [1, 5, 0] {
            annotations.set_color(&path, slot);
            let note = if slot == 0 { "" } else { "Directory note" };
            annotations.set_note(&path, note);
            refresh_annotation_models(&annotations, &panels, &favorites);
            for (index, panel) in panels.iter().enumerate() {
                assert_eq!(panel, before[index]);
                let row = panel.rows.row_data(0).unwrap();
                assert_eq!(row.folder_slot, i32::from(slot));
                assert_eq!(row.comment, note);
                // Empty Slint images do not compare equal, so check the
                // interaction and layout fields independently of those images.
                assert_eq!(row.name, original_row.name);
                assert_eq!(row.path, original_row.path);
                assert_eq!(row.selected, original_row.selected);
                assert_eq!(row.cut, original_row.cut);
                assert_eq!(row.rendered, original_row.rendered);
                assert_eq!(row.model_index, original_row.model_index);
                assert_eq!(row.visual_y, original_row.visual_y);
                assert_eq!(row.visual_h, original_row.visual_h);
                assert_eq!(panel.tabs.row_data(0).unwrap(), TabInfo::default());
                assert_eq!(
                    panel.tabs.row_data(1).unwrap(),
                    TabInfo {
                        folder_slot: i32::from(slot),
                        ..original_tab.clone()
                    }
                );
            }
            // Same reason as the rows above: a favorite now carries an image
            // for its file icon, and an empty one never equals another, so the
            // node is compared field by field. Every field is covered, which
            // keeps the claim intact: only the colour slot moved.
            let favorite = favorites.row_data(0).unwrap();
            assert_eq!(favorite.folder_slot, i32::from(slot));
            assert_eq!(favorite.id, original_favorite.id);
            assert_eq!(favorite.label, original_favorite.label);
            assert_eq!(favorite.path, original_favorite.path);
            assert_eq!(favorite.is_container, original_favorite.is_container);
            assert_eq!(favorite.is_dir, original_favorite.is_dir);
            assert_eq!(favorite.available, original_favorite.available);
            assert_eq!(favorite.depth, original_favorite.depth);
            assert_eq!(favorite.expanded, original_favorite.expanded);
            assert_eq!(favorite.has_children, original_favorite.has_children);
            assert_eq!(favorites.row_data(1).unwrap().folder_slot, 0);
            assert_eq!(favorites.row_data(2).unwrap().folder_slot, 0);
        }
        // Navigating an existing tab away must not retain the old tint.
        annotations.set_color(&path, 2);
        let tabs = panels.row_data(0).unwrap().tabs;
        let mut tab = tabs.row_data(1).unwrap();
        tab.path = "directory_c".into();
        tab.folder_slot = 2;
        tabs.set_row_data(1, tab);
        refresh_annotation_models(&annotations, &panels, &favorites);
        assert_eq!(tabs.row_data(1).unwrap().folder_slot, 0);
        assert_eq!(
            panels
                .row_data(1)
                .unwrap()
                .tabs
                .row_data(1)
                .unwrap()
                .folder_slot,
            2
        );
    }

    #[test]
    fn colored_folder_grouping_preserves_selection_anchor_and_cursor() {
        let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
        {
            let mut panels = state.panels.borrow_mut();
            let panel = &mut panels[0];
            let tab = &mut panel.tabs.tabs[0];
            tab.group_mode = GroupMode::ColoredFoldersFirst;
            tab.selection_anchor = 0;
            tab.cursor = 1;
            let mut rows = vec![
                FileRow {
                    name: "folder_a".into(),
                    is_dir: true,
                    selected: true,
                    ..FileRow::default()
                },
                FileRow {
                    name: "folder_b".into(),
                    is_dir: true,
                    folder_slot: 3,
                    ..FileRow::default()
                },
                FileRow {
                    name: "folder_c".into(),
                    is_dir: true,
                    ..FileRow::default()
                },
                FileRow {
                    name: "my_file.bin".into(),
                    folder_slot: 4,
                    ..FileRow::default()
                },
            ];
            layout_rows(
                &mut rows,
                tab.zoom,
                state.config.borrow().compact_icon_rows_in_preview,
                state.config.borrow().view_item_spacing,
            );
            panel.replace_rows(rows);
        }

        assert!(regroup_colored_folder_panels(&state));
        let panels = state.panels.borrow();
        let panel = &panels[0];
        let rows: Vec<FileRow> = panel.rows_model.iter().collect();
        assert_eq!(
            rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            ["folder_b", "folder_a", "folder_c", "my_file.bin"]
        );
        assert!(rows[1].selected);
        assert_eq!(panel.tabs.tabs[0].selection_anchor, 1);
        assert_eq!(panel.tabs.tabs[0].cursor, 0);
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.model_index, index as i32);
        }
        drop(panels);
        assert!(!regroup_colored_folder_panels(&state));
    }

    fn names(rows: &[FileRow]) -> Vec<&str> {
        rows.iter().map(|row| row.name.as_str()).collect()
    }

    /// Five rows over two sections, tagged as a listing hands them over.
    fn sectioned_listing() -> Listing {
        let row = |name: &str, section: i32| FileRow {
            name: name.into(),
            section,
            ..FileRow::default()
        };
        let section = |key: SectionKey, first: usize, count: usize| Section {
            key,
            count,
            first,
            shown: count,
            top: 0.0,
            grid_top: 0.0,
            collapsed: false,
        };
        Listing {
            rows: vec![
                row("alpha.bin", 0),
                row("bravo.bin", 0),
                row("charlie.bin", 1),
                row("delta.bin", 1),
                row("echo.bin", 1),
            ],
            sections: vec![
                section(SectionKey::Size(0), 0, 2),
                section(SectionKey::Size(1), 2, 3),
            ],
            colored_folders: false,
        }
    }

    fn layout_params(state: &AppState) -> (bool, i32) {
        let config = state.config.borrow();
        (
            config.compact_icon_rows_in_preview,
            config.view_item_spacing,
        )
    }

    #[test]
    fn section_runs_follow_the_sorted_entries_and_count_their_members() {
        let entry = |name: &str, size: u64| Entry {
            name: name.into(),
            path: PathBuf::from(name),
            size_bytes: Some(size),
            mtime_unix: None,
            created_unix: None,
            is_dir: false,
            kind: FileKind::File,
            hidden: false,
            is_symlink: false,
            content_remote: false,
            is_share: false,
            executable: false,
        };
        let entries = [entry("a.bin", 0), entry("b.bin", 0), entry("c.bin", 10)];
        let settings = GroupSettings {
            by: Some(GroupBy::Size),
            ..Default::default()
        };
        let (sections, tags) = section_runs(&entries, Some(&settings), 0, 0);
        assert_eq!(tags, [0, 0, 1]);
        assert_eq!(sections.iter().map(|s| s.count).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(sections[0].key, SectionKey::Size(0));
        assert_eq!(sections[1].key, SectionKey::Size(1));
        let (flat, tags) = section_runs(&entries, None, 0, 0);
        assert!(flat.is_empty());
        assert_eq!(tags, [-1, -1, -1]);
    }

    #[test]
    fn arranging_a_collapsed_section_stashes_its_rows_and_lays_out_header_bands() {
        let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
        let (compact, spacing) = layout_params(&state);
        let mut panels = state.panels.borrow_mut();
        let panel = &mut panels[0];
        let mut listing = sectioned_listing();
        listing.rows[0].selected = true;
        listing.rows[2].selected = true;
        let key = listing.sections[1].key.clone();
        panel.tabs.tabs[0].collapsed_sections_mut().insert(key);
        // Cursor on a row about to be hidden, anchor on one that stays.
        let (cursor, anchor) = arrange_rows(panel, listing, 2, 0, compact, spacing);
        assert_eq!((cursor, anchor), (-1, 0));
        let shown: Vec<FileRow> = panel.rows_model.iter().collect();
        assert_eq!(names(&shown), ["alpha.bin", "bravo.bin"]);
        assert!(shown[0].selected);
        let stashed = panel.stashed_rows.borrow();
        assert_eq!(names(&stashed), ["charlie.bin", "delta.bin", "echo.bin"]);
        assert!(
            stashed.iter().all(|row| !row.selected),
            "a hidden row can neither be seen nor acted upon"
        );
        let sections = panel.sections.borrow();
        assert!(!sections[0].collapsed && sections[1].collapsed);
        assert_eq!(
            sections[1].count, 3,
            "a collapsed section keeps its full count"
        );
        // Header bands: one before the first row, one where the hidden
        // section would start, and nothing laid out after it.
        assert_eq!(sections[0].top, 0.0);
        assert_eq!(shown[0].visual_y, SECTION_HEADER_HEIGHT);
        assert_eq!(sections[1].top, shown[1].visual_y + shown[1].visual_h);
        for (index, row) in shown.iter().enumerate() {
            assert_eq!(row.model_index, index as i32);
        }
        // The bands are blank to the row hit-test, so a click there reaches
        // the header and never a row.
        let model = &*panel.rows_model;
        assert_eq!(row_index_at_content_y(model, sections[0].top + 5.0), -1);
        assert_eq!(row_index_at_content_y(model, shown[0].visual_y + 1.0), 0);
        assert_eq!(row_index_at_content_y(model, sections[1].top + 5.0), -1);
        // The header hit-test, on the rows Slint publishes.
        publish_sections(panel, Lang::En);
        assert_eq!(section_at_content_y(&*panel.sections_model, 5.0), 0);
        assert_eq!(
            section_at_content_y(&*panel.sections_model, sections[1].top + 25.0),
            1
        );
        assert_eq!(
            section_at_content_y(&*panel.sections_model, shown[0].visual_y + 1.0),
            -1
        );
        let published: Vec<SectionRow> = panel.sections_model.iter().collect();
        assert_eq!(published[0].title, "Empty (0 KB)");
        assert_eq!(published[1].title, "Tiny (0 - 16 KB)");
        assert_eq!(published[1].count, 3);
        assert!(published[1].collapsed);
    }

    #[test]
    fn expanding_restores_stashed_rows_in_order_and_an_unchanged_fold_is_not_republished() {
        let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
        let (compact, spacing) = layout_params(&state);
        let mut panels = state.panels.borrow_mut();
        let panel = &mut panels[0];
        let listing = sectioned_listing();
        let key = listing.sections[1].key.clone();
        panel.tabs.tabs[0]
            .collapsed_sections_mut()
            .insert(key.clone());
        arrange_rows(panel, listing, -1, -1, compact, spacing);
        assert_eq!(panel.rows_model.row_count(), 2);

        let revision = panel.rows_revision.get();
        let same = panel.listing(false);
        assert!(!replace_reordered_rows(panel, same, compact, spacing));
        assert_eq!(panel.rows_revision.get(), revision);

        panel.tabs.tabs[0].collapsed_sections_mut().remove(&key);
        let expanded = panel.listing(false);
        assert!(replace_reordered_rows(panel, expanded, compact, spacing));
        let shown: Vec<FileRow> = panel.rows_model.iter().collect();
        assert_eq!(
            names(&shown),
            [
                "alpha.bin",
                "bravo.bin",
                "charlie.bin",
                "delta.bin",
                "echo.bin"
            ]
        );
        assert!(panel.stashed_rows.borrow().is_empty());
        for (index, row) in shown.iter().enumerate() {
            assert_eq!(row.model_index, index as i32);
        }
        let sections = panel.sections.borrow();
        assert_eq!(shown[2].visual_y, sections[1].top + SECTION_HEADER_HEIGHT);
        assert!(sections.iter().all(|section| !section.collapsed));
    }

    #[test]
    fn leaving_the_grid_lays_sections_out_as_a_list_before_the_view_reports() {
        let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
        let (compact, spacing) = layout_params(&state);
        let mut panels = state.panels.borrow_mut();
        let panel = &mut panels[0];
        panel.tabs.tabs[0].item_arrangement = ItemArrangement::Grid;
        panel
            .item_grid
            .set(Some(GridLayout::fit(480.0, 80.0, 13.0, 0.0, 8.0)));
        arrange_rows(panel, sectioned_listing(), -1, -1, compact, spacing);
        // The switch to the list relays the rows while the lattice Slint
        // published last is still held by the panel.
        panel.tabs.tabs[0].item_arrangement = ItemArrangement::List;
        assert!(panel.item_grid.get().is_some());
        refresh_panel_visuals(panel, false, LIST_DEFAULT_ZOOM, compact, spacing);
        let shown: Vec<FileRow> = panel.rows_model.iter().collect();
        let sections = panel.sections.borrow();
        assert_eq!(sections[0].top, 0.0);
        assert_eq!(shown[0].visual_y, SECTION_HEADER_HEIGHT);
        assert_eq!(sections[1].top, shown[1].visual_y + shown[1].visual_h);
        assert_eq!(shown[2].visual_y, sections[1].top + SECTION_HEADER_HEIGHT);
    }

    #[test]
    fn a_plain_replacement_drops_sections_and_stash_and_folds_belong_to_one_folder() {
        let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
        let (compact, spacing) = layout_params(&state);
        let mut panels = state.panels.borrow_mut();
        let panel = &mut panels[0];
        let listing = sectioned_listing();
        let key = listing.sections[0].key.clone();
        panel.tabs.tabs[0]
            .collapsed_sections_mut()
            .insert(key.clone());
        arrange_rows(panel, listing, -1, -1, compact, spacing);
        assert_eq!(panel.stashed_rows.borrow().len(), 2);
        panel.replace_rows(Vec::new());
        assert!(panel.sections.borrow().is_empty());
        assert!(panel.stashed_rows.borrow().is_empty());
        // Another folder starts with every section open; coming back does not
        // bring the old fold along.
        let tab = &mut panel.tabs.tabs[0];
        assert!(
            tab.collapsed_sections()
                .is_some_and(|set| set.contains(&key))
        );
        tab.current_path = PathBuf::from("folder02");
        assert!(tab.collapsed_sections().is_none());
        assert!(tab.collapsed_sections_mut().is_empty());
    }

    #[test]
    fn a_single_open_section_folds_the_others_when_one_expands() {
        let keys = || {
            vec![
                SectionKey::Size(0),
                SectionKey::Size(1),
                SectionKey::Size(2),
            ]
        };
        let mut collapsed = HashSet::new();
        fold_section(&mut collapsed, keys(), SectionKey::Size(0), true);
        assert_eq!(collapsed, HashSet::from([SectionKey::Size(0)]));
        // Expanding the folded section leaves it the only open one.
        fold_section(&mut collapsed, keys(), SectionKey::Size(0), true);
        assert_eq!(
            collapsed,
            HashSet::from([SectionKey::Size(1), SectionKey::Size(2)])
        );
        // Then opening another one folds the first again.
        fold_section(&mut collapsed, keys(), SectionKey::Size(1), true);
        assert_eq!(
            collapsed,
            HashSet::from([SectionKey::Size(0), SectionKey::Size(2)])
        );
        // Without the option, a toggle touches its own section only.
        let mut free = HashSet::from([SectionKey::Size(0)]);
        fold_section(&mut free, keys(), SectionKey::Size(0), false);
        assert!(free.is_empty());
        fold_section(&mut free, keys(), SectionKey::Size(2), false);
        assert_eq!(free, HashSet::from([SectionKey::Size(2)]));
    }

    #[test]
    fn section_titles_name_their_value_or_their_translation() {
        assert_eq!(
            section_title(&SectionKey::Initial(Initial::Letter('A')), Lang::En),
            "A"
        );
        assert_eq!(
            section_title(
                &SectionKey::Extension(ExtensionKey::Named("png".into())),
                Lang::En
            ),
            "PNG"
        );
        assert_eq!(
            section_title(&SectionKey::Extension(ExtensionKey::Missing), Lang::En),
            "No extension"
        );
        assert_eq!(section_title(&SectionKey::Folders, Lang::En), "Folders");
        assert_eq!(
            section_title(&SectionKey::Kind(rfs::kind_rank(FileKind::Image)), Lang::En),
            "Images"
        );
        assert_eq!(section_title(&SectionKey::Date(0), Lang::En), "Today");
        assert_eq!(section_title(&SectionKey::Unknown, Lang::En), "Unknown");
        // A tranche index beyond the table cannot name a missing key.
        assert_eq!(section_title(&SectionKey::Size(99), Lang::En), "Unknown");
    }

    #[test]
    fn folder_navigation_requires_exactly_one_directory() {
        let root =
            std::env::temp_dir().join(format!("favnyr-folder-navigation-{}", std::process::id()));
        std::fs::create_dir_all(root.join("folder01")).unwrap();
        let folder = root.join("folder01");
        let file = root.join("my_file.bin");
        std::fs::write(&file, b"data").unwrap();
        assert_eq!(
            single_directory_target(std::slice::from_ref(&folder)),
            Some(folder.clone())
        );
        #[cfg(windows)]
        {
            let shortcut = root.join("my_shortcut.lnk");
            crate::openwith::create_shortcut(&shortcut, &folder).unwrap();
            assert!(acts_as_dir(&shortcut));
            let target = single_directory_target(&[shortcut]).unwrap();
            assert_eq!(
                target.canonicalize().unwrap(),
                folder.canonicalize().unwrap()
            );
        }
        #[cfg(unix)]
        {
            let link = root.join("my_link");
            std::os::unix::fs::symlink(&folder, &link).unwrap();
            assert_eq!(
                single_directory_target(std::slice::from_ref(&link)),
                Some(link.clone())
            );
        }
        assert!(single_directory_target(&[]).is_none());
        assert!(single_directory_target(std::slice::from_ref(&file)).is_none());
        assert!(single_directory_target(&[folder.clone(), file]).is_none());
        assert!(single_directory_target(&[folder.clone(), folder]).is_none());
        assert!(single_directory_target(&[root.join("missing")]).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_sidebar_directory_split_creates_a_new_view_with_target_chrome() {
        let state = AppState::new_at(Config::default(), PathBuf::from("folder01"), 2);
        let expected_columns = {
            let mut panels = state.panels.borrow_mut();
            panels[0].vbar_user_w = 184.0;
            panels[0].columns.clone()
        };

        assert!(split_with_path(
            &state,
            PathBuf::from("folder02"),
            0,
            SplitDir::Row,
            true,
        ));

        let panels = state.panels.borrow();
        assert_eq!(panels.len(), 2);
        assert_eq!(*state.active_panel.borrow(), 1);
        assert_eq!(
            panels[1].tabs.tabs[0].current_path,
            PathBuf::from("folder02")
        );
        assert_eq!(panels[1].tab_bar_mode, 2);
        assert_eq!(panels[1].vbar_user_w, 184.0);
        assert_eq!(panels[1].columns, expected_columns);
        drop(panels);
        assert_eq!(state.layout.borrow().leaf_indices(), vec![1, 0]);
    }

    #[test]
    fn a_favorite_drop_outside_its_visible_tree_has_no_reorder_target() {
        let clamped = fav_drag_target(-1000.0, 100.0, 1, 3);
        assert_eq!(
            clamped.0, 0,
            "raw geometry deliberately clamps to the first row"
        );
        assert_eq!(fav_drop_target(false, -1000.0, 100.0, 1, 3), None);
        assert_eq!(fav_drop_target(true, -1000.0, 100.0, 1, 3), Some(clamped));
    }

    #[test]
    fn manual_order_moves_a_multi_selection_as_one_stable_block() {
        let names: Vec<String> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let contiguous: HashSet<String> = ["b", "c"].into_iter().map(str::to_string).collect();
        assert_eq!(
            move_selected_names(&names, &contiguous, 0).unwrap(),
            ["b", "c", "a", "d", "e"]
        );
        assert_eq!(
            move_selected_names(&names, &contiguous, names.len()).unwrap(),
            ["a", "d", "e", "b", "c"]
        );
        assert!(move_selected_names(&names, &contiguous, 2).is_none());

        let separated: HashSet<String> = ["b", "d"].into_iter().map(str::to_string).collect();
        assert_eq!(
            move_selected_names(&names, &separated, names.len()).unwrap(),
            ["a", "c", "e", "b", "d"]
        );
    }

    #[test]
    fn manual_drop_inserts_only_completed_names_at_the_requested_neighbor() {
        let insertion = ManualOrderInsertion {
            directory: PathBuf::from("folder01"),
            before: Some("c".to_string()),
            after: Some("b".to_string()),
            fallback_gap: 2,
        };
        let mut order = vec![
            "a".to_string(),
            "b".to_string(),
            "hidden".to_string(),
            "c".to_string(),
            // Operation completion first discovers created targets at the end,
            // then the insertion intent moves them to the requested neighbors.
            "copied01".to_string(),
            "copied02".to_string(),
        ];
        assert!(insert_manual_order_names(
            &mut order,
            &insertion,
            &["copied01".to_string(), "copied02".to_string()]
        ));
        assert_eq!(order, ["a", "b", "hidden", "copied01", "copied02", "c"]);
    }

    #[test]
    fn filename_caret_stops_before_a_real_extension() {
        assert_eq!(filename_caret_offset("test.txt", false), 4);
        // Also the span the rename popup's "select name" button highlights.
        assert_eq!(
            filename_caret_offset("my_file01.txt", false),
            "my_file01".len() as i32
        );
        assert_eq!(
            filename_caret_offset("résumé.txt", false),
            "résumé".len() as i32
        );
    }

    #[test]
    fn filename_caret_keeps_folders_dotfiles_and_numeric_suffixes_whole() {
        for (name, is_dir) in [
            ("folder.with.dot", true),
            // A folder has no extension to set aside: the button selects it whole.
            ("my_dir01", true),
            (".bashrc", false),
            ("data.2024", false),
            ("README", false),
        ] {
            assert_eq!(
                filename_caret_offset(name, is_dir),
                name.len() as i32,
                "{name}"
            );
        }
    }

    fn thumb_test_request(path: &str, panel: usize, row: usize, row_count: usize) -> ThumbRequest {
        ThumbRequest {
            job: ThumbJob {
                path: PathBuf::from(path),
                kind: FileKind::Image,
                svg: false,
                probe: None,
                #[cfg(windows)]
                link_target: None,
            },
            locations: vec![ThumbLocation {
                panel,
                row,
                row_count,
            }],
        }
    }

    #[test]
    fn thumbnail_scroll_reprioritizes_the_next_job() {
        let scheduler = ThumbScheduler::new();
        scheduler.replace_pending(
            (0..20)
                .map(|row| thumb_test_request(&format!("image-{row:02}.png"), 0, row, 20))
                .collect(),
        );
        scheduler.update_viewport(0, 0, 1);

        // The first decode has already started when the user jumps to the bottom.
        let first = scheduler.try_take_next().unwrap();
        assert_eq!(first.path, PathBuf::from("image-00.png"));
        // Several intermediate positions may be published during a
        // fast scroll: only the most recent one should drive the next choice.
        scheduler.update_viewport(0, 7, 8);
        scheduler.update_viewport(0, 12, 13);
        scheduler.update_viewport(0, 18, 19);
        scheduler.complete(&first.path, first.serial);

        // The next one comes from the new visible zone, not the old FIFO.
        let next = scheduler.try_take_next().unwrap();
        assert_eq!(next.path, PathBuf::from("image-18.png"));
        scheduler.complete(&next.path, next.serial);
        let next = scheduler.try_take_next().unwrap();
        assert_eq!(next.path, PathBuf::from("image-19.png"));
        scheduler.complete(&next.path, next.serial);
    }

    #[test]
    fn thumbnail_pool_takes_each_job_exactly_once_under_concurrency() {
        use std::sync::Mutex;
        // Invariant that makes the pool safe: several workers pull in
        // parallel, but `take_next` removes the path from `pending` UNDER LOCK →
        // no path is decoded twice, none is lost. We stress it
        // with lots of jobs and more threads than the real pool.
        const JOBS: usize = 500;
        let scheduler = Arc::new(ThumbScheduler::new());
        scheduler.replace_pending(
            (0..JOBS)
                .map(|row| thumb_test_request(&format!("img-{row:04}.png"), 0, row, JOBS))
                .collect(),
        );

        let taken: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::with_capacity(JOBS)));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let sched = scheduler.clone();
            let taken = taken.clone();
            handles.push(std::thread::spawn(move || {
                // `try_take_next` returns `None` on an empty queue (clean test exit);
                // in production it's `take_next`, blocking, that waits for the next job.
                while let Some(job) = sched.try_take_next() {
                    taken
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(job.path.clone());
                    sched.complete(&job.path, job.serial);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let mut paths = taken.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(paths.len(), JOBS, "each job taken exactly once");
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), JOBS, "no duplicate decode");
    }

    #[test]
    fn thumbnail_requests_are_deduplicated_and_stale_paths_are_removed() {
        let scheduler = ThumbScheduler::new();
        scheduler.replace_pending(vec![
            thumb_test_request("shared.png", 0, 3, 10),
            thumb_test_request("shared.png", 1, 1, 10),
            thumb_test_request("obsolete.png", 0, 4, 10),
        ]);
        scheduler.replace_pending(vec![
            thumb_test_request("shared.png", 0, 3, 10),
            thumb_test_request("shared.png", 1, 1, 10),
        ]);
        scheduler.update_viewport(1, 1, 2);

        let only = scheduler.try_take_next().unwrap();
        assert_eq!(only.path, PathBuf::from("shared.png"));
        // A refresh during decoding must not create a duplicate.
        scheduler.replace_pending(vec![thumb_test_request("shared.png", 1, 1, 10)]);
        scheduler.complete(&only.path, only.serial);
        assert!(scheduler.try_take_next().is_none());
    }

    #[test]
    fn invalidated_thumbnail_generation_cannot_complete_a_new_request() {
        let scheduler = ThumbScheduler::new();
        let path = PathBuf::from("gallery").join("image-02.jpg");
        scheduler.replace_pending(vec![thumb_test_request(
            path.to_string_lossy().as_ref(),
            0,
            0,
            1,
        )]);
        let stale = scheduler.try_take_next().expect("stale generation");

        scheduler.invalidate_paths(std::slice::from_ref(&path));
        scheduler.merge_pending(vec![thumb_test_request(
            path.to_string_lossy().as_ref(),
            0,
            0,
            1,
        )]);
        let current = scheduler.try_take_next().expect("current generation");
        assert_ne!(stale.serial, current.serial);
        assert!(
            scheduler
                .in_flight_locations(&path, stale.serial)
                .is_empty(),
            "an invalidated decode must lose ownership of the path"
        );
        assert_eq!(
            scheduler.in_flight_locations(&path, current.serial).len(),
            1
        );

        // A late callback from the old decode cannot acknowledge/remove the
        // replacement job that now owns the same path.
        scheduler.complete(&path, stale.serial);
        assert_eq!(
            scheduler.in_flight_locations(&path, current.serial).len(),
            1
        );
        scheduler.complete(&path, current.serial);
    }

    #[test]
    fn thumbnail_lru_removes_only_the_reused_path() {
        let image = image_from_thumb(&Thumbnail {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
        });
        let reused = PathBuf::from("gallery").join("image-02.jpg");
        let untouched = PathBuf::from("gallery").join("image-03.jpg");
        let mut cache = ThumbLru::new(8);
        cache.put(reused.to_string_lossy().into_owned(), image.clone());
        cache.put(untouched.to_string_lossy().into_owned(), image);

        cache.remove_path(&reused);

        assert!(cache.get(reused.to_string_lossy().as_ref()).is_none());
        assert!(cache.get(untouched.to_string_lossy().as_ref()).is_some());
    }

    #[test]
    fn thumbnail_idempotent_merge_keeps_the_ready_heap_intact() {
        let scheduler = ThumbScheduler::new();
        scheduler.replace_pending(vec![thumb_test_request("stable.png", 0, 4, 10)]);
        {
            let mut queue = scheduler.queue.lock().unwrap_or_else(|e| e.into_inner());
            scheduler.ensure_ready(&mut queue);
            assert_eq!(queue.ready.len(), 1);
            assert!(!scheduler.priorities_dirty.load(Ordering::Acquire));
        }

        // Hot path of the viewport callback: the visible row is already known at the
        // same location. No O(n) rebuild, no worker wake-up needed.
        scheduler.merge_pending(vec![thumb_test_request("stable.png", 0, 4, 10)]);
        let queue = scheduler.queue.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(queue.ready.len(), 1);
        assert!(!scheduler.priorities_dirty.load(Ordering::Acquire));
    }

    #[test]
    fn thumbnail_navigation_keeps_new_queue_after_stale_job_finishes() {
        let scheduler = ThumbScheduler::new();
        scheduler.replace_pending(vec![thumb_test_request("old-folder.png", 0, 0, 1)]);
        let stale = scheduler.try_take_next().unwrap();

        // Navigation during decoding: the new request replaces the whole
        // old queue, but the already-started job can finish without polluting it.
        scheduler.replace_pending(
            (0..6)
                .map(|row| thumb_test_request(&format!("new-{row}.png"), 0, row, 6))
                .collect(),
        );
        scheduler.update_viewport(0, 5, 5);
        scheduler.complete(&stale.path, stale.serial);

        let next = scheduler.try_take_next().unwrap();
        assert_eq!(next.path, PathBuf::from("new-5.png"));
        scheduler.complete(&next.path, next.serial);
        assert_ne!(next.path, stale.path);
    }

    #[test]
    fn visible_thumbnail_holes_are_reconciled_when_render_window_is_unchanged() {
        let gallery = PathBuf::from("gallery");
        let state = AppState::new_at(Config::default(), gallery.clone(), 0);
        let (top, height, expected) = {
            let mut panels = state.panels.borrow_mut();
            let panel = &mut panels[0];
            panel.tabs.tabs[0].preview = true;
            panel.tabs.tabs[0].zoom = THUMB_DEFAULT_ZOOM;

            let mut rows: Vec<FileRow> = (0..100)
                .map(|index| FileRow {
                    name: format!("image-{index:03}.png").into(),
                    path: gallery.to_string_lossy().into_owned().into(),
                    ext: "png".into(),
                    kind: FileKind::Image.as_i32(),
                    preview_capable: true,
                    ..Default::default()
                })
                .collect();
            layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
            let top = rows[50].visual_y;
            let height = rows[50].visual_h * 2.0;
            let range = slice_geometry(&rows).visible_range(top, top + height);
            let visible = (range.start, range.end);
            let expected = (visible.0..visible.1)
                .map(|index| gallery.join(format!("image-{index:03}.png")))
                .collect::<Vec<_>>();
            panel.viewport_top.set(top);
            panel.viewport_height.set(height);
            panel.replace_rows(rows);
            // Reproduces the zoom relayout: `replace_rows` has already pre-marked
            // exactly the window that the callback is going to republish.
            assert_eq!(
                (panel.rendered_first.get(), panel.rendered_end.get()),
                row_range_for_content_span(
                    &*panel.rows_model,
                    (top - height).max(0.0),
                    top + height * 2.0,
                )
            );
            (top, height, expected)
        };

        // Same range twice: the second reconciliation must neither lose nor
        // duplicate the already-pending requests.
        update_panel_render_window(&state, 0, top, height);
        update_panel_render_window(&state, 0, top, height);

        let mut actual = Vec::new();
        while let Some(job) = state.thumb_scheduler.try_take_next() {
            actual.push(job.path.clone());
            state.thumb_scheduler.complete(&job.path, job.serial);
        }
        actual.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(actual, expected);
    }

    #[test]
    fn cached_offscreen_thumbnails_are_not_redecoded_by_a_global_refresh() {
        let gallery = PathBuf::from("gallery-cache");
        let state = AppState::new_at(Config::default(), gallery.clone(), 0);
        let cached_image = image_from_thumb(&Thumbnail {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 255],
        });
        {
            let mut panels = state.panels.borrow_mut();
            let panel = &mut panels[0];
            panel.tabs.tabs[0].preview = true;
            panel.tabs.tabs[0].zoom = THUMB_DEFAULT_ZOOM;
            panel.viewport_height.set(76.0);
            let mut rows: Vec<FileRow> = (0..40)
                .map(|index| FileRow {
                    name: format!("cached-{index:02}.png").into(),
                    path: gallery.to_string_lossy().into_owned().into(),
                    ext: "png".into(),
                    kind: FileKind::Image.as_i32(),
                    preview_capable: true,
                    ..Default::default()
                })
                .collect();
            layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
            panel.replace_rows(rows);
        }
        for index in 0..40 {
            let key = gallery
                .join(format!("cached-{index:02}.png"))
                .to_string_lossy()
                .into_owned();
            state
                .thumb_cache
                .borrow_mut()
                .put(key, cached_image.clone());
        }

        request_thumbnails(&state);
        assert!(
            state.thumb_scheduler.try_take_next().is_none(),
            "a texture already in the LRU must not be re-decoded off-screen"
        );
    }

    #[test]
    fn only_normal_windows_persist_their_dimensions() {
        assert!(should_persist_window_dimensions(false, false, false));
        assert!(!should_persist_window_dimensions(true, false, false));
        assert!(!should_persist_window_dimensions(false, true, false));
        assert!(!should_persist_window_dimensions(false, false, true));
    }

    #[test]
    fn window_persistence_ignores_favnyr_ui_zoom() {
        // 150% OS DPI and 110% Favnyr zoom produce an effective Slint scale
        // of 1.65. Persistence must divide by 1.5, not by 1.65.
        assert_eq!(
            persisted_logical_window_size((1650, 1050), 1.5, 1.65),
            (1100, 700)
        );
    }

    #[test]
    fn ui_zoom_is_recomputed_from_each_native_scale() {
        assert_eq!(effective_ui_scale(1.0, 1.25), 1.25);
        assert_eq!(effective_ui_scale(1.5, 1.25), 1.875);
        assert_eq!(effective_ui_scale(4.0, 1.5), 4.0);
    }

    #[test]
    fn window_persistence_has_a_pre_zoom_startup_fallback() {
        assert_eq!(
            persisted_logical_window_size((1375, 875), 0.0, 1.25),
            (1100, 700)
        );
    }

    /// Reduces a `Vec<Crumb>` to comparable `(label, path)` pairs.
    fn pairs(path: &Path) -> Vec<(String, String)> {
        breadcrumbs(path)
            .iter()
            .map(|c| (c.label.to_string(), c.path.to_string()))
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn breadcrumbs_unix_absolute() {
        assert_eq!(
            pairs(Path::new("/usr/lib")),
            vec![
                ("/".into(), "/".into()),
                ("usr".into(), "/usr".into()),
                ("lib".into(), "/usr/lib".into()),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn breadcrumbs_unix_root() {
        assert_eq!(pairs(Path::new("/")), vec![("/".into(), "/".into())]);
    }

    /// Windows: the drive prefix and the root merge into "C:\", and
    /// each segment accumulates a valid navigable path (no incorrect "/").
    #[cfg(windows)]
    #[test]
    fn breadcrumbs_windows_drive() {
        assert_eq!(
            pairs(Path::new(r"C:\Users\user")),
            vec![
                (r"C:\".into(), r"C:\".into()),
                ("Users".into(), r"C:\Users".into()),
                ("user".into(), r"C:\Users\user".into()),
            ]
        );
    }

    #[cfg(windows)]
    #[test]
    fn breadcrumbs_windows_drive_root() {
        assert_eq!(
            pairs(Path::new(r"C:\")),
            vec![(r"C:\".into(), r"C:\".into())]
        );
    }

    #[test]
    fn upward_navigation_reveals_only_the_folder_just_left() {
        let parent = PathBuf::from("folder_01").join("folder_02");
        let child = parent.join("folder_03");

        assert_eq!(
            upward_navigation_child_name(&parent, &child).as_deref(),
            Some("folder_03")
        );
        assert_eq!(
            upward_navigation_child_name(&parent, &child.join("deeper")),
            None
        );
        assert_eq!(
            upward_navigation_child_name(&parent, &PathBuf::from("folder_01").join("folder_04")),
            None
        );
    }

    #[test]
    fn own_icon_only_for_self_iconed_types() {
        // Executables & co: EMBEDDED icon → "by path" route.
        for ext in ["exe", "scr", "cpl", "ico"] {
            assert!(has_own_icon(ext), "{ext} should carry its own icon");
        }
        // Ordinary types: "by extension" route (cached, no I/O).
        for ext in ["txt", "png", "pdf", "docx", "lnk", ""] {
            assert!(!has_own_icon(ext), "{ext} should NOT trigger per-file I/O");
        }
    }

    #[test]
    fn thumbnail_candidates_and_compact_height_keep_their_existing_modes() {
        assert_eq!(
            thumbnail_kind_for_row(FileKind::Image.as_i32(), "svg"),
            Some((FileKind::Image, true))
        );
        for ext in ["af", "afdesign", "afphoto", "afpub"] {
            assert_eq!(
                thumbnail_kind_for_row(FileKind::Image.as_i32(), ext),
                Some((FileKind::Image, false)),
                "{ext}"
            );
        }
        assert_eq!(
            thumbnail_kind_for_row(FileKind::Document.as_i32(), "pdf"),
            Some((FileKind::Document, false))
        );
        assert_eq!(
            thumbnail_kind_for_row(FileKind::Audio.as_i32(), "mp3"),
            Some((FileKind::Audio, false))
        );
        assert_eq!(
            thumbnail_kind_for_row(FileKind::Audio.as_i32(), "FLAC"),
            Some((FileKind::Audio, false))
        );
        for extension in [
            "3mf", "BLEND", "blend1", "blend2", "BLEND12", "stl", "STL", "obj", "OBJ", "glb",
            "GLTF",
        ] {
            assert_eq!(
                thumbnail_kind_for_row(FileKind::File.as_i32(), extension),
                Some((FileKind::File, false))
            );
        }
        for extension in [
            "step",
            "blender",
            "blend1bak",
            "blend-1",
            "blend\u{0661}",
            "",
            "blen",
        ] {
            assert!(
                thumbnail_kind_for_row(FileKind::File.as_i32(), extension).is_none(),
                "{extension}"
            );
        }
        assert!(thumbnail_kind_for_row(FileKind::Document.as_i32(), "docx").is_none());

        assert_eq!(effective_row_height(true, THUMB_DEFAULT_ZOOM, true), 76.0);
        assert_eq!(effective_row_height(false, THUMB_DEFAULT_ZOOM, true), 28.0);
        assert_eq!(effective_row_height(false, THUMB_DEFAULT_ZOOM, false), 76.0);
        // The setting never alters the list mode's levels.
        assert_eq!(effective_row_height(false, LIST_DEFAULT_ZOOM, true), 28.0);

        // Zoom scale: the LIST is a single-level floor and the
        // FIRST notch upward enters thumbnail mode. (The purely
        // constant invariants are verified at COMPILE TIME near the `const`s, see `_`.)
        assert_eq!(zoom_to_height(LIST_DEFAULT_ZOOM), 28.0); // list (floor)
        assert_eq!(zoom_to_height(THUMB_ZOOM), 52.0); // 1st thumbnail
        assert_eq!(zoom_to_height(MAX_ZOOM), 220.0); // sharp upper bound
    }

    #[test]
    fn item_spacing_expands_row_bands_without_changing_content_height() {
        let mut rows = vec![FileRow::default(), FileRow::default()];
        let content_height = effective_row_height(false, LIST_DEFAULT_ZOOM, false);

        layout_rows(&mut rows, LIST_DEFAULT_ZOOM, false, 8);

        assert_eq!(rows[0].visual_h, content_height + 8.0);
        assert_eq!(rows[1].visual_y, content_height + 8.0);
        let model = VecModel::from(rows);
        assert_eq!(row_index_at_content_y(&model, content_height + 7.0), 0);
        assert_eq!(row_index_at_content_y(&model, content_height + 8.0), 1);
    }

    #[test]
    fn zoom_keeps_the_single_visible_selection_at_the_same_screen_position() {
        let panel = Panel::with_mode(
            PathBuf::from("gallery"),
            columns::default_columns(),
            0,
            false,
        );
        let mut rows: Vec<FileRow> = (0..80)
            .map(|index| FileRow {
                name: format!("image-{index:02}.png").into(),
                preview_capable: true,
                selected: index == 22,
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, false, 0);
        let viewport = ZoomViewport {
            top: rows[20].visual_y + 10.0,
            height: 420.0,
            // Deliberately points at another row: the single visible
            // selection must take priority.
            pointer_y: 15.0,
        };
        let anchor =
            capture_zoom_anchor(&rows, viewport.top, viewport.height, viewport.pointer_y).unwrap();
        assert_eq!(anchor.index, 22);
        panel.viewport_top.set(viewport.top);
        panel.viewport_height.set(viewport.height);
        panel.replace_rows(rows);

        let new_top = zoom_panel_visuals(&panel, true, MAX_ZOOM, false, 0, false, viewport);
        let selected = panel.rows_model.row_data(anchor.index).unwrap();
        let selected_anchor_y = selected.visual_y + selected.visual_h * anchor.fraction - new_top;
        assert!((selected_anchor_y - anchor.viewport_y).abs() < 0.01);
        assert!(selected_anchor_y >= 0.0 && selected_anchor_y <= viewport.height);
        assert!((panel.viewport_top.get() - new_top).abs() < 0.01);
        assert_eq!(
            (panel.rendered_first.get(), panel.rendered_end.get()),
            row_range_for_content_span(
                &*panel.rows_model,
                (new_top - viewport.height).max(0.0),
                new_top + viewport.height * 2.0,
            )
        );
    }

    #[test]
    fn zoom_uses_the_pointer_for_multiple_or_offscreen_selections() {
        let mut rows: Vec<FileRow> = (0..100)
            .map(|index| FileRow {
                preview_capable: index % 2 == 0,
                selected: matches!(index, 2 | 31),
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        let top = rows[30].visual_y;
        let height = 360.0;
        let pointer_y = 95.0;
        let old_content_y = top + pointer_y;
        let expected_row = slice_geometry(&rows).index_at(old_content_y).unwrap();
        let anchor = capture_zoom_anchor(&rows, top, height, pointer_y).unwrap();
        assert_eq!(anchor.index, expected_row);

        layout_rows(&mut rows, MAX_ZOOM, true, 0);
        let new_top = restore_zoom_viewport_top(&rows, Some(anchor), top, height);
        let row = &rows[anchor.index];
        let restored_pointer_y = row.visual_y + row.visual_h * anchor.fraction - new_top;
        assert!((restored_pointer_y - pointer_y).abs() < 0.01);

        // Same policy with a single OFF-screen selection: no jump to
        // it, the user keeps the zone they're actually looking at.
        for row in &mut rows {
            row.selected = false;
        }
        rows[2].selected = true;
        let anchor = capture_zoom_anchor(&rows, new_top, height, pointer_y).unwrap();
        assert_ne!(anchor.index, 2);
        assert_eq!(
            anchor.index,
            slice_geometry(&rows).index_at(new_top + pointer_y).unwrap()
        );
    }

    #[test]
    fn zoom_falls_back_to_the_view_center_and_clamps_short_content() {
        let mut rows: Vec<FileRow> = (0..10)
            .map(|_| FileRow {
                preview_capable: true,
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, LIST_DEFAULT_ZOOM, false, 0);
        let viewport_height = 500.0;
        // The pointer is in the blank space below the 280 px of content; the center
        // (250 px), however, stays on a valid row.
        let anchor = capture_zoom_anchor(&rows, 0.0, viewport_height, 450.0).unwrap();
        assert_eq!(anchor.viewport_y, viewport_height * 0.5);

        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, false, 0);
        let top = restore_zoom_viewport_top(&rows, Some(anchor), 0.0, viewport_height);
        let row = &rows[anchor.index];
        let max_top =
            rows.last().unwrap().visual_y + rows.last().unwrap().visual_h - viewport_height;
        assert!((top - max_top).abs() < 0.01);
        let anchored_row_y = row.visual_y + row.visual_h * anchor.fraction - top;
        assert!(anchored_row_y >= 0.0 && anchored_row_y <= viewport_height);

        // If the content fits in the view again, no negative position or
        // one above the maximum can leak out to the Slint scrollbar.
        layout_rows(&mut rows, LIST_DEFAULT_ZOOM, false, 0);
        assert_eq!(
            restore_zoom_viewport_top(&rows, Some(anchor), 9_999.0, viewport_height),
            0.0
        );
    }

    #[test]
    fn variable_row_geometry_drives_hit_test_and_rubber_band() {
        let mut rows = vec![
            FileRow {
                preview_capable: true,
                ..Default::default()
            },
            FileRow {
                preview_capable: false,
                ..Default::default()
            },
            FileRow {
                preview_capable: true,
                ..Default::default()
            },
        ];
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        let model = VecModel::from(rows);

        assert_eq!(row_index_at_content_y(&model, 75.0), 0);
        assert_eq!(row_index_at_content_y(&model, 76.0), 1);
        assert_eq!(row_index_at_content_y(&model, 103.0), 1);
        assert_eq!(row_index_at_content_y(&model, 104.0), 2);
        assert_eq!(row_index_at_content_y(&model, 180.0), -1);
        assert_eq!(row_band_for_content_range(&model, 70.0, 110.0), (0, 2));
    }

    #[test]
    fn variable_row_binary_search_matches_a_linear_oracle_far_from_the_top() {
        let mut rows: Vec<FileRow> = (0..4_000)
            .map(|index| FileRow {
                preview_capable: index % 3 != 1,
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        let total_height = rows.last().map(|row| row.visual_y + row.visual_h).unwrap();
        let model = VecModel::from(rows.clone());

        // Samples every zone of the gallery, including exactly
        // at the heterogeneous boundaries where rounding errors appear.
        let mut samples = vec![-1.0, 0.0, total_height, total_height + 1.0];
        for row in rows.iter().step_by(37) {
            samples.extend([
                row.visual_y,
                row.visual_y + row.visual_h * 0.5,
                row.visual_y + row.visual_h,
            ]);
        }
        for y in samples {
            let expected = rows
                .iter()
                .position(|row| y >= row.visual_y && y < row.visual_y + row.visual_h)
                .map(|index| index as i32)
                .unwrap_or(-1);
            assert_eq!(row_index_at_content_y(&model, y), expected, "y={y}");
        }
    }

    #[test]
    fn render_window_is_exact_bounded_and_tracks_a_far_scroll() {
        let mut rows: Vec<FileRow> = (0..10_000)
            .map(|index| FileRow {
                preview_capable: index % 2 == 0,
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        let top = rows[8_500].visual_y;
        let height = 720.0;
        let range = slice_geometry(&rows).visible_range(top - height, top + height * 2.0);
        let expected = (range.start, range.end);
        let actual = mark_render_window(&mut rows, top, height, None);

        assert_eq!(actual, expected);
        assert!(actual.0 > 8_400, "the window must follow a distant scroll");
        assert!(
            actual.1 - actual.0 < 80,
            "the overscan must never materialize all 10,000 rows"
        );
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(
                row.rendered,
                index >= actual.0 && index < actual.1,
                "index={index}"
            );
        }

        let changed = render_window_changed_indices(0, 48, actual.0, actual.1);
        assert_eq!(
            changed.len(),
            48 + actual.1 - actual.0,
            "a distant jump must visit only the old and the new window"
        );
        assert_eq!(
            render_window_changed_indices(10, 20, 15, 25),
            vec![10, 11, 12, 13, 14, 20, 21, 22, 23, 24],
            "a normal scroll must not notify the shared area twice"
        );
    }

    #[test]
    fn filtered_render_model_keeps_logical_indexes_and_selection_in_sync() {
        let (rows_model, rendered_model) = new_row_models();
        let mut rows: Vec<FileRow> = (0..120)
            .map(|index| FileRow {
                name: format!("row-{index}").into(),
                preview_capable: index % 2 == 0,
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        let top = rows[80].visual_y;
        let (first, end) = mark_render_window(&mut rows, top, 300.0, None);
        rows_model.set_vec(rows);

        assert_eq!(rendered_model.row_count(), end - first);
        for visible in 0..rendered_model.row_count() {
            let row = rendered_model.row_data(visible).unwrap();
            assert_eq!(row.model_index, (first + visible) as i32);
        }

        let logical = first + (end - first) / 2;
        let mut row = rows_model.row_data(logical).unwrap();
        row.selected = true;
        rows_model.set_row_data(logical, row);
        assert!(
            rendered_model
                .row_data(logical - first)
                .is_some_and(|row| row.selected)
        );
    }

    #[test]
    fn changing_context_resets_the_exact_viewport_before_replacing_rows() {
        let panel = Panel::with_mode(PathBuf::from("old"), columns::default_columns(), 0, false);
        let mut rows: Vec<FileRow> = (0..2_000)
            .map(|index| FileRow {
                preview_capable: index % 2 == 0,
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        panel.viewport_top.set(rows[1_500].visual_y);
        panel.viewport_height.set(600.0);
        panel.replace_rows(rows.clone());
        assert!(panel.rendered_first.get() > 1_400);

        let previous_gen = panel.viewport_reset_gen.get();
        panel.reset_rows_viewport();
        panel.replace_rows(rows);
        assert_eq!(panel.viewport_top.get(), 0.0);
        assert_eq!(panel.rendered_first.get(), 0);
        assert_eq!(panel.viewport_reset_gen.get(), previous_gen.wrapping_add(1));
    }

    #[test]
    fn heterogeneous_rows_do_not_change_multi_selection_semantics() {
        let mut rows: Vec<FileRow> = (0..8)
            .map(|index| FileRow {
                preview_capable: index % 2 == 0,
                selected: matches!(index, 1 | 5 | 7),
                ..Default::default()
            })
            .collect();
        layout_rows(&mut rows, THUMB_DEFAULT_ZOOM, true, 0);
        let model = VecModel::from(rows);
        let base = snapshot_selection(&model);

        assert_eq!(selection_apply_band(&model, 2, 4, 1, &base), 6);
        assert_eq!(
            snapshot_selection(&model),
            vec![false, true, true, true, true, true, false, true]
        );
        assert_eq!(selection_apply_band(&model, 2, 5, 2, &base), 2);
        assert_eq!(
            snapshot_selection(&model),
            vec![false, true, false, false, false, false, false, true]
        );
    }

    /// A delegate can only be corrected by a row being written back, and a
    /// write only happens for a row the rule accepts. On screen the rule must
    /// therefore accept even an unchanged row — that re-push is the one chance
    /// a display left out of step has of catching up. Off screen it must keep
    /// refusing, or a hundred-thousand-entry folder would pay for every move.
    #[test]
    fn a_row_on_screen_is_pushed_back_even_when_nothing_changed() {
        let on_screen = FileRow {
            selected: false,
            rendered: true,
            ..Default::default()
        };
        let off_screen = FileRow {
            selected: false,
            rendered: false,
            ..Default::default()
        };

        assert!(
            selection_needs_write(&on_screen, false),
            "unchanged but visible: re-pushed so a stale delegate can catch up"
        );
        assert!(
            !selection_needs_write(&off_screen, false),
            "unchanged and invisible: nothing to correct, nothing to pay"
        );
        // A real change is always written, wherever the row sits.
        assert!(selection_needs_write(&off_screen, true));
        assert!(selection_needs_write(&on_screen, true));
    }

    #[test]
    fn collapsing_a_multiple_selection_is_told_apart_from_re_clicking_one_row() {
        // The distinction the deferred rename hangs on. On the clicked row the
        // two cases look identical — selected before, selected after — so only
        // "did anything else change" separates them.
        let rows: Vec<FileRow> = (0..5)
            .map(|index| FileRow {
                selected: matches!(index, 1..=3),
                ..Default::default()
            })
            .collect();
        let model = VecModel::from(rows);

        // Clicking one member of a multiple selection DROPS the others: the
        // user is narrowing down, not asking to edit a name.
        let (count, was_alone) = selection_set_only(&model, 2);
        assert_eq!(count, 1);
        assert!(
            !was_alone,
            "the click removed rows 1 and 3 from the selection"
        );
        assert_eq!(
            snapshot_selection(&model),
            vec![false, false, true, false, false]
        );

        // Clicking it AGAIN changes nothing — that is the second click Explorer
        // treats as "rename this".
        let (count, was_alone) = selection_set_only(&model, 2);
        assert_eq!(count, 1);
        assert!(was_alone);

        // And clicking a different, unselected row is a plain new selection.
        let (_, was_alone) = selection_set_only(&model, 4);
        assert!(!was_alone);
    }

    #[test]
    fn workspace_names_are_compared_trimmed_and_case_insensitive() {
        assert_eq!(
            normalized_workspace_name("  Café Project  "),
            "café project"
        );
        assert_eq!(
            normalized_workspace_name("CAFÉ PROJECT"),
            normalized_workspace_name("café project")
        );
    }

    #[test]
    fn type_ahead_filter_matches_any_name_substring() {
        assert!(name_contains_filter("user handbook", "han"));
        assert!(name_contains_filter("user handbook", "book"));
        assert!(name_contains_filter("HANDBOOK Notes", "book"));
        assert!(!name_contains_filter("user handbook", "report"));
    }

    #[test]
    fn rename_status_only_offers_force_replace_for_two_files() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "favnyr-rename-status-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.txt");
        std::fs::write(&source, b"source").unwrap();

        assert_eq!(
            rename_name_status(&source, "source.txt"),
            RenameNameStatus::Valid
        );
        assert_eq!(
            rename_name_status(&source, "free.txt"),
            RenameNameStatus::Valid
        );
        assert_eq!(
            entry_name_availability(&dir, "free.txt"),
            EntryNameAvailability::Available
        );
        assert_eq!(
            rename_name_status(&source, "../bad"),
            RenameNameStatus::Invalid
        );
        assert_eq!(
            entry_name_availability(&dir, "../bad"),
            EntryNameAvailability::Invalid
        );

        std::fs::write(dir.join("target.txt"), b"target").unwrap();
        assert_eq!(
            entry_name_availability(&dir, "target.txt"),
            EntryNameAvailability::ExistingNonDirectory
        );
        assert_eq!(
            rename_name_status(&source, "target.txt"),
            RenameNameStatus::ReplaceableFile
        );

        std::fs::create_dir(dir.join("target-dir")).unwrap();
        assert_eq!(
            entry_name_availability(&dir, "target-dir"),
            EntryNameAvailability::ExistingDirectory
        );
        assert_eq!(
            rename_name_status(&source, "target-dir"),
            RenameNameStatus::Conflict
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn image_depth_separates_color_bits_from_alpha() {
        assert_eq!(
            format_img_meta(1920, 1080, 24, true, Lang::En),
            ("1920x1080".to_string(), "24-bit + alpha".to_string())
        );
        assert_eq!(
            format_img_meta(800, 600, 24, false, Lang::En),
            ("800x600".to_string(), "24-bit".to_string())
        );
        // The alpha bits are excluded from `bits`, and the wording follows the
        // catalogue: an RGBA8 image reads as colour depth, not as 32 bits.
        assert_eq!(
            format_img_meta(800, 600, 24, true, Lang::Fr).1,
            "24 bits + alpha".to_string()
        );
    }

    #[test]
    fn opener_filter_searches_label_program_arguments_and_extensions() {
        let opener = openers::Opener {
            id: "editor".into(),
            label: "Text Editor".into(),
            program: r"C:\Apps\Editor.exe".into(),
            assoc: Some("Applications\\Editor.exe".into()),
            icon: openers::OpenerIcon::None,
            archive_dialog: false,
            args: vec!["--wait".into(), "{file}".into()],
            default_exts: vec!["rs".into()],
            default_no_ext: false,
            used_exts: vec!["txt".into()],
            use_count: 0,
            last_used: 0,
            elevated: false,
            ctx_menu: 0,
            ctx_exts: Vec::new(),
        };
        for needle in ["text", "editor.exe", "--wait", "rs", "txt"] {
            assert!(opener_matches_filter(&opener, needle), "{needle}");
        }
        assert!(!opener_matches_filter(&opener, "archiver"));
    }

    #[test]
    fn picker_filter_is_trimmed_case_insensitive_and_non_destructive() {
        let item = |id: &str, label: &str| OpenerItem {
            id: id.into(),
            label: label.into(),
            available: true,
            icon: Image::default(),
            icon_kind: 0,
        };
        let cached = vec![
            item("image", "Image Editor"),
            item("reader", "Document Reader"),
            item("browser", "Web Browser"),
        ];

        let visible = filtered_ow_picker_items(&cached, "  EDITOR ");
        assert_eq!(
            visible
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["image"]
        );
        assert!(filtered_ow_picker_items(&cached, "missing").is_empty());
        assert_eq!(filtered_ow_picker_items(&cached, "").len(), cached.len());
        assert_eq!(
            cached.len(),
            3,
            "filtering must leave the full cache intact"
        );
    }

    #[test]
    fn async_listing_only_accepts_the_latest_matching_navigation() {
        let path = PathBuf::from("network-a");
        let mut panel = Panel::with_mode(path.clone(), columns::default_columns(), 0, false);
        panel.pending_listing = true;
        panel.listing_gen = 7;

        assert!(async_listing_is_current(&panel, 7, &path));
        assert!(!async_listing_is_current(&panel, 6, &path));
        assert!(!async_listing_is_current(&panel, 7, Path::new("network-b")));

        panel.pending_listing = false;
        assert!(!async_listing_is_current(&panel, 7, &path));
    }

    #[cfg(windows)]
    #[test]
    fn dropped_files_can_launch_windows_programs_and_batch_scripts() {
        for candidate in ["tool.exe", "tool.COM", "tool.cmd", "tool.BaT"] {
            assert!(is_drop_runnable(Path::new(candidate)), "{candidate}");
        }
        for candidate in ["notes.txt", "archive.zip", "folder"] {
            assert!(!is_drop_runnable(Path::new(candidate)), "{candidate}");
        }
    }

    /// Two items of one paste must never aim at the same destination. Nothing
    /// is on disk while the job is being arbitrated, so the filesystem check
    /// beside this one cannot answer: a name typed in the popup differing only
    /// in case from one already resolved would be accepted, and the second copy
    /// would land on the first.
    #[test]
    fn a_paste_never_lets_two_items_claim_one_destination() {
        let job = PasteJob {
            op: ClipOp::Copy,
            dst_dir: PathBuf::from("/dst"),
            source_order: vec![PathBuf::from("/src/a.txt")],
            pending: std::collections::VecDeque::new(),
            resolved: vec![(
                PathBuf::from("/src/a.txt"),
                PathBuf::from("/dst/Merged.txt"),
                Placement::Free,
            )],
            current: None,
            conflicts: 0,
            apply_to_rest: None,
            transient_cleanup: None,
            manual_insertion: None,
        };

        assert!(job.claims(Path::new("/dst/Merged.txt")), "the exact name");
        assert!(
            !job.claims(Path::new("/dst/Other.txt")),
            "an unrelated name stays free"
        );
        // The platform decides whether a different spelling is the same file.
        assert_eq!(
            job.claims(Path::new("/dst/merged.txt")),
            cfg!(windows),
            "case follows the filesystem's own rule"
        );
    }

    /// What faces what decides the answers offered: folders merge, files
    /// are replaced, a file facing a folder is only ever asked, and a copy
    /// into its own folder, or into a folder holding it, can only be renamed.
    #[test]
    fn a_paste_conflict_offers_what_the_two_sides_allow() {
        let folder = crate::test_support::TestFolder::new();
        let root = folder.0.clone();
        let source = root.join("source");
        let target = root.join("target");
        for dir in [
            source.join("folder01"),
            source.join("folder02"),
            target.join("folder01"),
            target.join("file02"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in [
            source.join("file01"),
            source.join("file02"),
            target.join("file01"),
        ] {
            std::fs::write(file, b"x").unwrap();
        }
        std::fs::write(target.join("folder02"), b"x").unwrap();
        let job = PasteJob {
            op: ClipOp::Copy,
            dst_dir: target.clone(),
            source_order: Vec::new(),
            pending: std::collections::VecDeque::new(),
            resolved: Vec::new(),
            current: None,
            conflicts: 0,
            apply_to_rest: None,
            transient_cleanup: None,
            manual_insertion: None,
        };
        let kind = |src: &Path| conflict_kind(&job, src, &target.join(src.file_name().unwrap()));
        assert_eq!(kind(&source.join("folder01")), ConflictKind::Folders);
        assert_eq!(kind(&source.join("file01")), ConflictKind::Files);
        assert_eq!(kind(&source.join("file02")), ConflictKind::Mixed);
        assert_eq!(kind(&source.join("folder02")), ConflictKind::Mixed);
        assert_eq!(kind(&target.join("file01")), ConflictKind::RenameOnly);
        // The pasted folder lives in the one it would merge into.
        let inner = target.join("folder01").join("folder01");
        std::fs::create_dir(&inner).unwrap();
        assert_eq!(
            conflict_kind(&job, &inner, &target.join("folder01")),
            ConflictKind::RenameOnly
        );
        assert_eq!(
            ConflictKind::Folders.default_choice(),
            ConflictChoice::Primary
        );
        assert_eq!(
            ConflictKind::Mixed.default_choice(),
            ConflictChoice::KeepBoth
        );

        #[cfg(unix)]
        {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&target, &alias).unwrap();
            let job = PasteJob {
                dst_dir: alias,
                ..job
            };
            assert_eq!(
                conflict_kind(
                    &job,
                    &target.join("folder01"),
                    &job.dst_dir.join("folder01")
                ),
                ConflictKind::RenameOnly
            );
        }
    }

    #[test]
    fn resolved_conflicts_return_to_the_original_selection_order() {
        let source_order = vec![
            PathBuf::from("source").join("first.txt"),
            PathBuf::from("source").join("second.txt"),
            PathBuf::from("source").join("third.txt"),
        ];
        let mut resolved = vec![
            (
                source_order[1].clone(),
                PathBuf::from("target").join("second.txt"),
                Placement::Free,
            ),
            (
                source_order[2].clone(),
                PathBuf::from("target").join("third.txt"),
                Placement::Free,
            ),
            (
                source_order[0].clone(),
                PathBuf::from("target").join("renamed_first.txt"),
                Placement::Free,
            ),
        ];

        sort_resolved_by_source_order(&mut resolved, &source_order);
        assert_eq!(
            resolved
                .iter()
                .map(|(source, _, _)| source.as_path())
                .collect::<Vec<_>>(),
            source_order
                .iter()
                .map(PathBuf::as_path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_reorder_switching_a_folder_to_manual_order_keeps_what_was_on_screen() {
        let shown: Vec<String> = ["folder01", "File03.txt", "File01.txt", "File02.txt"]
            .map(String::from)
            .to_vec();
        // A folder leaving its sort starts from the order its view shows,
        // then takes the move: the first file dropped after the last one.
        let selected = HashSet::from(["File03.txt".to_string()]);
        let next = move_selected_names(&shown, &selected, 4).unwrap();
        let mut store = FolderStateStore::default();
        let directory = PathBuf::from("root").join("folder05");
        assert!(store.enable(&directory, shown.clone()));
        assert!(project_visible_order(
            store.order_mut(&directory).unwrap(),
            &shown,
            &next
        ));
        assert_eq!(
            store.order(&directory).unwrap(),
            ["folder01", "File01.txt", "File02.txt", "File03.txt"]
        );
        // A later listing adds what the view was hiding after everything
        // else, and leaves the given order alone.
        let mut listing = next.clone();
        listing.push(".hidden01".to_string());
        store.reconcile(&directory, &listing);
        assert_eq!(
            store.order(&directory).unwrap(),
            [
                "folder01",
                "File01.txt",
                "File02.txt",
                "File03.txt",
                ".hidden01"
            ]
        );
        // A hidden name already stored keeps its slot through a later move.
        let visible: Vec<String> = next.clone();
        let moved = move_selected_names(
            &visible,
            &HashSet::from(["folder01".to_string()]),
            visible.len(),
        )
        .unwrap();
        let order = store.order_mut(&directory).unwrap();
        order.insert(1, ".hidden02".to_string());
        assert!(project_visible_order(order, &visible, &moved));
        assert_eq!(order[1], ".hidden02");
        assert_eq!(order[0], "File01.txt");
    }

    #[test]
    fn a_text_preview_is_one_short_line() {
        assert_eq!(
            text_preview("line01\r\n\n  line02\tend"),
            "line01 line02 end"
        );
        let long = "word ".repeat(200);
        let preview = text_preview(&long);
        assert_eq!(preview.chars().count(), 121);
        assert!(preview.ends_with('…'));
        // Past what is read, only blanks hide nothing; a word does.
        let padded = format!("word01{}", " ".repeat(1000));
        assert_eq!(text_preview(&padded), "word01");
        assert_eq!(text_preview(&format!("{padded}word02")), "word01…");
    }

    #[test]
    fn a_proposed_name_avoids_collisions_without_repeated_failed_queries() {
        let occupied = ["File01.bin", "File01 (2).bin"];
        assert_eq!(
            proposed_name("File01", ".bin", |name| Some(!occupied.contains(&name))),
            "File01 (3).bin"
        );
        let mut queries = 0;
        assert_eq!(
            proposed_name("File01", ".bin", |_| {
                queries += 1;
                None
            }),
            "File01.bin"
        );
        assert_eq!(queries, 1);
    }

    #[test]
    fn a_tab_refuses_only_a_drop_that_changes_nothing_or_recurses() {
        let folder01 = PathBuf::from("root").join("folder01");
        let folder02 = PathBuf::from("root").join("folder02");
        let selection = vec![folder01.join("my_file.pdf"), folder01.join("folder03")];
        // Everything already sits there: releasing would be a no-op.
        assert!(folder_drop_is_refused(&selection, &folder01));
        // Another folder takes it, even one holding part of the selection.
        assert!(!folder_drop_is_refused(&selection, &folder02));
        let mixed = vec![folder01.join("my_file.pdf"), folder02.join("my_file.txt")];
        assert!(!folder_drop_is_refused(&mixed, &folder01));
        // A dragged folder cannot receive itself or go inside itself.
        assert!(folder_drop_is_refused(
            &selection,
            &folder01.join("folder03")
        ));
        assert!(folder_drop_is_refused(
            &selection,
            &folder01.join("folder03").join("folder04")
        ));
        assert!(folder_drop_is_refused(&[], &folder02));
    }

    #[test]
    fn file_drop_rejects_the_source_itself_and_folder_descendants() {
        let album = PathBuf::from("gallery").join("album");
        let sources = vec![album.clone()];

        assert!(paths_conflict_with_drop_target(&sources, &album, true));
        assert!(paths_conflict_with_drop_target(
            &sources,
            &album.join("subfolder"),
            true
        ));
        assert!(!paths_conflict_with_drop_target(
            &sources,
            &PathBuf::from("gallery").join("other"),
            true
        ));

        let filtered = filter_drop_sources(
            vec![album.clone(), PathBuf::from("gallery").join("notes.txt")],
            &album.join("subfolder"),
        );
        assert_eq!(filtered, [PathBuf::from("gallery").join("notes.txt")]);

        let file = PathBuf::from("gallery").join("notes.txt");
        assert!(paths_conflict_with_drop_target(
            std::slice::from_ref(&file),
            &file,
            false
        ));
    }

    #[test]
    fn rename_redirects_shortcuts_without_touching_neighboring_paths() {
        let mut redirects = std::collections::BTreeMap::from([
            (
                "root/original_shortcut".to_string(),
                "root/directory_a/nested".to_string(),
            ),
            (
                "root/other_shortcut".to_string(),
                "root/directory_ab".to_string(),
            ),
        ]);
        let visible = vec![
            PathBuf::from("root/directory_a"),
            PathBuf::from("root/directory_ab"),
        ];

        assert!(redirect_shortcuts_after_rename(
            &mut redirects,
            &visible,
            Path::new("root/directory_a"),
            Path::new("root/directory_b"),
        ));
        // Compared as PATHS: a redirect is rebuilt with the platform's own
        // separator, which is not a fact about the redirection.
        assert_eq!(
            redirects.get("root/original_shortcut").map(Path::new),
            Some(Path::new("root/directory_b/nested"))
        );
        assert_eq!(
            redirects.get("root/directory_a").map(Path::new),
            Some(Path::new("root/directory_b"))
        );
        assert_eq!(
            redirects.get("root/other_shortcut").map(Path::new),
            Some(Path::new("root/directory_ab"))
        );
    }

    #[test]
    fn rename_relocates_open_tabs_histories_and_closed_tabs() {
        let source = PathBuf::from("root/directory_a");
        let destination = PathBuf::from("root/directory_b");
        let mut panels = vec![Panel::with_mode(
            source.clone(),
            columns::default_columns(),
            0,
            false,
        )];
        panels[0].tabs.open(source.join("nested"), false);
        panels[0]
            .tabs
            .open(PathBuf::from("root/directory_ab"), false);
        panels[0].displayed_path = source.join("shown");
        panels[0].tabs.tabs[0].history.push(source.join("history"));
        let mut closed_tabs = vec![
            tab("root/directory_a/closed"),
            tab("root/directory_ab/closed"),
        ];

        assert!(relocate_open_paths(
            &mut panels,
            &mut closed_tabs,
            &source,
            &destination
        ));

        assert_eq!(panels[0].displayed_path, destination.join("shown"));
        assert_eq!(panels[0].tabs.tabs[0].current_path, destination);
        assert_eq!(
            panels[0].tabs.tabs[0].history.stack,
            vec![
                PathBuf::from("root/directory_b"),
                PathBuf::from("root/directory_b/history"),
            ]
        );
        assert_eq!(
            panels[0].tabs.tabs[1].current_path,
            PathBuf::from("root/directory_b/nested")
        );
        assert_eq!(
            panels[0].tabs.tabs[2].current_path,
            PathBuf::from("root/directory_ab")
        );
        assert_eq!(
            closed_tabs
                .iter()
                .map(|tab| Path::new(tab.path.as_str()))
                .collect::<Vec<_>>(),
            vec![
                Path::new("root/directory_b/closed"),
                Path::new("root/directory_ab/closed")
            ]
        );
        assert!(!relocate_open_paths(
            &mut panels,
            &mut closed_tabs,
            Path::new("root/missing"),
            Path::new("root/replacement")
        ));
    }

    // Workspace "modified" detection -----

    #[test]
    fn grid_state_restoration_preserves_legacy_zoom_precedence() {
        for preview in [false, true] {
            for zoom in [None, Some(-4), Some(0), Some(5), Some(100)] {
                let mut saved = tab("folder01");
                saved.preview = preview;
                saved.zoom = zoom;
                let restored = tab_from_state(saved.clone());
                let expected_zoom =
                    zoom.map(|z| z.clamp(MIN_ZOOM, MAX_ZOOM))
                        .unwrap_or(if preview {
                            THUMB_DEFAULT_ZOOM
                        } else {
                            LIST_DEFAULT_ZOOM
                        });
                assert_eq!(restored.item_arrangement, ItemArrangement::List);
                assert_eq!(restored.zoom, expected_zoom);
                assert_eq!(restored.preview, expected_zoom >= THUMB_ZOOM);
                assert_eq!(restored.grid_zoom, None);

                saved.item_arrangement = ItemArrangement::Grid;
                saved.grid_zoom = Some(100);
                let restored = tab_from_state(saved);
                assert_eq!(restored.zoom, expected_zoom);
                assert_eq!(restored.preview, preview);
                assert_eq!(restored.grid_zoom, Some(MAX_GRID_ZOOM));
            }
        }
        let mut saved = tab("folder01");
        saved.grid_zoom = Some(-4);
        assert_eq!(tab_from_state(saved).grid_zoom, Some(MIN_GRID_ZOOM));
    }

    #[test]
    fn grid_state_follows_duplication_closed_tabs_and_workspace_restore() {
        for item_arrangement in [ItemArrangement::List, ItemArrangement::Grid] {
            for preview in [false, true] {
                let mut saved = tab("folder01");
                saved.item_arrangement = item_arrangement;
                saved.preview = preview;
                saved.zoom = Some(if preview { 5 } else { 0 });
                saved.grid_zoom = Some(3);
                saved.show_hidden = true;
                saved.sort_column = SortColumn::Size;
                saved.sort_order = SortOrder::Desc;
                saved.group_mode = GroupMode::Mixed;
                let mut original = tab_from_state(saved.clone());
                original.cursor = 7;
                original.selection_anchor = 4;
                let mut book = TabBook {
                    identity: Default::default(),
                    selection: Default::default(),
                    focused_group: None,
                    active_group: None,
                    groups: Default::default(),
                    tabs: vec![original],
                    active: 0,
                };
                assert!(book.duplicate(0));
                assert_eq!(tab_to_state(&book.tabs[1]), saved);
                assert_eq!(book.tabs[1].cursor, -1);
                assert_eq!(book.tabs[1].selection_anchor, -1);

                let closed = tab_to_state(&book.close(1).unwrap());
                assert_eq!(tab_to_state(&tab_from_state(closed)), saved);
                let workspace = ws(vec![panel(vec![saved.clone()])]);
                let (panels, _, _) = build_panels(workspace.clone(), "Group");
                assert_eq!(tab_to_state(&panels[0].tabs.tabs[0]), saved);
                let captured = ws(panels.iter().map(panel_to_state).collect());
                assert!(!workspaces_differ(&workspace, &captured));
            }
        }
    }

    #[test]
    fn grid_state_changes_are_part_of_the_workspace_signature() {
        let original = ws(vec![panel(vec![tab("folder01")])]);
        let mut changed = original.clone();
        changed.panels[0].tabs[0].item_arrangement = ItemArrangement::Grid;
        assert!(workspaces_differ(&original, &changed));
        changed = original.clone();
        changed.panels[0].tabs[0].grid_zoom = Some(3);
        assert!(workspaces_differ(&original, &changed));
    }

    #[test]
    fn grid_state_transfer_accepts_old_payloads_and_appends_new_fields() {
        for payload in [
            "folder01\tsize\t1\t1\t0\tfolders",
            "folder01\tsize\t1\t1\t0\tfolders\t20\t40",
            "folder01\tsize\t1\t1\t0\tfolders\t20\t40\t5",
        ] {
            let (tab, _) = deserialize_tab(payload).unwrap();
            assert_eq!(tab.item_arrangement, ItemArrangement::List);
            assert_eq!(tab.grid_zoom, None);
            assert!(tab.preview);
        }
        for preview in [false, true] {
            let mut saved = tab("folder01");
            saved.item_arrangement = ItemArrangement::Grid;
            saved.preview = preview;
            saved.zoom = Some(5);
            saved.grid_zoom = Some(3);
            let original = tab_from_state(saved.clone());
            let payload = serialize_tab(&original, (-200, 400));
            let fields: Vec<_> = payload.split('\t').collect();
            assert_eq!(&fields[6..9], &["-200", "400", "5"]);
            assert_eq!(&fields[9..], &["grid", "3", "", "1", "0", ""]);
            let (restored, drop) = deserialize_tab(&payload).unwrap();
            assert_eq!(drop, Some((-200, 400)));
            assert_eq!(tab_to_state(&restored), saved);
            let (legacy, _) = deserialize_tab(&fields[..9].join("\t")).unwrap();
            assert_eq!(legacy.item_arrangement, ItemArrangement::List);
            assert_eq!(legacy.zoom, 5);
        }
        let (fallback, _) =
            deserialize_tab("folder01\tname\t1\t0\t0\tfolders\t0\t0\t0\tfuture\tbad").unwrap();
        assert_eq!(fallback.item_arrangement, ItemArrangement::List);
        assert_eq!(fallback.grid_zoom, None);
    }

    #[test]
    fn secondary_sort_survives_tab_transfer_and_marks_the_workspace_modified() {
        let mut saved = tab("folder01");
        saved.zoom = Some(LIST_DEFAULT_ZOOM);
        saved.secondary_sort = Some(SecondarySort {
            column: SortColumn::Created,
            order: SortOrder::Desc,
            group_dates_by_day: true,
        });
        let original = tab_from_state(saved.clone());
        let (restored, _) = deserialize_tab(&serialize_tab(&original, (0, 0))).unwrap();
        assert_eq!(tab_to_state(&restored), saved);

        let initial = ws(vec![panel(vec![tab("folder01")])]);
        let changed = ws(vec![panel(vec![saved])]);
        assert!(workspaces_differ(&initial, &changed));
    }

    #[test]
    fn grid_state_detachment_keeps_tab_order_active_index_and_native_paths() {
        let mut saved = panel(vec![tab("ignored01"), tab("ignored02")]);
        saved.active_tab = 1;
        saved.tab_bar_mode = 2;
        saved.vbar_width = 170.0;
        saved.tabs[0].item_arrangement = ItemArrangement::Grid;
        saved.tabs[0].zoom = Some(5);
        saved.tabs[0].grid_zoom = Some(3);
        saved.tabs[0].preview = false;
        saved.tabs[1].zoom = Some(0);
        let dirs = vec![PathBuf::from("folder01"), PathBuf::from("folder02")];
        let arguments = crate::detached_view::arguments(&saved, &dirs, None).unwrap();
        let packet = crate::detached_view::parse(arguments.into_iter().skip(1)).unwrap();
        let restored = Panel::from_detached(&packet.view, &packet.dirs, "Group").unwrap();
        assert_eq!(restored.tabs.active, 1);
        assert_eq!(restored.displayed_path, dirs[1]);
        assert_eq!(restored.tab_bar_mode, 2);
        assert_eq!(restored.vbar_user_w, 170.0);
        for (tab, path) in restored.tabs.tabs.iter().zip(&dirs) {
            assert_eq!(&tab.current_path, path);
        }
        for (tab, path) in saved.tabs.iter_mut().zip(&dirs) {
            tab.path = path.display().to_string();
        }
        assert_eq!(panel_to_state(&restored), saved);
        assert!(Panel::from_detached(&saved, &[], "Group").is_none());
        assert!(Panel::from_detached(&saved, &dirs[..1], "Group").is_none());
    }

    #[test]
    fn a_preview_tab_travels_to_another_window_as_the_native_path_of_its_file() {
        let folder = PathBuf::from("folder01");
        let file = folder.join("my_file.txt");
        let mut previewing = tab("folder01");
        previewing.preview_file = Some("my_file.txt".into());
        let tabs = [tab_from_state(previewing), tab_from_state(tab("folder02"))];
        // Detached or dragged to another window: the file itself is carried.
        let dirs: Vec<PathBuf> = tabs.iter().map(tabs::native_location).collect();
        assert_eq!(dirs, [file.clone(), PathBuf::from("folder02")]);
        let saved = panel(tabs.iter().map(tab_to_state).collect());
        let arguments = crate::detached_view::arguments(&saved, &dirs, None).unwrap();
        let packet = crate::detached_view::parse(arguments.into_iter().skip(1)).unwrap();
        let restored = Panel::from_detached(&packet.view, &packet.dirs, "Group").unwrap();
        assert_eq!(restored.tabs.tabs[0].current_path, folder);
        assert_eq!(
            restored.tabs.tabs[0].preview_file.as_deref(),
            Some(file.as_path())
        );
        assert!(restored.tabs.tabs[1].preview_file.is_none());
        // The single-tab payload carries it by name.
        let (received, _) = deserialize_tab(&serialize_tab(&tabs[0], (0, 0))).unwrap();
        assert_eq!(received.preview_file.as_deref(), Some(file.as_path()));
    }

    fn tab(path: &str) -> TabState {
        TabState {
            tab_group_id: None,
            path: path.into(),
            sort_column: SortColumn::Name,
            sort_order: SortOrder::Asc,
            secondary_sort: None,
            preview: false,
            show_hidden: false,
            group_mode: GroupMode::FoldersFirst,
            group: favnyr_core::fs::GroupSettings::default(),
            zoom: None,
            item_arrangement: ItemArrangement::List,
            grid_zoom: None,
            preview_file: None,
        }
    }

    fn panel(tabs: Vec<TabState>) -> ViewState {
        ViewState {
            tab_groups: Default::default(),
            stretch: 1.0,
            active_tab: 0,
            tabs,
            columns: columns::default_columns(),
            tab_bar_mode: 0,
            tab_bar_restore_mode: 0,
            vbar_width: 0.0,
        }
    }

    #[test]
    fn hidden_tab_bar_preserves_tabs_and_restores_its_position_after_serialization() {
        for mode in 0..=2 {
            let mut panel =
                Panel::with_mode("folder01".into(), columns::default_columns(), mode, false);
            panel.tabs.tabs.push(Tab::new("folder02".into(), false));
            panel.tabs.active = 1;
            panel.tabs_viewport_x = -80.0;
            assert!(panel.set_tab_bar_mode(-1));
            assert_eq!(panel.tab_bar_mode, 3);
            assert_eq!(panel.tabs_viewport_x, 0.0);
            let saved = panel_to_state(&panel);
            let text = toml::to_string(&saved).unwrap();
            let mut restored: ViewState = toml::from_str(&text).unwrap();
            restored.sanitize();
            assert_eq!(restored, saved);
            let dirs = [PathBuf::from("folder01"), PathBuf::from("folder02")];
            let mut panel = Panel::from_detached(&restored, &dirs, "Group").unwrap();
            assert_eq!(panel.tabs.active, 1);
            assert_eq!(panel.tabs.tabs.len(), 2);
            assert!(panel.set_tab_bar_mode(-1));
            assert_eq!(panel.tab_bar_mode, mode);
            assert!(!panel.set_tab_bar_mode(i32::from(mode)));
        }
        let mut old: ViewState =
            toml::from_str("tab_bar_mode = 2\n[[tabs]]\npath = 'folder01'").unwrap();
        old.sanitize();
        assert_eq!(old.tab_bar_mode, 2);
        assert_eq!(old.tab_bar_restore_mode, 0);
        old.tab_bar_mode = 255;
        old.tab_bar_restore_mode = 255;
        old.sanitize();
        assert_eq!((old.tab_bar_mode, old.tab_bar_restore_mode), (0, 0));
    }

    fn ws(panels: Vec<ViewState>) -> WorkspaceState {
        WorkspaceState {
            active_panel: 0,
            panels,
            layout: None,
            workspace_name: None,
            closed_tabs: Vec::new(),
            sidebar_sections: SidebarSectionsState::default(),
        }
    }

    /// Adding an open tab constitutes a workspace modification.
    #[test]
    fn differ_detects_added_tab() {
        let a = ws(vec![panel(vec![tab(r"C:\a")])]);
        let b = ws(vec![panel(vec![tab(r"C:\a"), tab(r"C:\b")])]);
        assert!(workspaces_differ(&a, &b));
    }

    /// A per-tab display setting (hidden files, previews, sort) counts.
    #[test]
    fn differ_detects_per_tab_settings() {
        let a = ws(vec![panel(vec![tab(r"C:\a")])]);
        let mut b = ws(vec![panel(vec![tab(r"C:\a")])]);
        b.panels[0].tabs[0].show_hidden = true;
        assert!(workspaces_differ(&a, &b));

        let mut c = ws(vec![panel(vec![tab(r"C:\a")])]);
        c.panels[0].tabs[0].preview = true;
        assert!(workspaces_differ(&a, &c));

        // The thumbnail zoom is saved with the view, so changing it has to
        // raise the asterisk like any other per-tab setting — the title and
        // the Update button both read this one comparison.
        let mut d = ws(vec![panel(vec![tab(r"C:\a")])]);
        d.panels[0].tabs[0].zoom = Some(4);
        assert!(workspaces_differ(&a, &d));

        // Two levels that differ are two different states, even inside
        // preview mode where `preview` alone cannot tell them apart.
        let mut e = ws(vec![panel(vec![tab(r"C:\a")])]);
        e.panels[0].tabs[0].zoom = Some(2);
        let mut f = ws(vec![panel(vec![tab(r"C:\a")])]);
        f.panels[0].tabs[0].zoom = Some(5);
        assert!(workspaces_differ(&e, &f));
    }

    /// Tab bar position (per-view): counted.
    #[test]
    fn differ_detects_tab_bar_mode() {
        let a = ws(vec![panel(vec![tab(r"C:\a")])]);
        let mut b = ws(vec![panel(vec![tab(r"C:\a")])]);
        b.panels[0].tab_bar_mode = 1;
        assert!(workspaces_differ(&a, &b));
    }

    /// A left-bar section's collapse state goes through the same signature as
    /// the tabs: the asterisk and the Update button can never diverge.
    #[test]
    fn differ_detects_sidebar_section_state() {
        let a = ws(vec![panel(vec![tab(r"C:\a")])]);
        let mut b = a.clone();
        b.sidebar_sections.favorites_collapsed = true;
        assert!(workspaces_differ(&a, &b));

        b.sidebar_sections.favorites_collapsed = false;
        b.sidebar_sections.network_collapsed = true;
        assert!(workspaces_differ(&a, &b));
    }

    #[test]
    fn sidebar_section_state_survives_app_state_capture_and_reset() {
        let mut saved = ws(vec![panel(vec![tab(r"C:\a")])]);
        saved.sidebar_sections = SidebarSectionsState {
            shortcuts_collapsed: true,
            favorites_collapsed: true,
            drives_collapsed: false,
            network_collapsed: true,
        };
        let config = Config {
            sidebar_section_order: [
                SidebarSection::Favorites,
                SidebarSection::Network,
                SidebarSection::Drives,
                SidebarSection::Shortcuts,
            ],
            ..Config::default()
        };
        let state = AppState::from_workspace(config.clone(), saved.clone());
        assert_eq!(
            state.capture_workspace().sidebar_sections,
            saved.sidebar_sections
        );

        state.reset_to_blank();
        assert_eq!(
            state.capture_workspace().sidebar_sections,
            SidebarSectionsState::default()
        );
        // Reset and loading a workspace never touch the
        // global section order preference.
        assert_eq!(
            state.snapshot_config().sidebar_section_order,
            config.sidebar_section_order
        );
    }

    /// Volatile fields (split ratios, column widths, active tab or panel,
    /// and `workspace_name`) don't affect the workspace's persistent state.
    #[test]
    fn differ_ignores_volatile_fields() {
        let base = ws(vec![panel(vec![tab(r"C:\a")]), panel(vec![tab(r"C:\b")])]);
        let mut other = base.clone();
        // Split ratios.
        other.panels[0].stretch = 2.5;
        // Active tab / panel (simple focus).
        other.active_panel = 1;
        other.panels[1].active_tab = 0;
        // Vertical bar width + attached name.
        other.panels[0].vbar_width = 220.0;
        other.workspace_name = Some("My Workspace".into());
        // Columns (resized widths).
        if let Some(c) = other.panels[0].columns.first_mut() {
            c.width += 40.0;
        }
        assert!(!workspaces_differ(&base, &other));
    }

    /// Idempotence: a workspace never differs from itself.
    #[test]
    fn differ_reflexive() {
        let a = ws(vec![panel(vec![tab(r"C:\a"), tab(r"C:\b")])]);
        assert!(!workspaces_differ(&a, &a.clone()));
    }
}
