//! An in-memory index of everything under one or more folders, for searching a whole disk.
//!
//! Items are a tree of nodes, each a parent folder, an interned name and a kind: no path is kept,
//! only the results' paths are rebuilt. What a search would rank last (build output,
//! dependencies, hidden items, `~/Library`) is left out entirely.
//!
//! Matching gives what `Search::matches` gives on the same items, but works once per folder and
//! once per unique name where it can. The fuzzy matcher reads the whole relative path, so an atom
//! is matched in three places:
//! - in the name alone: its score depends on the name only, so it is computed once per name;
//! - in the folders above, when fzf's first window ends before the name: once per folder;
//! - across both: scored per item, but only for items whose score bound can still make the cut.
//!
//! Updates (`events`) apply while queries run: they read the disk without holding the tree and
//! take it only to change it. Each folder keeps a list of its items, so an event is checked
//! against its folder's alone. `snapshot` writes the index with the last event applied, and
//! `Index::watch` (FSEvents, macOS) replays what happened since.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread;

use crate::fuzzy::{self, Atom, Pattern};
use crate::search::{self, Matches, NAME_BONUS, NOISE};

pub mod events;
#[cfg(target_os = "macos")]
mod fsevents;
mod snapshot;

pub use events::Event;
#[cfg(target_os = "macos")]
pub use fsevents::Watcher;

/// What the index leaves out entirely, with everything under it. Package contents (.app...),
/// other volumes and the data volume seen again from `/` are never entered either, but the
/// package or the mount point itself is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exclusions {
  /// Folders left out by path.
  pub paths: Vec<PathBuf>,
  /// Items left out by name, wherever they are.
  pub names: Vec<String>,
  /// Items whose name starts with a dot.
  pub hidden: bool,
  /// Folders kept as items but not entered: macOS asks the user before an app reads some
  /// (Desktop, Documents...), and the index must not be what makes it ask.
  pub closed: Vec<PathBuf>,
}

impl Default for Exclusions {
  fn default() -> Self {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    Self {
      paths: home.map(|home| home.join("Library")).into_iter().collect(),
      names: NOISE.iter().map(|name| (*name).to_owned()).collect(),
      hidden: true,
      closed: Vec::new(),
    }
  }
}

impl Exclusions {
  /// Whether the item `name` in `dir` is left out.
  pub(crate) fn excludes(&self, dir: &Path, name: &str) -> bool {
    (self.hidden && name.starts_with('.'))
      || self.names.iter().any(|n| n == name)
      || self
        .paths
        .iter()
        .any(|p| p.file_name() == Some(OsStr::new(name)) && p.parent() == Some(dir))
  }

  /// Whether the folder `name` in `dir` is kept but not entered.
  pub(crate) fn closes(&self, dir: &Path, name: &str) -> bool {
    self
      .closed
      .iter()
      .any(|p| p.file_name() == Some(OsStr::new(name)) && p.parent() == Some(dir))
  }
}

const NO_PARENT: u32 = u32::MAX;
const KIND_BITS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Kind {
  File = 0,
  /// A folder the walk entered: it has a dir id.
  Dir = 1,
  /// A folder not entered: a package or a mount point.
  Folder = 2,
  Other = 3,
  /// Removed: the slot waits to be reused.
  Gone = 4,
}

#[derive(Clone, Copy)]
struct Node {
  /// The dir id of the folder holding it; NO_PARENT for a root.
  parent: u32,
  /// Name id, then the kind in the low bits.
  name: u32,
}

impl Node {
  fn name(self) -> u32 {
    self.name >> KIND_BITS
  }

  fn kind(self) -> Kind {
    match self.name & ((1 << KIND_BITS) - 1) {
      0 => Kind::File,
      1 => Kind::Dir,
      2 => Kind::Folder,
      3 => Kind::Other,
      _ => Kind::Gone,
    }
  }
}

/// Every distinct name once, with the set of chars it holds.
#[derive(Default)]
struct Names {
  text: String,
  ends: Vec<u32>,
  signatures: Vec<u64>,
  /// Open addressing on the names' hashes: name ids, EMPTY where none.
  slots: Vec<u32>,
}

const EMPTY: u32 = u32::MAX;

impl Names {
  fn get(&self, id: u32) -> &str {
    let id = id as usize;
    let start = if id == 0 { 0 } else { self.ends[id - 1] as usize };
    &self.text[start..self.ends[id] as usize]
  }

  /// The slot holding `name`, or the empty one where it would go.
  fn slot(&self, name: &str) -> usize {
    let mask = self.slots.len() - 1;
    let mut slot = hash(name) as usize & mask;
    loop {
      let id = self.slots[slot];
      if id == EMPTY || self.get(id) == name {
        return slot;
      }
      slot = (slot + 1) & mask;
    }
  }

  fn find(&self, name: &str) -> Option<u32> {
    if self.slots.is_empty() {
      return None;
    }
    Some(self.slots[self.slot(name)]).filter(|&id| id != EMPTY)
  }

  fn intern(&mut self, name: &str) -> u32 {
    // At most 3/4 full.
    if (self.ends.len() + 1) * 4 > self.slots.len() * 3 {
      let mut slots = vec![EMPTY; (self.slots.len() * 2).max(1024)];
      let mask = slots.len() - 1;
      for id in 0..self.ends.len() as u32 {
        let mut slot = hash(self.get(id)) as usize & mask;
        while slots[slot] != EMPTY {
          slot = (slot + 1) & mask;
        }
        slots[slot] = id;
      }
      self.slots = slots;
    }
    let slot = self.slot(name);
    if self.slots[slot] != EMPTY {
      return self.slots[slot];
    }
    let id = self.ends.len() as u32;
    self.text.push_str(name);
    self.ends.push(self.text.len() as u32);
    self.signatures.push(signature(units(name)));
    self.slots[slot] = id;
    id
  }

  /// Names `save` wrote: their text and where each ends.
  fn from_parts(text: String, ends: Vec<u32>) -> Self {
    let mut names = Self {
      text,
      ends,
      ..Self::default()
    };
    names.signatures = (0..names.ends.len() as u32)
      .map(|id| signature(units(names.get(id))))
      .collect();
    let mut slots = vec![EMPTY; (names.ends.len() * 4 / 3 + 1).next_power_of_two().max(1024)];
    let mask = slots.len() - 1;
    for id in 0..names.ends.len() as u32 {
      let mut slot = hash(names.get(id)) as usize & mask;
      while slots[slot] != EMPTY {
        slot = (slot + 1) & mask;
      }
      slots[slot] = id;
    }
    names.slots = slots;
    names
  }

  fn shrink_to_fit(&mut self) {
    self.text.shrink_to_fit();
    self.ends.shrink_to_fit();
    self.signatures.shrink_to_fit();
  }

  fn heap_size(&self) -> usize {
    self.text.capacity() + self.ends.capacity() * 4 + self.signatures.capacity() * 8 + self.slots.capacity() * 4
  }
}

fn hash(text: &str) -> u64 {
  hash_bytes(text.as_bytes())
}

fn hash_bytes(bytes: &[u8]) -> u64 {
  // FxHash over 8-byte words, then murmur3's finalizer to spread it to the low bits.
  let mut h: u64 = bytes.len() as u64;
  let (words, rest) = bytes.as_chunks::<8>();
  for word in words {
    h = (h.rotate_left(5) ^ u64::from_le_bytes(*word)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
  }
  for &b in rest {
    h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
  }
  h ^= h >> 33;
  h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
  h ^= h >> 33;
  h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
  h ^ (h >> 33)
}

/// The folded chars of `text`, as the matcher sees them.
fn units(text: &str) -> impl Iterator<Item = u32> + '_ {
  text.chars().filter_map(fuzzy::fold).map(u32::from)
}

/// One bit per char a text holds: a text without all the bits of an atom can't match it.
fn signature(units: impl Iterator<Item = u32>) -> u64 {
  units.fold(0, |bits, unit| {
    let bit = match unit {
      0x61..=0x7a => unit - 0x61,
      0x30..=0x39 => 26 + unit - 0x30,
      0..=0x7f => 36 + unit % 14,
      _ => 50 + unit % 14,
    };
    bits | 1 << bit
  })
}

