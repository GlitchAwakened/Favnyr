use super::*;
use crate::{FloatingPreviewWindow, NavKeys};
use favnyr_core::theme::Palette;

pub(super) struct Floating {
    pub(super) window: FloatingPreviewWindow,
    pub(super) job: Job,
    pending_selection: Option<Rc<VecModel<FileRow>>>,
}

pub(super) fn detach(owner: &MainWindow, state: &AppState, panel: usize) {
    let Some(job) = preview_of(state, panel) else {
        return;
    };
    if open_file(owner, state, job.file, job.page) {
        dismiss(owner, state, panel);
    }
}

pub(super) fn open_file(owner: &MainWindow, state: &AppState, file: PathBuf, page: u32) -> bool {
    let preview = &state.preview;
    let lang = state.config.borrow().language;
    match open(owner, preview, file, page, lang) {
        Ok(job) => {
            let already_requested = preview
                .shown
                .borrow()
                .get(&job.tab)
                .is_some_and(|shown| shown.file == job.file && shown.page == job.page);
            if !already_requested {
                request_file(owner, preview, job);
            }
            true
        }
        Err(error) => {
            warn!(%error, "floating preview window could not open");
            show_notice(owner, i18n::tr(lang, "preview_detach_failed"));
            false
        }
    }
}

fn open(
    owner: &MainWindow,
    preview: &Rc<State>,
    file: PathBuf,
    page: u32,
    lang: Lang,
) -> Result<Job, slint::PlatformError> {
    if let Some(floating) = preview.floating.borrow_mut().as_mut() {
        floating.window.show()?;
        floating.job.file = file;
        floating.job.page = page;
        floating.pending_selection = None;
        return Ok(floating.job.clone());
    }

    let window = FloatingPreviewWindow::new()?;
    let owner_weak = owner.as_weak();
    window.on_open_file(move || {
        let Some(owner) = owner_weak.upgrade() else {
            return;
        };
        owner.invoke_preview_open(-1);
    });
    set_language(owner, &window, lang);
    if let Some((palette, custom)) = preview.palette.borrow().as_ref() {
        crate::theme::apply_colors(window.global::<crate::Theme>(), palette, *custom);
    }

    let weak = Rc::downgrade(preview);
    window.on_dismiss(move || {
        if let Some(preview) = weak.upgrade() {
            close(&preview);
        }
    });
    let weak = Rc::downgrade(preview);
    window.window().on_close_requested(move || {
        if let Some(preview) = weak.upgrade() {
            close(&preview);
        }
        slint::CloseRequestResponse::HideWindow
    });
    let weak = Rc::downgrade(preview);
    let owner_weak = owner.as_weak();
    window.on_turn_page(move |delta| {
        if let (Some(owner), Some(preview)) = (owner_weak.upgrade(), weak.upgrade()) {
            turn_page(&owner, &preview, delta);
        }
    });
    let weak = Rc::downgrade(preview);
    window.on_find(move |query, from, forward| {
        let Some(preview) = weak.upgrade() else {
            return PreviewMatch::default();
        };
        preview
            .floating
            .borrow()
            .as_ref()
            .map_or_else(PreviewMatch::default, |floating| {
                find_in_preview(&preview, &floating.job, &query, from, forward)
            })
    });
    let owner_weak = owner.as_weak();
    window
        .global::<crate::KeyAdapter>()
        .on_normalize_key(move |key| {
            owner_weak.upgrade().map_or(key.clone(), |owner| {
                owner
                    .global::<crate::KeyAdapter>()
                    .invoke_normalize_key(key)
            })
        });

    let job = Job {
        tab: TabId::new(),
        file,
        page,
        serial: 0,
    };
    window.set_preview(PreviewView {
        title: file_title(&job.file).into(),
        ..Default::default()
    });
    window.show()?;
    *preview.floating.borrow_mut() = Some(Floating {
        window,
        job: job.clone(),
        pending_selection: None,
    });
    Ok(job)
}

pub(in crate::bridge) fn close(preview: &State) {
    let Some(floating) = preview.floating.borrow_mut().take() else {
        return;
    };
    let id = floating.job.tab;
    if let Some(watch) = preview.watches.borrow_mut().remove(&id) {
        watch.stop();
    }
    preview.shown.borrow_mut().remove(&id);
    preview.requests.borrow_mut().remove(&id);
    preview.queued.borrow_mut().remove(&id);
    if let Err(error) = floating.window.hide() {
        warn!(%error, "floating preview window could not close");
    }
}

pub(super) fn selection_changed(state: &AppState) -> bool {
    let mut floating = state.preview.floating.borrow_mut();
    let Some(floating) = floating.as_mut() else {
        return false;
    };
    floating.pending_selection = state
        .with_tabs(TabBook::shows_listing)
        .then(|| state.active_rows_model());
    floating.pending_selection.is_some()
}

pub(super) fn follow(owner: &MainWindow, preview: &State) {
    let pending = preview
        .floating
        .borrow_mut()
        .as_mut()
        .and_then(|floating| floating.pending_selection.take());
    let Some(rows) = pending else {
        return;
    };
    let mut selected = rows.iter().filter(|row| row.selected);
    let Some(row) = selected.next().filter(|row| !row.is_dir) else {
        return;
    };
    if selected.next().is_some() {
        return;
    }
    let file = row_path(&row);
    let job = {
        let mut floating = preview.floating.borrow_mut();
        let Some(floating) = floating
            .as_mut()
            .filter(|floating| floating.job.file != file)
        else {
            return;
        };
        floating.job.file = file;
        floating.job.page = 0;
        floating.job.clone()
    };
    request_file(owner, preview, job);
}

