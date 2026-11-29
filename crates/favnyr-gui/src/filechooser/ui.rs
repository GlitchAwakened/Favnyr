//! Read-only picker controller. Listing and selection checks run off the UI thread.

use std::cell::RefCell;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use favnyr_core::{
    Config, Lang, fs, paths,
    theme::{BuiltinTheme, Scheme},
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use super::{
    filters::{Filters, ListedEntry},
    selection::Selection,
    service::{Hub, Request},
};

#[path = "navigation.rs"]
mod navigation;
#[path = "previews.rs"]
mod previews;
#[path = "settings.rs"]
mod settings;
#[cfg(test)]
#[path = "ui_tests.rs"]
mod tests;
use crate::item_geometry::{GridLayout, grid_from_ui, grid_image_size, grid_to_ui};
use crate::navigation_history::NavHistory;
use crate::{ChooserChoice, ChooserRow, FileChooserWindow, Theme, file_uri, i18n, theme};

/// The dialog's address bar, as the shared completion rules see it.
struct Bar<'a>(&'a FileChooserWindow);

impl crate::path_bar::AddressBar for Bar<'_> {
    fn line(&self) -> String {
        self.0.get_address_text().to_string()
    }

    fn rewrite_line(&self, text: &str) {
        self.0.set_address_text(text.into());
        self.0
            .set_address_caret_serial(self.0.get_address_caret_serial() + 1);
    }

    fn show_offers(&self, rows: Vec<String>, ghost: &str, can_complete: bool) {
        let rows: Vec<SharedString> = rows.into_iter().map(SharedString::from).collect();
        self.0
            .set_address_suggestions(ModelRc::new(VecModel::from(rows)));
        self.0.set_address_suggestion_index(-1);
        self.show_tail(ghost, can_complete);
    }

    fn show_tail(&self, tail: &str, can_complete: bool) {
        self.0.set_address_ghost(tail.into());
        self.0.set_address_can_complete(can_complete);
    }

    fn waker(&self) -> impl FnOnce() + Send + 'static {
        let weak = self.0.as_weak();
        move || {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.invoke_address_completion_drain();
                }
            });
        }
    }
}

enum Work {
    SaveMany(PathBuf, Vec<OsString>),
    Save(PathBuf, OsString, Option<PathBuf>),
    List(PathBuf, bool, Arc<Filters>),
    Verify(Vec<PathBuf>, bool),
}

enum Delivery {
    ManyChecked(Result<Vec<String>, String>),
    SaveChecked(Result<(PathBuf, bool), super::save::Issue>),
    Listed(PathBuf, Result<Vec<ListedEntry>, String>),
    Verified(Result<Vec<String>, String>),
}

fn perform(work: Work, database: &mut Option<xdg_mime::SharedMimeInfo>) -> Delivery {
    match work {
        Work::SaveMany(folder, names) => {
            Delivery::ManyChecked(super::save::destinations(&folder, &names).map(|paths| {
                paths
                    .iter()
                    .map(|path| file_uri::encode_file_uri(path.as_os_str().as_bytes()))
                    .collect()
            }))
        }
        Work::Save(folder, name, approved) => {
            Delivery::SaveChecked(super::save::inspect(&folder, &name).map(|(path, exists)| {
                let confirm = exists && approved.as_ref() != Some(&path);
                (path, confirm)
            }))
        }
        Work::List(folder, hidden, filters) => {
            let result = fs::list_dir(&folder, hidden)
                .map(|entries| filters.annotate(entries, database))
                .map_err(|error| error.to_string());
            Delivery::Listed(folder, result)
        }
        Work::Verify(paths, directory) => {
            let result = paths
                .into_iter()
                .map(|path| {
                    let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
                    if !path.is_absolute()
                        || (directory && !metadata.is_dir())
                        || (!directory && !metadata.is_file())
                    {
                        return Err("Selection no longer has the requested type".into());
                    }
                    Ok(file_uri::encode_file_uri(path.as_os_str().as_bytes()))
                })
                .collect();
            Delivery::Verified(result)
        }
    }
}

fn install_viewport(window: &FileChooserWindow, rows: Rc<VecModel<ChooserRow>>) {
    use crate::item_geometry::{ItemBand, ItemBands, changed_indices};
    use std::cell::Cell;
    let rendered = slint::FilterModel::new(rows.clone(), |row: &ChooserRow| row.rendered);
    window.set_rendered_rows(ModelRc::new(rendered));
    let hit_rows = rows.clone();
    window.on_item_at(move |x, y, grid, lattice| {
        let index = if grid {
            grid_from_ui(lattice).and_then(|layout| layout.index_at(hit_rows.row_count(), x, y))
        } else {
            ItemBands::new(hit_rows.row_count(), |index| {
                let row = hit_rows.row_data(index).unwrap();
                ItemBand {
                    top: row.visual_y,
                    height: row.visual_h,
                }
            })
            .index_at(y)
        };
        index.map_or(-1, |index| index as i32)
    });
    let range = Cell::new((0, 0));
    let updating = Cell::new(false);
    let weak = window.as_weak();
    let layout_rows = rows.clone();
    window.on_layout_items(move || {
        let Some(window) = weak.upgrade() else {
            return;
        };
        let zoom = if window.get_previews() {
            window.get_zoom().max(1)
        } else {
            0
        };
        let mut top = 0.0;
        for index in 0..layout_rows.row_count() {
            let mut row = layout_rows.row_data(index).unwrap();
            let height = crate::item_geometry::effective_row_height(
                crate::preview_images::reserves_preview_space(row.kind, row.ext.as_str()),
                zoom,
                window.get_compact_icon_rows(),
            ) + window.get_item_spacing() as f32;
            if row.visual_y != top || row.visual_h != height {
                row.visual_y = top;
                row.visual_h = height;
                layout_rows.set_row_data(index, row);
            }
            top += height;
        }
        window.set_list_extent(top);
        window.invoke_sync_viewport();
    });
    let weak = window.as_weak();
    window.on_viewport_changed(move |top, height, grid, lattice| {
        if updating.replace(true) {
            return;
        }
        let count = rows.row_count();
        let next = if grid {
            grid_from_ui(lattice)
                .map_or(0..0, |layout| layout.bands(count).render_range(top, height))
        } else {
            ItemBands::new(count, |index| ItemBand {
                top: rows.row_data(index).map_or(0.0, |row| row.visual_y),
                height: rows.row_data(index).map_or(0.0, |row| row.visual_h),
            })
            .render_range(top, height)
        };
        if let Some(window) = weak.upgrade() {
            window.set_first_visible(next.start as i32);
            window.set_visible_count(next.len() as i32);
        }
        let (first, end) = range.replace((next.start, next.end));
        // Reconcile visible rows too: a new listing may retain the same bounds.
        let mut indices = changed_indices(first..end, next.clone());
        indices.extend(next.clone());
        indices.sort_unstable();
        indices.dedup();
        for index in indices {
            if let Some(mut row) = rows.row_data(index) {
                let visible = next.contains(&index);
                if row.rendered != visible {
                    row.rendered = visible;
                    rows.set_row_data(index, row);
                }
            }
        }
        updating.set(false);
    });
}

