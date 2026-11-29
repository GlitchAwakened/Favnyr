//! Off-thread, serialized updates of the dialog's independent preferences.

use favnyr_core::picker_state::PickerState;
use std::{path::PathBuf, sync::mpsc, thread::JoinHandle};

type Edit = Box<dyn Fn(&mut PickerState) + Send>;

pub(super) struct Settings {
    pub state: PickerState,
    jobs: Option<mpsc::Sender<Edit>>,
    results: mpsc::Receiver<std::io::Result<PickerState>>,
    worker: Option<JoinHandle<()>>,
}

impl Settings {
    pub fn new(path: PathBuf, fallback: PickerState) -> std::io::Result<Self> {
        let state = PickerState::load(&path, &fallback).unwrap_or_else(|error| {
            tracing::warn!(%error, "Cannot read file picker preferences; writes will preserve the original file");
            fallback.clone()
        });
        let (jobs, work) = mpsc::channel::<Edit>();
        let (results, deliveries) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("picker-preferences".into())
            .spawn(move || {
                while let Ok(edit) = work.recv() {
                    let result = PickerState::update(&path, &fallback, edit);
                    if let Err(error) = &result {
                        tracing::warn!(%error, "Cannot save file picker preferences");
                    }
                    let _ = results.send(result);
                }
            })?;
        Ok(Self {
            state,
            jobs: Some(jobs),
            results: deliveries,
            worker: Some(worker),
        })
    }

    pub fn edit(&mut self, edit: impl Fn(&mut PickerState) + Send + 'static) {
        // Publish only the committed result. In particular, generated favorite
        // identifiers must not differ between an optimistic tree and the store.
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send(Box::new(edit));
        }
    }

    pub fn poll(&mut self) -> (bool, bool) {
        let mut changed = false;
        let mut failed = false;
        while let Ok(result) = self.results.try_recv() {
            match result {
                Ok(state) => {
                    self.state = state;
                    changed = true;
                }
                Err(_) => failed = true,
            }
        }
        (changed, failed)
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_flushes_edits_and_keeps_other_dialogs_favorites() {
        let folder = crate::test_support::TestFolder::new();
        let path = folder.0.join("filepicker.toml");
        let defaults = PickerState::default();
        let mut first = Settings::new(path.clone(), defaults.clone()).unwrap();
        let mut second = Settings::new(path.clone(), defaults.clone()).unwrap();
        first.edit(|state| {
            state.favorites.add_favorite("", "Folder", "/folder01");
        });
        second.edit(|state| {
            state.width = 1200;
        });
        drop(first);
        drop(second);
        let saved = PickerState::load(&path, &defaults).unwrap();
        assert_eq!(saved.width, 1200);
        assert_eq!(saved.favorites.nodes.len(), 1);
        assert_eq!(saved.favorites.nodes[0].path.as_deref(), Some("/folder01"));
    }
}