pub(super) fn renamed(owner: &MainWindow, preview: &State, steps: &[(PathBuf, PathBuf)]) {
    let job = {
        let mut floating = preview.floating.borrow_mut();
        let Some(floating) = floating.as_mut() else {
            return;
        };
        let relocated = bulk_rename::relocated(&floating.job.file, steps);
        if relocated == floating.job.file {
            return;
        }
        floating.job.file = relocated;
        floating.job.clone()
    };
    request_file(owner, preview, job);
}

fn turn_page(owner: &MainWindow, preview: &State, delta: i32) {
    let job = {
        let mut floating = preview.floating.borrow_mut();
        let Some(floating) = floating.as_mut() else {
            return;
        };
        let page = page_for_delta(preview, &floating.job, delta);
        if floating.job.page == page {
            return;
        }
        floating.job.page = page;
        floating.job.clone()
    };
    request_file(owner, preview, job);
}

pub(super) fn request_file(owner: &MainWindow, preview: &State, job: Job) {
    sync_watch(owner, preview, job.tab, &job.file);
    request(owner, preview, job);
    publish(preview);
}

pub(super) fn publish(preview: &State) {
    let floating = preview.floating.borrow();
    if let Some(floating) = floating.as_ref()
        && let Some(shown) = preview.shown.borrow().get(&floating.job.tab)
    {
        floating.window.set_preview(shown.view.clone());
    }
}

pub(in crate::bridge) fn paint(preview: &State, palette: &Palette, custom: bool) {
    *preview.palette.borrow_mut() = Some((palette.clone(), custom));
    if let Some(floating) = preview.floating.borrow().as_ref() {
        crate::theme::apply_colors(floating.window.global::<crate::Theme>(), palette, custom);
    }
}

fn set_language(owner: &MainWindow, window: &FloatingPreviewWindow, lang: Lang) {
    i18n::apply_floating_strings(window, lang);
    window.set_interface_font_family(owner.get_interface_font_family());
    let keys = window.global::<NavKeys>();
    keys.set_find(chord_display(lang, "Ctrl+F").into());
    keys.set_page_up(i18n::tr(lang, "key_pageup").into());
    keys.set_page_down(i18n::tr(lang, "key_pagedown").into());
}

pub(in crate::bridge) fn apply_language(owner: &MainWindow, state: &AppState, lang: Lang) {
    let job = state.preview.floating.borrow().as_ref().map(|floating| {
        set_language(owner, &floating.window, lang);
        floating.job.clone()
    });
    if let Some(job) = job {
        request_file(owner, &state.preview, job);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_preview_follows_single_files_and_rejects_a_late_result() {
        crate::test_support::run(|| {
            let folder = crate::test_support::TestFolder::new();
            let other = folder.0.join("folder01");
            std::fs::create_dir(&other).unwrap();
            let state = AppState::new_at(Config::default(), folder.0.clone(), 0);
            let owner = MainWindow::new().unwrap();
            owner.show().unwrap();
            let preview = &state.preview;
            preview.suspended.set(true);
            let first_file = folder.0.join("file01.txt");
            std::fs::write(&first_file, "First").unwrap();
            let first = open(&owner, preview, first_file.clone(), 0, Lang::En).unwrap();
            let id = first.tab;

            // Hold the initial worker in flight to control the delivery order.
            preview.running.borrow_mut().insert(id);
            request_file(&owner, preview, first);
            let old = preview.queued.borrow_mut().remove(&id).unwrap();
            let file = other.join("file02.txt");
            std::fs::write(&file, "Second").unwrap();
            let rows = state.active_rows_model();
            let row = |path: &Path, name: &str, is_dir| FileRow {
                path: path.to_string_lossy().as_ref().into(),
                name: name.into(),
                selected: true,
                is_dir,
                ..Default::default()
            };
            rows.set_vec(vec![row(&folder.0, "folder01", true)]);
            assert!(selection_changed(&state));
            follow(&owner, preview);
            assert!(preview.queued.borrow().is_empty());
            rows.set_vec(vec![
                row(&other, "file02.txt", false),
                row(&other, "file03.txt", false),
            ]);
            assert!(selection_changed(&state));
            follow(&owner, preview);
            assert!(preview.queued.borrow().is_empty());
            rows.set_vec(vec![row(&other, "file02.txt", false)]);
            assert!(selection_changed(&state));
            follow(&owner, preview);
            let latest = preview.queued.borrow_mut().remove(&id).unwrap();
            assert_eq!(latest.file, file);

            preview
                .deliveries
                .lock()
                .unwrap()
                .extend([read(latest, 1024), read(old, 1024)]);
            apply_deliveries(&owner, &state);
            let window = preview
                .floating
                .borrow()
                .as_ref()
                .unwrap()
                .window
                .clone_strong();
            assert_eq!(window.get_preview().text.as_str(), "Second");
            // The menu opens the same floating window from an ordinary listing.
            rows.set_vec(vec![row(&folder.0, "file01.txt", false)]);
            preview.running.borrow_mut().insert(id);
            super::super::open(&owner, &state, WORKSPACE);
            assert_eq!(preview.queued.borrow().get(&id).unwrap().file, first_file);
            assert!(state.with_tabs(TabBook::shows_listing));
            window.invoke_dismiss();
            assert!(preview.floating.borrow().is_none());
            assert!(preview.shown.borrow().is_empty());
            assert!(preview.queued.borrow().is_empty());
            assert!(!selection_changed(&state));
        });
    }
}