struct Controller {
    settings: Option<settings::Settings>,
    pending_favorite_container: Option<(mpsc::Receiver<String>, Option<String>)>,
    navigation: Option<navigation::Navigation>,
    history: NavHistory,
    pending_history: Option<NavHistory>,
    previews: Option<previews::Previews>,
    single_request: Option<Arc<Request>>,
    announced: bool,
    attachment: Option<super::parent::Attachment>,
    parent_ready: bool,
    parent_started: std::time::Instant,
    choices: Rc<VecModel<ChooserChoice>>,
    save_name: OsString,
    replace_path: Option<PathBuf>,
    hub: Arc<Hub>,
    active: Option<Arc<Request>>,
    lang: Lang,
    columns: Vec<favnyr_core::ColumnSpec>,
    sort_column: fs::SortColumn,
    sort_order: fs::SortOrder,
    clock_utc: bool,
    translate: fn(Lang, &str) -> String,
    folder: PathBuf,
    /// The folder read behind the address bar, for the names it offers while
    /// one is being typed.
    completion: crate::path_bar::Completion,
    entries: Vec<ListedEntry>,
    selection: Selection,
    rows: Rc<VecModel<ChooserRow>>,
    generation: u64,
    pending: Option<(u64, Work)>,
    jobs: mpsc::SyncSender<(u64, Work)>,
    deliveries: mpsc::Receiver<(u64, Delivery)>,
}

impl Controller {
    fn publish_preferences(&self, window: &FileChooserWindow) {
        let Some(settings) = &self.settings else {
            return;
        };
        let saved = &settings.state;
        let selected = window
            .get_favorite_container_ids()
            .row_data(window.get_favorite_container_index().max(0) as usize)
            .unwrap_or_default();
        let (ids, labels) = crate::favorites_view::containers(&saved.favorites, self.lang);
        let index = ids
            .iter()
            .position(|id| id == selected.as_str())
            .unwrap_or(0);
        window.set_favorite_container_labels(ModelRc::new(VecModel::from(labels)));
        window.set_favorite_container_ids(ModelRc::new(VecModel::from(
            ids.into_iter().map(SharedString::from).collect::<Vec<_>>(),
        )));
        window.set_favorite_container_index(index as i32);
        window.set_sidebar_order(ModelRc::new(VecModel::from(
            saved
                .section_order
                .iter()
                .map(|section| section.index() as i32)
                .collect::<Vec<_>>(),
        )));
        window.set_sidebar_collapsed(ModelRc::new(VecModel::from(saved.collapsed.to_vec())));
        window.set_favorites_expanded(saved.favorites.any_expanded());
        let rows = saved
            .favorites
            .flatten()
            .iter()
            .map(|node| {
                // Picker bookmarks target folders. Access is checked by the listing worker on navigation.
                crate::favorites_view::row(node, true, !node.is_container, slint::Image::default())
            })
            .collect::<Vec<_>>();
        window.set_favorites(ModelRc::new(VecModel::from(rows)));
    }

    fn edit_preferences(
        &mut self,
        edit: impl Fn(&mut favnyr_core::picker_state::PickerState) + Send + 'static,
    ) {
        if let Some(settings) = &mut self.settings {
            settings.edit(edit);
        }
    }

    fn save_view_preferences(&mut self, window: &FileChooserWindow) {
        let Some(settings) = &mut self.settings else {
            return;
        };
        let size = window
            .window()
            .size()
            .to_logical(window.window().scale_factor());
        let sidebar_width = window.get_sidebar_width().round() as u32;
        let (grid, previews, zoom, hidden) = (
            window.get_grid_mode(),
            window.get_previews(),
            window.get_zoom(),
            window.get_hidden(),
        );
        let columns = self.columns.clone();
        let (sort_column, sort_order) = (self.sort_column, self.sort_order);
        settings.edit(move |state| {
            state.width = size.width.round() as u32;
            state.height = size.height.round() as u32;
            state.sidebar_width = sidebar_width;
            state.grid = grid;
            state.previews = previews;
            state.zoom = zoom;
            state.hidden = hidden;
            state.columns.clone_from(&columns);
            state.sort_column = sort_column;
            state.sort_order = sort_order;
        });
    }

