//! Writing an index to a file and reading it back, with the last event applied, so that a launch
//! replays the events since instead of walking everything again.
//!
//! Little-endian, versioned: magic, version, last event id, the events' volume, the roots, the
//! exclusions, the names (their text and ends), the folders (their nodes), the nodes (parent
//! folder and name with kind), then a hash of all that. Removed nodes and folders and names no
//! item uses are left out, so loading gives a compact tree; lookups are rebuilt.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use super::{Exclusions, Index, KIND_BITS, Kind, NO_PARENT, NONE, Names, Node, Root, Tree, hash_bytes};
use crate::search;

const MAGIC: &[u8; 8] = b"FURETIDX";
const VERSION: u32 = 2;

impl Index {
  /// Writes the index to `path` atomically, and returns its size in bytes.
  pub fn save(&self, path: &Path) -> io::Result<u64> {
    // No update half applied, and the event id matches the tree.
    let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = self.encode();
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    let mut file = fs::File::create(&temporary)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    Ok(bytes.len() as u64)
  }

  fn encode(&self) -> Vec<u8> {
    let tree = self.read();
    let mut out = Out(Vec::with_capacity(tree.nodes.len() * 8 + tree.names.text.len() * 2));
    out.0.extend_from_slice(MAGIC);
    out.u32(VERSION);
    out.u64(self.last_event_id.load(Ordering::Acquire));
    out
      .0
      .extend_from_slice(&*self.volume.lock().unwrap_or_else(|e| e.into_inner()));
    out.u32(self.roots.len() as u32);
    for root in &self.roots {
      out.str(&root.path.to_string_lossy());
    }
    out.u32(u32::from(self.exclusions.hidden));
    out.u32(self.exclusions.paths.len() as u32);
    for path in &self.exclusions.paths {
      out.str(&path.to_string_lossy());
    }
    out.u32(self.exclusions.names.len() as u32);
    for name in &self.exclusions.names {
      out.str(name);
    }
    out.u32(self.exclusions.closed.len() as u32);
    for path in &self.exclusions.closed {
      out.str(&path.to_string_lossy());
    }
    // New ids for what's left, in the same order: parents stay before their children.
    const USED: u32 = NONE - 1;
    let mut nodes = vec![NONE; tree.nodes.len()];
    let mut names = vec![NONE; tree.names.ends.len()];
    let mut count = 0;
    for (id, node) in tree.nodes.iter().enumerate() {
      if node.kind() != Kind::Gone {
        nodes[id] = count;
        count += 1;
        names[node.name() as usize] = USED;
      }
    }
    let mut kept = 0;
    let mut text = String::new();
    let mut ends = Vec::new();
    for (id, new) in names.iter_mut().enumerate() {
      if *new == USED {
        *new = kept;
        kept += 1;
        text.push_str(tree.names.get(id as u32));
        ends.push(text.len() as u32);
      }
    }
    let mut dirs = vec![NONE; tree.dirs.len()];
    let mut live_dirs = Vec::new();
    for (id, &node) in tree.dirs.iter().enumerate() {
      if node != NO_PARENT {
        dirs[id] = live_dirs.len() as u32;
        live_dirs.push(nodes[node as usize]);
      }
    }
    out.u32(kept);
    out.str(&text);
    ends.iter().for_each(|&end| out.u32(end));
    out.u32(live_dirs.len() as u32);
    live_dirs.iter().for_each(|&node| out.u32(node));
    out.u32(count);
    for node in tree.nodes.iter().filter(|n| n.kind() != Kind::Gone) {
      let parent = if node.parent == NO_PARENT {
        NO_PARENT
      } else {
        dirs[node.parent as usize]
      };
      out.u32(parent);
      out.u32((names[node.name() as usize] << KIND_BITS) | node.kind() as u32);
    }
    let check = hash_bytes(&out.0);
    out.u64(check);
    out.0
  }

