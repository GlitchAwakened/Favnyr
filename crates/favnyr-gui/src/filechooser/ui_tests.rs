use super::*;
use crate::filechooser::protocol::{ChooserOptions, Options};

#[test]
fn right_click_retargets_folder_and_column_menus_without_consuming_the_next_click() {
    use slint::platform::{PointerEventButton, WindowEvent};
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        std::fs::create_dir(folder.0.join("folder01")).unwrap();
        std::fs::create_dir(folder.0.join("folder02")).unwrap();
        let window = FileChooserWindow::new().unwrap();
        window.set_sidebar_visible(false);
        window.set_previews(false);
        window
            .window()
            .set_size(slint::LogicalSize::new(1000.0, 720.0));
        let (controller, _) = fixture(&window, folder.0.clone(), true);
        install(&window, Rc::new(RefCell::new(controller)));
        let column = Rc::new(RefCell::new(SharedString::default()));
        let changed = column.clone();
        window.on_column_toggled(move |id| *changed.borrow_mut() = id);
        let bookmarked = Rc::new(RefCell::new(SharedString::default()));
        let chosen = bookmarked.clone();
        window.on_favorite_alias(move |path| {
            *chosen.borrow_mut() = path;
            "Folder".into()
        });
        window.show().unwrap();
        window
            .window()
            .dispatch_event(WindowEvent::WindowActiveChanged(true));
        let click = |x, y, button| {
            let position = slint::LogicalPosition::new(x, y);
            window
                .window()
                .dispatch_event(WindowEvent::PointerMoved { position });
            window
                .window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            window
                .window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
            slint::platform::update_timers_and_animations();
        };
        let (index, expected) = window
            .get_all_columns()
            .iter()
            .enumerate()
            .find(|(_, column)| column.id != "name")
            .unwrap();
        click(100.0, 116.0, PointerEventButton::Right);
        click(600.0, 116.0, PointerEventButton::Right);
        click(610.0, 133.0 + index as f32 * 26.0, PointerEventButton::Left);
        assert_eq!(*column.borrow(), expected.id);
        click(100.0, 150.0, PointerEventButton::Right);
        click(500.0, 178.0, PointerEventButton::Right);
        click(510.0, 191.0, PointerEventButton::Left);
        assert_eq!(
            bookmarked.borrow().as_str(),
            folder.0.join("folder02").to_str().unwrap()
        );
        window.hide().unwrap();
    });
}

