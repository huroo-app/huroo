//! Keeping an index up to date from file system events: FSEvents on macOS, or anything else that
//! reports which paths changed.
//!
//! An event only says where to look. Each item named is checked on disk and in its folder's
//! known children, then added, removed or left alone, so renames and moves are a removal and an
//! addition, and replaying events already applied changes nothing. New folders are walked into
//! a separate tree without holding the index, then grafted in.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;

use super::{Index, Job, Kind, NO_PARENT, Tree, walk, walk_roots};
use crate::search;

/// FSEvents' event flags, which other sources map theirs to. Others are ignored.
pub mod flags {
  /// Something changed under the path: read it all again.
  pub const MUST_SCAN_SUB_DIRS: u32 = 0x1;
  pub const USER_DROPPED: u32 = 0x2;
  pub const KERNEL_DROPPED: u32 = 0x4;
  pub const EVENT_IDS_WRAPPED: u32 = 0x8;
  /// The events since the id asked for were all sent.
  pub const HISTORY_DONE: u32 = 0x10;
  /// A root, or a folder above it, was moved, removed or created.
  pub const ROOT_CHANGED: u32 = 0x20;
}

/// Something changed at `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
  pub path: PathBuf,
  pub flags: u32,
  pub id: u64,
}

impl Event {
  pub fn new(path: impl Into<PathBuf>, flags: u32) -> Self {
    Self {
      path: path.into(),
      flags,
      id: 0,
    }
  }
}

/// The id of the last event the system recorded; 0 without FSEvents.
pub(crate) fn current_event_id() -> u64 {
  #[cfg(target_os = "macos")]
  return super::fsevents::current_event_id();
  #[cfg(not(target_os = "macos"))]
  0
}

/// What identifies the history of events of a device; zeros without FSEvents.
pub(crate) fn volume(device: &Option<u64>) -> [u8; 16] {
  #[cfg(target_os = "macos")]
  return device.map_or([0; 16], super::fsevents::volume);
  #[cfg(not(target_os = "macos"))]
  {
    let _ = device;
    [0; 16]
  }
}

/// Whether the folder holding `path` can be listed.
fn listable(path: &Path) -> bool {
  path.parent().is_some_and(|parent| fs::read_dir(parent).is_ok())
}

/// Where a path is in the tree.
enum Located {
  /// An indexed folder.
  Dir(u32),
  /// The first missing item on the way, in its folder: what to check on disk.
  Missing(u32, String, PathBuf),
  /// Not under a root, left out, or inside an item the index doesn't enter.
  Outside,
}

impl Index {
  /// Applies a batch of events, then remembers the last id.
  pub fn apply(&self, events: &[Event]) {
    let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
    self.apply_events(events);
    self.write().settle();
    if let Some(id) = events.iter().map(|e| e.id).max() {
      self.last_event_id.fetch_max(id, Ordering::AcqRel);
    }
  }

  /// Checks the item at `path` again.
  pub fn refresh(&self, path: &Path) {
    self.apply(&[Event::new(path, 0)]);
  }

  /// Reads `folder` again, with everything under it.
  pub fn rescan(&self, folder: &Path) -> io::Result<()> {
    let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
    let found = self.rescan_folder(folder);
    self.write().settle();
    found
  }

  /// Walks every root again and swaps the result in: for when events were lost.
  pub fn rescan_all(&self) -> io::Result<()> {
    let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
    self.rescan_roots()
  }

  fn rescan_roots(&self) -> io::Result<()> {
    let roots: Vec<PathBuf> = self.roots.iter().map(|r| r.path.clone()).collect();
    let (mut tree, _) = walk_roots(&roots, &self.exclusions)?;
    let mut current = self.write();
    tree.generation = current.generation + 1;
    *current = tree;
    Ok(())
  }

