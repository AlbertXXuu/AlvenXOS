//! Small read/write overlay on top of the read-only ext4 root filesystem.
//!
//! Most oscomp test suites create temporary files in the root filesystem even
//! though the contest image is mounted read-only.  Keep all mutations in a RAM
//! overlay and fall back to ext4 for reads.

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use axstd::sync::Mutex;
use lazyinit::LazyInit;

#[derive(Debug, Clone)]
pub struct Meta {
    pub size: u64,
    pub is_dir: bool,
    pub mode: u32,
    pub ino: u64,
    pub blocks: u64,
    pub uid: u32,
    pub gid: u32,
}

struct MemFs {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    /// Symbolic links created at runtime: link path -> target.
    symlinks: BTreeMap<String, String>,
    /// Hard links created at runtime: extra path -> existing path.
    links: BTreeMap<String, String>,
    /// Permission bits changed through chmod.
    modes: BTreeMap<String, u32>,
    /// Owner/group changed through chown.
    owners: BTreeMap<String, (u32, u32)>,
    /// Paths from ext4 that were unlinked in the overlay.
    removed: BTreeSet<String>,
}

static MEMFS: LazyInit<Mutex<MemFs>> = LazyInit::new();

fn fs() -> &'static Mutex<MemFs> {
    if !MEMFS.is_inited() {
        let mut dirs = BTreeSet::new();
        for d in [
            "/", "/tmp", "/var", "/var/tmp", "/dev", "/proc", "/sys", "/etc",
            "/bin", "/sbin", "/lib", "/usr", "/usr/bin", "/usr/lib", "/home",
            // The oscomp `openat` test opens "./mnt" as a directory before
            // creating a file inside it; the contest image has no /mnt.
            "/mnt",
        ] {
            dirs.insert(String::from(d));
        }
        MEMFS.init_once(Mutex::new(MemFs {
            files: BTreeMap::new(),
            dirs,
            symlinks: BTreeMap::new(),
            links: BTreeMap::new(),
            modes: BTreeMap::new(),
            owners: BTreeMap::new(),
            removed: BTreeSet::new(),
        }));
    }
    &MEMFS
}

pub fn init() {
    let _ = fs();
}

fn hash_path(path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn normalize(base: &str, path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for p in base.split('/').chain(path.split('/')) {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(p),
        }
    }
    if parts.is_empty() {
        String::from("/")
    } else {
        let mut s = String::new();
        for p in parts {
            s.push('/');
            s.push_str(p);
        }
        s
    }
}

/// Normalize a path against a base directory and expand runtime symlinks.
pub fn resolve(_cwd: &str, dir: &str, path: &str) -> String {
    let base = if path.starts_with('/') { "" } else { dir };
    let mut cur = normalize(base, path);
    for _ in 0..16 {
        let (target, hard) = {
            let g = fs().lock();
            (g.symlinks.get(&cur).cloned(), g.links.get(&cur).cloned())
        };
        if let Some(t) = target {
            if t.starts_with('/') {
                cur = normalize("", &t);
            } else {
                let parent = parent_of(&cur);
                cur = normalize(parent, &t);
            }
        } else if let Some(t) = hard {
            cur = t;
        } else {
            break;
        }
    }
    cur
}

/// Normalize without expanding a symlink/hardlink in the final component.
pub fn resolve_no_follow(_cwd: &str, dir: &str, path: &str) -> String {
    let base = if path.starts_with('/') { "" } else { dir };
    let n = normalize(base, path);
    if n == "/" {
        return n;
    }
    let parent = parent_of(&n);
    let name = base_name(&n);
    let resolved_parent = resolve("", "/", parent);
    normalize(&resolved_parent, name)
}

fn parent_of(path: &str) -> &str {
    if path == "/" {
        return "/";
    }
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn read_ext4(path: &str) -> Option<Vec<u8>> {
    let meta = axstd::fs::metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }
    axlog::warn!("[dbg] read_ext4: {} ({} bytes)", path, meta.len());
    axstd::fs::read(path).ok()
}

fn symlink_target(path: &str) -> Option<String> {
    let target = fs().lock().symlinks.get(path).cloned();
    target.map(|t| {
        if t.starts_with('/') {
            resolve("", "/", &t)
        } else {
            resolve("", parent_of(path), &t)
        }
    })
}