#[test]
fn viewport_is_bounded_and_a_new_short_listing_starts_at_the_top() {
    crate::test_support::run(|| {
        let window = FileChooserWindow::new().unwrap();
        let rows = Rc::new(VecModel::from(
            (0..10_000)
                .map(|index| ChooserRow {
                    index,
                    kind: 2,
                    directory: true,
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        ));
        window.set_rows(rows.clone().into());
        install_viewport(&window, rows.clone());
        window.set_previews(true);
        window.invoke_layout_items();
        assert_eq!(rows.row_data(0).unwrap().visual_h, 28.0);
        window.invoke_viewport_changed(140_000.0, 560.0, false, Default::default());
        assert!(window.get_rendered_rows().row_count() <= 61);
        assert_eq!(window.get_rendered_rows().row_data(0).unwrap().index, 4980);
        rows.set_vec(vec![ChooserRow {
            kind: 2,
            directory: true,
            ..Default::default()
        }]);
        window.invoke_layout_items();
        window.invoke_reset_list();
        assert_eq!(window.get_rendered_rows().row_count(), 1);
        assert_eq!(
            window.get_rendered_rows().row_data(0).unwrap().visual_y,
            0.0
        );
        assert_eq!(window.get_list_extent(), 28.0);
        assert_eq!(
            window.invoke_item_at(30.0, 14.0, false, Default::default()),
            0
        );
        assert_eq!(
            window.invoke_item_at(30.0, 28.0, false, Default::default()),
            -1
        );
    });
}

#[test]
fn wheel_zoom_changes_previews_without_changing_the_arrangement() {
    crate::test_support::run(|| {
        let window = FileChooserWindow::new().unwrap();
        window.set_previews(false);
        window.set_zoom(3);
        window.invoke_zoom_items(-1);
        assert_eq!(window.get_zoom(), 0);
        assert!(!window.get_previews());
        window.invoke_zoom_items(1);
        assert_eq!(window.get_zoom(), 1);
        assert!(window.get_previews());
        assert!(!window.get_grid_mode());
        window.invoke_zoom_items(-1);
        assert!(!window.get_previews());
        window.set_grid_mode(true);
        window.invoke_zoom_items(100);
        assert_eq!(window.get_zoom(), 8);
        window.invoke_zoom_items(-100);
        assert_eq!(window.get_zoom(), 0);
        assert!(window.get_grid_mode());
    });
}

#[test]
fn favorite_dialog_and_drop_share_persistence_and_nested_destinations() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        let path = folder.0.join("filepicker.toml");
        let defaults = favnyr_core::picker_state::PickerState::default();
        let window = FileChooserWindow::new().unwrap();
        let (mut controller, _) = fixture(&window, folder.0.clone(), false);
        controller.settings =
            Some(settings::Settings::new(path.clone(), defaults.clone()).unwrap());
        controller.publish_preferences(&window);
        let state = Rc::new(RefCell::new(controller));
        install(&window, state.clone());
        window.invoke_edit_favorite("".into(), "".into(), "/folder03".into(), "".into());
        let wait_for = |count| {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                state.borrow_mut().tick(&window);
                if state
                    .borrow()
                    .settings
                    .as_ref()
                    .unwrap()
                    .state
                    .favorites
                    .nodes
                    .len()
                    == count
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "Preference worker timed out"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        window.invoke_favorite_new_container("Group01".into(), "".into());
        assert!(window.get_favorite_destination_pending());
        wait_for(1);
        assert!(!window.get_favorite_destination_pending());
        let parent = window
            .get_favorite_container_ids()
            .row_data(window.get_favorite_container_index() as usize)
            .unwrap();
        assert!(!parent.is_empty());
        window.invoke_favorite_new_container("Group02".into(), parent.clone());
        wait_for(2);
        let child = window
            .get_favorite_container_ids()
            .row_data(window.get_favorite_container_index() as usize)
            .unwrap();
        assert_ne!(child, parent);
        window.invoke_bookmark_add("/folder01".into(), child.clone());
        wait_for(3);
        // Saving the same folder through the dialog must not duplicate a dropped bookmark.
        window.invoke_favorite_save("".into(), child.clone(), "/folder01".into(), "Alias".into());
        window.invoke_favorite_save(
            "".into(),
            parent.clone(),
            "/folder02".into(),
            "Alias".into(),
        );
        wait_for(4);
        window.invoke_favorite_new_container("Group03".into(), parent.clone());
        window.invoke_favorite_dialog_closed();
        window.invoke_edit_favorite("".into(), "".into(), "/folder04".into(), "".into());
        wait_for(5);
        assert_eq!(window.get_favorite_container_index(), 0);
        assert!(!window.get_favorite_destination_pending());
        drop(state.borrow_mut().settings.take());
        let saved = favnyr_core::picker_state::PickerState::load(&path, &defaults).unwrap();
        assert_eq!(saved.favorites.nodes.len(), 5);
        assert!(saved.favorites.container_has_path(&child, "/folder01"));
        assert!(saved.favorites.container_has_path(&parent, "/folder02"));
        assert_eq!(
            saved
                .favorites
                .nodes
                .iter()
                .find(|node| node.id == child.as_str())
                .unwrap()
                .parent,
            parent.as_str()
        );
    });
}

#[test]
fn sorting_preserves_selected_paths_and_publishes_column_order() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        std::fs::write(folder.0.join("file01.txt"), b"12345").unwrap();
        std::fs::write(folder.0.join("file02.txt"), b"1").unwrap();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, _) = fixture(&window, folder.0.clone(), false);
        state.selection.select(0, true, false, false);
        state.publish_selection(&window);
        state.sort(&window, "size");
        assert_eq!(state.selection.entries[0].name, "file02.txt");
        assert_eq!(
            state.selection.paths(&folder.0, false),
            vec![folder.0.join("file01.txt")]
        );
        assert!(state.rows.row_data(1).unwrap().selected);
        assert_eq!(window.get_sort_column(), "size");
        assert_eq!(window.get_column_infos().row_data(0).unwrap().id, "name");
    });
}

