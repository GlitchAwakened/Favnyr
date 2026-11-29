//! Path segments shared by explorer views and selection dialogs, and the
//! folders a bar offers while one is being typed into it.

use crate::Crumb;
use favnyr_core::address;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// - Linux: `/usr/lib` → [("/", "/"), ("usr", "/usr"), ("lib", "/usr/lib")].
/// - Windows: `C:\Users\user` → [("C:\\", "C:\\"), ("Users", "C:\\Users"),
///   ("user", "C:\\Users\\user")]. The **drive prefix** (`C:`) and the
///   **root** (`\`) are merged into ONE `C:\` segment, without this we'd get
///   a "C:" segment (drive-relative, ambiguous) followed by an incorrect "/".
pub(crate) fn breadcrumbs(path: &Path) -> Vec<Crumb> {
    use std::path::{Component, Prefix};
    // UNC server root `\\HOST`: `std::path` recognizes NO prefix there
    // (it requires `server\share`) → components = RootDir + Normal("HOST"), and the
    // generic rendering used to give "/ › HOST", a "/" that makes no sense on
    // Windows. A single "\\HOST" crumb.
    #[cfg(windows)]
    if let Some(server) = favnyr_core::fs::unc_server_root(path) {
        let nav = format!(r"\\{server}");
        return vec![Crumb {
            label: nav.clone().into(),
            path: nav.into(),
        }];
    }
    let mut out: Vec<Crumb> = Vec::new();
    let mut acc = PathBuf::new();
    // Windows: we defer emitting the prefix (`C:`) until the root, to
    // merge them into "C:\". `pending_prefix` = a prefix seen but not yet
    // emitted.
    let mut pending_prefix = false;
    // Emits the prefix alone (degenerate case: prefix without a root, e.g. "C:foo"
    // drive-relative, unlikely since we only navigate absolute paths,
    // but we stay robust).
    macro_rules! flush_prefix {
        () => {
            if pending_prefix {
                pending_prefix = false;
                let nav = acc.display().to_string();
                out.push(Crumb {
                    label: nav.clone().into(),
                    path: nav.into(),
                });
            }
        };
    }
    // UNC share name (remembered at the prefix): the share-root crumb
    // then displays as "share" alone, the server crumb already precedes it.
    let mut unc_share: Option<String> = None;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                // UNC path `\\HOST\share\…`: a clickable "\\HOST" crumb
                // leads to the server root, which enumerates the shares.
                if let Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) = p.kind() {
                    let nav = format!(r"\\{}", server.to_string_lossy());
                    out.push(Crumb {
                        label: nav.clone().into(),
                        path: nav.into(),
                    });
                    unc_share = Some(share.to_string_lossy().into_owned());
                }
                acc.push(p.as_os_str());
                pending_prefix = true;
            }
            Component::RootDir => {
                acc.push(Component::RootDir.as_os_str());
                let nav = acc.display().to_string();
                // UNC → "share" label (server already in the preceding crumb);
                // with a drive prefix (Windows) → "C:\"; otherwise (Unix) → "/".
                let label = match unc_share.take() {
                    Some(share) if !share.is_empty() => share,
                    _ if pending_prefix => nav.clone(),
                    _ => "/".to_string(),
                };
                pending_prefix = false;
                out.push(Crumb {
                    label: label.into(),
                    path: nav.into(),
                });
            }
            Component::Normal(seg) => {
                flush_prefix!();
                acc.push(seg);
                out.push(Crumb {
                    label: seg.to_string_lossy().to_string().into(),
                    path: acc.display().to_string().into(),
                });
            }
            // `.` / `..`: added as-is while staying robust (rare case
            // after canonicalization).
            other => {
                flush_prefix!();
                let s = other.as_os_str().to_string_lossy().to_string();
                if !s.is_empty() {
                    acc.push(&s);
                    out.push(Crumb {
                        label: s.clone().into(),
                        path: acc.display().to_string().into(),
                    });
                }
            }
        }
    }
    // Final flush (degenerate case "C:" without a root), inline to avoid
    // reassigning `pending_prefix` one last time (dead assignment).
    if pending_prefix {
        let nav = acc.display().to_string();
        out.push(Crumb {
            label: nav.clone().into(),
            path: nav.into(),
        });
    }
    if out.is_empty() {
        out.push(Crumb {
            label: "/".into(),
            path: "/".into(),
        });
    }
    out
}