/// How many of `atom`'s chars, from `p`, `text` matches in order: fzf's forward scan.
fn advance(text: &str, atom: &[u32], mut p: usize) -> usize {
  if text.is_ascii() {
    for &b in text.as_bytes() {
      if p == atom.len() {
        break;
      }
      if u32::from(b.to_ascii_lowercase()) == atom[p] {
        p += 1;
      }
    }
  } else {
    for unit in units(text) {
      if p == atom.len() {
        break;
      }
      if unit == atom[p] {
        p += 1;
      }
    }
  }
  p
}

/// No node: the end of a child list.
const NONE: u32 = u32::MAX;

/// The nodes and names, what the walk fills.
#[derive(Default)]
pub(crate) struct Tree {
  nodes: Vec<Node>,
  /// Per node, the next child of the same folder.
  next: Vec<u32>,
  /// The node of each folder the walk entered, by dir id, NO_PARENT once removed; a parent's id
  /// is below its children's.
  dirs: Vec<u32>,
  /// Per dir, its first child.
  first_child: Vec<u32>,
  /// The dir id of each folder node.
  dir_ids: HashMap<u32, u32, BuildHasherDefault<IdHasher>>,
  names: Names,
  /// Items, roots and removed ones aside.
  live: usize,
  /// Removed nodes, reused by the next ones.
  free: Vec<u32>,
  /// Removed nodes that may still be linked in their folder, freed by `settle`.
  removed: Vec<u32>,
  /// Folders whose child list may hold removed nodes.
  unlinked: Vec<u32>,
  /// Changes with every update, so a query doesn't narrow what an update changed.
  generation: u64,
}

/// Node ids are spread enough to hash by a multiplication.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
  fn finish(&self) -> u64 {
    self.0
  }

  fn write(&mut self, bytes: &[u8]) {
    for &b in bytes {
      self.0 = (self.0 << 8 | u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
  }

  fn write_u32(&mut self, value: u32) {
    self.0 = u64::from(value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
  }
}

impl Tree {
  /// Adds an item in folder `parent` (NO_PARENT for a root), and a dir id when it's `Kind::Dir`.
  fn add(&mut self, parent: u32, name: &str, kind: Kind) -> u32 {
    let node = Node {
      parent,
      name: (self.names.intern(name) << KIND_BITS) | kind as u32,
    };
    let id = match self.free.pop() {
      Some(id) => {
        self.nodes[id as usize] = node;
        id
      }
      None => {
        self.nodes.push(node);
        self.next.push(NONE);
        self.nodes.len() as u32 - 1
      }
    };
    self.next[id as usize] = NONE;
    if parent != NO_PARENT {
      self.live += 1;
      self.next[id as usize] = self.first_child[parent as usize];
      self.first_child[parent as usize] = id;
    }
    if kind == Kind::Dir {
      let dir = self.dirs.len() as u32;
      self.dirs.push(id);
      self.first_child.push(NONE);
      self.dir_ids.insert(id, dir);
    }
    id
  }

  fn dir_id(&self, node: u32) -> Option<u32> {
    self.dir_ids.get(&node).copied()
  }

  fn parent_dir(&self, dir: u32) -> u32 {
    self.nodes[self.dirs[dir as usize] as usize].parent
  }

  fn dir_name(&self, dir: u32) -> &str {
    self.names.get(self.nodes[self.dirs[dir as usize] as usize].name())
  }

  fn is_live_dir(&self, dir: u32) -> bool {
    self.dirs[dir as usize] != NO_PARENT
  }

  /// The items in folder `dir`.
  fn children(&self, dir: u32) -> impl Iterator<Item = u32> + '_ {
    let first = Some(self.first_child[dir as usize]).filter(|&n| n != NONE);
    std::iter::successors(first, |&n| Some(self.next[n as usize]).filter(|&n| n != NONE))
      .filter(|&n| self.nodes[n as usize].kind() != Kind::Gone)
  }

  /// The item named `name` in folder `dir`.
  fn child(&self, dir: u32, name: &str) -> Option<u32> {
    let name = self.names.find(name)?;
    self.children(dir).find(|&n| self.nodes[n as usize].name() == name)
  }

  /// Removes an item, and everything under it.
  fn remove(&mut self, node: u32) {
    if let Some(dir) = self.dir_id(node) {
      self.clear(dir);
      self.dirs[dir as usize] = NO_PARENT;
      self.dir_ids.remove(&node);
    }
    let parent = self.nodes[node as usize].parent;
    self.kill(node);
    self.unlinked.push(parent);
  }

  /// Removes everything in folder `dir`.
  fn clear(&mut self, dir: u32) {
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
      let mut child = std::mem::replace(&mut self.first_child[d as usize], NONE);
      while child != NONE {
        let next = self.next[child as usize];
        if self.nodes[child as usize].kind() != Kind::Gone {
          if let Some(sub) = self.dir_id(child) {
            stack.push(sub);
            self.dirs[sub as usize] = NO_PARENT;
            self.dir_ids.remove(&child);
          }
          self.kill(child);
        }
        child = next;
      }
    }
  }

  fn kill(&mut self, node: u32) {
    let item = &mut self.nodes[node as usize];
    item.name = (item.name & !((1 << KIND_BITS) - 1)) | Kind::Gone as u32;
    if item.parent != NO_PARENT {
      self.live -= 1;
    }
    self.removed.push(node);
  }

  /// Unlinks the removed nodes from their folders, so their slots can be reused.
  fn settle(&mut self) {
    let mut unlinked = std::mem::take(&mut self.unlinked);
    unlinked.sort_unstable();
    unlinked.dedup();
    for dir in unlinked {
      if dir == NO_PARENT || !self.is_live_dir(dir) {
        continue;
      }
      let (mut previous, mut node) = (NONE, self.first_child[dir as usize]);
      while node != NONE {
        let next = self.next[node as usize];
        if self.nodes[node as usize].kind() == Kind::Gone {
          if previous == NONE {
            self.first_child[dir as usize] = next;
          } else {
            self.next[previous as usize] = next;
          }
        } else {
          previous = node;
        }
        node = next;
      }
    }
    self.free.append(&mut self.removed);
    self.generation += 1;
  }

  /// Adds what `fragment`, a walk of one folder, found to folder `dir` of this tree.
  fn graft(&mut self, dir: u32, fragment: &Tree) {
    let mut ids = vec![NONE; fragment.dirs.len()];
    ids[0] = dir;
    for (from, &node) in fragment.dirs.iter().enumerate().skip(1) {
      let item = fragment.nodes[node as usize];
      self.add(ids[item.parent as usize], fragment.names.get(item.name()), Kind::Dir);
      ids[from] = self.dirs.len() as u32 - 1;
    }
    for item in &fragment.nodes {
      if item.parent != NO_PARENT && item.kind() != Kind::Dir && item.kind() != Kind::Gone {
        self.add(ids[item.parent as usize], fragment.names.get(item.name()), item.kind());
      }
    }
  }

  fn shrink_to_fit(&mut self) {
    self.nodes.shrink_to_fit();
    self.next.shrink_to_fit();
    self.dirs.shrink_to_fit();
    self.first_child.shrink_to_fit();
    self.names.shrink_to_fit();
  }

  /// The dir id of an indexed folder.
  fn dir_at(&self, roots: &[Root], folder: &Path) -> Option<u32> {
    let (mut dir, relative) = roots
      .iter()
      .filter_map(|root| {
        Some((
          root.path.as_os_str().len(),
          root.dir,
          folder.strip_prefix(&root.path).ok()?,
        ))
      })
      .max_by_key(|found| found.0)
      .map(|(_, dir, relative)| (dir, relative))?;
    for component in relative {
      dir = self.dir_id(self.child(dir, &component.to_string_lossy())?)?;
    }
    Some(dir)
  }
}

/// One indexed folder.
pub(crate) struct Root {
  path: PathBuf,
  dir: u32,
  /// Folders on other volumes are found but not entered.
  device: Option<u64>,
}