#[test]
fn picker_appearance_uses_saved_family_and_keeps_windows_independent() {
    crate::test_support::run(|| {
        let first = FileChooserWindow::new().unwrap();
        let second = FileChooserWindow::new().unwrap();
        let family = BuiltinTheme::Atom;
        let mut config = Config {
            theme: favnyr_core::Theme::Dark,
            theme_id: family.id().map(str::to_owned),
            ..Config::default()
        };
        install_appearance(&first, &config);
        config.theme = favnyr_core::Theme::Light;
        install_appearance(&second, &config);
        for (window, scheme) in [(&first, Scheme::Dark), (&second, Scheme::Light)] {
            let [r, g, b, a] = family
                .palette(scheme)
                .color(favnyr_core::theme::ColorRole::Background)
                .0;
            assert_eq!(
                window.global::<Theme>().get_background(),
                slint::Color::from_argb_u8(a, r, g, b)
            );
        }
        assert_eq!(
            theme::resolve_scheme(favnyr_core::Theme::Auto, true),
            Scheme::Dark
        );
        assert_eq!(
            theme::resolve_scheme(favnyr_core::Theme::Auto, false),
            Scheme::Light
        );
    });
}

#[test]
fn row_icons_and_batch_footer_keep_their_vertical_spacing() {
    crate::test_support::run_with_windows(|windows| {
        let window = FileChooserWindow::new().unwrap();
        i18n::apply_picker_strings(&window, Lang::En);
        theme::apply_colors(
            window.global::<Theme>(),
            &favnyr_core::theme::builtin(Scheme::Dark),
            true,
        );
        let colors = window.global::<Theme>();
        colors.set_background(slint::Color::from_rgb_u8(0, 0, 0));
        colors.set_surface(slint::Color::from_rgb_u8(0, 0, 0));
        colors.set_foreground(slint::Color::from_rgb_u8(255, 0, 0));
        colors.set_file_document(slint::Color::from_rgb_u8(255, 0, 0));
        colors.set_accent_background(slint::Color::from_rgb_u8(0, 0, 255));
        colors.set_accent_foreground(slint::Color::from_rgb_u8(255, 0, 0));
        window.set_rows(ModelRc::new(VecModel::from(vec![ChooserRow {
            name: "file01.txt".into(),
            visual_h: 28.0,
            name_base: "file01".into(),
            name_ext: ".txt".into(),
            kind: 5,
            directory: false,
            selected: true,
            ..Default::default()
        }])));
        window.set_rendered_rows(window.get_rows());
        window.set_list_extent(28.0);
        window.set_sort_column("".into());
        window.invoke_set_column_width("name".into(), 280.0);
        window.set_column_infos(ModelRc::new(VecModel::from(vec![crate::ColumnInfo {
            id: "name".into(),
            label: "Name".into(),
            visible: true,
            ..Default::default()
        }])));
        window.set_accept_label("Save".into());
        window.set_can_accept(true);
        window.show().unwrap();
        let adapter = windows.borrow()[0].clone();
        for width in [480usize, 800] {
            for sidebar in [false, true] {
                window.set_sidebar_visible(sidebar);
                for batch in [false, true] {
                    window.set_notice(if batch { "No matching items." } else { "" }.into());
                    window.set_batch_hint(if batch {
                    "Choose a folder for the files. Existing files are kept; conflicting names receive a number."
                } else { "" }.into());
                    window
                        .window()
                        .set_size(slint::LogicalSize::new(width as f32, 640.));
                    let mut pixels = vec![slint::Rgb8Pixel::default(); width * 640];
                    for _ in 0..2 {
                        window.window().request_redraw();
                        adapter.draw_if_needed(|renderer| {
                            renderer.render(&mut pixels, width);
                        });
                        slint::platform::update_timers_and_animations();
                    }
                    let rows: Vec<_> = (80..550)
                        .filter(|&y| {
                            pixels[y * width..(y + 1) * width]
                                .iter()
                                .any(|p| p.b > 30 && p.r < 20 && p.g < 20)
                        })
                        .collect();
                    let top = *rows.first().unwrap_or_else(|| {
                        let blue: Vec<_> = pixels.iter().enumerate().filter(|(_, p)| p.b > 30 && p.r < 20 && p.g < 20)
                            .map(|(index, _)| (index % width, index / width)).collect();
                        panic!("Selected row must be visible: width={width} sidebar={sidebar} batch={batch} blue bounds={:?}",
                            (blue.iter().map(|p| p.0).min(), blue.iter().map(|p| p.0).max(), blue.iter().map(|p| p.1).min(), blue.iter().map(|p| p.1).max()));
                    });
                    let bottom = *rows.last().unwrap();
                    let left = (0..width)
                        .find(|&x| {
                            let p = pixels[(top + 2) * width + x];
                            p.b > 30 && p.r < 20 && p.g < 20
                        })
                        .unwrap();
                    let ink: Vec<_> = (top..=bottom)
                        .filter(|&y| {
                            (left + 4..left + 36).any(|x| {
                                let p = pixels[y * width + x];
                                p.r > 150 && p.g < 30 && p.b < 100
                            })
                        })
                        .collect();
                    let icon_middle = (ink.first().unwrap() + ink.last().unwrap()) as i32;
                    assert!(
                        (icon_middle - (top + bottom) as i32).abs() <= 2,
                        "Icon must be centered: width={width}, sidebar={sidebar}, batch={batch}, row={top}..{bottom}, ink={ink:?}"
                    );
                    assert!(
                        pixels[630 * width..]
                            .iter()
                            .all(|p| *p == slint::Rgb8Pixel::new(0, 0, 0)),
                        "Footer must retain its bottom margin"
                    );
                }
            }
        }
    });
}

