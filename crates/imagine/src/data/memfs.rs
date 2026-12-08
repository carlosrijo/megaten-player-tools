//! Data files kept in memory instead of on disk, for Capture live (the user's wish, 2026-12-08: "no files needed").
//!
//! The snapshot and rebuild steps read and write their data files (JSON, the CSV, tooltips.txt) through the functions
//! here. On a thread that has entered an [`Overlay`] ([`enter`]), a write goes into the overlay and a read finds the
//! overlay's copy first, the disk only for a file the overlay doesn't hold; nothing is written to disk. Every other
//! thread (and the same thread outside [`enter`]) uses the disk as before. So a live capture runs the very same steps
//! as Take snapshot, gets the same numbers, and leaves the character's files exactly as they were: stopping it throws
//! the overlay away.
//!
//! Pictures (.png, .tga, ...) are not overlaid: they are caches of the game's pictures that the page loads by address
//! from the disk, the same files whoever makes them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// One overlaid file: its bytes and when it was written, or `None`: removed.
type Entry = Option<(Arc<Vec<u8>>, SystemTime)>;

/// Data files held in memory (see the module notes).
#[derive(Default)]
pub struct Overlay {
    files: Mutex<HashMap<String, Entry>>,
}

impl Overlay {
    pub fn new() -> Arc<Overlay> {
        Arc::new(Overlay::default())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.files.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Forget the copy of one file: the next read finds the disk's again.
    pub fn forget(&self, path: &Path) {
        self.lock().remove(&key(path));
    }

    /// Forget every copy.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// How many files it holds (for the log).
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Overlay>>> = const { RefCell::new(None) };
}

/// While the returned guard lives, this thread's data files go to `overlay` (see the module notes).
pub fn enter(overlay: Arc<Overlay>) -> Entered {
    let before = CURRENT.with(|c| c.replace(Some(overlay)));
    Entered { before }
}

/// See [`enter`]: puts back what was there before when dropped.
pub struct Entered {
    before: Option<Arc<Overlay>>,
}

impl Drop for Entered {
    fn drop(&mut self) {
        let before = self.before.take();
        CURRENT.with(|c| *c.borrow_mut() = before);
    }
}

/// The overlay a data file of this thread goes to, if any.
fn overlay_for(path: &Path) -> Option<Arc<Overlay>> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if matches!(ext.as_str(), "png" | "tga" | "jpg" | "jpeg" | "gif" | "bmp" | "dds" | "ico") {
        return None;
    }
    CURRENT.with(|c| c.borrow().clone())
}

/// Paths are compared whole and case-insensitively (Windows), with / and \ alike.
fn key(path: &Path) -> String {
    let p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    p.to_string_lossy().replace('/', "\\").to_lowercase()
}

/// `std::fs::read`.
pub fn read(path: impl AsRef<Path>) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    if let Some(o) = overlay_for(path) {
        match o.lock().get(&key(path)) {
            Some(Some((data, _))) => return Ok(data.as_ref().clone()),
            Some(None) => return Err(io::Error::new(io::ErrorKind::NotFound, "removed")),
            None => {}
        }
    }
    std::fs::read(path)
}

/// `std::fs::read_to_string` (UTF-8; invalid bytes are an error, as there).
pub fn read_to_string(path: impl AsRef<Path>) -> io::Result<String> {
    String::from_utf8(read(path)?).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// `std::fs::write`.
pub fn write(path: impl AsRef<Path>, data: impl AsRef<[u8]>) -> io::Result<()> {
    let path = path.as_ref();
    if let Some(o) = overlay_for(path) {
        o.lock().insert(key(path), Some((Arc::new(data.as_ref().to_vec()), SystemTime::now())));
        return Ok(());
    }
    // a picture during a live capture: left alone when the disk already has exactly it (a snapshot saves the digitalize
    // demon's picture every time; a live capture reads one every gear change)
    if active() && std::fs::read(path).is_ok_and(|old| old == data.as_ref()) {
        return Ok(());
    }
    std::fs::write(path, data)
}

/// `std::fs::remove_file`.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    if let Some(o) = overlay_for(path) {
        if !exists(path) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "not there"));
        }
        o.lock().insert(key(path), None);
        return Ok(());
    }
    std::fs::remove_file(path)
}

/// `std::fs::copy` (returns the length).
pub fn copy(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<u64> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if overlay_for(from).is_some() || overlay_for(to).is_some() {
        let data = read(from)?;
        write(to, &data)?;
        return Ok(data.len() as u64);
    }
    std::fs::copy(from, to)
}

/// `std::fs::create_dir_all`: nothing to make for a file kept in memory.
pub fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    if CURRENT.with(|c| c.borrow().is_some()) {
        return Ok(());
    }
    std::fs::create_dir_all(path)
}

/// `Path::exists` for a file (a folder too, on disk).
pub fn exists(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if let Some(o) = overlay_for(path) {
        if let Some(e) = o.lock().get(&key(path)) {
            return e.is_some();
        }
    }
    path.exists()
}

/// `Path::is_file`.
pub fn is_file(path: impl AsRef<Path>) -> bool {
    let path = path.as_ref();
    if let Some(o) = overlay_for(path) {
        if let Some(e) = o.lock().get(&key(path)) {
            return e.is_some();
        }
    }
    path.is_file()
}

/// When the file was last written (`metadata().modified()`), or None when it isn't there.
pub fn modified(path: impl AsRef<Path>) -> Option<SystemTime> {
    let path = path.as_ref();
    if let Some(o) = overlay_for(path) {
        if let Some(e) = o.lock().get(&key(path)) {
            return e.as_ref().map(|(_, t)| *t);
        }
    }
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// `.exists()` and `.is_file()` that see the files kept in memory (for the snapshot and rebuild code).
pub trait MemPath {
    fn mem_exists(&self) -> bool;
    fn mem_is_file(&self) -> bool;
}

impl<P: AsRef<Path> + ?Sized> MemPath for P {
    fn mem_exists(&self) -> bool {
        exists(self.as_ref())
    }
    fn mem_is_file(&self) -> bool {
        is_file(self.as_ref())
    }
}

/// Whether this thread's data files go to an overlay now.
pub fn active() -> bool {
    CURRENT.with(|c| c.borrow().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_stay_in_memory_on_the_thread_that_entered() {
        let dir = std::env::temp_dir().join(format!("memfs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.json");
        std::fs::write(&f, "disk").unwrap();
        let o = Overlay::new();
        {
            let _in = enter(o.clone());
            assert_eq!(read_to_string(&f).unwrap(), "disk", "a file the overlay doesn't hold is read from disk");
            write(&f, "memory").unwrap();
            assert_eq!(read_to_string(&f).unwrap(), "memory");
            let g = dir.join("new.json");
            write(&g, "x").unwrap();
            assert!(exists(&g) && !g.exists(), "nothing was written to disk");
            remove_file(&f).unwrap();
            assert!(!exists(&f));
            // another thread sees the disk
            let f2 = f.clone();
            assert_eq!(std::thread::spawn(move || read_to_string(&f2).unwrap()).join().unwrap(), "disk");
            // pictures go to disk
            assert!(overlay_for(&dir.join("x.png")).is_none());
        }
        assert_eq!(read_to_string(&f).unwrap(), "disk", "outside enter the disk again");
        assert!(f.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
