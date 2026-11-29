//! Navigation history shared by explorer tabs and file selection dialogs.

use favnyr_core::fs::ops;
use std::path::{Path, PathBuf};

// ---------- Navigation history ----------

#[derive(Debug, Default, Clone)]
pub(crate) struct NavHistory {
    pub(crate) stack: Vec<PathBuf>,
    cursor: usize,
}

impl NavHistory {
    pub(crate) fn current(&self) -> Option<&Path> {
        self.stack.get(self.cursor).map(|p| p.as_path())
    }

    /// Pushes a new path, truncating any "forward" entries.
    pub(crate) fn push(&mut self, path: PathBuf) {
        if self.current().map(|c| c == path).unwrap_or(false) {
            return;
        }
        if !self.stack.is_empty() {
            self.stack.truncate(self.cursor + 1);
        }
        self.stack.push(path);
        self.cursor = self.stack.len() - 1;
    }

    pub(crate) fn can_back(&self) -> bool {
        self.cursor > 0
    }
    pub(crate) fn can_forward(&self) -> bool {
        self.cursor + 1 < self.stack.len()
    }
    pub(crate) fn back(&mut self) -> Option<PathBuf> {
        if !self.can_back() {
            return None;
        }
        self.cursor -= 1;
        Some(self.stack[self.cursor].clone())
    }
    pub(crate) fn forward(&mut self) -> Option<PathBuf> {
        if !self.can_forward() {
            return None;
        }
        self.cursor += 1;
        Some(self.stack[self.cursor].clone())
    }

    pub(crate) fn relocate(&mut self, from: &Path, to: &Path) -> bool {
        let mut changed = false;
        for path in &mut self.stack {
            if let Some(relocated) = ops::relocated_path(path, from, to) {
                *path = relocated;
                changed = true;
            }
        }
        changed
    }
}