fn fixture(
    window: &FileChooserWindow,
    folder: PathBuf,
    directory: bool,
) -> (Controller, mpsc::SyncSender<(u64, Delivery)>) {
    let options = Options::from([
        ("directory".into(), directory.into()),
        ("multiple".into(), true.into()),
    ]);
    let request = Request::for_test(ChooserOptions::parse(String::new(), "", options).unwrap());
    let (jobs, _) = mpsc::sync_channel(1);
    let (results, deliveries) = mpsc::sync_channel(1);
    let rows = Rc::new(VecModel::default());
    window.set_rows(ModelRc::from(rows.clone()));
    install_viewport(window, rows.clone());
    let choices = Rc::new(VecModel::default());
    window.set_choices(ModelRc::from(choices.clone()));
    let mut entries = fs::list_dir(&folder, false).unwrap();
    fs::sort(
        &mut entries,
        fs::SortColumn::Name,
        fs::SortOrder::Asc,
        fs::GroupMode::FoldersFirst,
    );
    let mut state = Controller {
        settings: None,
        pending_favorite_container: None,
        navigation: None,
        history: NavHistory::default(),
        pending_history: None,
        previews: None,
        single_request: None,
        announced: false,
        attachment: None,
        parent_ready: true,
        parent_started: std::time::Instant::now(),
        choices,
        save_name: OsString::new(),
        replace_path: None,
        hub: Arc::new(Hub::default()),
        active: Some(request),
        lang: Lang::En,
        columns: favnyr_core::columns::default_columns(),
        sort_column: fs::SortColumn::Name,
        sort_order: fs::SortOrder::Asc,
        clock_utc: true,
        translate: |_, key| key.to_owned(),
        folder: folder.clone(),
        completion: crate::path_bar::Completion::default(),
        entries: Filters::default().annotate(entries, &mut None),
        selection: Selection::default(),
        rows,
        generation: 0,
        pending: None,
        jobs,
        deliveries,
    };
    state.publish_columns(window);
    state.refilter(window);
    (state, results)
}

#[test]
fn parent_readiness_blocks_acceptance_and_native_failure_finishes_the_request() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, _) = fixture(&window, folder.0.clone(), true);
        state.parent_ready = false;
        state.publish_selection(&window);
        assert!(!window.get_can_accept());
        window.set_can_accept(true);
        state.accept(&window);
        assert!(state.pending.is_none());
        assert!(!state.active.as_ref().unwrap().completion.finished());

        let request = Request::for_test(
            ChooserOptions::parse(String::new(), "x11:12", Options::new()).unwrap(),
        );
        state.active = Some(request.clone());
        // The software test backend has no native window to attach to.
        state.parent_started = std::time::Instant::now() - Duration::from_secs(4);
        state.tick(&window);
        let std::task::Poll::Ready((status, reply)) = std::future::Future::poll(
            std::pin::pin!(request.completion.wait()).as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        ) else {
            panic!("A failed parent attachment must finish the request");
        };
        assert_eq!(status, 2);
        assert!(reply.is_empty());
        assert!(state.active.is_none());
        assert!(state.attachment.is_none());
    });
}