/// How many offers a window publishes at once. A folder can hold far more
/// children than anyone will read past; the list narrows as the name grows,
/// and the ending below is decided on every match, not on this slice.
const MAX_OFFERS: usize = 200;

/// What a bar can offer for the text it holds.
pub(crate) struct Offer {
    /// Whole addresses, ready to navigate to, in listing order.
    pub(crate) rows: Vec<String>,
    /// The agreed-upon rest of the name, to draw behind the caret. Empty when
    /// showing it would respell what the user has already written.
    pub(crate) ghost: String,
    /// The whole line a completion key would write, `None` when a key would
    /// gain nothing.
    pub(crate) completed: Option<String>,
}

/// The answer to "what can be offered for this text right now".
pub(crate) enum Offering {
    /// The folder the text names has been read: this is what it holds.
    Ready(Offer),
    /// That folder has not been read yet. Read it and ask again.
    Unread(PathBuf),
    /// Nothing can be offered, and whatever is on show belongs to a text that
    /// is no longer there.
    Nothing,
}

struct Delivery {
    generation: u64,
    dir: PathBuf,
    names: Vec<String>,
}

/// The folder read behind an address bar, kept until another one is named, so
/// spelling a name out one letter at a time reads that folder once and
/// filters it afterwards.
///
/// A folder is read off the UI thread, for the reason the bar already states
/// elsewhere: a network path can take seconds to answer, and a bar that froze
/// at every keystroke would be worse than no offers at all. A worker queues
/// its result and wakes the window; a generation per request discards what a
/// later keystroke made stale.
#[derive(Default)]
pub(crate) struct Completion {
    /// The folder the names below were read from.
    dir: RefCell<Option<PathBuf>>,
    /// Its child folders, in listing order.
    names: RefCell<Vec<String>>,
    /// The folder a worker is reading right now, so the same request is not
    /// sent again at the next keystroke.
    pending: RefCell<Option<PathBuf>>,
    /// The offer the pointer rests on. For as long as it does, it is what the
    /// bar draws behind the caret and what the completion key accepts, so one
    /// can be reached by pointing at it and taken without clicking.
    pointed: RefCell<Option<String>>,
    /// The bar was opened to carry on from the folder it shows, and that
    /// folder is being read to learn whether it holds anything to offer.
    browsing: Cell<bool>,
    serial: Cell<u64>,
    deliveries: Arc<Mutex<VecDeque<Delivery>>>,
}

impl Completion {
    /// What can be offered for `text`, given the folder already read.
    fn offer(&self, text: &str) -> Offering {
        if text == "~" {
            return Offering::Ready(Offer {
                rows: Vec::new(),
                ghost: "/".into(),
                completed: Some("~/".into()),
            });
        }
        #[cfg(windows)]
        if let Some(root) = address::drive_root(text)
            && favnyr_core::places::drive_letter_available(text.as_bytes()[0])
        {
            return Offering::Ready(Offer {
                rows: Vec::new(),
                ghost: root[text.len()..].into(),
                completed: Some(root),
            });
        }
        let Some(address) = address::split_typed_address(text) else {
            // No separator at all: such an address names no folder to read,
            // so there is nothing to spell out either.
            return Offering::Nothing;
        };
        if self.dir.borrow().as_deref() != Some(address.dir.as_path()) {
            return Offering::Unread(address.dir);
        }
        let names = self.names.borrow();
        let matches = address::matching(&names, &address.fragment);
        let ending = address::complete(&matches, &address.fragment, address.separator);
        let rows = matches
            .iter()
            .take(MAX_OFFERS)
            .map(|name| {
                let mut whole = String::with_capacity(
                    address.prefix.len() + name.len() + address.separator.len_utf8(),
                );
                whole.push_str(&address.prefix);
                whole.push_str(name);
                whole.push(address.separator);
                whole
            })
            .collect();
        let completed =
            (!ending.applied.is_empty()).then(|| format!("{}{}", address.prefix, ending.applied));
        Offering::Ready(Offer {
            rows,
            ghost: ending.shown,
            completed,
        })
    }