  /// Reads an index `save` wrote. Its roots must still be folders.
  pub fn load(path: &Path) -> io::Result<Self> {
    let bytes = fs::read(path)?;
    let invalid = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("index snapshot: {what}"));
    if bytes.len() < MAGIC.len() + 12 || &bytes[..MAGIC.len()] != MAGIC {
      return Err(invalid("not one"));
    }
    let (body, check) = bytes.split_at(bytes.len() - 8);
    if hash_bytes(body) != u64::from_le_bytes(check.try_into().map_err(|_| invalid("truncated"))?) {
      return Err(invalid("damaged"));
    }
    let mut input = In {
      bytes: body,
      at: MAGIC.len(),
    };
    let version = input.u32()?;
    if version != VERSION {
      return Err(invalid(&format!("version {version}, not {VERSION}")));
    }
    let event_id = input.u64()?;
    let volume: [u8; 16] = input.take(16)?.try_into().map_err(|_| invalid("volume"))?;
    let roots: Vec<PathBuf> = (0..input.u32()?)
      .map(|_| input.str().map(PathBuf::from))
      .collect::<io::Result<_>>()?;
    let hidden = input.u32()? != 0;
    let paths = (0..input.u32()?)
      .map(|_| input.str().map(PathBuf::from))
      .collect::<io::Result<_>>()?;
    let names = (0..input.u32()?).map(|_| input.str()).collect::<io::Result<_>>()?;
    let closed = (0..input.u32()?)
      .map(|_| input.str().map(PathBuf::from))
      .collect::<io::Result<_>>()?;
    let exclusions = Exclusions {
      paths,
      names,
      hidden,
      closed,
    };

    let name_count = input.u32()? as usize;
    let text = input.str()?;
    let ends = input.u32s(name_count)?;
    if ends.windows(2).any(|w| w[0] > w[1])
      || ends.last().is_some_and(|&e| e as usize != text.len())
      || ends.iter().any(|&e| !text.is_char_boundary(e as usize))
    {
      return Err(invalid("names"));
    }
    let dir_count = input.u32()? as usize;
    let dirs = input.u32s(dir_count)?;
    let node_count = input.u32()? as usize;
    let raw = input.u32s(node_count.saturating_mul(2))?;
    let nodes: Vec<Node> = raw
      .as_chunks::<2>()
      .0
      .iter()
      .map(|&[parent, name]| Node { parent, name })
      .collect();
    let valid = nodes
      .iter()
      .all(|n| (n.parent == NO_PARENT || (n.parent as usize) < dir_count) && (n.name() as usize) < name_count)
      && dirs
        .iter()
        .all(|&d| (d as usize) < node_count && nodes[d as usize].kind() == Kind::Dir)
      && dirs.len() >= roots.len();
    if !valid {
      return Err(invalid("nodes"));
    }

    let mut tree = Tree {
      names: Names::from_parts(text, ends),
      next: vec![NONE; nodes.len()],
      first_child: vec![NONE; dirs.len()],
      ..Tree::default()
    };
    for (id, &node) in dirs.iter().enumerate() {
      tree.dir_ids.insert(node, id as u32);
    }
    for (id, node) in nodes.iter().enumerate() {
      if node.parent != NO_PARENT {
        tree.live += 1;
        tree.next[id] = tree.first_child[node.parent as usize];
        tree.first_child[node.parent as usize] = id as u32;
      }
    }
    tree.nodes = nodes;
    tree.dirs = dirs;
    let roots = roots
      .into_iter()
      .enumerate()
      .map(|(dir, path)| {
        let metadata = fs::metadata(&path)?;
        Ok(Root {
          device: search::device(&metadata),
          path,
          dir: dir as u32,
        })
      })
      .collect::<io::Result<_>>()?;
    Ok(Self::with(roots, exclusions, tree, event_id, volume))
  }
}

struct Out(Vec<u8>);

impl Out {
  fn u32(&mut self, value: u32) {
    self.0.extend_from_slice(&value.to_le_bytes());
  }

  fn u64(&mut self, value: u64) {
    self.0.extend_from_slice(&value.to_le_bytes());
  }

  fn str(&mut self, text: &str) {
    self.u32(text.len() as u32);
    self.0.extend_from_slice(text.as_bytes());
  }
}

struct In<'a> {
  bytes: &'a [u8],
  at: usize,
}

impl<'a> In<'a> {
  fn take(&mut self, len: usize) -> io::Result<&'a [u8]> {
    let end = self.at.checked_add(len).filter(|&end| end <= self.bytes.len());
    let end = end.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "index snapshot: truncated"))?;
    let taken = &self.bytes[self.at..end];
    self.at = end;
    Ok(taken)
  }

  fn u32(&mut self) -> io::Result<u32> {
    let bytes = self.take(4)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
  }

  fn u64(&mut self) -> io::Result<u64> {
    let (low, high) = (self.u32()?, self.u32()?);
    Ok(u64::from(low) | (u64::from(high) << 32))
  }

  fn str(&mut self) -> io::Result<String> {
    let len = self.u32()? as usize;
    String::from_utf8(self.take(len)?.to_vec())
      .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "index snapshot: text"))
  }

  fn u32s(&mut self, count: usize) -> io::Result<Vec<u32>> {
    let bytes = self.take(count.saturating_mul(4))?;
    let (words, _) = bytes.as_chunks::<4>();
    Ok(words.iter().map(|w| u32::from_le_bytes(*w)).collect())
  }
}
