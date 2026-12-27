//! Following an index's roots with FSEvents, from the last event it applied.

use std::ffi::{CStr, c_char, c_void};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::Index;
use super::events::{Event, flags};

type CFRef = *const c_void;
type Stream = *mut c_void;
type Callback = extern "C" fn(Stream, *mut c_void, usize, *mut c_void, *const u32, *const u64);

#[repr(C)]
struct StreamContext {
  version: isize,
  info: *mut c_void,
  retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
  release: Option<extern "C" fn(*const c_void)>,
  copy_description: Option<extern "C" fn(*const c_void) -> CFRef>,
}

#[repr(C)]
struct UuidBytes([u8; 16]);

const NO_DEFER: u32 = 0x2;
const WATCH_ROOT: u32 = 0x4;
const FILE_EVENTS: u32 = 0x10;
const UTF8: u32 = 0x0800_0100;
/// How long FSEvents gathers events after the first one of a burst, which comes at once.
const LATENCY: f64 = 0.05;
/// FSEvents ignores more exclusion paths than that.
const MAX_EXCLUSIONS: usize = 8;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
  fn FSEventStreamCreate(
    allocator: CFRef,
    callback: Callback,
    context: *const StreamContext,
    paths: CFRef,
    since: u64,
    latency: f64,
    flags: u32,
  ) -> Stream;
  fn FSEventStreamSetDispatchQueue(stream: Stream, queue: *mut c_void);
  fn FSEventStreamSetExclusionPaths(stream: Stream, paths: CFRef) -> u8;
  fn FSEventStreamStart(stream: Stream) -> u8;
  fn FSEventStreamStop(stream: Stream);
  fn FSEventStreamInvalidate(stream: Stream);
  fn FSEventStreamRelease(stream: Stream);
  fn FSEventsGetCurrentEventId() -> u64;
  fn FSEventsCopyUUIDForDevice(device: i32) -> CFRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
  static kCFTypeArrayCallBacks: u8;
  fn CFArrayCreate(allocator: CFRef, values: *const CFRef, count: isize, callbacks: *const c_void) -> CFRef;
  fn CFStringCreateWithBytes(allocator: CFRef, bytes: *const u8, len: isize, encoding: u32, external: u8) -> CFRef;
  fn CFUUIDGetUUIDBytes(uuid: CFRef) -> UuidBytes;
  fn CFRelease(object: CFRef);
}

unsafe extern "C" {
  fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> *mut c_void;
  fn dispatch_release(object: *mut c_void);
}

pub(crate) fn current_event_id() -> u64 {
  // SAFETY: no arguments, no state.
  unsafe { FSEventsGetCurrentEventId() }
}

/// The UUID of the device's event history: it changes when that history is reset.
pub(crate) fn volume(device: u64) -> [u8; 16] {
  // SAFETY: a CF object we own and release, read only when not null.
  unsafe {
    let uuid = FSEventsCopyUUIDForDevice(device as i32);
    if uuid.is_null() {
      return [0; 16];
    }
    let bytes = CFUUIDGetUUIDBytes(uuid).0;
    CFRelease(uuid);
    bytes
  }
}

/// An array of CFStrings, released with the array.
fn paths_array(paths: &[&Path]) -> CFRef {
  // SAFETY: every string is created from valid bytes and released once the array holds it.
  unsafe {
    let strings: Vec<CFRef> = paths
      .iter()
      .map(|p| {
        let bytes = p.as_os_str().as_bytes();
        CFStringCreateWithBytes(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize, UTF8, 0)
      })
      .filter(|s| !s.is_null())
      .collect();
    let array = CFArrayCreate(
      std::ptr::null(),
      strings.as_ptr(),
      strings.len() as isize,
      (&raw const kCFTypeArrayCallBacks).cast(),
    );
    for string in strings {
      CFRelease(string);
    }
    array
  }
}

struct Shared {
  index: Arc<Index>,
  caught_up: Mutex<bool>,
  changed: Condvar,
}

/// Applies the events on its roots to an index until dropped.
pub struct Watcher {
  stream: Stream,
  queue: *mut c_void,
  shared: Arc<Shared>,
}

// SAFETY: the stream and queue are only used to stop and release them, from any thread.
unsafe impl Send for Watcher {}