/// Everything under some folders, minus the exclusions. Queries run while updates apply.
pub struct Index {
  roots: Vec<Root>,
  exclusions: Exclusions,
  tree: RwLock<Tree>,
  /// Held by an update waiting for `tree`, so that back-to-back queries don't starve it.
  gate: Mutex<()>,
  /// What `matches` and `matches_in` narrow from.
  state: Mutex<Searcher>,
  /// One update at a time: it reads the disk without holding `tree`.
  writer: Mutex<()>,
  /// The last file system event applied.
  last_event_id: AtomicU64,
  /// What tells the events' history of the roots' volume apart from another one.
  volume: Mutex<[u8; 16]>,
}

/// What a query leaves to the next: its matches, and its buffers so typing allocates nothing.
/// Each place that takes queries one keystroke at a time keeps its own, so that they don't undo
/// each other's narrowing.
#[derive(Default)]
pub struct Searcher {
  last: Option<Narrowing>,
  /// Match lists to fill.
  spare: Vec<Vec<u32>>,
  folders: Vec<AtomicU32>,
  folder_scores: Vec<AtomicU32>,
  name_scores: Vec<AtomicU32>,
}

/// The last query's matches, which the next one checks alone when it extends it.
struct Narrowing {
  query: String,
  scope: Option<u32>,
  generation: u64,
  hits: Vec<Vec<u32>>,
}

/// Memory held by an index, in bytes.
#[derive(Debug, Clone, Copy)]
pub struct HeapSize {
  pub nodes: usize,
  pub dirs: usize,
  pub names: usize,
  /// What queries keep between keystrokes: the last matches, per-name and per-folder buffers.
  pub queries: usize,
  pub unique_names: usize,
  pub folders: usize,
}

impl HeapSize {
  pub fn total(&self) -> usize {
    self.nodes + self.dirs + self.names + self.queries
  }
}

/// Walks `roots` into a new tree: their dir ids are their positions.
fn walk_roots(roots: &[PathBuf], exclusions: &Exclusions) -> io::Result<(Tree, Vec<Root>)> {
  let mut tree = Tree::default();
  let mut jobs = Vec::new();
  let mut indexed = Vec::new();
  for root in roots {
    let metadata = fs::metadata(root)?;
    if !metadata.is_dir() {
      return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a folder"));
    }
    tree.add(NO_PARENT, &root.to_string_lossy(), Kind::Dir);
    let dir = tree.dirs.len() as u32 - 1;
    let device = search::device(&metadata);
    indexed.push(Root {
      path: root.clone(),
      dir,
      device,
    });
    jobs.push(Job {
      dir: root.clone(),
      id: dir,
      device,
    });
  }
  walk(&mut tree, jobs, exclusions);
  Ok((tree, indexed))
}

impl Index {
  /// Walks `roots` in parallel and indexes what they hold.
  pub fn build(roots: &[PathBuf], exclusions: Exclusions) -> io::Result<Self> {
    // Before the walk: replaying the events from there catches what changes during it.
    let event_id = events::current_event_id();
    let (tree, roots) = walk_roots(roots, &exclusions)?;
    let volume = events::volume(&roots_device(&roots));
    Ok(Self::with(roots, exclusions, tree, event_id, volume))
  }

  fn with(roots: Vec<Root>, exclusions: Exclusions, tree: Tree, event_id: u64, volume: [u8; 16]) -> Self {
    Self {
      roots,
      exclusions,
      tree: RwLock::new(tree),
      gate: Mutex::new(()),
      state: Mutex::default(),
      writer: Mutex::new(()),
      last_event_id: AtomicU64::new(event_id),
      volume: Mutex::new(volume),
    }
  }

  fn read(&self) -> RwLockReadGuard<'_, Tree> {
    drop(self.gate.lock().unwrap_or_else(|e| e.into_inner()));
    self.tree.read().unwrap_or_else(|e| e.into_inner())
  }

  fn write(&self) -> RwLockWriteGuard<'_, Tree> {
    let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
    self.tree.write().unwrap_or_else(|e| e.into_inner())
  }

  /// The indexed folders.
  pub fn roots(&self) -> Vec<PathBuf> {
    self.roots.iter().map(|r| r.path.clone()).collect()
  }

  pub fn exclusions(&self) -> &Exclusions {
    &self.exclusions
  }

  /// The id of the last file system event the index reflects.
  pub fn last_event_id(&self) -> u64 {
    self.last_event_id.load(Ordering::Acquire)
  }

  /// How many items it holds.
  pub fn len(&self) -> usize {
    self.read().live
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  pub fn heap_size(&self) -> HeapSize {
    let tree = self.read();
    HeapSize {
      nodes: (tree.nodes.capacity() * std::mem::size_of::<Node>())
        + (tree.next.capacity() + tree.free.capacity() + tree.removed.capacity()) * 4
        + self.roots.iter().map(|r| r.path.capacity() + 48).sum::<usize>(),
      // hashbrown: about 8 buckets per 7 entries, a control byte each.
      dirs: (tree.dirs.capacity() + tree.first_child.capacity()) * 4 + tree.dir_ids.capacity() * 8 / 7 * 9,
      names: tree.names.heap_size(),
      queries: {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let lists = state.last.iter().flat_map(|l| &l.hits).chain(&state.spare);
        lists.map(|l| l.capacity() * 4).sum::<usize>()
          + (state.folders.capacity() + state.folder_scores.capacity() + state.name_scores.capacity()) * 4
      },
      unique_names: tree.names.ends.len(),
      folders: tree.dirs.len(),
    }
  }

  /// The `limit` best matches for `query`, everything indexed; 0 keeps them all.
  pub fn matches(&self, query: &str, limit: usize) -> Matches {
    self.search(query, limit, None)
  }

  /// The `limit` best matches for `query` under `folder`, ranked like a search started there.
  pub fn matches_in(&self, folder: &Path, query: &str, limit: usize) -> Matches {
    self.search(query, limit, Some(folder))
  }

  /// Whether `folder` is indexed with all it holds, so that `matches_in` finds what a search
  /// started there would, minus the exclusions.
  pub fn covers(&self, folder: &Path) -> bool {
    self.closed_under(folder).is_some_and(|closed| closed.is_empty())
  }

  /// The closed folders under `folder`, when `matches_in` finds what a search started there
  /// would, minus the exclusions and what those folders hold; `None` when `folder` isn't indexed
  /// or lies in a closed folder.
  pub fn closed_under(&self, folder: &Path) -> Option<Vec<PathBuf>> {
    let closed = &self.exclusions.closed;
    if closed.iter().any(|c| folder.starts_with(c)) {
      return None;
    }
    self.read().dir_at(&self.roots, folder)?;
    Some(closed.iter().filter(|c| c.starts_with(folder)).cloned().collect())
  }

  /// `matches`, or `matches_in` with a folder, narrowing from the last query `searcher` ran.
  pub fn matches_with(&self, searcher: &mut Searcher, folder: Option<&Path>, query: &str, limit: usize) -> Matches {
    self.search_with(searcher, query, limit, folder)
  }

  fn search(&self, query: &str, limit: usize, folder: Option<&Path>) -> Matches {
    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
    self.search_with(&mut state, query, limit, folder)
  }

  fn search_with(&self, state: &mut Searcher, query: &str, limit: usize, folder: Option<&Path>) -> Matches {
    let none = Matches {
      paths: Vec::new(),
      total: 0,
    };
    let pattern = Pattern::new(query);
    if pattern.is_empty() {
      return none;
    }
    let tree = self.read();
    let scope = match folder {
      Some(folder) => match tree.dir_at(&self.roots, folder) {
        Some(dir) => Some(dir),
        None => return none,
      },
      None => None,
    };
    let Searcher {
      last,
      spare,
      folders,
      folder_scores,
      name_scores,
    } = state;
    let previous = match last.take() {
      Some(previous)
        if previous.scope == scope && previous.generation == tree.generation && query.starts_with(&previous.query) =>
      {
        Some(previous.hits)
      }
      Some(previous) => {
        spare.extend(previous.hits);
        None
      }
      None => None,
    };
    let n = pattern.atoms().len();
    reset(folders, tree.dirs.len() * n);
    reset(folder_scores, tree.dirs.len() * n);
    reset(name_scores, tree.names.ends.len() * n);
    let q = Query::new(&tree, &self.roots, &pattern, scope, folders, folder_scores, name_scores);
    let count = previous
      .as_ref()
      .map_or(tree.nodes.len(), |p| p.iter().map(Vec::len).sum());
    let threads = thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = count.div_ceil(threads).max(4096);
    let work: Vec<Work> = match &previous {
      // Groups of slices, so that small lists don't make many threads.
      Some(lists) => lists
        .iter()
        .flat_map(|l| l.chunks(chunk))
        .fold(Vec::new(), |mut work: Vec<Work>, slice| {
          match work.last_mut() {
            Some(Work::Some(group)) if group.iter().map(|s| s.len()).sum::<usize>() < chunk => group.push(slice),
            _ => work.push(Work::Some(vec![slice])),
          }
          work
        }),
      None => (0..count)
        .step_by(chunk)
        .map(|i| Work::All(i..(i + chunk).min(count)))
        .collect(),
    };
    let mut hits: Vec<Vec<u32>> = work
      .iter()
      .map(|_| {
        let mut list = spare.pop().unwrap_or_default();
        list.clear();
        list
      })
      .collect();
    let k = if limit == 0 { usize::MAX } else { limit };
    let best: Vec<Vec<(u64, u32)>> = thread::scope(|s| {
      let workers: Vec<_> = work
        .iter()
        .zip(&mut hits)
        .map(|(work, hits)| {
          let q = &q;
          s.spawn(move || q.scan(work, hits, k))
        })
        .collect();
      workers.into_iter().map(|w| w.join().unwrap_or_default()).collect()
    });
    drop(work);
    spare.extend(previous.into_iter().flatten());
    let total = hits.iter().map(Vec::len).sum();
    *last = Some(Narrowing {
      query: query.to_owned(),
      scope,
      generation: tree.generation,
      hits,
    });
    Matches {
      paths: q.best(best, limit),
      total,
    }
  }
}