#[test]
fn navigation_commits_only_successful_paths_and_grid_preserves_selection() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        std::fs::create_dir(folder.0.join("folder01")).unwrap();
        std::fs::create_dir(folder.0.join("folder02")).unwrap();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, results) = fixture(&window, folder.0.clone(), true);
        state.history.push(folder.0.clone());
        state.navigate(&window, folder.0.join("folder01"));
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.receive(&window);
        assert!(window.get_can_back());
        assert_eq!(state.folder, folder.0.join("folder01"));

        state.history_step(&window, false);
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.receive(&window);
        assert!(window.get_can_forward());
        state.history_step(&window, true);
        let (generation, _) = state.pending.take().unwrap();
        results
            .send((
                generation,
                Delivery::Listed(folder.0.join("folder01"), Err("Unavailable".into())),
            ))
            .unwrap();
        state.receive(&window);
        assert_eq!(state.history.current(), Some(folder.0.as_path()));
        assert!(window.get_can_forward());

        state.selection.select(0, true, false, false);
        state.selection.select(1, true, true, false);
        state.publish_selection(&window);
        window.show().unwrap();
        window
            .window()
            .set_size(slint::LogicalSize::new(1040., 720.));
        window.on_grid_layout(|width, zoom, font, spacing| {
            grid_to_ui(GridLayout::fit(
                width,
                grid_image_size(zoom),
                font,
                spacing,
                8.0,
            ))
        });
        window.set_grid_mode(true);
        window.invoke_sync_viewport();
        assert!(window.get_columns() > 1);
        assert!(window.get_rendered_rows().row_data(0).unwrap().selected);
        assert_eq!(state.selection.chosen.len(), 2);
        window.set_grid_mode(false);
        window.invoke_sync_viewport();
        assert_eq!(window.get_rendered_rows().row_count(), 2);
        assert!(state.rows.row_data(0).unwrap().selected);

        state.navigate(&window, folder.0.join("folder02"));
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.receive(&window);
        assert!(!window.get_can_forward());
    });
}

#[test]
fn filter_and_directory_selection_use_only_the_current_native_entries() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        std::fs::create_dir(folder.0.join("folder01")).unwrap();
        std::fs::write(folder.0.join("file01.txt"), b"content").unwrap();
        std::fs::write(folder.0.join("file02.txt"), []).unwrap();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, results) = fixture(&window, folder.0.clone(), false);
        assert_eq!(state.rows.row_count(), 3);
        state.selection.select(1, true, false, false);
        state.publish_selection(&window);
        assert!(window.get_can_accept());
        window.set_query("file02".into());
        state.refilter(&window);
        assert_eq!(state.rows.row_count(), 1);
        assert!(!window.get_can_accept());
        state.selection.select(0, true, false, false);
        state.publish_selection(&window);
        state.accept(&window);
        assert!(window.get_busy());
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.receive(&window);
        assert!(state.active.as_ref().unwrap().completion.finished());
        assert_eq!(
            std::fs::read(folder.0.join("file01.txt")).unwrap(),
            b"content"
        );
        window.set_query(SharedString::default());
        let (state, _) = fixture(&window, folder.0.clone(), true);
        assert_eq!(state.rows.row_count(), 1);
        assert!(window.get_can_accept());
        assert_eq!(
            state.selection.paths(&folder.0, true),
            vec![folder.0.clone()]
        );
        let state = Rc::new(RefCell::new(state));
        install(&window, state.clone());
        window.set_busy(true);
        window.invoke_select(0, false, false);
        window.invoke_select_all();
        assert!(state.borrow().selection.chosen.is_empty());
    });
}