impl Index {
  /// Follows the roots from the last event applied: the events since are replayed first (see
  /// `Watcher::wait_caught_up`). When that history is unusable, walks the roots again instead.
  pub fn watch(self: &Arc<Self>) -> io::Result<Watcher> {
    let device = super::roots_device(&self.roots);
    let volume = volume(device.unwrap_or_default());
    let mut since = self.last_event_id();
    let known = *self.volume.lock().unwrap_or_else(|e| e.into_inner());
    if since == 0 || volume == [0; 16] || volume != known {
      since = current_event_id();
      self.rescan_all()?;
      self.last_event_id.store(since, std::sync::atomic::Ordering::Release);
      *self.volume.lock().unwrap_or_else(|e| e.into_inner()) = volume;
    }
    let shared = Arc::new(Shared {
      index: self.clone(),
      caught_up: Mutex::new(false),
      changed: Condvar::new(),
    });
    let roots: Vec<PathBuf> = self.roots.iter().map(|r| r.path.clone()).collect();
    let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
    let excluded: Vec<&Path> = self
      .exclusions
      .paths
      .iter()
      .chain(&self.exclusions.closed)
      .filter(|p| roots.iter().any(|r| p.starts_with(r)))
      .take(MAX_EXCLUSIONS)
      .map(PathBuf::as_path)
      .collect();
    let context = StreamContext {
      version: 0,
      info: Arc::into_raw(shared.clone()).cast_mut().cast(),
      retain: None,
      release: Some(release),
      copy_description: None,
    };
    // SAFETY: the context's info is an Arc the stream releases with `release`; the arrays are
    // copied by the stream and released here.
    unsafe {
      let paths = paths_array(&roots);
      let stream = FSEventStreamCreate(
        std::ptr::null(),
        callback,
        &context,
        paths,
        since,
        LATENCY,
        NO_DEFER | WATCH_ROOT | FILE_EVENTS,
      );
      CFRelease(paths);
      if stream.is_null() {
        release(context.info);
        return Err(io::Error::other("FSEventStreamCreate failed"));
      }
      if !excluded.is_empty() {
        let excluded = paths_array(&excluded);
        FSEventStreamSetExclusionPaths(stream, excluded);
        CFRelease(excluded);
      }
      let queue = dispatch_queue_create(c"app.huroo.index".as_ptr(), std::ptr::null());
      FSEventStreamSetDispatchQueue(stream, queue);
      let watcher = Watcher { stream, queue, shared };
      if FSEventStreamStart(stream) == 0 {
        return Err(io::Error::other("FSEventStreamStart failed"));
      }
      Ok(watcher)
    }
  }
}

impl Watcher {
  /// Waits until the events missed since the last one applied were applied.
  pub fn wait_caught_up(&self, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut caught_up = self.shared.caught_up.lock().unwrap_or_else(|e| e.into_inner());
    while !*caught_up {
      let left = deadline.saturating_duration_since(Instant::now());
      if left.is_zero() {
        return false;
      }
      caught_up = self
        .shared
        .changed
        .wait_timeout(caught_up, left)
        .unwrap_or_else(|e| e.into_inner())
        .0;
    }
    true
  }

  pub fn index(&self) -> &Arc<Index> {
    &self.shared.index
  }
}

impl Drop for Watcher {
  fn drop(&mut self) {
    // SAFETY: the stream was started and is stopped and released once; its context is released
    // by the stream itself.
    unsafe {
      FSEventStreamStop(self.stream);
      FSEventStreamInvalidate(self.stream);
      FSEventStreamRelease(self.stream);
      dispatch_release(self.queue);
    }
  }
}

extern "C" fn release(info: *const c_void) {
  // SAFETY: `info` is the Arc given to the stream's context, released once.
  drop(unsafe { Arc::from_raw(info.cast::<Shared>()) });
}

extern "C" fn callback(
  _: Stream,
  info: *mut c_void,
  count: usize,
  paths: *mut c_void,
  flags: *const u32,
  ids: *const u64,
) {
  // SAFETY: FSEvents passes the context's info and `count` C paths, flags and ids.
  let (shared, paths, flags, ids) = unsafe {
    (
      &*info.cast::<Shared>(),
      std::slice::from_raw_parts(paths.cast::<*const c_char>(), count),
      std::slice::from_raw_parts(flags, count),
      std::slice::from_raw_parts(ids, count),
    )
  };
  let events: Vec<Event> = (0..count)
    .map(|i| Event {
      // SAFETY: each path is a NUL-terminated C string.
      path: PathBuf::from(std::ffi::OsStr::from_bytes(
        unsafe { CStr::from_ptr(paths[i]) }.to_bytes(),
      )),
      flags: flags[i],
      id: ids[i],
    })
    .collect();
  // Unwinding across the C callback would abort.
  let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shared.index.apply(&events)));
  if events.iter().any(|e| e.flags & flags::HISTORY_DONE != 0) {
    *shared.caught_up.lock().unwrap_or_else(|e| e.into_inner()) = true;
    shared.changed.notify_all();
  }
}
