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

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;

use crate::fuzzy::{self, Atom, Pattern};
use crate::search::{self, Matches, NAME_BONUS, NOISE};

/// What the index leaves out entirely, with everything under it. Package contents (.app...) and
/// other volumes are never entered either, but the package or the mount point itself is kept.
#[derive(Debug, Clone)]
pub struct Exclusions {
  /// Folders left out by path.
  pub paths: Vec<PathBuf>,
  /// Items left out by name, wherever they are.
  pub names: Vec<String>,
  /// Items whose name starts with a dot.
  pub hidden: bool,
}

impl Default for Exclusions {
  fn default() -> Self {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut paths: Vec<PathBuf> = home.map(|home| home.join("Library")).into_iter().collect();
    if cfg!(target_os = "macos") {
      // The data volume again, through the firmlinks that put it under `/`.
      paths.push("/System/Volumes/Data".into());
    }
    Self {
      paths,
      names: NOISE.iter().map(|name| (*name).to_owned()).collect(),
      hidden: true,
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
  // FxHash over 8-byte words, then murmur3's finalizer to spread it to the low bits.
  let mut h: u64 = text.len() as u64;
  let (words, rest) = text.as_bytes().as_chunks::<8>();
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

/// The nodes and names, what the walk fills.
#[derive(Default)]
struct Tree {
  nodes: Vec<Node>,
  /// The node of each folder the walk entered, by dir id; a parent's id is below its children's.
  dirs: Vec<u32>,
  names: Names,
  /// Items, roots and removed ones aside.
  live: usize,
  /// Removed nodes, reused by the next ones.
  free: Vec<u32>,
}

impl Tree {
  fn push(&mut self, parent: u32, name: &str, kind: Kind) -> u32 {
    let node = Node {
      parent,
      name: (self.names.intern(name) << KIND_BITS) | kind as u32,
    };
    if parent != NO_PARENT {
      self.live += 1;
    }
    match self.free.pop() {
      Some(id) => {
        self.nodes[id as usize] = node;
        id
      }
      None => {
        self.nodes.push(node);
        self.nodes.len() as u32 - 1
      }
    }
  }

  fn parent_dir(&self, dir: u32) -> u32 {
    self.nodes[self.dirs[dir as usize] as usize].parent
  }

  fn dir_name(&self, dir: u32) -> &str {
    self.names.get(self.nodes[self.dirs[dir as usize] as usize].name())
  }
}

/// Everything under some folders, minus the exclusions.
pub struct Index {
  roots: Vec<(PathBuf, u32)>,
  tree: Tree,
  exclusions: Exclusions,
  state: Mutex<State>,
}

/// What a query leaves to the next: its matches, and its buffers so typing allocates nothing.
#[derive(Default)]
struct State {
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

impl Index {
  /// Walks `roots` in parallel and indexes what they hold.
  pub fn build(roots: &[PathBuf], exclusions: Exclusions) -> io::Result<Self> {
    let mut tree = Tree::default();
    let mut jobs = Vec::new();
    let mut indexed = Vec::new();
    for root in roots {
      let metadata = fs::metadata(root)?;
      if !metadata.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a folder"));
      }
      let node = tree.push(NO_PARENT, &root.to_string_lossy(), Kind::Dir);
      let id = tree.dirs.len() as u32;
      tree.dirs.push(node);
      indexed.push((root.clone(), id));
      jobs.push(Job {
        dir: root.clone(),
        id,
        device: search::device(&metadata),
      });
    }
    walk(&mut tree, jobs, &exclusions);
    Ok(Self {
      roots: indexed,
      tree,
      exclusions,
      state: Mutex::default(),
    })
  }

  /// How many items it holds.
  pub fn len(&self) -> usize {
    self.tree.live
  }

  pub fn is_empty(&self) -> bool {
    self.tree.live == 0
  }

  pub fn heap_size(&self) -> HeapSize {
    HeapSize {
      nodes: self.tree.nodes.capacity() * std::mem::size_of::<Node>()
        + self.tree.free.capacity() * 4
        + self.roots.iter().map(|(p, _)| p.capacity() + 32).sum::<usize>(),
      dirs: self.tree.dirs.capacity() * 4,
      names: self.tree.names.heap_size(),
      queries: {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let lists = state.last.iter().flat_map(|l| &l.hits).chain(&state.spare);
        lists.map(|l| l.capacity() * 4).sum::<usize>()
          + (state.folders.capacity() + state.folder_scores.capacity() + state.name_scores.capacity()) * 4
      },
      unique_names: self.tree.names.ends.len(),
      folders: self.tree.dirs.len(),
    }
  }

  /// The `limit` best matches for `query`, everything indexed; 0 keeps them all.
  pub fn matches(&self, query: &str, limit: usize) -> Matches {
    self.search(query, limit, None)
  }

  /// The `limit` best matches for `query` under `folder`, ranked like a search started there.
  pub fn matches_in(&self, folder: &Path, query: &str, limit: usize) -> Matches {
    match self.dir_at(folder) {
      Some(dir) => self.search(query, limit, Some(dir)),
      None => Matches {
        paths: Vec::new(),
        total: 0,
      },
    }
  }

  /// Reads `folder` again, with everything under it: what changed there since is up to date.
  pub fn rescan(&mut self, folder: &Path) -> io::Result<()> {
    let dir = self
      .dir_at(folder)
      .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not indexed"))?;
    let tree = &mut self.tree;
    let mut under = vec![false; tree.dirs.len()];
    under[dir as usize] = true;
    for other in dir as usize + 1..tree.dirs.len() {
      let parent = if tree.dirs[other] == NO_PARENT {
        NO_PARENT
      } else {
        tree.parent_dir(other as u32)
      };
      under[other] = parent != NO_PARENT && under[parent as usize];
    }
    for (id, node) in tree.nodes.iter_mut().enumerate() {
      if node.parent != NO_PARENT && node.kind() != Kind::Gone && under[node.parent as usize] {
        node.name = (node.name & !((1 << KIND_BITS) - 1)) | Kind::Gone as u32;
        tree.live -= 1;
        tree.free.push(id as u32);
      }
    }
    for (other, node) in tree.dirs.iter_mut().enumerate().skip(dir as usize + 1) {
      if under[other] {
        *node = NO_PARENT;
      }
    }
    // Reused slots must keep children after their parents, which only fresh ids do for dirs:
    // dir ids are never reused, node slots are.
    let device = search::device(&fs::metadata(folder)?);
    walk(
      tree,
      vec![Job {
        dir: folder.to_path_buf(),
        id: dir,
        device,
      }],
      &self.exclusions,
    );
    self.state.get_mut().unwrap_or_else(|e| e.into_inner()).last = None;
    Ok(())
  }

  /// The dir id of an indexed folder.
  fn dir_at(&self, folder: &Path) -> Option<u32> {
    let (root_dir, relative) = self
      .roots
      .iter()
      .filter_map(|(root, id)| Some((root.as_os_str().len(), *id, folder.strip_prefix(root).ok()?)))
      .max_by_key(|found| found.0)
      .map(|(_, id, relative)| (id, relative))?;
    let names: Vec<u32> = relative
      .iter()
      .map(|c| self.tree.names.find(&c.to_string_lossy()))
      .collect::<Option<_>>()?;
    let Some(&last) = names.last() else {
      return Some(root_dir);
    };
    let tree = &self.tree;
    let is_it = |node: &Node| {
      if node.kind() != Kind::Dir || node.name() != last {
        return false;
      }
      let mut parent = node.parent;
      for &name in names.iter().rev().skip(1) {
        if parent == NO_PARENT || tree.nodes[tree.dirs[parent as usize] as usize].name() != name {
          return false;
        }
        parent = tree.parent_dir(parent);
      }
      parent == root_dir
    };
    let node = tree.nodes.iter().position(is_it)? as u32;
    tree.dirs.iter().position(|&n| n == node).map(|d| d as u32)
  }

  fn search(&self, query: &str, limit: usize, scope: Option<u32>) -> Matches {
    let pattern = Pattern::new(query);
    if pattern.is_empty() {
      return Matches {
        paths: Vec::new(),
        total: 0,
      };
    }
    let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
    let State {
      last,
      spare,
      folders,
      folder_scores,
      name_scores,
    } = &mut *state;
    let previous = match last.take() {
      Some(previous) if previous.scope == scope && query.starts_with(&previous.query) => Some(previous.hits),
      Some(previous) => {
        spare.extend(previous.hits);
        None
      }
      None => None,
    };
    let n = pattern.atoms().len();
    reset(folders, self.tree.dirs.len() * n);
    reset(folder_scores, self.tree.dirs.len() * n);
    reset(name_scores, self.tree.names.ends.len() * n);
    let q = Query::new(self, &pattern, scope, folders, folder_scores, name_scores);
    let count = previous
      .as_ref()
      .map_or(self.tree.nodes.len(), |p| p.iter().map(Vec::len).sum());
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
      hits,
    });
    Matches {
      paths: q.best(best, limit),
      total,
    }
  }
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
  index: &'a Index,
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
    index: &'a Index,
    pattern: &'a Pattern,
    scope: Option<u32>,
    folders: &'a [AtomicU32],
    folder_scores: &'a [AtomicU32],
    name_scores: &'a [AtomicU32],
  ) -> Self {
    let atoms = pattern.atoms();
    Self {
      index,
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
      None => self.index.tree.parent_dir(dir) == NO_PARENT,
    }
  }