    fn publish_columns(&self, window: &FileChooserWindow) {
        let mut offset = 0.0;
        let mut columns = Vec::new();
        for column in &self.columns {
            window.invoke_set_column_width(column.id.as_str().into(), column.width);
            if column.visible {
                columns.push(crate::row_labels::column_info(self.lang, column, offset));
                offset += column.width + 8.0;
            }
        }
        window.set_column_infos(ModelRc::new(VecModel::from(columns)));
        window.set_all_columns(ModelRc::new(VecModel::from(
            self.columns
                .iter()
                .filter(|column| !matches!(column.id.as_str(), "resolution" | "depth"))
                .map(|column| crate::row_labels::column_info(self.lang, column, 0.0))
                .collect::<Vec<_>>(),
        )));
        window.set_sort_column(self.sort_column.code().into());
        window.set_sort_asc(self.sort_order == fs::SortOrder::Asc);
    }

    fn sort(&mut self, window: &FileChooserWindow, id: &str) {
        let Some(column) = fs::SortColumn::from_code(id) else {
            return;
        };
        if window.get_busy() {
            return;
        }
        let chosen: std::collections::BTreeSet<_> = self
            .selection
            .chosen
            .iter()
            .filter_map(|&index| {
                self.selection
                    .entries
                    .get(index)
                    .map(|entry| entry.path.clone())
            })
            .collect();
        let cursor = self
            .selection
            .cursor
            .and_then(|index| self.selection.entries.get(index))
            .map(|entry| entry.path.clone());
        self.sort_order = if self.sort_column == column && self.sort_order == fs::SortOrder::Asc {
            fs::SortOrder::Desc
        } else {
            fs::SortOrder::Asc
        };
        self.sort_column = column;
        self.refilter(window);
        self.selection.chosen = self
            .selection
            .entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| chosen.contains(&entry.path).then_some(index))
            .collect();
        self.selection.cursor = cursor.and_then(|path| {
            self.selection
                .entries
                .iter()
                .position(|entry| entry.path == path)
        });
        self.publish_selection(window);
        self.publish_columns(window);
    }

    fn load_choices(&self, choices: &[super::choices::Choice]) {
        self.choices.set_vec(
            choices
                .iter()
                .map(|choice| ChooserChoice {
                    label: choice.label.as_str().into(),
                    options: ModelRc::new(VecModel::from(
                        choice
                            .options
                            .iter()
                            .map(|(_, label)| label.as_str().into())
                            .collect::<Vec<SharedString>>(),
                    )),
                    selected: choice.initial as i32,
                })
                .collect::<Vec<_>>(),
        );
    }

    fn choose(&self, window: &FileChooserWindow, index: i32, selected: i32) {
        if window.get_busy() || index < 0 || selected < 0 {
            return;
        }
        let Some(request) = &self.active else {
            return;
        };
        if request.completion.finished()
            || !request
                .options
                .choices
                .get(index as usize)
                .is_some_and(|choice| choice.value(selected as usize).is_some())
        {
            return;
        }
        if let Some(mut row) = self.choices.row_data(index as usize) {
            row.selected = selected;
            self.choices.set_row_data(index as usize, row);
        }
    }

    fn schedule(&mut self, window: &FileChooserWindow, work: Work) {
        self.replace_path = None;
        window.set_confirm_replace(false);
        self.generation += 1;
        self.pending = Some((self.generation, work));
        window.set_busy(true);
        window.set_can_accept(false);
        window.set_notice(SharedString::default());
    }

    fn navigate(&mut self, window: &FileChooserWindow, folder: PathBuf) {
        if self.active.is_none() || !folder.is_absolute() {
            return;
        }
        let mut history = self.history.clone();
        history.push(folder.clone());
        self.navigate_with_history(window, folder, history);
    }

    fn navigate_with_history(
        &mut self,
        window: &FileChooserWindow,
        folder: PathBuf,
        history: NavHistory,
    ) {
        let filters = self.active.as_ref().unwrap().options.matching.clone();
        window.invoke_navigation_started();
        self.schedule(window, Work::List(folder, window.get_hidden(), filters));
        self.pending_history = Some(history);
    }

    fn history_step(&mut self, window: &FileChooserWindow, forward: bool) {
        if window.get_busy() || self.active.is_none() {
            return;
        }
        let mut history = self.history.clone();
        let path = if forward {
            history.forward()
        } else {
            history.back()
        };
        if let Some(path) = path {
            self.navigate_with_history(window, path, history);
        }
    }

    fn update_row(&self, index: usize, row: ChooserRow) {
        self.rows.set_row_data(index, row);
    }

    fn refilter(&mut self, window: &FileChooserWindow) {
        if window.get_busy() {
            return;
        }
        let Some(request) = &self.active else {
            return;
        };
        let query = window.get_query().to_lowercase();
        let filter_index = window.get_filter_index().max(0) as usize;
        let mut entries = self
            .entries
            .iter()
            .filter(|listed| {
                let entry = &listed.entry;
                (!request.options.directory || entry.is_dir)
                    && (query.is_empty() || entry.name.to_lowercase().contains(&query))
                    && listed.matches(filter_index)
            })
            .map(|listed| listed.entry.clone())
            .collect::<Vec<_>>();
        fs::sort(
            &mut entries,
            self.sort_column,
            self.sort_order,
            fs::GroupMode::FoldersFirst,
        );
        self.selection.replace(entries);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_secs() as i64);
        let offset = if self.clock_utc {
            0
        } else {
            crate::actions::local_utc_offset_secs()
        };
        self.rows.set_vec(
            self.selection
                .entries
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let labels = crate::row_labels::row_labels(entry, self.lang, now, offset);
                    ChooserRow {
                        index: index as i32,
                        name: entry.name.as_str().into(),
                        name_base: labels.name_base.into(),
                        name_ext: labels.name_ext.into(),
                        size: labels.size.into(),
                        modified: labels.modified.into(),
                        created: labels.created.into(),
                        age: labels.age.into(),
                        age_bucket: labels.age_bucket,
                        ext: labels.ext_raw.into(),
                        path: self.folder.to_string_lossy().as_ref().into(),
                        full_path: entry.path.to_str().unwrap_or_default().into(),
                        directory: entry.is_dir,
                        selected: false,
                        kind: entry.kind.as_i32(),
                        hidden: entry.hidden,
                        symlink: entry.is_symlink,
                        share: entry.is_share,
                        ..Default::default()
                    }
                })
                .collect::<Vec<_>>(),
        );
        if let Some(previews) = &mut self.previews {
            previews.reset();
        }
        window.invoke_layout_items();
        window.set_notice(if self.selection.entries.is_empty() {
            (self.translate)(self.lang, "picker_empty").into()
        } else {
            SharedString::default()
        });
        window.invoke_reset_list();
        self.publish_selection(window);
    }

    fn publish_selection(&self, window: &FileChooserWindow) {
        for index in 0..self.rows.row_count() {
            let mut row = self.rows.row_data(index).unwrap();
            let selected = self.selection.chosen.contains(&index);
            if row.selected != selected {
                row.selected = selected;
                self.update_row(index, row);
            }
        }
        window.set_cursor(self.selection.cursor.map(|i| i as i32).unwrap_or(-1));
        window.set_can_accept(
            self.parent_ready
                && self.active.as_ref().is_some_and(|request| {
                    if request.options.save_name.is_some() {
                        return super::save::valid_name(&self.save_name);
                    }
                    !self
                        .selection
                        .paths(&self.folder, request.options.directory)
                        .is_empty()
                }),
        );
    }

    fn accept(&mut self, window: &FileChooserWindow) {
        if !self.parent_ready || window.get_busy() || !window.get_can_accept() {
            return;
        }
        let Some(request) = &self.active else {
            return;
        };
        if request.options.save_name.is_some() {
            self.schedule(
                window,
                Work::Save(self.folder.clone(), self.save_name.clone(), None),
            );
            return;
        }
        let paths = self
            .selection
            .paths(&self.folder, request.options.directory);
        if let Some(names) = &request.options.save_names {
            if let Some(folder) = paths.first() {
                self.schedule(window, Work::SaveMany(folder.clone(), names.clone()));
            }
            return;
        }
        if !paths.is_empty() {
            self.schedule(window, Work::Verify(paths, request.options.directory));
        }
    }

    fn activate(&mut self, window: &FileChooserWindow, index: i32) {
        if window.get_busy() {
            return;
        }
        if let Some(entry) = usize::try_from(index)
            .ok()
            .and_then(|i| self.selection.entries.get(i))
            && entry.is_dir
        {
            self.navigate(window, entry.path.clone());
            return;
        }
        self.accept(window);
    }

    fn complete(&self, window: &FileChooserWindow, uris: Vec<String>) {
        if let Some(request) = &self.active {
            match request.options.result(
                uris,
                window.get_filter_index().max(0) as usize,
                &self
                    .choices
                    .iter()
                    .map(|choice| choice.selected as usize)
                    .collect::<Vec<_>>(),
            ) {
                Ok(reply) => request.completion.finish(reply),
                Err(error) => {
                    eprintln!("FileChooser reply failed: {error}");
                    request.completion.finish((2, Default::default()));
                }
            }
        }
    }

    fn receive(&mut self, window: &FileChooserWindow) {
        while let Ok((generation, result)) = self.deliveries.try_recv() {
            if generation != self.generation
                || self.active.as_ref().is_none_or(|r| r.completion.finished())
            {
                continue;
            }
            window.set_busy(false);
            match result {
                Delivery::SaveChecked(Ok((path, true))) => {
                    self.replace_path = Some(path);
                    window.set_confirm_replace(true);
                    window.set_can_accept(false);
                }
                Delivery::SaveChecked(Ok((path, false))) => {
                    self.complete(
                        window,
                        vec![file_uri::encode_file_uri(path.as_os_str().as_bytes())],
                    );
                }
                Delivery::SaveChecked(Err(issue)) => {
                    eprintln!("FileChooser save destination failed: {}", issue.detail);
                    window.set_notice((self.translate)(self.lang, issue.key).into());
                }
                Delivery::ManyChecked(Err(error)) => {
                    eprintln!("FileChooser save destination failed: {error}");
                    window.set_notice((self.translate)(self.lang, "picker_save_error").into());
                }
                Delivery::Listed(folder, Ok(entries)) => {
                    if let Some(history) = self.pending_history.take() {
                        self.history = history;
                    }
                    self.folder = folder;
                    window.set_can_back(self.history.can_back());
                    window.set_can_forward(self.history.can_forward());
                    window.set_can_parent(self.folder.parent().is_some());
                    self.entries = entries;
                    window.set_folder(self.folder.to_string_lossy().as_ref().into());
                    window.set_bookmark_folder(self.folder.to_str().unwrap_or_default().into());
                    window.set_crumbs(ModelRc::new(VecModel::from(crate::path_bar::breadcrumbs(
                        &self.folder,
                    ))));
                    self.refilter(window);
                    window.invoke_focus_list();
                }
                Delivery::Verified(Ok(uris)) | Delivery::ManyChecked(Ok(uris)) => {
                    self.complete(window, uris);
                }
                Delivery::Listed(_, Err(error)) => {
                    self.pending_history = None;
                    eprintln!("FileChooser listing failed: {error}");
                    window.set_folder(self.folder.to_string_lossy().as_ref().into());
                    window.set_bookmark_folder(self.folder.to_str().unwrap_or_default().into());
                    window.set_crumbs(ModelRc::new(VecModel::from(crate::path_bar::breadcrumbs(
                        &self.folder,
                    ))));
                    window.set_notice((self.translate)(self.lang, "picker_read_error").into());
                    self.publish_selection(window);
                }
                Delivery::Verified(Err(error)) => {
                    eprintln!("FileChooser selection failed: {error}");
                    window.set_notice((self.translate)(self.lang, "picker_selection_error").into());
                }
            }
        }
    }

    fn tick(&mut self, window: &FileChooserWindow) {
        if let Some(settings) = &mut self.settings {
            let (changed, failed) = settings.poll();
            if changed {
                self.publish_preferences(window);
                let mut completed = false;
                if let Some((receiver, pending_id)) = &mut self.pending_favorite_container {
                    if pending_id.is_none() {
                        match receiver.try_recv() {
                            Ok(id) => *pending_id = Some(id),
                            Err(mpsc::TryRecvError::Disconnected) => completed = true,
                            Err(mpsc::TryRecvError::Empty) => (),
                        }
                    }
                    if let Some(id) = pending_id.as_ref()
                        && let Some(index) = window
                            .get_favorite_container_ids()
                            .iter()
                            .position(|item| item == id.as_str())
                    {
                        window.set_favorite_container_index(index as i32);
                        completed = true;
                    }
                }
                if completed {
                    self.pending_favorite_container = None;
                    window.set_favorite_destination_pending(false);
                }
            }
            if failed {
                self.pending_favorite_container = None;
                window.set_favorite_destination_pending(false);
                window.set_notice((self.translate)(self.lang, "picker_preferences_error").into());
            }
        }
        if let Some(navigation) = &mut self.navigation {
            navigation.tick(window);
        }
        if let Some(request) = &self.active
            && !request.completion.finished()
            && request.options.parent != super::parent::Parent::None
        {
            let result = (|| -> anyhow::Result<bool> {
                if self.attachment.is_none() {
                    self.attachment = super::parent::Attachment::start(
                        window.window(),
                        &request.options.parent,
                        request.options.modal,
                    )?;
                }
                if let Some(attachment) = &mut self.attachment {
                    return attachment.poll();
                }
                anyhow::ensure!(
                    self.parent_started.elapsed() < Duration::from_secs(3),
                    "Native picker window was not created"
                );
                Ok(false)
            })();
            match result {
                Ok(ready) => {
                    if self.parent_ready != ready {
                        self.parent_ready = ready;
                        if !window.get_busy() {
                            self.publish_selection(window);
                        }
                    }
                }
                Err(error) => {
                    eprintln!("FileChooser parent attachment failed: {error}");
                    request.completion.finish((2, Default::default()));
                }
            }
        }
        if self.single_request.is_some()
            && !self.announced
            && self.parent_ready
            && let Some(request) = &self.active
            && !request.completion.finished()
        {
            match super::parent::native_window(window.window()) {
                Ok(Some(_)) => {
                    if super::wire::write_frame(std::io::stdout().lock(), &[1]).is_err() {
                        request.completion.cancel();
                    }
                    self.announced = true;
                }
                Ok(None) => (),
                Err(error) => {
                    eprintln!("FileChooser native window failed: {error}");
                    request.completion.finish((2, Default::default()));
                }
            }
        }
        self.receive(window);
        if let Some(previews) = &mut self.previews {
            let first = (window.get_first_visible().max(0) as usize).min(self.rows.row_count());
            let end = (first + window.get_visible_count().clamp(0, 256) as usize)
                .min(self.rows.row_count());
            let range = if window.get_previews() && !window.get_busy() {
                first..end
            } else {
                0..0
            };
            let changes = previews.tick(&self.selection.entries, range);
            for (index, image) in changes {
                if let Some(mut row) = self.rows.row_data(index) {
                    row.thumbnail = image;
                    self.update_row(index, row);
                }
            }
        }
        if self
            .active
            .as_ref()
            .is_some_and(|r| r.completion.finished())
        {
            self.save_view_preferences(window);
            self.attachment = None;
            self.active = None;
            self.generation += 1;
            self.pending = None;
            self.entries.clear();
            self.selection.replace(Vec::new());
            self.rows.set_vec(Vec::new());
            if let Some(previews) = &mut self.previews {
                previews.reset();
            }
            self.choices.set_vec(Vec::new());
            let _ = window.hide();
        }
        if self.active.is_none()
            && let Some(request) = self.hub.pop()
        {
            self.parent_ready = request.options.parent == super::parent::Parent::None;
            self.parent_started = std::time::Instant::now();
            let saving =
                request.options.save_name.is_some() || request.options.save_names.is_some();
            self.save_name = request.options.save_name.clone().unwrap_or_default();
            self.load_choices(&request.options.choices);
            self.replace_path = None;
            window.set_save_mode(request.options.save_name.is_some());
            window.set_batch_hint(
                request
                    .options
                    .save_names
                    .as_ref()
                    .map(|names| {
                        (self.translate)(self.lang, "picker_save_many")
                            .replace("{count}", &names.len().to_string())
                    })
                    .unwrap_or_default()
                    .into(),
            );
            window.set_save_name(self.save_name.to_string_lossy().as_ref().into());
            window.set_confirm_replace(false);
            self.folder = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
            self.history = NavHistory::default();
            self.pending_history = None;
            window.set_can_back(false);
            window.set_can_forward(false);
            window.set_caption(
                format!(
                    "{} · Favnyr",
                    if request.options.title.is_empty() {
                        (self.translate)(
                            self.lang,
                            if saving { "fav_save" } else { "picker_choose" },
                        )
                    } else {
                        request.options.title.clone()
                    }
                )
                .into(),
            );
            window.set_accept_label(
                request
                    .options
                    .accept_label
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        (self.translate)(
                            self.lang,
                            if saving { "fav_save" } else { "picker_choose" },
                        )
                    })
                    .into(),
            );
            window.set_multiple(request.options.multiple);
            window.set_query(SharedString::default());
            window.set_filters(ModelRc::new(VecModel::from(
                request
                    .options
                    .filters
                    .iter()
                    .map(|(label, _)| label.as_str().into())
                    .collect::<Vec<SharedString>>(),
            )));
            window.set_filter_index(request.options.filter_index as i32);
            let folder = request
                .options
                .folder
                .clone()
                .unwrap_or_else(|| self.folder.clone());
            self.active = Some(request);
            self.navigate(window, folder);
            if let Err(error) = window.show() {
                eprintln!("FileChooser window failed: {error}");
                self.active
                    .as_ref()
                    .unwrap()
                    .completion
                    .finish((2, Default::default()));
            }
            window.invoke_reset_list();
        }
        if let Some(work) = self.pending.take() {
            match self.jobs.try_send(work) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(work)) => self.pending = Some(work),
                Err(mpsc::TrySendError::Disconnected(_)) => self.hub.shutdown(),
            }
        }
        if self
            .single_request
            .as_ref()
            .is_some_and(|request| request.completion.finished())
        {
            let _ = slint::quit_event_loop();
        }
    }
}