    /// Reads a folder off the UI thread, unless that very folder is already
    /// being read. `wake` runs on the worker once the answer is queued; it is
    /// what brings the window back to [`Completion::drain`].
    fn request(&self, dir: PathBuf, wake: impl FnOnce() + Send + 'static) {
        if self.pending.borrow().as_deref() == Some(dir.as_path()) {
            return;
        }
        let generation = self.serial.get() + 1;
        self.serial.set(generation);
        *self.pending.borrow_mut() = Some(dir.clone());
        let queue = self.deliveries.clone();
        std::thread::spawn(move || {
            // Hidden folders are read too: whether a name opens with a dot is
            // what decides if it is offered, and that is decided against the
            // text, not here.
            let names = favnyr_core::fs::list_subfolder_names(&dir, true).unwrap_or_else(|error| {
                tracing::debug!(error = %error, path = %dir.display(),
                    "no completion for this folder");
                Vec::new()
            });
            if let Ok(mut queue) = queue.lock() {
                queue.push_back(Delivery {
                    generation,
                    dir,
                    names,
                });
            }
            wake();
        });
    }

    /// Takes in what came back, dropping whatever a later keystroke outran.
    /// `true` when the folder on hand changed and the text deserves another
    /// answer.
    fn drain(&self) -> bool {
        let mut landed = false;
        loop {
            let next = self
                .deliveries
                .lock()
                .ok()
                .and_then(|mut queue| queue.pop_front());
            let Some(delivery) = next else { break };
            if delivery.generation != self.serial.get() {
                continue;
            }
            *self.pending.borrow_mut() = None;
            *self.dir.borrow_mut() = Some(delivery.dir);
            *self.names.borrow_mut() = delivery.names;
            landed = true;
        }
        landed
    }
}

/// An address bar as the rules above need to see it. Two windows carry the
/// same bar and the same behaviour; only the names of their properties
/// differ, so everything else below is written once.
pub(crate) trait AddressBar {
    /// The text the field holds right now.
    fn line(&self) -> String;
    /// Replaces that text and puts the caret back at its end, where the user
    /// was writing before the line moved under them.
    fn rewrite_line(&self, text: &str);
    /// Shows what can be offered. No rows means nothing is on offer, which is
    /// what takes the list away.
    fn show_offers(&self, rows: Vec<String>, ghost: &str, can_complete: bool);
    /// Draws what accepting would add, leaving the offers themselves alone.
    /// Separate from the above so that moving the pointer over a list never
    /// rebuilds it, which would lose its place and its highlighted row.
    fn show_tail(&self, tail: &str, can_complete: bool);
    /// Hands a worker the means to reach this window once a folder has been
    /// read. Called before the worker starts, so nothing of the window itself
    /// travels to another thread.
    fn waker(&self) -> impl FnOnce() + Send + 'static;
}

/// The text changed under the keyboard.
pub(crate) fn typed(bar: &impl AddressBar, completion: &Completion, text: &str) {
    // What the pointer rested on belonged to the list the previous text
    // asked for, and a keystroke means the user is no longer just browsing.
    completion.pointed.borrow_mut().take();
    completion.browsing.set(false);
    match completion.offer(text) {
        Offering::Ready(offer) => {
            bar.show_offers(offer.rows, &offer.ghost, offer.completed.is_some());
        }
        Offering::Unread(dir) => {
            // What is on show belongs to the folder left behind.
            dismissed(bar);
            completion.request(dir, bar.waker());
        }
        Offering::Nothing => dismissed(bar),
    }
}