  /// Fills `folders` for `dir` and the folders above it that lack it.
  fn folder(&self, dir: u32, chain: &mut Vec<u32>) {
    let tree = &self.index.tree;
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
    let names = &self.index.tree.names;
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
    let tree = &self.index.tree;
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
    let tree = &self.index.tree;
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
    let names = &self.index.tree.names;
    let nodes = &self.index.tree.nodes;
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
    let tree = &self.index.tree;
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
        let root = self.index.roots.iter().position(|r| r.1 == base).unwrap_or(0);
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
        None => self.index.roots[root].0.join(path),
      })
      .collect()
  }

  /// The length in bytes of the item's path from the base.
  fn path_len(&self, node: u32) -> usize {
    let tree = &self.index.tree;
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
    let tree = &self.index.tree;
    let mut chain = Vec::new();
    let mut d = dir;
    while tree.parent_dir(d) != NO_PARENT {
      chain.push(tree.dir_name(d));
      d = tree.parent_dir(d);
    }
    let root = self
      .index
      .roots
      .iter()
      .find(|r| r.1 == d)
      .map(|r| r.0.clone())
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
              let node = tree.push(job.id, &name, kind);
              if kind == Kind::Dir {
                let id = tree.dirs.len() as u32;
                tree.dirs.push(node);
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
  tree.nodes.shrink_to_fit();
  tree.dirs.shrink_to_fit();
  tree.names.shrink_to_fit();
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
        if !search::is_package(&name) && search::same_device_as(&entry, job.device) {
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
    "furet store",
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
    "furet/src/store.rs",
    "furet/crates/furet-core/src/store.rs",
    "demo/failure-stories.mjs",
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
      "Furet.app/Contents/Info.plist",
      "config.yml",
    ]);
    let index = index(dir.path());
    assert_eq!(
      relative(dir.path(), &index.matches("config", 10)),
      ["config.yml", "Documents/Library/config.txt"]
    );
    if cfg!(target_os = "macos") {
      assert_eq!(relative(dir.path(), &index.matches("furet", 10)), ["Furet.app"]);
    } else {
      assert_eq!(index.matches("furet", 10).total, 3);
    }
    assert!(index.matches("node_modules", 10).paths.is_empty());
  }

  #[test]
  fn scoped_queries_rank_like_a_search_started_there() {
    let dir = tree(TREE);
    let index = index(dir.path());
    for folder in ["kinora", "Projects", "Projects/App", "furet/crates", "empty", ""] {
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
    let mut index = index(dir.path());
    index.matches("store", 10);
    fs::remove_dir_all(dir.path().join("furet")).unwrap();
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
    assert!(index.rescan(&dir.path().join("kinora/src")).is_err());
  }
}
