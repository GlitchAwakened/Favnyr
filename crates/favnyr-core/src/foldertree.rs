//! Expandable tree of folders, filled lazily from the filesystem.
//!
//! The core holds the data alone: which folders are known, which ones are
//! expanded, what the children of each one are once they have been listed,
//! and a flattening step that hands the visible rows to the interface. The
//! tree never reads the disk itself. Expanding a node answers with a request
//! to list it when its children are not known yet; the caller lists the
//! folder on whichever thread suits it and hands the result back with
//! [`FolderTree::set_children`]. The same tree can sit under the places of a
//! side panel or under the folders of a view.
//!
//! Nodes live in an arena indexed by position. A path identifies a node for
//! every caller-facing operation, so the interface never holds an index that
//! a relisting could move.

use std::path::{Path, PathBuf};

/// What is known about the children of a node.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Children {
    /// Never listed. A probe may already have told whether there is anything
    /// to list, `None` before any probe answered.
    Unlisted(Option<bool>),
    /// Listed; the vector holds the children in listing order.
    Known(Vec<usize>),
    /// The last listing failed. The node keeps its chevron so it can be
    /// tried again.
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    path: PathBuf,
    name: String,
    parent: Option<usize>,
    children: Children,
    /// A listing was requested and has not come back yet. A known listing
    /// stays on show meanwhile, so a relisting never blanks the rows.
    pending: bool,
    expanded: bool,
}

/// Whether a node can show a chevron.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expandable {
    /// Nothing known yet, or the last listing failed: the chevron is shown
    /// and a click lists the folder.
    Maybe,
    /// At least one child folder is known, from a listing or a probe.
    Yes,
    /// Listed or probed and found without a child folder: no chevron.
    No,
}

/// One visible row of the tree, in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatFolder {
    pub path: PathBuf,
    pub name: String,
    /// Roots are at depth 0.
    pub depth: usize,
    pub expanded: bool,
    pub expandable: Expandable,
    /// A listing of this node is on its way.
    pub loading: bool,
}

/// A child folder as a listing reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildFolder {
    pub name: String,
    pub path: PathBuf,
    /// Whether the folder holds a folder of its own, when the listing probed
    /// it one level down. `None` leaves the question to a later probe or
    /// listing, and the row shows its chevron meanwhile.
    pub has_subfolders: Option<bool>,
}

/// What the caller should do after [`FolderTree::invalidate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalidated {
    /// The node is expanded: list it now, its rows stay on show meanwhile.
    List,
    /// The node is collapsed: probe it again so its chevron stays right.
    Probe,
    /// Nothing to do: no node has that path, or a listing already on its way
    /// will answer.
    Nothing,
}

/// Outcome of a toggle, telling the caller what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    /// The node is now expanded and its children are already known.
    Expanded,
    /// The node is now expanded and waits for a listing the caller must run.
    ExpandedPendingListing,
    /// The node is now collapsed.
    Collapsed,
    /// No node has that path.
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderTree {
    nodes: Vec<Node>,
    roots: Vec<usize>,
}