/// The pointer came onto an offer, or left one.
///
/// Entering and leaving are reported in no fixed order when the pointer slides
/// from one row to the next, so a row that leaves only gives the ghost back if
/// it is still the one holding it.
pub(crate) fn pointed_at(
    bar: &impl AddressBar,
    completion: &Completion,
    entry: &str,
    under_pointer: bool,
) {
    {
        let mut pointed = completion.pointed.borrow_mut();
        if under_pointer {
            *pointed = Some(entry.to_owned());
        } else if pointed.as_deref() == Some(entry) {
            *pointed = None;
        } else {
            return;
        }
    }
    show_tail(bar, completion);
}

/// Draws what accepting would add: the offer under the pointer while there is
/// one, and what every offer agrees on otherwise.
fn show_tail(bar: &impl AddressBar, completion: &Completion) {
    let line = bar.line();
    if let Some(entry) = completion.pointed.borrow().as_deref() {
        // An offer that spells the name differently is still worth accepting,
        // it is simply not worth drawing: the grey would respell what the
        // user has written.
        bar.show_tail(entry.strip_prefix(line.as_str()).unwrap_or_default(), true);
        return;
    }
    match completion.offer(&line) {
        Offering::Ready(offer) => bar.show_tail(&offer.ghost, offer.completed.is_some()),
        _ => bar.show_tail("", false),
    }
}

/// Writes as much of the name as the offers agree on, then offers again: a
/// completion that reached a separator names another folder to read.
///
/// An offer under the pointer answers first, so pointing at one and pressing
/// the completion key takes it whole.
pub(crate) fn complete(bar: &impl AddressBar, completion: &Completion) {
    let pointed = completion.pointed.borrow_mut().take();
    if let Some(entry) = pointed {
        bar.rewrite_line(&entry);
        typed(bar, completion, &entry);
        return;
    }
    let Offering::Ready(offer) = completion.offer(&bar.line()) else {
        return;
    };
    let Some(written) = offer.completed else {
        return;
    };
    bar.rewrite_line(&written);
    typed(bar, completion, &written);
}

/// The bar was opened on the folder it shows, to carry on from there: when
/// that folder holds subfolders, a separator is added and they are offered,
/// otherwise the line is left exactly as it was. The folder is read off the UI
/// thread like any other, and nothing is offered until it has answered.
pub(crate) fn browse(bar: &impl AddressBar, completion: &Completion) {
    completion.pointed.borrow_mut().take();
    let line = bar.line();
    let Some(inside) = with_trailing_separator(&line) else {
        // A root, or a path already ending with its separator: it names the
        // folder whose children are offered.
        typed(bar, completion, &line);
        return;
    };
    match completion.offer(&inside) {
        Offering::Ready(offer) if !offer.rows.is_empty() => {
            completion.browsing.set(false);
            bar.rewrite_line(&inside);
            bar.show_offers(offer.rows, &offer.ghost, offer.completed.is_some());
        }
        Offering::Unread(dir) => {
            // Whatever is on show belongs to another text.
            dismissed(bar);
            completion.browsing.set(true);
            completion.request(dir, bar.waker());
        }
        Offering::Ready(_) | Offering::Nothing => {
            completion.browsing.set(false);
            dismissed(bar);
        }
    }
}

/// `line` followed by a separator, the one it already uses or the platform's
/// own, or `None` when it is empty or already ends with one.
fn with_trailing_separator(line: &str) -> Option<String> {
    let last = line.chars().next_back()?;
    if last == '/' || (cfg!(windows) && last == '\\') {
        return None;
    }
    let separator = line
        .chars()
        .rev()
        .find(|c| *c == '/' || (cfg!(windows) && *c == '\\'))
        .unwrap_or(std::path::MAIN_SEPARATOR);
    Some(format!("{line}{separator}"))
}

/// A folder came back. The name may have grown while it was being read, so
/// the text is read again rather than remembered.
pub(crate) fn delivered(bar: &impl AddressBar, completion: &Completion) {
    if completion.drain() {
        if completion.browsing.get() {
            browse(bar, completion);
        } else {
            typed(bar, completion, &bar.line());
        }
    }
}