  fn apply_events(&self, events: &[Event]) {
    let lost = flags::USER_DROPPED | flags::KERNEL_DROPPED | flags::EVENT_IDS_WRAPPED;
    if events.iter().any(|e| e.flags & lost != 0) {
      let _ = self.rescan_roots();
      return;
    }
    let (mut folders, mut items) = (Vec::new(), Vec::new());
    for event in events {
      if event.flags & flags::HISTORY_DONE != 0 {
        continue;
      }
      let path = self.normalize(&event.path);
      if event.flags & flags::ROOT_CHANGED != 0 {
        folders.extend(
          self
            .roots
            .iter()
            .filter(|r| r.path.starts_with(&path))
            .map(|r| r.path.clone()),
        );
      } else if event.flags & flags::MUST_SCAN_SUB_DIRS != 0 {
        folders.push(path);
      } else {
        items.push(path);
      }
    }
    folders.sort();
    folders.dedup();
    let mut outer: Vec<PathBuf> = Vec::new();
    for folder in folders {
      if !outer.iter().any(|o| folder.starts_with(o)) {
        outer.push(folder);
      }
    }
    for folder in &outer {
      let _ = self.rescan_folder(folder);
    }
    items.retain(|item| !outer.iter().any(|o| item.starts_with(o)));
    // Folders before what they hold, so that an item whose folder was just added is found.
    items.sort_by(|a, b| a.components().count().cmp(&b.components().count()).then(a.cmp(b)));
    items.dedup();
    let mut start = 0;
    while start < items.len() {
      let parent = items[start].parent().map(Path::to_path_buf);
      let end = start
        + items[start..]
          .iter()
          .take_while(|i| i.parent() == parent.as_deref())
          .count();
      if let Some(parent) = parent {
        self.refresh_in(&parent, &items[start..end]);
      }
      start = end;
    }
  }

  /// Checks `items`, all in folder `parent`, again.
  fn refresh_in(&self, parent: &Path, items: &[PathBuf]) {
    let located = self.locate(&self.read(), parent);
    let dir = match located {
      Located::Dir(dir) => dir,
      Located::Missing(dir, name, path) => {
        let existing = self.read().child(dir, &name);
        return self.reconcile(dir, &name, &path, existing, listable(&path));
      }
      Located::Outside => return,
    };
    let listable = fs::read_dir(parent).is_ok();
    // A burst in one folder looks its children up once.
    let known: Option<HashMap<String, u32>> = (items.len() > 16).then(|| {
      let tree = self.read();
      tree
        .children(dir)
        .map(|n| (tree.names.get(tree.nodes[n as usize].name()).to_owned(), n))
        .collect()
    });
    for item in items {
      let Some(name) = item.file_name() else {
        continue;
      };
      let name = name.to_string_lossy();
      let existing = match &known {
        Some(known) => known.get(&*name).copied(),
        None => self.read().child(dir, &name),
      };
      self.reconcile(dir, &name, item, existing, listable);
    }
  }

  /// Brings the item `name` of folder `dir`, at `path`, in line with the disk. Items of a folder
  /// that can't be listed are left out, as the walk can't see them.
  fn reconcile(&self, dir: u32, name: &str, path: &Path, existing: Option<u32>, listable: bool) {
    let excluded = path
      .parent()
      .is_none_or(|parent| self.exclusions.excludes(parent, name));
    let on_disk = if excluded || !listable {
      None
    } else {
      self.kind_on_disk(path)
    };
    let known = existing.map(|n| self.read().nodes[n as usize].kind());
    if on_disk == known {
      return;
    }
    // Walked before taking the index, which queries keep reading meanwhile.
    let fragment = (on_disk == Some(Kind::Dir)).then(|| self.walk_folder(path));
    let mut tree = self.write();
    if let Some(node) = existing {
      tree.remove(node);
    }
    if let Some(kind) = on_disk {
      tree.add(dir, name, kind);
      if let Some(fragment) = fragment {
        let added = tree.dirs.len() as u32 - 1;
        tree.graft(added, &fragment);
      }
    }
    tree.generation += 1;
  }