pub fn metadata(path: &str) -> Option<Meta> {
    if let Some(target) = symlink_target(path) {
        return metadata(&target);
    }
    let hard = fs().lock().links.get(path).cloned();
    if let Some(target) = hard {
        return metadata(&target);
    }
    let g = fs().lock();
    if g.removed.contains(path) {
        return None;
    }
    let (uid, gid) = *g.owners.get(path).unwrap_or(&(0, 0));
    if let Some(data) = g.files.get(path) {
        let size = data.len() as u64;
        let perm = *g.modes.get(path).unwrap_or(&0o644);
        return Some(Meta {
            size,
            is_dir: false,
            mode: 0o100000 | (perm & 0o7777),
            ino: hash_path(path),
            blocks: size.div_ceil(512),
            uid,
            gid,
        });
    }
    if g.dirs.contains(path) {
        let perm = *g.modes.get(path).unwrap_or(&0o755);
        return Some(Meta {
            size: 512,
            is_dir: true,
            mode: 0o040000 | (perm & 0o7777),
            ino: hash_path(path),
            blocks: 1,
            uid,
            gid,
        });
    }
    drop(g);

    match axstd::fs::metadata(path) {
        Ok(m) => {
            let is_dir = m.is_dir();
            let size = if is_dir { 512 } else { m.len() };
            let overrides = {
                let g = fs().lock();
                (
                    g.modes.get(path).copied(),
                    g.owners.get(path).copied().unwrap_or((0, 0)),
                )
            };
            let perm = overrides
                .0
                .unwrap_or(if is_dir { 0o755 } else { 0o644 });
            Some(Meta {
                size,
                is_dir,
                mode: if is_dir {
                    0o040000 | perm
                } else {
                    0o100000 | perm
                },
                ino: hash_path(path),
                blocks: size.div_ceil(512),
                uid: overrides.1 .0,
                gid: overrides.1 .1,
            })
        }
        Err(_) => None,
    }
}

pub fn set_mode(path: &str, mode: u32) {
    fs().lock().modes.insert(path.to_string(), mode & 0o7777);
}

pub fn set_owner(path: &str, uid: u32, gid: u32) {
    fs().lock().owners.insert(path.to_string(), (uid, gid));
}

pub fn exists(path: &str) -> bool {
    metadata(path).is_some()
}

pub fn ino(path: &str) -> u64 {
    metadata(path).map(|m| m.ino).unwrap_or_else(|| hash_path(path))
}

pub fn is_dir(path: &str) -> bool {
    metadata(path).map(|m| m.is_dir).unwrap_or(false)
}

/// Read a file, preferring the RAM overlay.
pub fn read_all(path: &str) -> Option<Vec<u8>> {
    if let Some(target) = symlink_target(path) {
        return read_all(&target);
    }
    let g = fs().lock();
    if g.removed.contains(path) {
        return None;
    }
    if let Some(data) = g.files.get(path) {
        return Some(data.clone());
    }
    drop(g);
    read_ext4(path)
}


/// Create an empty overlay file if it does not exist.
pub fn create_file(path: &str) -> bool {
    let mut g = fs().lock();
    if g.files.contains_key(path) {
        g.removed.remove(path);
        return true;
    }
    let parent = parent_of(path);
    let parent_ok = g.dirs.contains(parent);
    let removed = g.removed.contains(path);
    drop(g);

    if !parent_ok && !is_dir(parent) {
        return false;
    }
    if removed || read_ext4(path).is_none() {
        let mut g = fs().lock();
        g.files.insert(path.to_string(), Vec::new());
        g.removed.remove(path);
    } else if let Some(data) = read_ext4(path) {
        // Preserve ext4 contents on first write.
        let mut g = fs().lock();
        g.files.insert(path.to_string(), data);
        g.removed.remove(path);
    }
    true
}

pub fn create_dir(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    if exists(path) {
        return is_dir(path);
    }
    let mut g = fs().lock();
    let mut cur = String::new();
    for p in path.split('/') {
        if p.is_empty() {
            continue;
        }
        cur.push('/');
        cur.push_str(p);
        g.dirs.insert(cur.clone());
        g.removed.remove(&cur);
    }
    true
}

/// Create a symbolic link. Returns false if the link path already exists.
pub fn create_symlink(target: &str, link: &str) -> bool {
    if exists(link) {
        return false;
    }
    let parent = parent_of(link);
    if !is_dir(parent) {
        return false;
    }
    let mut g = fs().lock();
    g.symlinks.insert(link.to_string(), target.to_string());
    g.removed.remove(link);
    true
}

pub fn read_link(path: &str) -> Option<String> {
    fs().lock().symlinks.get(path).cloned()
}