fn install_appearance(window: &FileChooserWindow, config: &Config) {
    let preference = config.theme;
    let family = BuiltinTheme::from_id(config.theme_id.as_deref());
    let palettes = family
        .is_none()
        .then(|| {
            favnyr_core::theme::load(
                &paths::themes_dir(),
                config.theme_id.as_deref().unwrap_or_default(),
            )
            .ok()
        })
        .flatten();
    let paint = move |window: &FileChooserWindow| {
        let scheme = theme::resolve_scheme(preference, window.get_system_dark());
        let builtin;
        let palette = match &palettes {
            Some(palettes) => palettes.variant(scheme),
            None => {
                builtin = family.unwrap_or_default().palette(scheme);
                &builtin
            }
        };
        theme::apply_colors(
            window.global::<Theme>(),
            palette,
            palettes.is_some() || family.unwrap_or_default() != BuiltinTheme::Nord,
        );
    };
    let automatic = preference == favnyr_core::Theme::Auto;
    let scheme = theme::resolve_scheme(preference, window.get_system_dark());
    window.invoke_apply_appearance(scheme == Scheme::Light, automatic);
    paint(window);
    let weak = window.as_weak();
    window.on_system_theme_changed(move || {
        if automatic && let Some(window) = weak.upgrade() {
            paint(&window);
        }
    });
}