#[test]
fn additional_choices_keep_ids_and_reset_between_requests() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, _) = fixture(&window, folder.0.clone(), false);
        let request = Request::for_test(
            ChooserOptions::parse(
                String::new(),
                "",
                crate::filechooser::tests::choice_options(),
            )
            .unwrap(),
        );
        state.load_choices(&request.options.choices);
        state.active = Some(request.clone());
        let state = Rc::new(RefCell::new(state));
        install(&window, state.clone());
        assert_eq!(window.get_choices().row_data(0).unwrap().selected, 1);
        window.set_busy(true);
        window.invoke_choice_selected(0, 0);
        assert_eq!(window.get_choices().row_data(0).unwrap().selected, 1);
        window.set_busy(false);
        for (index, selected) in [(-1, 0), (4, 0), (0, -1), (0, 2), (1, 2)] {
            window.invoke_choice_selected(index, selected);
        }
        assert_eq!(window.get_choices().row_data(0).unwrap().selected, 1);
        window.invoke_choice_selected(0, 0);
        window.invoke_choice_selected(1, 1);
        state.borrow().complete(&window, vec![]);
        let std::task::Poll::Ready((_, mut reply)) = std::future::Future::poll(
            std::pin::pin!(request.completion.wait()).as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        ) else {
            panic!("The completed request must be ready");
        };
        assert_eq!(
            Vec::<(String, String)>::try_from(reply.remove("choices").unwrap()).unwrap(),
            vec![
                ("mode".into(), "first".into()),
                ("enabled".into(), "true".into())
            ]
        );
        window.invoke_choice_selected(1, 0);
        assert_eq!(window.get_choices().row_data(1).unwrap().selected, 1);
        // Loading another request always restores its own defaults.
        state.borrow().load_choices(&request.options.choices);
        assert_eq!(window.get_choices().row_data(0).unwrap().selected, 1);
        assert_eq!(window.get_choices().row_data(1).unwrap().selected, 0);
        state.borrow_mut().tick(&window);
        assert_eq!(window.get_choices().row_count(), 0);
    });
}

#[test]
fn mime_filter_changes_use_the_worker_snapshot_and_clear_selection() {
    crate::test_support::run(|| {
        use zbus::zvariant::Value;
        let folder = crate::test_support::TestFolder::new();
        let mut database = Some(super::super::filters::test_database(&folder.0));
        let files = folder.0.join("folder01");
        std::fs::create_dir(&files).unwrap();
        std::fs::create_dir(files.join("folder02")).unwrap();
        for name in ["file.png", "file.txt", ".hidden.png"] {
            std::fs::write(files.join(name), []).unwrap();
        }
        let filters = vec![
            ("Images".to_owned(), vec![(1u32, "image/*".to_owned())]),
            ("Text".to_owned(), vec![(1u32, "text/plain".to_owned())]),
        ];
        let options = Options::from([
            (
                "filters".into(),
                Value::from(filters.clone()).try_to_owned().unwrap(),
            ),
            (
                "current_filter".into(),
                Value::from(filters[1].clone()).try_to_owned().unwrap(),
            ),
        ]);
        let request = Request::for_test(ChooserOptions::parse(String::new(), "", options).unwrap());
        let window = FileChooserWindow::new().unwrap();
        let (mut state, results) = fixture(&window, files.clone(), false);
        window.set_filter_index(request.options.filter_index as i32);
        state.active = Some(request.clone());
        state.navigate(&window, files.clone());
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut database)))
            .unwrap();
        state.receive(&window);
        assert_eq!(state.rows.row_count(), 2);
        assert_eq!(state.rows.row_data(1).unwrap().name, "file.txt");
        state.selection.select(1, false, false, false);
        state.publish_selection(&window);
        assert!(window.get_can_accept());
        // Removing the database proves UI filter changes do not read it again.
        std::fs::remove_dir_all(folder.0.join("mime")).unwrap();
        window.set_filter_index(0);
        state.refilter(&window);
        assert_eq!(state.rows.row_count(), 2);
        assert_eq!(state.rows.row_data(1).unwrap().name, "file.png");
        assert!(!window.get_can_accept());
        assert!(state.pending.is_none());
        window.set_query("file".into());
        state.refilter(&window);
        assert_eq!(state.rows.row_count(), 1);
        state.selection.select(0, false, false, false);
        state.publish_selection(&window);
        state.accept(&window);
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut database)))
            .unwrap();
        state.receive(&window);
        let std::task::Poll::Ready((status, mut reply)) = std::future::Future::poll(
            std::pin::pin!(request.completion.wait()).as_mut(),
            &mut std::task::Context::from_waker(std::task::Waker::noop()),
        ) else {
            panic!("The completed request must be ready");
        };
        assert_eq!(status, 0);
        assert_eq!(
            super::super::protocol::Filter::try_from(reply.remove("current_filter").unwrap())
                .unwrap(),
            filters[0]
        );
        assert_eq!(
            Vec::<String>::try_from(reply.remove("uris").unwrap()).unwrap(),
            vec![file_uri::encode_file_uri(
                files.join("file.png").as_os_str().as_bytes()
            )]
        );
    });
}

