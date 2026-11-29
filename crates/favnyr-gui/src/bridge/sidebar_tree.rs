//! Subfolders unfolded under the places of the side panel.
//!
//! Each place that can be entered carries its own [`FolderTree`], keyed by
//! section and place path: two shortcuts may well sit on the same folder
//! lineage, so a path alone does not name a node. The rows of a section stay
//! in the one `[SidebarPlace]` model the panel already shows: a place row is
//! followed by its visible descendants, which are plain folder rows with a
//! depth, so every existing gesture on a place works on them unchanged.
//!
//! Listings and probes run off the UI thread. A worker never captures the
//! application state: it pushes its result into a shared queue and wakes
//! Slint, and the drain applies it on the UI thread. A generation per request
//! discards a result that a later collapse, refresh or relisting made stale.
//!
//! A chevron only shows where there is something to unfold. A listing probes
//! each child one level down, and a fresh place is probed as soon as its
//! section is built, so a folder without a subfolder never offers an arrow
//! that a click would take away.
use super::*;
use crate::sidebar::{apply_flags, child_row};
use favnyr_core::foldertree::{ChildFolder, FolderTree, Invalidated, Toggle};

/// Identifies one tree: the section code and the path of its place.
type Key = (i32, PathBuf);

/// What a worker is asked about a folder.
#[derive(Clone, Copy)]
enum Job {
    /// Its child folders, each probed one level down.
    List,
    /// Whether it holds a child folder at all.
    Probe,
}

enum Outcome {
    Listing(Result<Vec<ChildFolder>, ()>),
    Probe(bool),
}

struct Delivery {
    key: Key,
    path: PathBuf,
    generation: u64,
    outcome: Outcome,
}

#[derive(Default)]
pub(super) struct State {
    trees: RefCell<HashMap<Key, FolderTree>>,
    /// Listing requests in flight, with the generation that will be accepted.
    requests: RefCell<HashMap<(Key, PathBuf), u64>>,
    serial: Cell<u64>,
    deliveries: Arc<Mutex<VecDeque<Delivery>>>,
}

pub(super) fn rows_with_trees(
    state: &AppState,
    section: i32,
    places: Vec<SidebarPlace>,
) -> Vec<SidebarPlace> {
    crate::sidebar::rows_with_trees(&mut state.sidebar_tree.trees.borrow_mut(), section, places)
}

fn section_model(window: &MainWindow, section: i32) -> Option<ModelRc<SidebarPlace>> {
    match section {
        0 => Some(window.get_sidebar_places_drives()),
        1 => Some(window.get_sidebar_places_shortcuts()),
        3 => Some(window.get_sidebar_places_network()),
        _ => None,
    }
}

/// Rewrites the rows of one node in place: its own flags, then its visible
/// descendants in place of the `before` rows that followed it.
fn replace_rows(window: &MainWindow, state: &AppState, key: &Key, path: &Path, before: usize) {
    let Some(model) = section_model(window, key.0) else {
        return;
    };
    let Some(model) = model.as_any().downcast_ref::<VecModel<SidebarPlace>>() else {
        return;
    };
    let root: SharedString = key.1.display().to_string().into();
    let wanted: SharedString = path.display().to_string().into();
    let Some(index) = (0..model.row_count()).find(|&i| {
        model
            .row_data(i)
            .is_some_and(|row| row.root == root && row.path == wanted)
    }) else {
        return;
    };
    let (own, children) = {
        let trees = state.sidebar_tree.trees.borrow();
        let Some(tree) = trees.get(key) else { return };
        (tree.row_at(path), tree.flatten_children(path))
    };
    if let (Some(own), Some(mut row)) = (own, model.row_data(index)) {
        apply_flags(&mut row, &own);
        model.set_row_data(index, row);
    }
    for _ in 0..before.min(model.row_count().saturating_sub(index + 1)) {
        model.remove(index + 1);
    }
    for (offset, child) in children.iter().enumerate() {
        model.insert(index + 1 + offset, child_row(&root, child));
    }
}