fn install(window: &FileChooserWindow, state: Rc<RefCell<Controller>>) {
    let weak = window.as_weak();
    window.on_bookmark_add(move |path, parent| {
        if let Some(window) = weak.upgrade() {
            window.invoke_favorite_save("".into(), parent, path, "".into());
        }
    });
    window.on_valid_favorite_name(|name| fs::ops::is_valid_entry_name(name.trim()));
    window.on_favorite_alias(|path| {
        std::path::Path::new(path.as_str())
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(path.as_str())
            .into()
    });
    window.on_grid_cursor(|grid, count, index, direction| {
        if index < 0 {
            return if direction == 3 {
                (count - 1).max(0)
            } else {
                0
            };
        }
        grid_from_ui(grid).map_or(0, |layout| {
            layout.move_cursor(count.max(0) as usize, index.max(0) as usize, direction) as i32
        })
    });
    window.on_grid_layout(|width, zoom, font, spacing| {
        grid_to_ui(GridLayout::fit(
            width,
            grid_image_size(zoom),
            font,
            spacing,
            8.0,
        ))
    });
    // One adapter keeps every callback on the UI thread without strong window cycles.
    macro_rules! connect {
        ($method:ident, |$s:ident, $w:ident $(, $arg:ident)*| $body:block) => {{
            let state = state.clone();
            let weak = window.as_weak();
            window.$method(move |$($arg),*| {
                if let Some($w) = weak.upgrade() {
                    let mut borrowed = state.borrow_mut();
                    let $s = &mut *borrowed;
                    $body
                }
            });
        }};
    }
    connect!(on_choice_selected, |s, w, index, selected| {
        s.choose(&w, index, selected);
    });
    connect!(on_back, |s, w| {
        s.history_step(&w, false);
    });
    connect!(on_forward, |s, w| {
        s.history_step(&w, true);
    });
    connect!(on_sidebar_toggle, |s, _w, section, root, path| {
        if let Some(navigation) = &mut s.navigation {
            navigation.toggle(section, root.as_str(), path.as_str());
        }
    });
    connect!(on_navigate, |s, w, value| {
        // An unchanged lossy address must keep its original native path.
        let folder = if value.as_str() == s.folder.to_string_lossy() {
            s.folder.clone()
        } else {
            fs::expand_typed_folder_path(value.as_str())
        };
        let folder = if folder.is_absolute() {
            folder
        } else {
            s.folder.join(folder)
        };
        s.navigate(&w, folder);
    });
    connect!(on_address_typed, |s, w, text| {
        crate::path_bar::typed(&Bar(&w), &s.completion, text.as_str());
    });
    connect!(on_address_complete, |s, w| {
        crate::path_bar::complete(&Bar(&w), &s.completion);
    });
    connect!(on_address_browse, |s, w| {
        crate::path_bar::browse(&Bar(&w), &s.completion);
    });
    connect!(on_address_hovered, |s, w, entry, over| {
        crate::path_bar::pointed_at(&Bar(&w), &s.completion, entry.as_str(), over);
    });
    connect!(on_address_completion_drain, |s, w| {
        crate::path_bar::delivered(&Bar(&w), &s.completion);
    });
    {
        // Nothing to read and nothing to keep: the window alone is involved.
        let weak = window.as_weak();
        window.on_address_suggestions_dismissed(move || {
            if let Some(window) = weak.upgrade() {
                crate::path_bar::dismissed(&Bar(&window));
            }
        });
    }
    connect!(on_parent_folder, |s, w| {
        if let Some(parent) = s.folder.parent() {
            s.navigate(&w, parent.to_owned());
        }
    });
    connect!(on_reload, |s, w| {
        if let Some(navigation) = &mut s.navigation {
            navigation.refresh(w.get_hidden());
        }
        s.navigate(&w, s.folder.clone());
    });
    connect!(on_refilter, |s, w| {
        s.replace_path = None;
        w.set_confirm_replace(false);
        s.refilter(&w);
    });
    connect!(on_save_name_edited, |s, w, name| {
        if w.get_busy() {
            return;
        }
        s.save_name = OsString::from(name.as_str());
        s.replace_path = None;
        w.set_confirm_replace(false);
        w.set_notice(SharedString::default());
        s.publish_selection(&w);
    });
    connect!(on_replace_confirmed, |s, w| {
        if w.get_busy() {
            return;
        }
        if let Some(path) = s.replace_path.take() {
            s.schedule(
                &w,
                Work::Save(s.folder.clone(), s.save_name.clone(), Some(path)),
            );
        }
    });
    connect!(on_select, |s, w, index, toggle, range| {
        if w.get_busy() {
            return;
        }
        if let (Some(request), Ok(index)) = (&s.active, usize::try_from(index)) {
            s.selection
                .select(index, request.options.multiple, toggle, range);
            if request.options.save_name.is_some()
                && let Some(entry) = s.selection.entries.get(index)
                && !entry.is_dir
                && let Some(name) = entry.path.file_name()
            {
                s.save_name = name.to_owned();
                w.set_save_name(name.to_string_lossy().as_ref().into());
            }
            s.replace_path = None;
            w.set_confirm_replace(false);
            s.publish_selection(&w);
        }
    });
    connect!(on_section_toggled, |s, _w, section| {
        if let Ok(index) = usize::try_from(section)
            && index < 4
        {
            s.edit_preferences(move |state| {
                state.collapsed[index] = !state.collapsed[index];
            });
        }
    });
    connect!(on_section_reordered, |s, _w, section, target| {
        if let Some(section) = favnyr_core::SidebarSection::from_index(section as usize) {
            s.edit_preferences(move |state| {
                favnyr_core::SidebarSection::reorder(
                    &mut state.section_order,
                    section,
                    target.max(0) as usize,
                );
            });
        }
    });
    connect!(on_favorite_activated, |s, w, id| {
        let node = s
            .settings
            .as_ref()
            .and_then(|settings| {
                settings
                    .state
                    .favorites
                    .nodes
                    .iter()
                    .find(|node| node.id == id.as_str())
            })
            .cloned();
        if let Some(node) = node {
            if let Some(path) = node.path {
                s.navigate(&w, PathBuf::from(path));
            } else {
                s.edit_preferences(move |state| {
                    state.favorites.set_expanded(&node.id, !node.expanded);
                });
            }
        }
    });
    connect!(on_favorite_save, |s, _w, id, parent, path, name| {
        let (id, parent, path, name) = (
            id.to_string(),
            parent.to_string(),
            path.to_string(),
            name.trim().to_owned(),
        );
        s.edit_preferences(move |state| {
            if !id.is_empty() {
                if fs::ops::is_valid_entry_name(&name) {
                    state.favorites.rename(&id, &name);
                }
            } else if path.is_empty() {
                if fs::ops::is_valid_entry_name(&name) {
                    state.favorites.add_container(&parent, &name);
                }
            } else if std::path::Path::new(&path).is_absolute() {
                let alias = if name.is_empty() {
                    std::path::Path::new(&path)
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(&path)
                } else {
                    &name
                };
                if !state.favorites.container_has_path(&parent, &path) {
                    state.favorites.add_favorite(&parent, alias, &path);
                }
            }
        });
    });
    connect!(on_favorite_dialog_closed, |s, w| {
        s.pending_favorite_container = None;
        w.set_favorite_destination_pending(false);
    });
    connect!(on_favorite_new_container, |s, w, name, parent| {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        let parent = parent.to_string();
        let (sender, receiver) = mpsc::channel();
        s.pending_favorite_container = Some((receiver, None));
        w.set_favorite_destination_pending(true);
        s.edit_preferences(move |state| {
            if let Some(id) = state.favorites.add_container(&parent, &name) {
                let _ = sender.send(id);
            }
        });
    });
    connect!(on_favorite_delete, |s, _w, id| {
        let id = id.to_string();
        s.edit_preferences(move |state| {
            state.favorites.delete(&id);
        });
    });
    connect!(on_favorite_unfold, |s, _w, id| {
        let id = id.to_string();
        s.edit_preferences(move |state| {
            if id.is_empty() {
                state.collapsed[2] = false;
            } else {
                state.favorites.set_expanded(&id, true);
            }
        });
    });
    connect!(on_favorites_expand, |s, _w, expanded| {
        s.edit_preferences(move |state| {
            if expanded {
                state.favorites.expand_all();
            } else {
                state.favorites.collapse_all();
            }
        });
    });
    connect!(on_favorite_drag_move, |s, w, index, y, top| {
        let count =
            s.settings
                .as_ref()
                .map_or(0, |settings| settings.state.favorites.flatten().len()) as i32;
        let (target, zone) = crate::favorites_view::fav_drag_target(y, top, index, count);
        w.set_favorite_drag(true);
        w.set_favorite_drop_index(target);
        w.set_favorite_drop_zone(zone);
    });
    connect!(on_favorite_drag_drop, |s, w, index, y, top, inside| {
        w.set_favorite_drag(false);
        w.set_favorite_drop_index(-1);
        if inside && let Some(settings) = &s.settings {
            let flat = settings.state.favorites.flatten();
            let (target, zone) =
                crate::favorites_view::fav_drag_target(y, top, index, flat.len() as i32);
            if let (Some(source), Some(target)) =
                (flat.get(index as usize), flat.get(target as usize))
            {
                let (source, target) = (source.id.clone(), target.id.clone());
                s.edit_preferences(move |state| {
                    if let Some(index) = state
                        .favorites
                        .flatten()
                        .iter()
                        .position(|node| node.id == target)
                    {
                        crate::favorites_view::perform_move(
                            &mut state.favorites,
                            &source,
                            index as i32,
                            zone,
                        );
                    }
                });
            }
        }
    });
    connect!(on_sort_clicked, |s, w, id| {
        s.sort(&w, id.as_str());
    });
    connect!(on_column_toggled, |s, w, id| {
        if id != "name"
            && let Some(column) = s.columns.iter_mut().find(|column| column.id == id.as_str())
        {
            column.visible = !column.visible;
        }
        s.publish_columns(&w);
    });
    connect!(on_column_resized, |s, w, id, width| {
        if let Some(column) = s.columns.iter_mut().find(|column| column.id == id.as_str()) {
            column.width = width.max(60.0);
        }
        s.publish_columns(&w);
    });
    connect!(on_column_moved, |s, w, id, delta| {
        crate::row_labels::reorder_column_by_delta(&mut s.columns, id.as_str(), delta);
        s.publish_columns(&w);
    });
    connect!(on_select_all, |s, w| {
        if w.get_busy() {
            return;
        }
        if let Some(request) = &s.active {
            s.selection
                .all(request.options.directory, request.options.multiple);
            s.publish_selection(&w);
        }
    });
    connect!(on_activate, |s, w, index| {
        s.activate(&w, index);
    });
    connect!(on_accept_selection, |s, w| {
        s.accept(&w);
    });
    let cancel_state = state.clone();
    window.on_cancelled(move || {
        if let Some(request) = &cancel_state.borrow().active {
            request.completion.cancel();
        }
    });
    window.window().on_close_requested(move || {
        if let Some(request) = &state.borrow().active {
            request.completion.cancel();
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
}

pub(super) fn run(hub: Arc<Hub>, request: Arc<Request>) -> anyhow::Result<()> {
    let mut builder = slint::winit_030::winit::event_loop::EventLoop::with_user_event();
    match &request.options.parent {
        super::parent::Parent::Wayland(_) => {
            slint::winit_030::winit::platform::wayland::EventLoopBuilderExtWayland::with_wayland(
                &mut builder,
            );
        }
        super::parent::Parent::X11(_) => {
            slint::winit_030::winit::platform::x11::EventLoopBuilderExtX11::with_x11(&mut builder);
        }
        super::parent::Parent::None => (),
    }
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_event_loop_builder(builder)
        .select()?;
    slint::set_xdg_app_id("favnyr")?;
    let window = FileChooserWindow::new()?;
    window
        .global::<crate::TextMetrics>()
        .on_byte_length(|text| text.len().min(i32::MAX as usize) as i32);
    // The backend never creates, repairs or saves explorer preferences.
    let config: Config = std::fs::read_to_string(paths::config_path())
        .ok()
        .and_then(|text| toml::from_str::<Config>(&text).ok())
        .unwrap_or_default()
        .sanitized();
    let settings = settings::Settings::new(
        paths::data_dir().join("filepicker.toml"),
        favnyr_core::picker_state::PickerState::from_config(&config),
    )?;
    let preferences = settings.state.clone();
    window.window().set_size(slint::LogicalSize::new(
        preferences.width as f32,
        preferences.height as f32,
    ));
    i18n::apply_picker_strings(&window, config.language);
    install_appearance(&window, &config);
    window.set_hidden(preferences.hidden);
    window.set_grid_mode(preferences.grid);
    window.set_previews(preferences.previews);
    window.set_zoom(preferences.zoom);
    window.set_text_size(if config.view_text_font_size_override {
        config.view_text_font_size
    } else {
        13
    });
    window.set_text_size_override(config.view_text_font_size_override);
    window.set_item_spacing(config.view_item_spacing);
    window.set_compact_icon_rows(config.compact_icon_rows_in_preview);
    let (jobs, work) = mpsc::sync_channel::<(u64, Work)>(1);
    let (results, deliveries) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("picker-files".into())
        .spawn(move || {
            let mut database = None;
            while let Ok((generation, job)) = work.recv() {
                if results
                    .send((generation, perform(job, &mut database)))
                    .is_err()
                {
                    break;
                }
            }
        })?;
    let rows = Rc::new(VecModel::default());
    window.set_rows(ModelRc::from(rows.clone()));
    install_viewport(&window, rows.clone());
    let choices = Rc::new(VecModel::default());
    window.set_choices(ModelRc::from(choices.clone()));
    let state = Rc::new(RefCell::new(Controller {
        settings: Some(settings),
        pending_favorite_container: None,
        navigation: Some(navigation::Navigation::new(&window, &config)?),
        history: NavHistory::default(),
        pending_history: None,
        previews: Some(previews::Previews::new()?),
        single_request: Some(request),
        announced: false,
        attachment: None,
        parent_ready: true,
        parent_started: std::time::Instant::now(),
        choices,
        save_name: OsString::new(),
        replace_path: None,
        hub,
        active: None,
        lang: config.language,
        columns: preferences
            .columns
            .iter()
            .cloned()
            .map(|mut column| {
                if matches!(column.id.as_str(), "resolution" | "depth") {
                    column.visible = false;
                }
                column
            })
            .collect(),
        sort_column: preferences.sort_column,
        sort_order: preferences.sort_order,
        clock_utc: config.clock_utc,
        translate: i18n::tr,
        folder: PathBuf::from("/"),
        completion: crate::path_bar::Completion::default(),
        entries: Vec::new(),
        selection: Selection::default(),
        rows,
        generation: 0,
        pending: None,
        jobs,
        deliveries,
    }));
    window.set_sidebar_width(preferences.sidebar_width as f32);
    state.borrow().publish_preferences(&window);
    state.borrow().publish_columns(&window);
    install(&window, state.clone());
    let timer = slint::Timer::default();
    let weak = window.as_weak();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(30),
        move || {
            if let Some(window) = weak.upgrade() {
                state.borrow_mut().tick(&window);
            }
        },
    );
    slint::run_event_loop_until_quit()?;
    Ok(())
}