  /// Replaces what the index holds under `folder` by what the disk holds.
  fn rescan_folder(&self, folder: &Path) -> io::Result<()> {
    let located = self.locate(&self.read(), folder);
    match located {
      Located::Dir(dir) if folder.is_dir() => {
        let fragment = self.walk_folder(folder);
        let mut tree = self.write();
        tree.clear(dir);
        tree.graft(dir, &fragment);
        tree.generation += 1;
      }
      Located::Dir(dir) => {
        let mut tree = self.write();
        if tree.parent_dir(dir) == NO_PARENT {
          // A root gone: nothing left under it.
          tree.clear(dir);
          tree.generation += 1;
        } else {
          drop(tree);
          self.apply_events(&[Event::new(folder, 0)]);
        }
      }
      Located::Missing(dir, name, path) => {
        let existing = self.read().child(dir, &name);
        self.reconcile(dir, &name, &path, existing, listable(&path));
      }
      Located::Outside => return Err(io::Error::new(io::ErrorKind::NotFound, "not indexed")),
    }
    Ok(())
  }

  /// A tree of what `folder` holds, its root standing for `folder`.
  fn walk_folder(&self, folder: &Path) -> Tree {
    let mut tree = Tree::default();
    tree.add(NO_PARENT, "", Kind::Dir);
    let device = self.root_of(folder).and_then(|r| r.device);
    walk(
      &mut tree,
      vec![Job {
        dir: folder.to_path_buf(),
        id: 0,
        device,
      }],
      &self.exclusions,
    );
    tree
  }

  /// What the index would make of the item at `path`; None if there's none.
  fn kind_on_disk(&self, path: &Path) -> Option<Kind> {
    let metadata = fs::symlink_metadata(path).ok()?;
    let name = path.file_name()?.to_string_lossy();
    Some(if metadata.is_dir() {
      let device = self.root_of(path).and_then(|r| r.device);
      let parent = path.parent()?;
      if search::is_package(&name)
        || device.is_some_and(|d| search::device(&metadata) != Some(d))
        || search::is_data_volume(parent, &name)
        || self.exclusions.closes(parent, &name)
      {
        Kind::Folder
      } else {
        Kind::Dir
      }
    } else if metadata.is_file() {
      Kind::File
    } else {
      Kind::Other
    })
  }

  fn root_of(&self, path: &Path) -> Option<&super::Root> {
    self
      .roots
      .iter()
      .filter(|r| path.starts_with(&r.path))
      .max_by_key(|r| r.path.as_os_str().len())
  }

  fn locate(&self, tree: &Tree, path: &Path) -> Located {
    let Some(root) = self.root_of(path) else {
      return Located::Outside;
    };
    let Ok(relative) = path.strip_prefix(&root.path) else {
      return Located::Outside;
    };
    let (mut dir, mut current) = (root.dir, root.path.clone());
    for component in relative.components() {
      let Component::Normal(name) = component else {
        return Located::Outside;
      };
      let name = name.to_string_lossy();
      if self.exclusions.excludes(&current, &name) {
        return Located::Outside;
      }
      current.push(&*name);
      match tree.child(dir, &name) {
        None => return Located::Missing(dir, name.into_owned(), current),
        Some(node) => match tree.dir_id(node) {
          Some(sub) => dir = sub,
          None => return Located::Outside,
        },
      }
    }
    Located::Dir(dir)
  }

  /// FSEvents reports paths on the data volume by their real place, which `/` reaches through
  /// the firmlinks (`/Users`...): the index knows them by the latter.
  fn normalize(&self, path: &Path) -> PathBuf {
    let path: PathBuf = path.components().collect();
    if cfg!(target_os = "macos") {
      let data = Path::new("/System/Volumes/Data");
      if let Ok(rest) = path.strip_prefix(data)
        && !self.roots.iter().any(|r| r.path.starts_with(data))
      {
        return Path::new("/").join(rest);
      }
    }
    path
  }
}
