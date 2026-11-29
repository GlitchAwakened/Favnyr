//! Bounded, viewport-driven preview work for a single selection dialog.

use crate::preview_images::{image_from_thumb, thumbnail_kind_for_row};
use favnyr_core::{fs::Entry, thumbnail::Thumbnail};
use slint::Image;
use std::{collections::HashSet, ops::Range, path::PathBuf, sync::mpsc};

struct Job {
    generation: u64,
    index: usize,
    path: PathBuf,
    kind: favnyr_core::fs::FileKind,
    svg: bool,
}

pub(super) struct Previews {
    generation: u64,
    visible: Range<usize>,
    attempted: HashSet<usize>,
    busy: bool,
    jobs: mpsc::SyncSender<Job>,
    results: mpsc::Receiver<(Job, Option<Thumbnail>)>,
}

impl Previews {
    pub(super) fn new() -> std::io::Result<Self> {
        let (jobs, work) = mpsc::sync_channel::<Job>(1);
        let (results, deliveries) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("picker-previews".into())
            .spawn(move || {
                while let Ok(job) = work.recv() {
                    let thumbnail = if job.svg {
                        None
                    } else {
                        favnyr_core::thumbnail::generate(&job.path, job.kind, 256)
                    };
                    if results.send((job, thumbnail)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            generation: 0,
            visible: 0..0,
            attempted: HashSet::new(),
            busy: false,
            jobs,
            results: deliveries,
        })
    }

    pub(super) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.attempted.clear();
        self.visible = 0..0;
    }

    // Images are retained only in the visible window plus its small lookahead.
    // A slow decoder cannot queue work for the rest of a large directory.
    pub(super) fn tick(&mut self, entries: &[Entry], range: Range<usize>) -> Vec<(usize, Image)> {
        let mut changes = Vec::new();
        if self.visible != range {
            for index in self.visible.clone().filter(|i| !range.contains(i)) {
                changes.push((index, Image::default()));
            }
            self.attempted.retain(|i| range.contains(i));
            self.visible = range;
        }
        if let Ok((job, thumbnail)) = self.results.try_recv() {
            self.busy = false;
            if job.generation == self.generation && self.visible.contains(&job.index) {
                let image = if job.svg {
                    // Slint image handles stay on their owning UI thread.
                    Image::load_from_path(&job.path).unwrap_or_default()
                } else {
                    thumbnail.as_ref().map(image_from_thumb).unwrap_or_default()
                };
                changes.push((job.index, image));
            }
        }
        if !self.busy && self.attempted.len() < self.visible.len() {
            for index in self.visible.clone() {
                if self.attempted.contains(&index) {
                    continue;
                }
                self.attempted.insert(index);
                let Some(entry) = entries.get(index) else {
                    continue;
                };
                if entry.is_dir || entry.content_remote {
                    continue;
                }
                let extension = entry
                    .path
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                let Some((kind, svg)) = thumbnail_kind_for_row(entry.kind.as_i32(), extension)
                else {
                    continue;
                };
                let job = Job {
                    generation: self.generation,
                    index,
                    path: entry.path.clone(),
                    kind,
                    svg,
                };
                if self.jobs.try_send(job).is_ok() {
                    self.busy = true;
                }
                break;
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_results_and_offscreen_images_are_discarded() {
        crate::test_support::run(|| {
            let (jobs, _work) = mpsc::sync_channel(1);
            let (results, deliveries) = mpsc::sync_channel(1);
            let mut previews = Previews {
                generation: 0,
                visible: 0..0,
                attempted: HashSet::new(),
                busy: true,
                jobs,
                results: deliveries,
            };
            let job = |generation| Job {
                generation,
                index: 0,
                path: PathBuf::from("file01.png"),
                kind: favnyr_core::fs::FileKind::Image,
                svg: false,
            };
            let pixels = || {
                Some(Thumbnail {
                    width: 1,
                    height: 1,
                    rgba: vec![1, 2, 3, 255],
                })
            };
            previews.reset();
            results.send((job(0), pixels())).unwrap();
            assert!(previews.tick(&[], 0..1).is_empty());
            results.send((job(1), pixels())).unwrap();
            let ready = previews.tick(&[], 0..1);
            assert_eq!(ready.len(), 1);
            assert_eq!(ready[0].1.size().width, 1);
            let evicted = previews.tick(&[], 1..2);
            assert_eq!(evicted.len(), 1);
            assert_eq!(evicted[0].0, 0);
            assert_eq!(evicted[0].1.size().width, 0);
            assert!(!previews.attempted.contains(&0));
        });
    }
}