#[test]
fn batch_saving_uses_the_selected_folder_without_creating_files() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        let selected = folder.0.join("folder01");
        std::fs::create_dir(&selected).unwrap();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, results) = fixture(&window, folder.0.clone(), true);
        let options = Options::from([(
            "files".into(),
            zbus::zvariant::Value::from(vec![b"file01.txt\0".to_vec(), b"file01.txt\0".to_vec()])
                .try_to_owned()
                .unwrap(),
        )]);
        state.active = Some(Request::for_test(
            ChooserOptions::parse_many(String::new(), "", options).unwrap(),
        ));
        state.selection.select(0, false, false, false);
        state.publish_selection(&window);
        state.accept(&window);
        let (generation, work) = state.pending.take().unwrap();
        let delivery = perform(work, &mut None);
        let Delivery::ManyChecked(Ok(uris)) = &delivery else {
            panic!("expected batch destinations");
        };
        assert_eq!(
            uris,
            &vec![
                file_uri::encode_file_uri(selected.join("file01.txt").as_os_str().as_bytes()),
                file_uri::encode_file_uri(selected.join("file01 (1).txt").as_os_str().as_bytes())
            ]
        );
        results.send((generation, delivery)).unwrap();
        state.receive(&window);
        assert!(state.active.as_ref().unwrap().completion.finished());
        assert_eq!(std::fs::read_dir(&selected).unwrap().count(), 0);
    });
}

#[test]
fn saving_requires_confirmation_and_never_writes_the_destination() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        let file = folder.0.join("file01.txt");
        std::fs::write(&file, b"original").unwrap();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, results) = fixture(&window, folder.0.clone(), false);
        state.active = Some(Request::for_test(
            ChooserOptions::parse_save(String::new(), "", Options::new()).unwrap(),
        ));
        state.save_name = OsString::from("file01.txt");
        state.publish_selection(&window);
        state.accept(&window);
        let (generation, work) = state.pending.take().unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.receive(&window);
        assert!(window.get_confirm_replace());
        assert!(!state.active.as_ref().unwrap().completion.finished());
        let state = Rc::new(RefCell::new(state));
        install(&window, state.clone());
        window.invoke_save_name_edited("file02.txt".into());
        assert!(!window.get_confirm_replace());
        window.invoke_replace_confirmed();
        assert!(state.borrow().pending.is_none());
        window.invoke_accept_selection();
        let (generation, work) = state.borrow_mut().pending.take().unwrap();
        // A collision that appeared after choosing a name still needs consent.
        std::fs::write(folder.0.join("file02.txt"), b"second").unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.borrow_mut().receive(&window);
        assert!(window.get_confirm_replace());
        window.invoke_replace_confirmed();
        let (generation, work) = state.borrow_mut().pending.take().unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.borrow_mut().receive(&window);
        assert!(
            state
                .borrow()
                .active
                .as_ref()
                .unwrap()
                .completion
                .finished()
        );
        assert_eq!(
            std::fs::read(folder.0.join("file02.txt")).unwrap(),
            b"second"
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"original");
    });
}

#[test]
fn stale_reads_and_missing_selections_cannot_finish_the_current_request() {
    crate::test_support::run(|| {
        let folder = crate::test_support::TestFolder::new();
        let file = folder.0.join("file01.txt");
        std::fs::write(&file, []).unwrap();
        let window = FileChooserWindow::new().unwrap();
        let (mut state, results) = fixture(&window, folder.0.clone(), false);
        state.generation = 2;
        results
            .send((
                1,
                Delivery::Listed(PathBuf::from("/folder02"), Ok(Vec::new())),
            ))
            .unwrap();
        state.receive(&window);
        assert_eq!(state.folder, folder.0);
        assert_eq!(state.rows.row_count(), 1);
        state.selection.select(0, false, false, false);
        state.publish_selection(&window);
        state.accept(&window);
        let (generation, work) = state.pending.take().unwrap();
        std::fs::remove_file(&file).unwrap();
        results
            .send((generation, perform(work, &mut None)))
            .unwrap();
        state.receive(&window);
        assert!(!window.get_busy());
        assert_eq!(window.get_notice(), "picker_selection_error");
        assert!(!state.active.as_ref().unwrap().completion.finished());
        state.active.as_ref().unwrap().completion.cancel();
        results
            .send((
                generation,
                Delivery::Verified(Ok(vec!["file:///folder01/file01.txt".into()])),
            ))
            .unwrap();
        state.receive(&window);
        assert_eq!(window.get_notice(), "picker_selection_error");
    });
}
