//! Picker navigation uses the explorer's place presentation and folder trees.

use crate::{FileChooserWindow, SidebarPlace, sidebar};
use favnyr_core::{
    Config, SidebarSection,
    foldertree::{FolderTree, Toggle},
    fs, places,
};
use slint::{ModelRc, VecModel};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::mpsc,
};

type Key = (i32, PathBuf);
type Node = (Key, PathBuf);

enum Job {
    Places,
    Probe(Node, bool),
    Children(Node, bool),
}

enum ResultKind {
    Places(Vec<places::Place>, Vec<places::Place>),
    Children(Node, Result<Vec<favnyr_core::foldertree::ChildFolder>, ()>),
    Probe(Node, bool),
}

pub(super) struct Navigation {
    config: Config,
    trees: HashMap<Key, FolderTree>,
    bases: HashMap<i32, Vec<SidebarPlace>>,
    models: HashMap<i32, Rc<VecModel<SidebarPlace>>>,
    generation: u64,
    pending: VecDeque<Job>,
    jobs: mpsc::SyncSender<(u64, Job)>,
    results: mpsc::Receiver<(u64, ResultKind)>,
    hidden: bool,
}

impl Navigation {
    pub(super) fn new(window: &FileChooserWindow, config: &Config) -> std::io::Result<Self> {
        let (jobs, work) = mpsc::sync_channel::<(u64, Job)>(1);
        let (results, deliveries) = mpsc::sync_channel(1);
        let redirects = config.sidebar_shortcut_redirects.clone();
        let hidden_places = config.sidebar_hidden_places.clone();
        std::thread::Builder::new()
            .name("picker-places".into())
            .spawn(move || {
                while let Ok((generation, job)) = work.recv() {
                    let result = match job {
                        // A shortcut is hidden under the path the system
                        // declares, before any redirect.
                        Job::Places => ResultKind::Places(
                            places::drives(),
                            sidebar::shortcut_entries(&redirects)
                                .into_iter()
                                .filter(|(origin, _)| {
                                    !hidden_places.is_hidden(SidebarSection::Shortcuts, origin)
                                })
                                .map(|(_, place)| place)
                                .collect(),
                        ),
                        Job::Probe(node, hidden) => {
                            let available = fs::has_subfolders(&node.1, hidden).unwrap_or(true);
                            ResultKind::Probe(node, available)
                        }
                        Job::Children(node, hidden) => {
                            let listing = fs::list_subfolders(&node.1, hidden).map_err(|error| {
                                eprintln!("FileChooser sidebar listing failed: {error}");
                            });
                            ResultKind::Children(node, listing)
                        }
                    };
                    if results.send((generation, result)).is_err() {
                        break;
                    }
                }
            })?;
        let models: HashMap<_, _> = [0, 1, 3]
            .into_iter()
            .map(|section| (section, Rc::new(VecModel::default())))
            .collect();
        window.set_sidebar_drives(ModelRc::from(models[&0].clone()));
        window.set_sidebar_shortcuts(ModelRc::from(models[&1].clone()));
        window.set_sidebar_network(ModelRc::from(models[&3].clone()));
        window.set_sidebar_visible(true);
        Ok(Self {
            config: config.clone(),
            trees: HashMap::new(),
            bases: HashMap::new(),
            models,
            generation: 0,
            pending: VecDeque::from([Job::Places]),
            jobs,
            results: deliveries,
            hidden: window.get_hidden(),
        })
    }

    fn project(&mut self, section: i32) {
        let rows = sidebar::rows_with_trees(
            &mut self.trees,
            section,
            self.bases.get(&section).cloned().unwrap_or_default(),
        );
        if let Some(model) = self.models.get(&section) {
            model.set_vec(rows);
        }
    }

    pub(super) fn toggle(&mut self, section: i32, root: &str, path: &str) {
        let key = (section, PathBuf::from(root));
        let path = PathBuf::from(path);
        let Some(tree) = self.trees.get_mut(&key) else {
            return;
        };
        if tree.toggle(&path) == Toggle::ExpandedPendingListing {
            self.pending
                .push_back(Job::Children((key, path), self.hidden));
        }
        self.project(section);
    }