fn roots_device(roots: &[Root]) -> Option<u64> {
  roots.first().and_then(|r| r.device)
}

/// Zeroes the first `len` slots of `cache`, grown if it's too short.
fn reset(cache: &mut Vec<AtomicU32>, len: usize) {
  if cache.len() < len {
    *cache = zeroed(len);
  } else {
    for slot in &mut cache[..len] {
      *slot.get_mut() = 0;
    }
  }
}

/// The items one thread checks: a range of nodes, or some of the last query's matches.
enum Work<'a> {
  All(std::ops::Range<usize>),
  Some(Vec<&'a [u32]>),
}

/// Ranks like `search::compare` up to the paths: higher score first, then shorter name.
fn rank(score: i32, name_len: usize) -> u64 {
  (((i64::from(i32::MAX) - i64::from(score)) as u64) << 32) | name_len as u64
}

fn rank_score(rank: u64) -> i32 {
  (i64::from(i32::MAX) - (rank >> 32) as i64) as i32
}

const COMPUTED: u32 = 1 << 31;
const IN_SCOPE: u32 = 1 << 30;
/// A folder above is named like the atom.
const NAMED: u32 = 1 << 29;
const MATCHED: u32 = NAMED - 1;

/// One query's work, shared by its threads: what is known per folder and per name fills in as
/// the items that need it are checked.
struct Query<'a> {
  tree: &'a Tree,
  roots: &'a [Root],
  pattern: &'a Pattern,
  atoms: &'a [Atom],
  scope: Option<u32>,
  /// Per atom, the signature of its chars from each position on.
  signatures: Vec<Vec<u64>>,
  /// Per folder and atom: COMPUTED, IN_SCOPE, NAMED, and how many of the atom's chars the
  /// folder's path matches, as fzf's forward scan does.
  folders: &'a [AtomicU32],
  /// Per folder and atom, when its path matches the whole atom: the atom's score there.
  folder_scores: &'a [AtomicU32],
  /// Per name and atom: its score in the name, bonuses included.
  name_scores: &'a [AtomicU32],
}

const UNKNOWN: u32 = 0;
const NO_MATCH: u32 = 1;
const SCORE_OFFSET: i32 = 1 << 30;

fn encode(score: Option<i32>) -> u32 {
  score.map_or(NO_MATCH, |s| (s + SCORE_OFFSET) as u32)
}

fn decode(value: u32) -> Option<i32> {
  (value != NO_MATCH).then(|| value as i32 - SCORE_OFFSET)
}

/// `len` zeroed atomics, from zeroed memory the system hands out lazily.
fn zeroed(len: usize) -> Vec<AtomicU32> {
  let mut zeros = std::mem::ManuallyDrop::new(vec![0u32; len]);
  // SAFETY: AtomicU32 has the size, alignment and bit validity of u32; the vec is not used after.
  unsafe { Vec::from_raw_parts(zeros.as_mut_ptr().cast::<AtomicU32>(), zeros.len(), zeros.capacity()) }
}

impl<'a> Query<'a> {
  fn new(
    tree: &'a Tree,
    roots: &'a [Root],
    pattern: &'a Pattern,
    scope: Option<u32>,
    folders: &'a [AtomicU32],
    folder_scores: &'a [AtomicU32],
    name_scores: &'a [AtomicU32],
  ) -> Self {
    let atoms = pattern.atoms();
    Self {
      tree,
      roots,
      pattern,
      atoms,
      scope,
      signatures: atoms
        .iter()
        .map(|atom| {
          let units = atom.units();
          (0..=units.len())
            .map(|p| signature(units[p..].iter().copied()))
            .collect()
        })
        .collect(),
      folders,
      folder_scores,
      name_scores,
    }
  }

  fn is_base(&self, dir: u32) -> bool {
    match self.scope {
      Some(scope) => dir == scope,
      None => self.tree.parent_dir(dir) == NO_PARENT,
    }
  }

  /// Fills `folders` for `dir` and the folders above it that lack it.
  fn folder(&self, dir: u32, chain: &mut Vec<u32>) {
    let tree = &self.tree;
    let n = self.atoms.len();
    let store = |dir: u32, state: &dyn Fn(usize) -> u32| {
      // Atom 0 last: a thread that sees it computed sees the others.
      for a in (0..n).rev() {
        let order = if a == 0 { Ordering::Release } else { Ordering::Relaxed };
        self.folders[dir as usize * n + a].store(state(a), order);
      }
    };
    chain.clear();
    let mut dir = dir;
    loop {
      if self.folders[dir as usize * n].load(Ordering::Acquire) & COMPUTED != 0 {
        break;
      }
      if self.is_base(dir) {
        store(dir, &|_| COMPUTED | IN_SCOPE);
        break;
      }
      let parent = tree.parent_dir(dir);
      if parent == NO_PARENT {
        store(dir, &|_| COMPUTED);
        break;
      }
      chain.push(dir);
      dir = parent;
    }
    while let Some(child) = chain.pop() {
      let parent = dir as usize * n;
      let name = tree.dir_name(child);
      store(child, &|a| {
        let state = self.folders[parent + a].load(Ordering::Relaxed);
        if state & IN_SCOPE == 0 {
          return COMPUTED;
        }
        let atom = self.atoms[a].units();
        // The folder's name, then a slash.
        let mut matched = advance(name, atom, (state & MATCHED) as usize);
        if matched < atom.len() && atom[matched] == u32::from(b'/') {
          matched += 1;
        }
        let named = state & NAMED != 0 || (n > 1 && self.atoms[a].equals(name));
        COMPUTED | IN_SCOPE | if named { NAMED } else { 0 } | matched as u32
      });
      dir = child;
    }
  }

  fn name_score(&self, name: u32, a: usize) -> Option<i32> {
    let slot = &self.name_scores[name as usize * self.atoms.len() + a];
    let known = slot.load(Ordering::Relaxed);
    if known != UNKNOWN {
      return decode(known);
    }
    let names = &self.tree.names;
    let required = self.signatures[a][0];
    let score = if names.signatures[name as usize] & required == required {
      search::name_score(names.get(name), &self.atoms[a])
    } else {
      None
    };
    slot.store(encode(score), Ordering::Relaxed);
    score
  }