/// Click on the chevron of a row.
pub(super) fn toggle(window: &MainWindow, state: &AppState, section: i32, root: &str, path: &str) {
    let key: Key = (section, PathBuf::from(root));
    let path = PathBuf::from(path);
    let (before, outcome) = {
        let mut trees = state.sidebar_tree.trees.borrow_mut();
        let Some(tree) = trees.get_mut(&key) else {
            return;
        };
        (tree.visible_descendants(&path), tree.toggle(&path))
    };
    match outcome {
        Toggle::Unknown => {}
        Toggle::Collapsed | Toggle::Expanded => replace_rows(window, state, &key, &path, before),
        Toggle::ExpandedPendingListing => {
            replace_rows(window, state, &key, &path, before);
            request(window, state, key, path, Job::List);
        }
    }
}

/// Probes the nodes nobody has looked at yet, above all the places of a
/// section just built, so a place without a subfolder loses its chevron
/// before anyone clicks it. A request already on its way is not doubled.
pub(super) fn probe_unprobed(window: &MainWindow, state: &AppState) {
    let wanted: Vec<(Key, PathBuf)> = {
        let trees = state.sidebar_tree.trees.borrow();
        let requests = state.sidebar_tree.requests.borrow();
        trees
            .iter()
            .flat_map(|(key, tree)| {
                tree.needs_probe()
                    .into_iter()
                    .map(move |path| (key.clone(), path))
            })
            .filter(|request| !requests.contains_key(request))
            .collect()
    };
    for (key, path) in wanted {
        request(window, state, key, path, Job::Probe);
    }
}

/// Reads a folder off the UI thread. Hidden folders follow the active tab,
/// as the view the click would open them in does. A later request on the
/// same folder supersedes this one, whatever either asked.
fn request(window: &MainWindow, state: &AppState, key: Key, path: PathBuf, job: Job) {
    let tree = &state.sidebar_tree;
    let generation = tree.serial.get() + 1;
    tree.serial.set(generation);
    tree.requests
        .borrow_mut()
        .insert((key.clone(), path.clone()), generation);
    let include_hidden = state.with_tabs(|book| book.tabs[book.active].show_hidden);
    let queue = tree.deliveries.clone();
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let outcome = match job {
            Job::List => {
                Outcome::Listing(rfs::list_subfolders(&path, include_hidden).map_err(|err| {
                    warn!(error = %err, path = %path.display(), "sidebar tree listing failed");
                }))
            }
            // A folder that cannot be probed keeps its chevron: the listing
            // a click runs reports the failure.
            Job::Probe => {
                Outcome::Probe(rfs::has_subfolders(&path, include_hidden).unwrap_or(true))
            }
        };
        if let Ok(mut queue) = queue.lock() {
            queue.push_back(Delivery {
                key,
                path,
                generation,
                outcome,
            });
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                window.invoke_sidebar_tree_drain();
            }
        });
    });
}

/// Applies the listings and probes that came back, on the UI thread.
pub(super) fn drain(window: &MainWindow, state: &AppState) {
    loop {
        let next = state
            .sidebar_tree
            .deliveries
            .lock()
            .ok()
            .and_then(|mut queue| queue.pop_front());
        let Some(delivery) = next else { break };
        let request = (delivery.key.clone(), delivery.path.clone());
        let current = {
            let mut requests = state.sidebar_tree.requests.borrow_mut();
            if requests.get(&request) == Some(&delivery.generation) {
                requests.remove(&request);
                true
            } else {
                false
            }
        };
        if !current {
            continue;
        }
        let before = {
            let mut trees = state.sidebar_tree.trees.borrow_mut();
            let Some(tree) = trees.get_mut(&delivery.key) else {
                continue;
            };
            let before = tree.visible_descendants(&delivery.path);
            match delivery.outcome {
                Outcome::Listing(listing) => {
                    tree.set_children(&delivery.path, listing);
                }
                Outcome::Probe(has_subfolders) => {
                    tree.set_has_subfolders(&delivery.path, has_subfolders);
                }
            }
            before
        };
        replace_rows(window, state, &delivery.key, &delivery.path, before);
    }
}