    pub(super) fn refresh(&mut self, hidden: bool) {
        // A new generation drops old listings after a filter change or refresh.
        self.generation = self.generation.wrapping_add(1);
        self.hidden = hidden;
        self.pending.clear();
        self.trees.clear();
        for section in [0, 1, 3] {
            self.project(section);
        }
        self.pending.push_back(Job::Places);
    }

    pub(super) fn tick(&mut self, window: &FileChooserWindow) {
        if self.hidden != window.get_hidden() {
            self.refresh(window.get_hidden());
        }
        while let Ok((generation, result)) = self.results.try_recv() {
            if generation != self.generation {
                continue;
            }
            match result {
                ResultKind::Places(drives, shortcuts) => {
                    for section in [0, 1, 3] {
                        let entries = if section == 1 { &shortcuts } else { &drives };
                        // Shortcuts arrive already filtered, by their original path.
                        let hidden = match section {
                            1 => None,
                            _ => SidebarSection::from_index(section as usize),
                        };
                        let rows = entries
                            .iter()
                            .filter(|place| {
                                section == 1
                                    || (place.kind == places::PlaceKind::Network) == (section == 3)
                            })
                            .filter(|place| {
                                hidden.is_none_or(|hidden| {
                                    !self
                                        .config
                                        .sidebar_hidden_places
                                        .is_hidden(hidden, &place.path)
                                })
                            })
                            .cloned()
                            .map(|place| sidebar::place_item(place, self.config.language))
                            .collect();
                        self.bases.insert(section, rows);
                        self.project(section);
                    }
                    for (key, tree) in &self.trees {
                        for path in tree.needs_probe() {
                            self.pending
                                .push_back(Job::Probe((key.clone(), path), self.hidden));
                        }
                    }
                }
                ResultKind::Probe((key, path), available) => {
                    if let Some(tree) = self.trees.get_mut(&key) {
                        tree.set_has_subfolders(&path, available);
                        self.project(key.0);
                    }
                }
                ResultKind::Children((key, path), listing) => {
                    if let Some(tree) = self.trees.get_mut(&key) {
                        tree.set_children(&path, listing);
                        self.project(key.0);
                    }
                }
            }
        }
        if let Some(job) = self.pending.pop_front() {
            match self.jobs.try_send((self.generation, job)) {
                Err(mpsc::TrySendError::Full((_, job))) => self.pending.push_front(job),
                Err(mpsc::TrySendError::Disconnected(_)) => self.pending.clear(),
                Ok(()) => (),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use favnyr_core::foldertree::ChildFolder;
    use slint::Model;

    #[test]
    fn collapsing_and_refreshing_reject_stale_sidebar_contents() {
        crate::test_support::run(|| {
            let window = FileChooserWindow::new().unwrap();
            let (jobs, _work) = mpsc::sync_channel(1);
            let (results, deliveries) = mpsc::sync_channel(4);
            let model = Rc::new(VecModel::default());
            let mut nav = Navigation {
                config: Config::default(),
                trees: HashMap::new(),
                bases: HashMap::from([(
                    0,
                    vec![SidebarPlace {
                        path: "folder01".into(),
                        label: "folder01".into(),
                        kind: 0,
                        space_level: -1,
                        ..Default::default()
                    }],
                )]),
                models: HashMap::from([(0, model.clone())]),
                generation: 0,
                pending: VecDeque::new(),
                jobs,
                results: deliveries,
                hidden: false,
            };
            nav.project(0);
            nav.toggle(0, "folder01", "folder01");
            nav.toggle(0, "folder01", "folder01");
            let node = ((0, PathBuf::from("folder01")), PathBuf::from("folder01"));
            let listing = || {
                ResultKind::Children(
                    node.clone(),
                    Ok(vec![ChildFolder {
                        name: "folder02".into(),
                        path: PathBuf::from("folder01/folder02"),
                        has_subfolders: Some(false),
                    }]),
                )
            };
            results.send((0, listing())).unwrap();
            nav.tick(&window);
            assert_eq!(model.row_count(), 1);
            nav.toggle(0, "folder01", "folder01");
            assert_eq!(model.row_count(), 2);
            assert!(!model.row_data(1).unwrap().expandable);
            nav.refresh(false);
            results.send((0, listing())).unwrap();
            nav.tick(&window);
            assert_eq!(model.row_count(), 1);
            assert!(!model.row_data(0).unwrap().expanded);
        });
    }
}