/// Create a hard link (an alias of an existing path).
pub fn link(old: &str, new: &str) -> bool {
    if exists(new) {
        return false;
    }
    if !exists(old) {
        return false;
    }
    let parent = parent_of(new);
    if !is_dir(parent) {
        return false;
    }
    let mut g = fs().lock();
    g.links.insert(new.to_string(), old.to_string());
    g.removed.remove(new);
    true
}

pub fn remove_file(path: &str) -> bool {
    let mut g = fs().lock();
    if g.symlinks.remove(path).is_some() || g.links.remove(path).is_some() {
        return true;
    }
    if g.files.remove(path).is_some() {
        g.removed.remove(path);
        return true;
    }
    if g.dirs.contains(path) {
        return false;
    }
    drop(g);
    if read_ext4(path).is_some() {
        fs().lock().removed.insert(path.to_string());
        true
    } else {
        false
    }
}

pub fn remove_dir(path: &str) -> bool {
    let mut g = fs().lock();
    if path == "/" || !g.dirs.contains(path) {
        return false;
    }
    let prefix = alloc::format!("{}/", path);
    if g.files.keys().any(|p| p.starts_with(&prefix))
        || g.dirs.iter().any(|p| p.starts_with(&prefix))
        || g.symlinks.keys().any(|p| p.starts_with(&prefix))
        || g.links.keys().any(|p| p.starts_with(&prefix))
    {
        return false;
    }
    g.dirs.remove(path);
    true
}

/// Write at `offset`, extending the file with zeroes when needed.
pub fn write_at(path: &str, offset: usize, data: &[u8]) -> Option<usize> {
    let cached = fs().lock().files.get(path).cloned();
    let mut buf = match cached {
        Some(b) => b,
        None => read_ext4(path).unwrap_or_default(),
    };
    if buf.len() < offset {
        buf.resize(offset, 0);
    }
    let end = offset.checked_add(data.len())?;
    if buf.len() < end {
        buf.resize(end, 0);
    }
    buf[offset..end].copy_from_slice(data);

    let mut g = fs().lock();
    g.removed.remove(path);
    g.files.insert(path.to_string(), buf);
    Some(data.len())
}

pub fn truncate(path: &str, len: usize) -> bool {
    let cached = fs().lock().files.get(path).cloned();
    let mut buf = match cached {
        Some(b) => b,
        None => read_ext4(path).unwrap_or_default(),
    };
    buf.resize(len, 0);
    let mut g = fs().lock();
    g.removed.remove(path);
    g.files.insert(path.to_string(), buf);
    true
}

pub fn rename(old: &str, new: &str) -> bool {
    let data = match read_all(old) {
        Some(d) => d,
        None => return false,
    };
    let old_is_ext4 = read_ext4(old).is_some();
    let mut g = fs().lock();
    g.files.insert(new.to_string(), data);
    g.removed.remove(new);
    g.files.remove(old);
    if old_is_ext4 {
        g.removed.insert(old.to_string());
    }
    true
}

/// Return `(name, is_dir)` entries, excluding "." and "..".
pub fn list_dir(path: &str) -> Option<Vec<(String, bool)>> {
    let mut result: BTreeMap<String, bool> = BTreeMap::new();
    let g = fs().lock();
    if g.removed.contains(path) {
        return None;
    }
    let overlay_dir = g.dirs.contains(path);
    let overlay_children: Vec<(String, bool)> = g
        .files
        .keys()
        .filter(|p| parent_of(p) == path)
        .map(|p| (base_name(p).to_string(), false))
        .chain(
            g.dirs
                .iter()
                .filter(|p| *p != path && parent_of(p) == path)
                .map(|p| (base_name(p).to_string(), true)),
        )
        .chain(
            g.symlinks
                .keys()
                .filter(|p| parent_of(p) == path)
                .map(|p| (base_name(p).to_string(), false)),
        )
        .chain(
            g.links
                .keys()
                .filter(|p| parent_of(p) == path)
                .map(|p| (base_name(p).to_string(), false)),
        )
        .collect();
    let removed = g.removed.clone();
    drop(g);

    if !overlay_dir && !is_dir(path) {
        return None;
    }
    for (name, dir) in overlay_children {
        result.insert(name, dir);
    }

    if let Ok(iter) = axstd::fs::read_dir(path) {
        for e in iter.flatten() {
            let name = e.file_name();
            let full = if path == "/" {
                alloc::format!("/{}", name)
            } else {
                alloc::format!("{}/{}", path, name)
            };
            if removed.contains(&full) {
                continue;
            }
            result.insert(name, e.file_type().is_dir());
        }
    }
    Some(result.into_iter().collect())
}