impl FolderTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the roots. A root that was already there keeps its subtree
    /// and its expanded state; the others are dropped. The order is the one
    /// given.
    pub fn set_roots<I>(&mut self, roots: I)
    where
        I: IntoIterator<Item = ChildFolder>,
    {
        let previous = std::mem::take(self);
        for root in roots {
            match previous
                .roots
                .iter()
                .find(|&&index| previous.nodes[index].path == root.path)
            {
                Some(&kept) => {
                    let index = self.graft(&previous, kept, None);
                    self.nodes[index].name = root.name;
                    self.roots.push(index);
                }
                None => {
                    let index = self.push(root, None);
                    self.roots.push(index);
                }
            }
        }
    }

    /// Paths of the roots, in order.
    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        self.roots
            .iter()
            .map(|&index| self.nodes[index].path.as_path())
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.find(path).is_some()
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        self.find(path)
            .is_some_and(|index| self.nodes[index].expanded)
    }

    pub fn any_expanded(&self) -> bool {
        self.nodes.iter().any(|node| node.expanded)
    }

    /// Expands or collapses a node. Expanding a node whose children are not
    /// known marks them pending and asks the caller for a listing.
    pub fn toggle(&mut self, path: &Path) -> Toggle {
        let Some(index) = self.find(path) else {
            return Toggle::Unknown;
        };
        if self.nodes[index].expanded {
            self.nodes[index].expanded = false;
            return Toggle::Collapsed;
        }
        self.expand_index(index)
    }

    /// Expands a node, see [`FolderTree::toggle`]. An expanded node stays so.
    pub fn expand(&mut self, path: &Path) -> Toggle {
        match self.find(path) {
            Some(index) => self.expand_index(index),
            None => Toggle::Unknown,
        }
    }

    pub fn collapse(&mut self, path: &Path) -> bool {
        match self.find(path) {
            Some(index) => {
                self.nodes[index].expanded = false;
                true
            }
            None => false,
        }
    }

    pub fn collapse_all(&mut self) {
        for node in &mut self.nodes {
            node.expanded = false;
        }
    }

    fn expand_index(&mut self, index: usize) -> Toggle {
        let node = &mut self.nodes[index];
        node.expanded = true;
        if node.pending || matches!(node.children, Children::Known(_)) {
            return Toggle::Expanded;
        }
        node.pending = true;
        Toggle::ExpandedPendingListing
    }

    /// Hands back the listing of a node. A child that was already there
    /// keeps its own subtree and expanded state; a child no longer listed is
    /// dropped with its descendants. `Err` records a failed listing: the node
    /// collapses and keeps its chevron for another try. Returns false when
    /// no node has that path.
    pub fn set_children(&mut self, path: &Path, listing: Result<Vec<ChildFolder>, ()>) -> bool {
        let Some(index) = self.find(path) else {
            return false;
        };
        self.nodes[index].pending = false;
        let Ok(children) = listing else {
            self.nodes[index].children = Children::Unavailable;
            self.nodes[index].expanded = false;
            self.prune();
            return true;
        };
        let previous: Vec<usize> = match &self.nodes[index].children {
            Children::Known(previous) => previous.clone(),
            _ => Vec::new(),
        };
        let mut kept = Vec::with_capacity(children.len());
        for child in children {
            match previous
                .iter()
                .find(|&&old| self.nodes[old].path == child.path)
            {
                Some(&old) => {
                    self.nodes[old].name = child.name;
                    if let Some(has_subfolders) = child.has_subfolders {
                        self.apply_probe(old, has_subfolders, true);
                    }
                    kept.push(old);
                }
                None => {
                    let new = self.push(child, Some(index));
                    kept.push(new);
                }
            }
        }
        self.nodes[index].children = Children::Known(kept);
        self.prune();
        true
    }

    /// Hands back a probe of a node: whether the folder holds a folder of
    /// its own. A collapsed node trusts it over whatever it knew and drops a
    /// listing it may hold, so its next expand reads the folder again. An
    /// expanded node, or one waiting for a listing, is left to that listing.
    /// Returns false when no node has that path.
    pub fn set_has_subfolders(&mut self, path: &Path, has_subfolders: bool) -> bool {
        let Some(index) = self.find(path) else {
            return false;
        };
        self.apply_probe(index, has_subfolders, false);
        self.prune();
        true
    }

    /// Records a probe on a collapsed node that waits for nothing. With
    /// `keep_listing`, a listing that agrees with the probe stays, which is
    /// what a relisting of the parent wants: the child keeps its subtree and
    /// the expanded state below it. The caller prunes afterwards, once.
    fn apply_probe(&mut self, index: usize, has_subfolders: bool, keep_listing: bool) {
        let node = &mut self.nodes[index];
        if node.expanded || node.pending {
            return;
        }
        let agreeing_listing = match &node.children {
            Children::Known(children) => has_subfolders && !children.is_empty(),
            _ => false,
        };
        if keep_listing && agreeing_listing {
            return;
        }
        node.children = Children::Unlisted(Some(has_subfolders));
    }

    /// Paths of the nodes nobody has looked at yet: neither listed nor
    /// probed, with no listing on its way. The caller probes them so their
    /// chevron only shows where there is something to unfold.
    pub fn needs_probe(&self) -> Vec<PathBuf> {
        self.nodes
            .iter()
            .filter(|node| node.children == Children::Unlisted(None) && !node.pending)
            .map(|node| node.path.clone())
            .collect()
    }

    /// The folder of a node changed on disk. An expanded node is listed
    /// again and keeps its rows on show meanwhile. A collapsed node drops a
    /// listing it may hold but keeps what that listing said about its
    /// chevron, so nothing flickers while the probe the caller runs confirms
    /// or corrects it.
    pub fn invalidate(&mut self, path: &Path) -> Invalidated {
        let Some(index) = self.find(path) else {
            return Invalidated::Nothing;
        };
        let node = &mut self.nodes[index];
        if node.pending {
            return Invalidated::Nothing;
        }
        if node.expanded {
            if matches!(node.children, Children::Known(_)) {
                node.pending = true;
                return Invalidated::List;
            }
            return Invalidated::Nothing;
        }
        if let Children::Known(children) = &node.children {
            // The subtree goes with the stale listing: a collapsed node shows
            // nothing, and its next expand rebuilds it.
            let had_children = !children.is_empty();
            node.children = Children::Unlisted(Some(had_children));
            self.prune();
        }
        Invalidated::Probe
    }

    /// Every visible row, roots first, each expanded node followed by its
    /// visible descendants.
    pub fn flatten(&self) -> Vec<FlatFolder> {
        let mut out = Vec::new();
        for &root in &self.roots {
            self.flatten_from(root, 0, &mut out);
        }
        out
    }

    /// The visible descendants of a node, for an insertion right after its
    /// own row. Empty when the node is collapsed or unknown.
    pub fn flatten_children(&self, path: &Path) -> Vec<FlatFolder> {
        let mut out = Vec::new();
        if let Some(index) = self.find(path) {
            let depth = self.depth_of(index);
            self.flatten_descendants(index, depth, &mut out);
        }
        out
    }

    /// Number of visible descendants of a node, which is how many rows a
    /// collapse removes after the node's own row.
    pub fn visible_descendants(&self, path: &Path) -> usize {
        self.flatten_children(path).len()
    }

    /// The row of one node, as `flatten` would give it.
    pub fn row_at(&self, path: &Path) -> Option<FlatFolder> {
        self.find(path)
            .map(|index| self.row(index, self.depth_of(index)))
    }

    fn flatten_from(&self, index: usize, depth: usize, out: &mut Vec<FlatFolder>) {
        out.push(self.row(index, depth));
        self.flatten_descendants(index, depth, out);
    }

    fn flatten_descendants(&self, index: usize, depth: usize, out: &mut Vec<FlatFolder>) {
        let node = &self.nodes[index];
        if !node.expanded {
            return;
        }
        if let Children::Known(children) = &node.children {
            for &child in children {
                self.flatten_from(child, depth + 1, out);
            }
        }
    }

    fn row(&self, index: usize, depth: usize) -> FlatFolder {
        let node = &self.nodes[index];
        FlatFolder {
            path: node.path.clone(),
            name: node.name.clone(),
            depth,
            expanded: node.expanded,
            expandable: match &node.children {
                Children::Unlisted(None) | Children::Unavailable => Expandable::Maybe,
                Children::Unlisted(Some(true)) => Expandable::Yes,
                Children::Unlisted(Some(false)) => Expandable::No,
                Children::Known(children) if children.is_empty() => Expandable::No,
                Children::Known(_) => Expandable::Yes,
            },
            loading: node.pending,
        }
    }

    fn depth_of(&self, mut index: usize) -> usize {
        let mut depth = 0;
        while let Some(parent) = self.nodes[index].parent {
            depth += 1;
            index = parent;
        }
        depth
    }

    fn find(&self, path: &Path) -> Option<usize> {
        self.nodes.iter().position(|node| node.path == path)
    }

    fn push(&mut self, folder: ChildFolder, parent: Option<usize>) -> usize {
        self.nodes.push(Node {
            path: folder.path,
            name: folder.name,
            parent,
            children: Children::Unlisted(folder.has_subfolders),
            pending: false,
            expanded: false,
        });
        self.nodes.len() - 1
    }

    /// Copies a node and its subtree from another tree.
    fn graft(&mut self, from: &FolderTree, index: usize, parent: Option<usize>) -> usize {
        let source = &from.nodes[index];
        self.nodes.push(Node {
            path: source.path.clone(),
            name: source.name.clone(),
            parent,
            children: Children::Unlisted(None),
            // A listing in flight is handed back by path and lands in the
            // new tree if the node is still waiting, so the wait carries over.
            pending: source.pending,
            expanded: source.expanded,
        });
        let here = self.nodes.len() - 1;
        self.nodes[here].children = match &source.children {
            Children::Known(children) => Children::Known(
                children
                    .iter()
                    .map(|&child| self.graft(from, child, Some(here)))
                    .collect(),
            ),
            other => other.clone(),
        };
        here
    }

    /// Drops the nodes no longer reachable from a root, renumbering the
    /// arena. Called after a relisting removed children.
    fn prune(&mut self) {
        let mut reachable = vec![false; self.nodes.len()];
        let mut stack: Vec<usize> = self.roots.clone();
        while let Some(index) = stack.pop() {
            if std::mem::replace(&mut reachable[index], true) {
                continue;
            }
            if let Children::Known(children) = &self.nodes[index].children {
                stack.extend(children.iter().copied());
            }
        }
        if reachable.iter().all(|&kept| kept) {
            return;
        }
        let mut remap = vec![usize::MAX; self.nodes.len()];
        let mut next = 0;
        for (index, &kept) in reachable.iter().enumerate() {
            if kept {
                remap[index] = next;
                next += 1;
            }
        }
        let nodes = std::mem::take(&mut self.nodes);
        self.nodes = nodes
            .into_iter()
            .enumerate()
            .filter(|(index, _)| reachable[*index])
            .map(|(_, mut node)| {
                node.parent = node.parent.map(|parent| remap[parent]);
                if let Children::Known(children) = &mut node.children {
                    for child in children.iter_mut() {
                        *child = remap[*child];
                    }
                }
                node
            })
            .collect();
        for root in &mut self.roots {
            *root = remap[*root];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(path: &str) -> ChildFolder {
        let path = PathBuf::from(path);
        ChildFolder {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            path,
            has_subfolders: None,
        }
    }

    fn probed(path: &str, has_subfolders: bool) -> ChildFolder {
        ChildFolder {
            has_subfolders: Some(has_subfolders),
            ..folder(path)
        }
    }

    fn names(rows: &[FlatFolder]) -> Vec<(String, usize)> {
        rows.iter()
            .map(|row| (row.name.clone(), row.depth))
            .collect()
    }

    fn tree() -> FolderTree {
        let mut tree = FolderTree::new();
        tree.set_roots([folder("root01"), folder("root02")]);
        tree
    }

    #[test]
    fn expanding_asks_for_one_listing_then_shows_what_came_back() {
        let mut tree = tree();
        let rows = tree.flatten();
        assert_eq!(names(&rows), [("root01".into(), 0), ("root02".into(), 0)]);
        assert!(rows.iter().all(|row| row.expandable == Expandable::Maybe));

        let root = Path::new("root01");
        assert_eq!(tree.toggle(root), Toggle::ExpandedPendingListing);
        let waiting = tree.flatten();
        assert!(waiting[0].loading && waiting[0].expanded);
        assert_eq!(waiting.len(), 2);

        assert!(tree.set_children(
            root,
            Ok(vec![folder("root01/folder01"), folder("root01/folder02")])
        ));
        let rows = tree.flatten();
        assert_eq!(
            names(&rows),
            [
                ("root01".into(), 0),
                ("folder01".into(), 1),
                ("folder02".into(), 1),
                ("root02".into(), 0)
            ]
        );
        assert_eq!(rows[0].expandable, Expandable::Yes);
        assert!(!rows[0].loading);

        assert_eq!(tree.toggle(root), Toggle::Collapsed);
        assert_eq!(tree.flatten().len(), 2);
        assert_eq!(tree.toggle(root), Toggle::Expanded);
        assert_eq!(tree.flatten().len(), 4);
    }

    #[test]
    fn collapsing_keeps_the_state_of_the_descendants() {
        let mut tree = tree();
        let root = Path::new("root01");
        let child = Path::new("root01/folder01");
        tree.toggle(root);
        tree.set_children(root, Ok(vec![folder("root01/folder01")]))
            .then_some(())
            .unwrap();
        assert_eq!(tree.toggle(child), Toggle::ExpandedPendingListing);
        tree.set_children(child, Ok(vec![folder("root01/folder01/folder02")]));
        assert_eq!(tree.flatten().len(), 4);

        tree.collapse(root);
        assert_eq!(tree.flatten().len(), 2);
        assert!(tree.is_expanded(child));
        tree.expand(root);
        assert_eq!(
            names(&tree.flatten()),
            [
                ("root01".into(), 0),
                ("folder01".into(), 1),
                ("folder02".into(), 2),
                ("root02".into(), 0)
            ]
        );
        assert_eq!(
            names(&tree.flatten_children(root)),
            [("folder01".into(), 1), ("folder02".into(), 2)]
        );
        assert_eq!(tree.visible_descendants(root), 2);
        assert!(tree.flatten_children(Path::new("root02")).is_empty());
    }

    #[test]
    fn relisting_keeps_known_children_and_drops_the_missing_ones() {
        let mut tree = tree();
        let root = Path::new("root01");
        tree.toggle(root);
        tree.set_children(
            root,
            Ok(vec![folder("root01/folder01"), folder("root01/folder02")]),
        );
        let gone = Path::new("root01/folder02");
        tree.toggle(gone);
        tree.set_children(gone, Ok(vec![folder("root01/folder02/folder03")]));
        let kept = Path::new("root01/folder01");
        tree.toggle(kept);
        tree.set_children(kept, Ok(vec![folder("root01/folder01/folder04")]));

        // An expanded node is relisted at once and keeps its rows on show
        // until the listing comes back; a collapsed one is relisted later.
        assert_eq!(tree.invalidate(root), Invalidated::List);
        assert!(tree.flatten()[0].loading);
        assert_eq!(tree.flatten().len(), 6);
        // A listing already on its way answers for the node.
        assert_eq!(tree.invalidate(root), Invalidated::Nothing);
        tree.set_children(
            root,
            Ok(vec![folder("root01/folder05"), folder("root01/folder01")]),
        );
        assert_eq!(
            names(&tree.flatten()),
            [
                ("root01".into(), 0),
                ("folder05".into(), 1),
                ("folder01".into(), 1),
                ("folder04".into(), 2),
                ("root02".into(), 0)
            ]
        );
        assert!(!tree.contains(gone));
        assert!(!tree.contains(Path::new("root01/folder02/folder03")));
        assert!(tree.is_expanded(kept));

        tree.collapse(kept);
        assert_eq!(tree.invalidate(kept), Invalidated::Probe);
        assert!(!tree.contains(Path::new("root01/folder01/folder04")));
        // The chevron keeps what the dropped listing said until the probe
        // answers, so nothing flickers.
        assert_eq!(tree.row_at(kept).unwrap().expandable, Expandable::Yes);
        assert_eq!(tree.expand(kept), Toggle::ExpandedPendingListing);
        assert_eq!(
            tree.invalidate(Path::new("elsewhere")),
            Invalidated::Nothing
        );
    }

    #[test]
    fn probes_decide_the_chevron_before_any_listing() {
        let mut tree = tree();
        // Fresh roots wait for a probe; the answer settles their chevron.
        assert_eq!(
            tree.needs_probe(),
            [PathBuf::from("root01"), PathBuf::from("root02")]
        );
        assert!(tree.set_has_subfolders(Path::new("root02"), false));
        assert_eq!(tree.needs_probe(), [PathBuf::from("root01")]);
        assert_eq!(tree.flatten()[1].expandable, Expandable::No);
        assert!(!tree.set_has_subfolders(Path::new("elsewhere"), true));

        // A listing hands over the probe of each child, so leaves show no
        // chevron from the first frame; an unprobed child keeps its chevron.
        let root = Path::new("root01");
        tree.toggle(root);
        assert!(tree.needs_probe().is_empty());
        tree.set_children(
            root,
            Ok(vec![
                probed("root01/folder01", true),
                probed("root01/folder02", false),
                folder("root01/folder03"),
            ]),
        );
        let rows = tree.flatten();
        assert_eq!(rows[1].expandable, Expandable::Yes);
        assert_eq!(rows[2].expandable, Expandable::No);
        assert_eq!(rows[3].expandable, Expandable::Maybe);
        assert_eq!(tree.needs_probe(), [PathBuf::from("root01/folder03")]);

        // A relisting of the parent refreshes the probe of a collapsed
        // child, keeps the listing of one that still has folders, and
        // leaves an expanded child to its own listing.
        let first = Path::new("root01/folder01");
        tree.toggle(first);
        tree.set_children(first, Ok(vec![probed("root01/folder01/folder04", false)]));
        tree.collapse(first);
        let second = Path::new("root01/folder02");
        let third = Path::new("root01/folder03");
        tree.toggle(third);
        tree.set_children(third, Ok(vec![probed("root01/folder03/folder05", false)]));
        tree.set_children(
            root,
            Ok(vec![
                probed("root01/folder01", true),
                probed("root01/folder02", true),
                probed("root01/folder03", false),
            ]),
        );
        assert!(tree.contains(Path::new("root01/folder01/folder04")));
        assert_eq!(tree.toggle(first), Toggle::Expanded);
        assert_eq!(tree.row_at(second).unwrap().expandable, Expandable::Yes);
        assert_eq!(tree.toggle(second), Toggle::ExpandedPendingListing);
        assert!(tree.is_expanded(third));
        assert!(tree.contains(Path::new("root01/folder03/folder05")));

        // A probe on a collapsed node drops the listing it held; on an
        // expanded node it changes nothing.
        tree.collapse(first);
        assert!(tree.set_has_subfolders(first, false));
        assert!(!tree.contains(Path::new("root01/folder01/folder04")));
        assert_eq!(tree.row_at(first).unwrap().expandable, Expandable::No);
        assert!(tree.set_has_subfolders(third, false));
        assert_eq!(tree.row_at(third).unwrap().expandable, Expandable::Yes);
    }

    #[test]
    fn an_empty_listing_makes_a_leaf_and_a_failure_keeps_the_chevron() {
        let mut tree = tree();
        let root = Path::new("root01");
        tree.toggle(root);
        tree.set_children(root, Ok(Vec::new()));
        let rows = tree.flatten();
        assert_eq!(rows[0].expandable, Expandable::No);
        assert_eq!(tree.toggle(root), Toggle::Collapsed);
        assert_eq!(tree.toggle(root), Toggle::Expanded);

        let other = Path::new("root02");
        tree.toggle(other);
        tree.set_children(other, Err(()));
        let rows = tree.flatten();
        assert!(!rows[1].expanded);
        assert_eq!(rows[1].expandable, Expandable::Maybe);
        assert!(!rows[1].loading);
        assert_eq!(tree.toggle(other), Toggle::ExpandedPendingListing);
        assert!(!tree.set_children(Path::new("elsewhere"), Ok(Vec::new())));
        assert_eq!(tree.toggle(Path::new("elsewhere")), Toggle::Unknown);
    }

    #[test]
    fn replacing_the_roots_keeps_the_subtrees_that_remain() {
        let mut tree = tree();
        let root = Path::new("root01");
        tree.toggle(root);
        tree.set_children(root, Ok(vec![folder("root01/folder01")]));
        tree.toggle(Path::new("root02"));

        tree.set_roots([folder("root03"), folder("root01")]);
        assert_eq!(
            tree.roots().collect::<Vec<_>>(),
            [Path::new("root03"), Path::new("root01")]
        );
        assert_eq!(
            names(&tree.flatten()),
            [
                ("root03".into(), 0),
                ("root01".into(), 0),
                ("folder01".into(), 1)
            ]
        );
        assert!(!tree.contains(Path::new("root02")));
        assert!(tree.any_expanded());
        tree.collapse_all();
        assert!(!tree.any_expanded());
        assert_eq!(tree.flatten().len(), 2);

        // A listing still in flight for a kept root lands in the new tree.
        tree.toggle(Path::new("root03"));
        tree.set_roots([folder("root03")]);
        assert!(tree.flatten()[0].loading);
        assert!(tree.set_children(Path::new("root03"), Ok(vec![folder("root03/folder06")])));
        assert_eq!(tree.flatten().len(), 2);
    }
}