  /// The atom's score in the path of `dir`, whose path matches all of it.
  fn folder_score(&self, dir: u32, a: usize) -> i32 {
    let slot = &self.folder_scores[dir as usize * self.atoms.len() + a];
    let known = slot.load(Ordering::Relaxed);
    if known != UNKNOWN {
      return decode(known).unwrap_or(i32::MIN);
    }
    let mut path = String::new();
    self.folder_path(dir, &mut path);
    path.push('/');
    let score = fuzzy::score(&path, &self.atoms[a]);
    debug_assert!(score.is_some(), "{path}");
    slot.store(encode(score), Ordering::Relaxed);
    score.unwrap_or(i32::MIN)
  }

  /// Appends the path of `dir` from the base, and returns the base.
  fn folder_path(&self, dir: u32, path: &mut String) -> u32 {
    let tree = &self.tree;
    let mut chain = Vec::new();
    let mut dir = dir;
    while !self.is_base(dir) {
      chain.push(dir);
      dir = tree.parent_dir(dir);
    }
    for (i, &d) in chain.iter().rev().enumerate() {
      if i > 0 {
        path.push('/');
      }
      path.push_str(tree.dir_name(d));
    }
    dir
  }

  /// Writes the item's path from the base, and returns where its name starts and the base.
  fn path(&self, node: u32, path: &mut String) -> (usize, u32) {
    let tree = &self.tree;
    let node = tree.nodes[node as usize];
    path.clear();
    let base = self.folder_path(node.parent, path);
    if !path.is_empty() {
      path.push('/');
    }
    let name_at = path.len();
    path.push_str(tree.names.get(node.name()));
    (name_at, base)
  }

  /// Checks `work`'s items: the matches go to `hits`, the `k` best are returned, unordered,
  /// with ties and a few more.
  fn scan(&self, work: &Work, hits: &mut Vec<u32>, k: usize) -> Vec<(u64, u32)> {
    let names = &self.tree.names;
    let nodes = &self.tree.nodes;
    let (mut chain, mut path) = (Vec::new(), String::new());
    let mut best: Vec<(u64, u32)> = Vec::new();
    // Below it, k items already rank higher.
    let mut cut = i32::MIN;
    let mut compact_at = k.saturating_mul(2).max(1024);
    let mut check = |node: u32| {
      let Some((mut score, exact)) = self.eval(node, &mut chain) else {
        return;
      };
      hits.push(node);
      if score < cut {
        return;
      }
      if !exact {
        let (name_at, _) = self.path(node, &mut path);
        let found = search::score(&path, name_at, self.pattern);
        debug_assert!(found.is_some(), "{path}");
        score = found.unwrap_or(i32::MIN);
        if score < cut {
          return;
        }
      }
      best.push((rank(score, names.get(nodes[node as usize].name()).len()), node));
      if best.len() >= compact_at {
        keep_best(&mut best, k, |b| b.0);
        cut = best.iter().map(|b| rank_score(b.0)).min().unwrap_or(cut);
        compact_at = best.len().max(k).saturating_mul(2);
      }
    };
    match work {
      Work::All(range) => range.clone().for_each(|node| check(node as u32)),
      Work::Some(slices) => slices.iter().flat_map(|s| s.iter()).for_each(|&node| check(node)),
    }
    best
  }

  /// Whether the item matches, and its score or a bound above it.
  fn eval(&self, node: u32, chain: &mut Vec<u32>) -> Option<(i32, bool)> {
    let tree = &self.tree;
    let item = tree.nodes[node as usize];
    if item.parent == NO_PARENT || item.kind() == Kind::Gone {
      return None;
    }
    let n = self.atoms.len();
    let dir = item.parent as usize;
    if self.folders[dir * n].load(Ordering::Acquire) & COMPUTED == 0 {
      self.folder(item.parent, chain);
    }
    if self.folders[dir * n].load(Ordering::Relaxed) & IN_SCOPE == 0 {
      return None;
    }
    let (mut total, mut exact) = (0, true);
    for (a, atom) in self.atoms.iter().enumerate() {
      let state = self.folders[dir * n + a].load(Ordering::Relaxed);
      let named = state & NAMED != 0;
      let in_name = self.name_score(item.name(), a);
      if let Some(score) = in_name
        && !named
      {
        total += score;
        continue;
      }
      let units = atom.units();
      let matched = (state & MATCHED) as usize;
      let bonus = if named { NAME_BONUS } else { 0 };
      // Mirrors `search::score_atom`: the best of the name and the whole path.
      let in_path = if matched == units.len() {
        Some((self.folder_score(item.parent, a) + bonus, true))
      } else if in_name.is_some() || {
        let required = self.signatures[a][matched];
        tree.names.signatures[item.name() as usize] & required == required
          && advance(tree.names.get(item.name()), units, matched) == units.len()
      } {
        // Across the folders and the name: scored later, if it can make the cut.
        Some((fuzzy::upper_bound(units.len()) + bonus, false))
      } else {
        None
      };
      match (in_name, in_path) {
        (None, None) => return None,
        (Some(score), None) => total += score,
        (None, Some((score, known))) => {
          total += score;
          exact &= known;
        }
        (Some(a), Some((b, known))) => {
          total += a.max(b);
          exact &= known || a >= b;
        }
      }
    }
    Some((total, exact))
  }

  /// The `limit` best of the threads' best, best first, as paths.
  fn best(&self, best: Vec<Vec<(u64, u32)>>, limit: usize) -> Vec<PathBuf> {
    let mut ranked: Vec<(u64, u32)> = best.into_iter().flatten().collect();
    let k = if limit == 0 {
      ranked.len()
    } else {
      limit.min(ranked.len())
    };
    if k == 0 {
      return Vec::new();
    }
    // Then shorter path, then the path.
    keep_best(&mut ranked, k, |r| r.0);
    let mut ranked: Vec<(u64, usize, u32)> = ranked
      .into_iter()
      .map(|(key, node)| (key, self.path_len(node), node))
      .collect();
    keep_best(&mut ranked, k, |r| (r.0, r.1));
    let mut ranked: Vec<(u64, String, usize)> = ranked
      .into_iter()
      .map(|(key, _, node)| {
        let mut path = String::new();
        let (_, base) = self.path(node, &mut path);
        let root = self.roots.iter().position(|r| r.dir == base).unwrap_or(0);
        (key, path, root)
      })
      .collect();
    ranked.sort_unstable_by(|a, b| {
      a.0
        .cmp(&b.0)
        .then(a.1.len().cmp(&b.1.len()))
        .then(a.1.cmp(&b.1))
        .then(a.2.cmp(&b.2))
    });
    ranked.truncate(k);
    let base = self.scope.map(|scope| self.base_path(scope));
    ranked
      .into_iter()
      .map(|(_, path, root)| match &base {
        Some(base) => base.join(path),
        None => self.roots[root].path.join(path),
      })
      .collect()
  }

  /// The length in bytes of the item's path from the base.
  fn path_len(&self, node: u32) -> usize {
    let tree = &self.tree;
    let node = tree.nodes[node as usize];
    let mut len = tree.names.get(node.name()).len();
    let mut dir = node.parent;
    while !self.is_base(dir) {
      len += tree.dir_name(dir).len() + 1;
      dir = tree.parent_dir(dir);
    }
    len
  }

  /// The absolute path of an indexed folder.
  fn base_path(&self, dir: u32) -> PathBuf {
    let tree = &self.tree;
    let mut chain = Vec::new();
    let mut d = dir;
    while tree.parent_dir(d) != NO_PARENT {
      chain.push(tree.dir_name(d));
      d = tree.parent_dir(d);
    }
    let root = self
      .roots
      .iter()
      .find(|r| r.dir == d)
      .map(|r| r.path.clone())
      .unwrap_or_default();
    chain.iter().rev().fold(root, |path, name| path.join(name))
  }
}

/// Keeps the items whose key is among the `k` best, ties at the cut included.
fn keep_best<T, K: Ord>(items: &mut Vec<T>, k: usize, key: impl Fn(&T) -> K) {
  if items.len() > k {
    let (_, cut, _) = items.select_nth_unstable_by_key(k - 1, &key);
    let cut = key(cut);
    items.retain(|item| key(item) <= cut);
  }
}