/// Nothing is being spelled out any more.
pub(crate) fn dismissed(bar: &impl AddressBar) {
    bar.show_offers(Vec::new(), "", false);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_home_prefix_offers_only_the_separator_without_reading_a_directory() {
        let completion = Completion::default();
        let Offering::Ready(offer) = completion.offer("~") else {
            panic!("the home prefix must offer its separator");
        };
        assert_eq!(offer.ghost, "/");
        assert_eq!(offer.completed.as_deref(), Some("~/"));
        assert!(offer.rows.is_empty());
        assert!(completion.pending.borrow().is_none());
        assert!(matches!(completion.offer(""), Offering::Nothing));
        assert!(matches!(completion.offer("folder01"), Offering::Nothing));
    }

    /// A bar with no window behind it: the flow above is the whole subject.
    struct TestBar {
        line: RefCell<String>,
        rows: RefCell<Vec<String>>,
        ghost: RefCell<String>,
        can_complete: Cell<bool>,
        read: mpsc::Sender<()>,
    }

    impl AddressBar for TestBar {
        fn line(&self) -> String {
            self.line.borrow().clone()
        }

        fn rewrite_line(&self, text: &str) {
            *self.line.borrow_mut() = text.to_string();
        }

        fn show_offers(&self, rows: Vec<String>, ghost: &str, can_complete: bool) {
            *self.rows.borrow_mut() = rows;
            self.show_tail(ghost, can_complete);
        }

        fn show_tail(&self, tail: &str, can_complete: bool) {
            *self.ghost.borrow_mut() = tail.to_string();
            self.can_complete.set(can_complete);
        }

        fn waker(&self) -> impl FnOnce() + Send + 'static {
            let read = self.read.clone();
            move || {
                let _ = read.send(());
            }
        }
    }

    #[test]
    fn a_folder_is_read_once_and_filtered_at_every_keystroke_afterwards() {
        let folder = crate::test_support::TestFolder::new();
        let root = folder.0.display().to_string();
        for name in ["folder01", "folder02", "other01", ".hidden01"] {
            std::fs::create_dir(folder.0.join(name)).unwrap();
        }
        // A file is not a place to go to, so it is never offered.
        std::fs::write(folder.0.join("folder03.txt"), b"x").unwrap();

        let (read, awaited) = mpsc::channel();
        let bar = TestBar {
            line: RefCell::new(String::new()),
            rows: RefCell::new(Vec::new()),
            ghost: RefCell::new(String::new()),
            can_complete: Cell::new(false),
            read,
        };
        let completion = Completion::default();

        // Nothing is known of that folder yet: it is read, and nothing is
        // offered meanwhile.
        bar.rewrite_line(&format!("{root}/fol"));
        typed(&bar, &completion, &bar.line());
        assert!(bar.rows.borrow().is_empty());
        awaited
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the folder is read on a worker and the bar is woken");
        delivered(&bar, &completion);

        assert_eq!(
            *bar.rows.borrow(),
            [format!("{root}/folder01/"), format!("{root}/folder02/")]
        );
        assert_eq!(*bar.ghost.borrow(), "der0");
        assert!(bar.can_complete.get());

        // Accepting writes what the two agree on, and asks again from the
        // same reading: no second worker is started.
        complete(&bar, &completion);
        assert_eq!(bar.line(), format!("{root}/folder0"));
        assert_eq!(bar.rows.borrow().len(), 2);
        assert_eq!(*bar.ghost.borrow(), "");
        assert!(!bar.can_complete.get());

        // The whole folder is offered once the text ends on the separator,
        // the dotted name excepted until a dot is typed.
        typed(&bar, &completion, &format!("{root}/"));
        assert_eq!(
            *bar.rows.borrow(),
            [
                format!("{root}/folder01/"),
                format!("{root}/folder02/"),
                format!("{root}/other01/")
            ]
        );
        typed(&bar, &completion, &format!("{root}/."));
        assert_eq!(*bar.rows.borrow(), [format!("{root}/.hidden01/")]);
        assert_eq!(*bar.ghost.borrow(), "hidden01/");

        // An address naming no folder at all takes the offers away.
        typed(&bar, &completion, "folder01");
        assert!(bar.rows.borrow().is_empty());
        assert!(awaited.try_recv().is_err(), "one reading, one wake-up");
    }

    #[test]
    fn browsing_adds_a_separator_only_when_the_folder_holds_subfolders() {
        let folder = crate::test_support::TestFolder::new();
        let root = folder.0.display().to_string();
        let separator = root
            .chars()
            .rev()
            .find(|c| *c == '/' || (cfg!(windows) && *c == '\\'))
            .unwrap();
        std::fs::create_dir(folder.0.join("folder01")).unwrap();
        std::fs::create_dir(folder.0.join("folder02")).unwrap();
        std::fs::write(folder.0.join("folder02").join("my_file.txt"), b"x").unwrap();

        let (read, awaited) = mpsc::channel();
        let bar = TestBar {
            line: RefCell::new(root.clone()),
            rows: RefCell::new(Vec::new()),
            ghost: RefCell::new(String::new()),
            can_complete: Cell::new(false),
            read,
        };
        let completion = Completion::default();

        // Nothing changes until the folder has answered.
        browse(&bar, &completion);
        assert_eq!(bar.line(), root);
        awaited
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        delivered(&bar, &completion);
        let inside = format!("{root}{separator}");
        assert_eq!(bar.line(), inside);
        let mut rows = bar.rows.borrow().clone();
        rows.sort();
        assert_eq!(
            rows,
            [
                format!("{inside}folder01{separator}"),
                format!("{inside}folder02{separator}")
            ]
        );

        // A folder holding only files offers nothing and keeps its line.
        let leaf = format!("{inside}folder02");
        bar.rewrite_line(&leaf);
        browse(&bar, &completion);
        awaited
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        delivered(&bar, &completion);
        assert_eq!(bar.line(), leaf);
        assert!(bar.rows.borrow().is_empty());
    }

    #[test]
    fn the_offer_under_the_pointer_is_the_one_drawn_and_the_one_accepted() {
        let folder = crate::test_support::TestFolder::new();
        let root = folder.0.display().to_string();
        for name in ["folder01", "folder02"] {
            std::fs::create_dir(folder.0.join(name)).unwrap();
        }
        let (read, awaited) = mpsc::channel();
        let bar = TestBar {
            line: RefCell::new(String::new()),
            rows: RefCell::new(Vec::new()),
            ghost: RefCell::new(String::new()),
            can_complete: Cell::new(false),
            read,
        };
        let completion = Completion::default();
        bar.rewrite_line(&format!("{root}/fol"));
        typed(&bar, &completion, &bar.line());
        awaited
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        delivered(&bar, &completion);
        // What the two agree on, before the pointer is involved.
        assert_eq!(*bar.ghost.borrow(), "der0");

        let first = bar.rows.borrow()[0].clone();
        let second = bar.rows.borrow()[1].clone();
        pointed_at(&bar, &completion, &first, true);
        assert_eq!(*bar.ghost.borrow(), "der01/");
        assert_eq!(bar.rows.borrow().len(), 2, "the list is left as it was");

        // Sliding onto the next row: the one being left must not take back a
        // ghost the one being entered has already claimed.
        pointed_at(&bar, &completion, &second, true);
        pointed_at(&bar, &completion, &first, false);
        assert_eq!(*bar.ghost.borrow(), "der02/");

        // Leaving the list altogether gives the agreed ending back.
        pointed_at(&bar, &completion, &second, false);
        assert_eq!(*bar.ghost.borrow(), "der0");

        // Accepting takes the whole of what the pointer rests on.
        pointed_at(&bar, &completion, &second, true);
        complete(&bar, &completion);
        assert_eq!(bar.line(), second);
        assert!(bar.ghost.borrow().is_empty(), "nothing left to point at");
    }
}