/// Runs what an invalidation asks for: a new listing of an unfolded node,
/// a new probe of a folded one.
fn follow_up(window: &MainWindow, state: &AppState, key: Key, path: PathBuf, next: Invalidated) {
    match next {
        Invalidated::List => request(window, state, key, path, Job::List),
        Invalidated::Probe => request(window, state, key, path, Job::Probe),
        Invalidated::Nothing => {}
    }
}

/// A view listed this folder again: every tree showing it reads it again,
/// so a folder created or removed in the view appears in the panel too, and
/// a folded row learns again whether it has anything to unfold.
pub(super) fn folder_changed(window: &MainWindow, state: &AppState, path: &Path) {
    let stale: Vec<(Key, Invalidated)> = {
        let mut trees = state.sidebar_tree.trees.borrow_mut();
        trees
            .iter_mut()
            .filter(|(_, tree)| tree.contains(path))
            .map(|(key, tree)| (key.clone(), tree.invalidate(path)))
            .collect()
    };
    for (key, next) in stale {
        follow_up(window, state, key, path.to_path_buf(), next);
    }
}

/// Manual refresh of the panel: every unfolded folder is read again and
/// every folded row on show is probed again.
pub(super) fn refresh_visible(window: &MainWindow, state: &AppState) {
    let stale: Vec<(Key, PathBuf, Invalidated)> = {
        let mut trees = state.sidebar_tree.trees.borrow_mut();
        let mut out = Vec::new();
        for (key, tree) in trees.iter_mut() {
            let paths: Vec<PathBuf> = tree.flatten().into_iter().map(|row| row.path).collect();
            for path in paths {
                let next = tree.invalidate(&path);
                out.push((key.clone(), path, next));
            }
        }
        out
    };
    for (key, path, next) in stale {
        follow_up(window, state, key, path, next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(kind: i32, path: &str) -> SidebarPlace {
        SidebarPlace {
            label: path.into(),
            path: path.into(),
            kind,
            space_level: -1,
            ..Default::default()
        }
    }

    #[test]
    fn section_rows_follow_the_places_and_keep_their_unfolded_trees() {
        let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
        let rows = rows_with_trees(
            &state,
            0,
            vec![
                place(2, "drive01"),
                place(5, "device01"),
                place(2, "drive02"),
            ],
        );
        assert_eq!(rows.len(), 3);
        assert!(rows[0].expandable && !rows[1].expandable && rows[2].expandable);
        assert_eq!(rows[0].root, rows[0].path);
        assert!(rows[1].root.is_empty());

        let key: Key = (0, PathBuf::from("drive01"));
        {
            let mut trees = state.sidebar_tree.trees.borrow_mut();
            let tree = trees.get_mut(&key).unwrap();
            tree.toggle(Path::new("drive01"));
            tree.set_children(
                Path::new("drive01"),
                Ok(vec![
                    ChildFolder {
                        name: "folder01".into(),
                        path: PathBuf::from("drive01/folder01"),
                        has_subfolders: Some(true),
                    },
                    ChildFolder {
                        name: "folder02".into(),
                        path: PathBuf::from("drive01/folder02"),
                        has_subfolders: Some(false),
                    },
                ]),
            );
        }
        // A rebuild of the section keeps the unfolded drive and drops the
        // tree of the drive that left.
        let rows = rows_with_trees(&state, 0, vec![place(2, "drive01"), place(5, "device01")]);
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["drive01", "folder01", "folder02", "device01"]);
        assert!(rows[0].expanded);
        assert_eq!(rows[1].depth, 1);
        assert_eq!(rows[1].kind, 0);
        assert_eq!(rows[1].root.as_str(), "drive01");
        // The probe each child came with decides its chevron at once.
        assert!(rows[1].expandable && !rows[2].expandable);
        assert_eq!(
            rows[1].path.as_str(),
            Path::new("drive01/folder01").display().to_string()
        );
        let trees = state.sidebar_tree.trees.borrow();
        assert!(trees.contains_key(&key));
        assert!(!trees.contains_key(&(0, PathBuf::from("drive02"))));
        // Another section with the same place path keeps its own tree.
        drop(trees);
        rows_with_trees(&state, 1, vec![place(0, "drive01")]);
        assert_eq!(state.sidebar_tree.trees.borrow().len(), 2);
    }

    fn labels(window: &MainWindow) -> Vec<String> {
        window
            .get_sidebar_places_drives()
            .iter()
            .map(|row| row.label.to_string())
            .collect()
    }

    #[test]
    fn listings_land_in_place_and_folding_keeps_the_rows_around_them() {
        crate::test_support::run(|| {
            let window = MainWindow::new().unwrap();
            let state = AppState::new_at(Config::default(), PathBuf::from("root"), 0);
            let rows = rows_with_trees(&state, 0, vec![place(2, "drive01"), place(2, "drive02")]);
            window.set_sidebar_places_drives(ModelRc::new(VecModel::from(rows)));
            let key: Key = (0, PathBuf::from("drive01"));
            let root = Path::new("drive01");
            // The chevron was clicked and a listing requested with generation 7.
            state
                .sidebar_tree
                .trees
                .borrow_mut()
                .get_mut(&key)
                .unwrap()
                .toggle(root);
            state
                .sidebar_tree
                .requests
                .borrow_mut()
                .insert((key.clone(), root.to_path_buf()), 7);
            let child = |name: &str| ChildFolder {
                name: name.into(),
                path: root.join(name),
                has_subfolders: Some(true),
            };
            // The other drive, a tree of its own, was probed with generation 5
            // and holds no folder.
            let other: Key = (0, PathBuf::from("drive02"));
            state
                .sidebar_tree
                .requests
                .borrow_mut()
                .insert((other.clone(), other.1.clone()), 5);
            {
                let mut queue = state.sidebar_tree.deliveries.lock().unwrap();
                // A result of an earlier request is ignored, the current one lands.
                queue.push_back(Delivery {
                    key: key.clone(),
                    path: root.to_path_buf(),
                    generation: 6,
                    outcome: Outcome::Listing(Ok(vec![child("folder03")])),
                });
                queue.push_back(Delivery {
                    key: key.clone(),
                    path: root.to_path_buf(),
                    generation: 7,
                    outcome: Outcome::Listing(Ok(vec![child("folder01"), child("folder02")])),
                });
                queue.push_back(Delivery {
                    path: other.1.clone(),
                    key: other,
                    generation: 5,
                    outcome: Outcome::Probe(false),
                });
            }
            drain(&window, &state);
            assert_eq!(
                labels(&window),
                ["drive01", "folder01", "folder02", "drive02"]
            );
            let model = window.get_sidebar_places_drives();
            assert!(model.row_data(0).unwrap().expanded);
            assert!(!model.row_data(0).unwrap().loading);
            assert_eq!(model.row_data(1).unwrap().depth, 1);
            assert_eq!(model.row_data(1).unwrap().root.as_str(), "drive01");
            assert!(!model.row_data(3).unwrap().expandable);
            assert!(state.sidebar_tree.requests.borrow().is_empty());

            // Folding removes the rows below the place and nothing else;
            // unfolding a listed folder puts them back without a new listing.
            toggle(&window, &state, 0, "drive01", "drive01");
            assert_eq!(labels(&window), ["drive01", "drive02"]);
            assert!(
                !window
                    .get_sidebar_places_drives()
                    .row_data(0)
                    .unwrap()
                    .expanded
            );
            toggle(&window, &state, 0, "drive01", "drive01");
            assert_eq!(
                labels(&window),
                ["drive01", "folder01", "folder02", "drive02"]
            );
            assert!(state.sidebar_tree.requests.borrow().is_empty());

            // A relisting that drops a folder removes its row and keeps the rest.
            state
                .sidebar_tree
                .requests
                .borrow_mut()
                .insert((key.clone(), root.to_path_buf()), 8);
            state
                .sidebar_tree
                .trees
                .borrow_mut()
                .get_mut(&key)
                .unwrap()
                .invalidate(root);
            state
                .sidebar_tree
                .deliveries
                .lock()
                .unwrap()
                .push_back(Delivery {
                    key,
                    path: root.to_path_buf(),
                    generation: 8,
                    outcome: Outcome::Listing(Ok(vec![child("folder02")])),
                });
            drain(&window, &state);
            assert_eq!(labels(&window), ["drive01", "folder02", "drive02"]);
        });
    }
}