struct Job {
  dir: PathBuf,
  id: u32,
  device: Option<u64>,
}

struct Queue {
  jobs: Vec<Job>,
  busy: usize,
}

/// Indexes what the jobs' folders hold, and everything under them.
fn walk(tree: &mut Tree, jobs: Vec<Job>, exclusions: &Exclusions) {
  let shared = Mutex::new(std::mem::take(tree));
  let queue = Mutex::new(Queue { jobs, busy: 0 });
  let changed = Condvar::new();
  let workers = thread::available_parallelism().map_or(4, |n| n.get()).min(8);
  thread::scope(|s| {
    for _ in 0..workers {
      s.spawn(|| {
        loop {
          let job = {
            let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
              if let Some(job) = queue.jobs.pop() {
                queue.busy += 1;
                break job;
              }
              if queue.busy == 0 {
                changed.notify_all();
                return;
              }
              queue = changed.wait(queue).unwrap_or_else(|e| e.into_inner());
            }
          };
          let entries = list(&job, exclusions);
          let mut found = Vec::new();
          {
            let mut tree = shared.lock().unwrap_or_else(|e| e.into_inner());
            for (name, kind) in entries {
              tree.add(job.id, &name, kind);
              if kind == Kind::Dir {
                let id = tree.dirs.len() as u32 - 1;
                found.push(Job {
                  dir: job.dir.join(&name),
                  id,
                  device: job.device,
                });
              }
            }
          }
          let mut queue = queue.lock().unwrap_or_else(|e| e.into_inner());
          queue.jobs.extend(found);
          queue.busy -= 1;
          changed.notify_all();
        }
      });
    }
  });
  *tree = shared.into_inner().unwrap_or_else(|e| e.into_inner());
  tree.shrink_to_fit();
}

fn list(job: &Job, exclusions: &Exclusions) -> Vec<(String, Kind)> {
  let Ok(entries) = fs::read_dir(&job.dir) else {
    return Vec::new();
  };
  entries
    .flatten()
    .filter_map(|entry| {
      let name = entry.file_name().to_string_lossy().into_owned();
      if exclusions.excludes(&job.dir, &name) {
        return None;
      }
      let file_type = entry.file_type().ok();
      let kind = if file_type.is_some_and(|t| t.is_dir()) {
        if !search::is_package(&name)
          && search::same_device_as(&entry, job.device)
          && !search::is_data_volume(&job.dir, &name)
          && !exclusions.closes(&job.dir, &name)
        {
          Kind::Dir
        } else {
          Kind::Folder
        }
      } else if file_type.is_some_and(|t| t.is_file()) {
        Kind::File
      } else {
        Kind::Other
      };
      Some((name, kind))
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::events::flags;
  use super::*;
  use crate::search::{Options, Search};

  fn tree(paths: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for path in paths {
      let full = dir.path().join(path);
      if path.ends_with('/') {
        fs::create_dir_all(&full).unwrap();
      } else {
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, "").unwrap();
      }
    }
    dir
  }

  fn exclusions(root: &Path) -> Exclusions {
    Exclusions {
      paths: vec![root.join("Library")],
      ..Exclusions::default()
    }
  }

  fn index(root: &Path) -> Index {
    Index::build(&[root.to_path_buf()], exclusions(root)).unwrap()
  }

  fn search(root: &Path) -> Search {
    let search = Search::start_excluding(root, Options::default(), exclusions(root)).unwrap();
    search.wait();
    search
  }

  fn relative(root: &Path, matches: &Matches) -> Vec<String> {
    matches
      .paths
      .iter()
      .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
      .collect()
  }

  const QUERIES: &[&str] = &[
    "a",
    "re",
    "readme",
    "src",
    "src/",
    "srcindexts",
    "src/index",
    "mainrs",
    "store",
    "huroo store",
    "kinora readme",
    "résumé",
    "resume",
    "app delegate",
    "x",
    "zz",
    "/",
    "s s",
  ];

  const TREE: &[&str] = &[
    "kinora/README.md",
    "kinora/readme-hero.mjs",
    "kinora/src/index.ts",
    "kinora/src/main.rs",
    "other/README.md",
    "huroo/src/store.rs",
    "huroo/crates/huroo-core/src/store.rs",
    "demo/hurry-overflow-stories.mjs",
    "store/task.msgpack",
    "src/store.rs",
    "src/task-store.json",
    "Documents/Re\u{301}sume\u{301}.pdf",
    "Documents/RÉSUMÉ final.pdf",
    "Projects/App/AppDelegate.swift",
    "Projects/App/Sources/app/delegate.swift",
    "Projects/web/node_modules/pkg/readme.md",
    "Projects/web/dist/index.js",
    "Projects/.git/config",
    "Library/Caches/readme.txt",
    "empty/",
    "a/b/c/d/e/f/readme",
    "r/e/a/d/m/e/x.txt",
  ];

  #[test]
  fn gives_what_a_search_gives() {
    let dir = tree(TREE);
    let (index, search) = (index(dir.path()), search(dir.path()));
    assert_eq!(index.len(), search.progress().found);
    for limit in [1, 3, 100, 0] {
      for query in QUERIES {
        assert_eq!(
          relative(dir.path(), &index.matches(query, limit)),
          relative(dir.path(), &search.matches(query, limit)),
          "{query} {limit}"
        );
      }
    }
  }

  #[test]
  fn narrowing_gives_the_same_results_as_a_fresh_query() {
    let dir = tree(TREE);
    let index = index(dir.path());
    for query in [
      "r", "re", "rea", "read", "readme", "readme k", "rea", "s", "sr", "src/", "src/i",
    ] {
      let fresh = Index::build(&[dir.path().to_path_buf()], exclusions(dir.path())).unwrap();
      assert_eq!(index.matches(query, 3), fresh.matches(query, 3), "{query}");
    }
  }

  #[test]
  fn searchers_narrow_apart() {
    let dir = tree(TREE);
    let index = index(dir.path());
    let src = dir.path().join("src");
    let (mut everywhere, mut in_src) = (Searcher::default(), Searcher::default());
    for (a, b) in [("r", "s"), ("re", "s"), ("rea", "sr"), ("read", "m"), ("readme", "ma")] {
      assert_eq!(
        index.matches_with(&mut everywhere, None, a, 3),
        index.matches(a, 3),
        "{a}"
      );
      assert_eq!(
        index.matches_with(&mut in_src, Some(&src), b, 3),
        index.matches_in(&src, b, 3),
        "{b}"
      );
    }
  }

  /// A small generator, so the random trees are the same on every run.
  struct Lcg(u64);

  impl Lcg {
    fn next(&mut self, below: usize) -> usize {
      self.0 = self
        .0
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
      ((self.0 >> 33) % below as u64) as usize
    }

    fn word(&mut self, alphabet: &[&str], max: usize) -> String {
      (0..1 + self.next(max))
        .map(|_| alphabet[self.next(alphabet.len())])
        .collect()
    }
  }

  #[test]
  fn ranks_random_trees_like_a_search() {
    let alphabet = ["a", "b", "r", "e", "A", "B", ".", "-", "_", " ", "é", "1"];
    let mut rng = Lcg(7);
    for _ in 0..4 {
      let mut paths = Vec::new();
      for _ in 0..300 {
        let depth = 1 + rng.next(5);
        let parts: Vec<String> = (0..depth).map(|_| rng.word(&alphabet, 4)).collect();
        let parts: Vec<String> = parts
          .into_iter()
          .map(|p| if p.starts_with('.') { format!("x{p}") } else { p })
          .collect();
        paths.push(parts.join("/"));
      }
      // A file can't also be a folder: keep the first of each.
      let dir = tempfile::tempdir().unwrap();
      for path in &paths {
        let full = dir.path().join(path);
        if fs::create_dir_all(full.parent().unwrap()).is_ok() && !full.exists() {
          let _ = fs::write(&full, "");
        }
      }
      let (index, search) = (index(dir.path()), search(dir.path()));
      assert_eq!(index.len(), search.progress().found);
      for _ in 0..150 {
        let query = match rng.next(3) {
          0 => rng.word(&alphabet, 3),
          1 => format!("{} {}", rng.word(&alphabet, 2), rng.word(&alphabet, 2)),
          _ => rng.word(&["a", "b", "r", "e", "/", "ab", "re"], 4),
        };
        for limit in [1, 5, 50] {
          assert_eq!(
            index.matches(&query, limit),
            search.matches(&query, limit),
            "{query:?} {limit}"
          );
        }
      }
    }
  }

  #[test]
  fn leaves_out_the_exclusions() {
    let dir = tree(&[
      ".git/config",
      "web/node_modules/pkg/config.js",
      "web/target/config",
      "Library/Preferences/config.plist",
      "Documents/Library/config.txt",
      "Huroo.app/Contents/Info.plist",
      "config.yml",
    ]);
    let index = index(dir.path());
    assert_eq!(
      relative(dir.path(), &index.matches("config", 10)),
      ["config.yml", "Documents/Library/config.txt"]
    );
    if cfg!(target_os = "macos") {
      assert_eq!(relative(dir.path(), &index.matches("huroo", 10)), ["Huroo.app"]);
    } else {
      assert_eq!(index.matches("huroo", 10).total, 3);
    }
    assert!(index.matches("node_modules", 10).paths.is_empty());
  }

  #[test]
  fn keeps_closed_folders_without_entering_them() {
    let dir = tree(&["Documents/report.txt", "Desktop/report.md", "report.csv"]);
    let root = dir.path();
    let exclusions = Exclusions {
      closed: vec![root.join("Documents")],
      ..exclusions(root)
    };
    let index = Index::build(&[root.to_path_buf()], exclusions.clone()).unwrap();
    assert_eq!(
      relative(root, &index.matches("report", 10)),
      ["Desktop/report.md", "report.csv"]
    );
    assert_eq!(relative(root, &index.matches("documents", 10)), ["Documents"]);
    let search = Search::start_excluding(root, Options::default(), exclusions).unwrap();
    search.wait();
    assert_eq!(index.matches("report", 10), search.matches("report", 10));
    assert!(!index.covers(root));
    assert_eq!(index.closed_under(root), Some(vec![root.join("Documents")]));
    assert_eq!(index.closed_under(&root.join("Documents")), None);
    assert_eq!(index.closed_under(&root.join("Desktop")), Some(vec![]));
    assert!(!index.covers(&root.join("Documents")));
    assert!(index.covers(&root.join("Desktop")));
    assert!(!index.covers(&root.join("nowhere")));
    fs::write(root.join("Documents/new report.txt"), "").unwrap();
    index.apply(&[
      Event::new(root.join("Documents/new report.txt"), 0),
      Event::new(root.join("Documents"), flags::MUST_SCAN_SUB_DIRS),
    ]);
    assert_eq!(index.matches("report", 10).total, 2);
    let file = root.join("Library/index.bin");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    index.save(&file).unwrap();
    assert_eq!(Index::load(&file).unwrap().exclusions(), index.exclusions());
  }

  #[test]
  fn scoped_queries_rank_like_a_search_started_there() {
    let dir = tree(TREE);
    let index = index(dir.path());
    for folder in ["kinora", "Projects", "Projects/App", "huroo/crates", "empty", ""] {
      let root = dir.path().join(folder);
      let search = Search::start_excluding(&root, Options::default(), exclusions(dir.path())).unwrap();
      search.wait();
      for query in QUERIES {
        assert_eq!(
          index.matches_in(&root, query, 10),
          search.matches(query, 10),
          "{folder} {query}"
        );
      }
    }
    assert_eq!(index.matches_in(&dir.path().join("nowhere"), "a", 10).total, 0);
    assert_eq!(index.matches_in(&dir.path().join("Library"), "a", 10).total, 0);
    // Narrowing across scopes starts over.
    assert_eq!(index.matches_in(&dir.path().join("kinora"), "re", 10).total, 3);
    assert_eq!(index.matches("rea", 10), search(dir.path()).matches("rea", 10));
  }

  #[test]
  fn indexes_several_roots() {
    let (one, two) = (tree(&["notes.md", "a/notes.txt"]), tree(&["notes.md", "b/other.md"]));
    let roots = [one.path().to_path_buf(), two.path().to_path_buf()];
    let index = Index::build(&roots, Exclusions::default()).unwrap();
    assert_eq!(index.len(), 6);
    let matches = index.matches("notes", 10);
    assert_eq!(matches.total, 3);
    // Equal paths come in the order of the roots.
    assert_eq!(
      matches.paths[..2],
      [one.path().join("notes.md"), two.path().join("notes.md")]
    );
    assert_eq!(matches.paths[2], one.path().join("a/notes.txt"));
    assert_eq!(
      index.matches_in(&two.path().join("b"), "md", 10).paths,
      [two.path().join("b/other.md")]
    );
  }

  #[test]
  fn rescan_brings_a_folder_up_to_date() {
    let dir = tree(TREE);
    let index = index(dir.path());
    index.matches("store", 10);
    fs::remove_dir_all(dir.path().join("huroo")).unwrap();
    fs::create_dir_all(dir.path().join("kinora/src/store")).unwrap();
    fs::write(dir.path().join("kinora/src/store/store.ts"), "").unwrap();
    fs::write(dir.path().join("src/store.ts"), "").unwrap();
    index.rescan(dir.path()).unwrap();
    let search = search(dir.path());
    assert_eq!(index.len(), search.progress().found);
    for query in QUERIES {
      assert_eq!(index.matches(query, 10), search.matches(query, 10), "{query}");
    }
    fs::remove_dir_all(dir.path().join("kinora/src")).unwrap();
    index.rescan(&dir.path().join("kinora")).unwrap();
    let search = self::search(dir.path());
    assert_eq!(index.len(), search.progress().found);
    assert_eq!(index.matches("src", 10), search.matches("src", 10));
    assert!(index.rescan(&dir.path().join("kinora/src")).is_ok());
    assert!(index.rescan(&dir.path().join("Projects/web/node_modules")).is_err());
    assert!(index.rescan(Path::new("/nowhere")).is_err());
  }

  /// Whether the index holds what a search finds now, ranked the same.
  fn same_as_search(index: &Index, root: &Path) -> Result<(), String> {
    let search = search(root);
    if index.len() != search.progress().found {
      return Err(format!(
        "{} items, the search finds {}",
        index.len(),
        search.progress().found
      ));
    }
    for query in QUERIES
      .iter()
      .chain(&["new", "shop", "source", "notes", "late", "burst", "f1"])
    {
      let (indexed, found) = (index.matches(query, 0), search.matches(query, 0));
      if indexed != found {
        return Err(format!(
          "{query}: {:?} != {:?}",
          relative(root, &indexed),
          relative(root, &found)
        ));
      }
    }
    Ok(())
  }

  fn events(root: &Path, paths: &[&str]) -> Vec<Event> {
    paths.iter().map(|p| Event::new(root.join(p), 0)).collect()
  }

  #[test]
  fn applies_what_events_name() {
    let dir = tree(TREE);
    let root = dir.path();
    let index = index(root);
    fs::write(root.join("kinora/new-store.ts"), "").unwrap();
    fs::create_dir_all(root.join("fresh/deep/a")).unwrap();
    fs::write(root.join("fresh/deep/a/notes.md"), "").unwrap();
    fs::remove_file(root.join("other/README.md")).unwrap();
    fs::remove_dir_all(root.join("huroo")).unwrap();
    fs::rename(root.join("src/store.rs"), root.join("src/shop.rs")).unwrap();
    fs::rename(root.join("kinora/src"), root.join("kinora/source")).unwrap();
    fs::rename(
      root.join("demo/hurry-overflow-stories.mjs"),
      root.join("store/hurry-overflow-stories.mjs"),
    )
    .unwrap();
    fs::remove_dir(root.join("empty")).unwrap();
    fs::write(root.join("empty"), "").unwrap();
    fs::create_dir_all(root.join("Projects/web/node_modules/x")).unwrap();
    fs::write(root.join("Projects/web/node_modules/x/new.md"), "").unwrap();
    fs::create_dir_all(root.join("late/a")).unwrap();
    fs::write(root.join("late/a/b.txt"), "").unwrap();
    let batch = events(
      root,
      &[
        "fresh/deep/a/notes.md",
        "kinora/new-store.ts",
        "fresh",
        "fresh/deep",
        "fresh/deep/a",
        "other/README.md",
        "huroo/src/store.rs",
        "huroo",
        "src/store.rs",
        "src/shop.rs",
        "kinora/src",
        "kinora/source",
        "kinora/source/index.ts",
        "demo/hurry-overflow-stories.mjs",
        "store/hurry-overflow-stories.mjs",
        "empty",
        "Projects/web/node_modules/x/new.md",
        "Projects/.git/config",
        // Its folders have no events of their own.
        "late/a/b.txt",
        "../elsewhere.txt",
      ],
    );
    index.apply(&batch);
    same_as_search(&index, root).unwrap();
    // Events already applied change nothing.
    index.apply(&batch);
    same_as_search(&index, root).unwrap();
  }

  #[test]
  fn applies_bursts_in_one_folder() {
    let dir = tree(TREE);
    let root = dir.path();
    let index = index(root);
    fs::create_dir(root.join("burst")).unwrap();
    let names: Vec<String> = (0..3000).map(|i| format!("burst/f{i}.txt")).collect();
    for name in &names {
      fs::write(root.join(name), "").unwrap();
    }
    let created: Vec<&str> = std::iter::once("burst")
      .chain(names.iter().map(String::as_str))
      .collect();
    for batch in events(root, &created).chunks(500) {
      index.apply(batch);
    }
    same_as_search(&index, root).unwrap();
    for name in names.iter().step_by(2) {
      fs::remove_file(root.join(name)).unwrap();
    }
    index.apply(&events(root, &names.iter().map(String::as_str).collect::<Vec<_>>()));
    same_as_search(&index, root).unwrap();
    assert_eq!(index.matches("burst f", 0).total, 1500);
  }

  #[test]
  fn rescans_what_events_lost() {
    let dir = tree(TREE);
    let root = dir.path();
    let index = index(root);
    fs::create_dir_all(root.join("kinora/src/lib")).unwrap();
    fs::write(root.join("kinora/src/lib/shop.rs"), "").unwrap();
    fs::remove_file(root.join("kinora/README.md")).unwrap();
    index.apply(&[Event::new(root.join("kinora"), flags::MUST_SCAN_SUB_DIRS)]);
    same_as_search(&index, root).unwrap();
    fs::write(root.join("Projects/notes.txt"), "").unwrap();
    fs::remove_dir_all(root.join("Projects/App")).unwrap();
    index.apply(&[Event::new(root.join("Projects/notes.txt"), flags::KERNEL_DROPPED)]);
    same_as_search(&index, root).unwrap();

    // A root removed, then made again.
    let inner = root.join("Documents");
    let documents = Index::build(std::slice::from_ref(&inner), exclusions(root)).unwrap();
    assert_eq!(documents.len(), 2);
    fs::remove_dir_all(&inner).unwrap();
    documents.apply(&[Event::new(&inner, flags::ROOT_CHANGED)]);
    assert_eq!(documents.len(), 0);
    fs::create_dir(&inner).unwrap();
    fs::write(inner.join("notes.md"), "").unwrap();
    documents.apply(&[Event::new(root, flags::ROOT_CHANGED)]);
    assert_eq!(documents.matches("notes", 10).paths, [inner.join("notes.md")]);
  }

  #[test]
  fn snapshots_round_trip() {
    let dir = tree(TREE);
    let root = dir.path();
    let index = index(root);
    // Removed folders and names no item uses any more are left out.
    fs::remove_dir_all(root.join("Projects")).unwrap();
    index.apply(&events(root, &["Projects"]));
    let file = root.join("Library/index.bin");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let size = index.save(&file).unwrap();
    assert_eq!(fs::metadata(&file).unwrap().len(), size);
    let loaded = Index::load(&file).unwrap();
    assert_eq!(loaded.roots(), index.roots());
    assert_eq!(loaded.exclusions(), index.exclusions());
    assert_eq!(loaded.last_event_id(), index.last_event_id());
    assert!(loaded.heap_size().unique_names < index.heap_size().unique_names);
    assert!(loaded.heap_size().folders < index.heap_size().folders);
    same_as_search(&loaded, root).unwrap();
    // It keeps following changes.
    fs::write(root.join("kinora/new.md"), "").unwrap();
    loaded.apply(&events(root, &["kinora/new.md"]));
    same_as_search(&loaded, root).unwrap();

    let mut bytes = fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 1;
    fs::write(&file, &bytes).unwrap();
    assert_eq!(
      Index::load(&file).err().map(|e| e.kind()),
      Some(io::ErrorKind::InvalidData)
    );
    fs::write(&file, b"not an index").unwrap();
    assert!(Index::load(&file).is_err());
  }

  #[test]
  fn queries_run_while_updates_apply() {
    let dir = tree(TREE);
    let root = dir.path().to_path_buf();
    let index = std::sync::Arc::new(index(&root));
    let writer = {
      let (index, root) = (index.clone(), root.clone());
      thread::spawn(move || {
        for i in 0..100 {
          let path = root.join(format!("kinora/churn{}", i % 7));
          if i % 2 == 0 {
            fs::create_dir_all(path.join("inner")).unwrap();
            fs::write(path.join("inner/readme.md"), "").unwrap();
          } else {
            let _ = fs::remove_dir_all(&path);
          }
          index.apply(&[Event::new(&path, 0)]);
        }
      })
    };
    while !writer.is_finished() {
      for query in ["r", "re", "readme", "kinora readme"] {
        let found = index.matches(query, 20);
        assert!(found.paths.len() <= found.total);
      }
    }
    writer.join().unwrap();
    same_as_search(&index, &root).unwrap();
  }

  #[cfg(target_os = "macos")]
  fn converges(index: &Index, root: &Path) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
      match same_as_search(index, root) {
        Err(e) if std::time::Instant::now() < deadline => {
          let _ = e;
          thread::sleep(std::time::Duration::from_millis(100));
        }
        result => return result,
      }
    }
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn follows_fsevents() {
    let dir = tree(TREE);
    // FSEvents reports real paths: /private/var, not /var.
    let root = dir.path().canonicalize().unwrap();
    let index = std::sync::Arc::new(Index::build(std::slice::from_ref(&root), exclusions(&root)).unwrap());
    let watcher = index.watch().unwrap();
    assert!(watcher.wait_caught_up(std::time::Duration::from_secs(15)));
    fs::write(root.join("kinora/new-store.ts"), "").unwrap();
    fs::create_dir_all(root.join("fresh/deep")).unwrap();
    fs::write(root.join("fresh/deep/notes.md"), "").unwrap();
    fs::rename(root.join("kinora/src"), root.join("kinora/source")).unwrap();
    fs::rename(root.join("src/store.rs"), root.join("store/shop.rs")).unwrap();
    fs::remove_dir_all(root.join("huroo")).unwrap();
    converges(&index, &root).unwrap();
    assert!(index.last_event_id() > 0);
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn catches_up_on_what_changed_while_not_watching() {
    let dir = tree(TREE);
    let root = dir.path().canonicalize().unwrap();
    let file = root.join("Library/index.bin");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    Index::build(std::slice::from_ref(&root), exclusions(&root))
      .unwrap()
      .save(&file)
      .unwrap();
    fs::write(root.join("kinora/new-store.ts"), "").unwrap();
    fs::rename(root.join("kinora/src"), root.join("kinora/source")).unwrap();
    fs::remove_dir_all(root.join("huroo")).unwrap();
    fs::create_dir_all(root.join("late/a")).unwrap();
    fs::write(root.join("late/a/b.txt"), "").unwrap();
    let index = std::sync::Arc::new(Index::load(&file).unwrap());
    let watcher = index.watch().unwrap();
    assert!(watcher.wait_caught_up(std::time::Duration::from_secs(15)));
    converges(&index, &root).unwrap();
  }
}
