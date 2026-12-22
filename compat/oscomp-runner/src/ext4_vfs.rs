#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::sync::Arc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use axfs_vfs::{VfsDirEntry, VfsError, VfsNodeAttr, VfsNodeOps, VfsNodePerm, VfsNodeRef, VfsNodeType, VfsOps, VfsResult};
use axstd::sync::Mutex;
use core::ops::RangeInclusive;
use ext4_view::{Ext4, Ext4Error, Ext4Read, File, FileType};
use lazyinit::LazyInit;

const BLOCK_SIZE: u64 = 512;
const MAX_READERS: usize = 8;
const WHOLE_FILE_CACHE_SIZES: RangeInclusive<u64> = 32 * 1024..=4 * 1024 * 1024;

struct Ext4Volume {
    fs: Ext4,
    symlink_targets: BTreeMap<String, Option<String>>,
    // Nodes are recreated on path lookup. Retain a few large immutable files
    // across opens so concurrent executables do not reread the same disk blocks.
    recent: VecDeque<(String, Arc<Vec<u8>>)>,
    // File cursors retain extent traversal state across sequential reads.
    // File data is shared through the ext4 block cache.
    readers: VecDeque<(String, File)>,
}

impl Ext4Volume {
    fn cached_contents(&mut self, path: &str) -> Option<Arc<Vec<u8>>> {
        let index = self.recent.iter().position(|(name, _)| name == path)?;
        let entry = self.recent.remove(index).unwrap();
        let data = entry.1.clone();
        self.recent.push_front(entry);
        Some(data)
    }

    fn contents(&mut self, path: &str) -> VfsResult<Arc<Vec<u8>>> {
        if let Some(data) = self.cached_contents(path) {
            return Ok(data);
        }
        let data = Arc::new(self.fs.read(path).map_err(as_vfs_err)?);
        // At most 16 MiB retained per mounted read-only EXT4 volume.
        if WHOLE_FILE_CACHE_SIZES.contains(&(data.len() as u64)) {
            if self.recent.len() == 4 { self.recent.pop_back(); }
            self.recent.push_front((path.to_string(), data.clone()));
        }
        Ok(data)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        let index = self.readers.iter().position(|(name, _)| name == path);
        let (path, mut file) = match index {
            Some(index) => self.readers.remove(index).unwrap(),
            None => (path.to_string(), self.fs.open(path).map_err(as_vfs_err)?),
        };
        file.seek_to(offset).map_err(as_vfs_err)?;
        let mut len = 0;
        while len < buf.len() {
            let count = file.read_bytes(&mut buf[len..]).map_err(as_vfs_err)?;
            if count == 0 {
                break;
            }
            len += count;
        }
        if self.readers.len() == MAX_READERS {
            self.readers.pop_back();
        }
        self.readers.push_front((path, file));
        Ok(len)
    }
}

// The reader is Send and Ext4 is constructed inside this adapter. Its Rc
// handles and mutably borrowed caches are only accessed under the volume lock
// and never escape it.
unsafe impl Send for Ext4Volume {}

/// Directories that only exist as mount points ("/dev", "/tmp", "/proc", ...).
///
/// `axfs::root::RootDirectory::mount` calls `create(path, Dir)` and then
/// `lookup(path)` on the main filesystem, but the contest image is mounted
/// read-only and may not contain those directories. Remember every directory
/// that was "created" this way and let `lookup` hand back a virtual (empty)
/// directory node for it.
///
/// Anything else that is missing must report `NotFound`: treating every
/// missing path as a directory makes `stat()` of a nonexistent file claim
/// "it is a directory", which makes `open(path, O_CREAT | O_RDWR)` fail with
/// `EISDIR` (this broke the oscomp `close`/`unlink`/`openat`/`mmap` tests).
static VIRTUAL_DIRS: LazyInit<Mutex<BTreeSet<String>>> = LazyInit::new();

fn virtual_dirs() -> &'static Mutex<BTreeSet<String>> {
    if !VIRTUAL_DIRS.is_inited() {
        VIRTUAL_DIRS.init_once(Mutex::new(BTreeSet::new()));
    }
    &VIRTUAL_DIRS
}

/// ext4 filesystem adapter implementing VfsOps.
pub struct Ext4FileSystem {
    root_dir: Arc<Ext4DirNode>,
}

impl Ext4FileSystem {
    pub fn advise(&self, path: &str, size: u64, offset: u64, len: u64, advice: u32) {
        if offset >= size { return; }
        let mut volume = self.root_dir.volume.lock();
        match advice {
            // The volume caches whole immutable files in this size class.
            3 if WHOLE_FILE_CACHE_SIZES.contains(&size) => {
                let _ = volume.contents(path);
            }
            4 if offset == 0 && (len == 0 || len >= size) => {
                volume.recent.retain(|(cached, _)| cached != path);
            }
            _ => {}
        }
    }

    pub fn read_link(&self, path: &str) -> Option<String> {
        let mut volume = self.root_dir.volume.lock();
        if let Some(target) = volume.symlink_targets.get(path) { return target.clone(); }
        let target = match volume.fs.read_link(path) {
            Ok(target) => Some(core::str::from_utf8(target.as_ref()).ok()?.to_string()),
            Err(Ext4Error::NotASymlink | Ext4Error::NotFound) => None,
            Err(_) => return None,
        };
        // Path walks check every component. Cache only facts from the read-only
        // lower volume. Memfs still checks its own overlay on each lookup.
        if path.len() <= 256 {
            if volume.symlink_targets.len() == 256 { volume.symlink_targets.clear(); }
            volume.symlink_targets.insert(path.into(), target.clone());
        }
        target
    }

    pub fn metadata(&self, path: &str) -> Option<ext4_view::Metadata> {
        self.root_dir.volume.lock().fs.metadata(path).ok()
    }

    pub fn new(reader: impl Ext4Read + Send + 'static) -> Result<Self, Ext4Error> {
        let volume = Arc::new(Mutex::new(Ext4Volume {
            fs: Ext4::load(Box::new(reader))?,
            symlink_targets: BTreeMap::new(),
            recent: VecDeque::new(),
            readers: VecDeque::new(),
        }));
        let root_dir = Arc::new(Ext4DirNode {
            path: String::from("/"),
            volume,
        });
        Ok(Self { root_dir })
    }
}

impl VfsOps for Ext4FileSystem {
    fn root_dir(&self) -> VfsNodeRef {
        self.root_dir.clone()
    }
}

/// Directory node in the ext4 filesystem.
pub struct Ext4DirNode {
    path: String,
    volume: Arc<Mutex<Ext4Volume>>,
}

/// File node in the ext4 filesystem.
pub struct Ext4FileNode {
    path: String,
    perm: VfsNodePerm,
    size: u64,
    volume: Arc<Mutex<Ext4Volume>>,
}

fn as_vfs_err(e: ext4_view::Ext4Error) -> VfsError {
    use ext4_view::Ext4Error::*;
    match e {
        NotFound => VfsError::NotFound,
        AlreadyExists => VfsError::AlreadyExists,
        NotADirectory => VfsError::NotADirectory,
        IsADirectory => VfsError::IsADirectory,
        InvalidInput => VfsError::InvalidInput,
        _ => VfsError::Io,
    }
}

fn join_path(base: &str, name: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        format!("/{}", name)
    } else {
        format!("{}/{}", base, name)
    }
}

fn ext4_file_type_to_vfs(ft: FileType) -> VfsNodeType {
    match ft {
        FileType::Directory => VfsNodeType::Dir,
        FileType::Regular => VfsNodeType::File,
        FileType::Symlink => VfsNodeType::SymLink,
        _ => VfsNodeType::File,
    }
}

impl VfsNodeOps for Ext4DirNode {
    axfs_vfs::impl_vfs_dir_default! {}

    fn get_attr(&self) -> VfsResult<VfsNodeAttr> {
        let disk = self.volume.lock().fs.metadata(&self.path);
        let mode = match disk {
            Ok(attr) => attr.mode(),
            Err(_) if virtual_dirs().lock().contains(&self.path) => 0o755,
            Err(err) => return Err(as_vfs_err(err)),
        };
        Ok(VfsNodeAttr::new(VfsNodePerm::from_bits_retain(mode), VfsNodeType::Dir, BLOCK_SIZE, 1))
    }

    fn parent(&self) -> Option<VfsNodeRef> {
        if self.path == "/" {
            return None;
        }
        let path = self.path.trim_end_matches('/');
        let last_sep = path.rfind('/')?;
        let parent_path = if last_sep == 0 {
            String::from("/")
        } else {
            String::from(&path[..last_sep])
        };
        Some(Arc::new(Ext4DirNode {
            path: parent_path,
            volume: self.volume.clone(),
        }))
    }

    fn lookup(self: Arc<Self>, path: &str) -> VfsResult<VfsNodeRef> {
        let path = path.trim_matches('/');
        if path.is_empty() || path == "." {
            return Ok(self.clone());
        }
        
        let components: Vec<&str> = path.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
        
        if components.is_empty() {
            return Ok(self.clone());
        }

        let first = components[0];
        let rest = if components.len() > 1 {
            Some(components[1..].join("/"))
        } else {
            None
        };

        let child_path = join_path(&self.path, first);
        let metadata = self.volume.lock().fs.metadata(&child_path);
        match metadata {
            Ok(meta) => {
                let node: VfsNodeRef = if meta.is_dir() {
                    Arc::new(Ext4DirNode {
                        path: child_path,
                        volume: self.volume.clone(),
                    })
                } else {
                    Arc::new(Ext4FileNode {
                        path: child_path,
                        size: meta.len(),
                        perm: VfsNodePerm::from_bits_retain(meta.mode()),
                        volume: self.volume.clone(),
                    })
                };

                if let Some(rest_path) = rest {
                    node.lookup(&rest_path)
                } else {
                    Ok(node)
                }
            }
            Err(_) => {
                // Only the mount points that the boot code "created" through
                // `create(path, Dir)` above are allowed to materialize out of
                // thin air; every other missing path is genuinely absent.
                if rest.is_none() && virtual_dirs().lock().contains(&child_path) {
                    Ok(Arc::new(Ext4DirNode {
                        path: child_path,
                        volume: self.volume.clone(),
                    }))
                } else {
                    Err(VfsError::NotFound)
                }
            }
        }
    }

    fn create(&self, path: &str, ty: VfsNodeType) -> VfsResult {
        // ext4 is read-only, but we need to allow "creating" directories
        // for mount points (/dev, /tmp, /proc, etc.) even if they don't
        // exist in the ext4 filesystem. These are virtual filesystem mount
        // points whose actual content comes from the mounted filesystem.
        if ty == VfsNodeType::Dir {
            // Allow directory creation for mount points regardless of
            // whether the directory exists in ext4. The mount subsystem
            // needs this to succeed so it can overlay virtual filesystems.
            // Remember the path so that the subsequent `lookup` succeeds.
            // `RootDirectory::mount` passes the full path ("/dev"), while
            // `join_path` already handles a relative name ("dev"); trim the
            // leading '/' so we do not end up recording "//dev".
            virtual_dirs()
                .lock()
                .insert(join_path(&self.path, path.trim_start_matches('/')));
            return Ok(());
        }
        Err(VfsError::Unsupported)
    }

    fn remove(&self, _path: &str) -> VfsResult {
        Err(VfsError::Unsupported)
    }

    fn read_dir(&self, start_idx: usize, dirents: &mut [VfsDirEntry]) -> VfsResult<usize> {
        let volume = self.volume.lock();
        let entries = volume.fs.read_dir(&self.path).map_err(as_vfs_err)?;

        let mut count = 0;
        for entry in entries.skip(start_idx) {
            if count >= dirents.len() {
                break;
            }
            match entry {
                Ok(e) => {
                    let name_str = e.file_name().as_str().unwrap_or("?");
                    let ft = e.file_type().map_err(as_vfs_err)?;
                    let vfs_type = ext4_file_type_to_vfs(ft);
                    dirents[count] = VfsDirEntry::new(name_str, vfs_type);
                    count += 1;
                }
                Err(_) => continue,
            }
        }
        Ok(count)
    }

    fn rename(&self, _src_path: &str, _dst_path: &str) -> VfsResult {
        Err(VfsError::Unsupported)
    }
}

impl VfsNodeOps for Ext4FileNode {
    axfs_vfs::impl_vfs_non_dir_default! {}

    fn get_attr(&self) -> VfsResult<VfsNodeAttr> {
        let blocks = if self.size > 0 { self.size.div_ceil(BLOCK_SIZE) } else { 0 };
        Ok(VfsNodeAttr::new(self.perm, VfsNodeType::File, self.size, blocks))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> VfsResult<usize> {
        if buf.is_empty() || offset >= self.size {
            return Ok(0);
        }

        let mut volume = self.volume.lock();
        let data = if offset == 0
            && buf.len() as u64 >= self.size
            && WHOLE_FILE_CACHE_SIZES.contains(&self.size)
        {
            Some(volume.contents(&self.path)?)
        } else {
            volume.cached_contents(&self.path)
        };
        if let Some(data) = data {
            drop(volume);
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            let bytes = data.get(start..).unwrap_or_default();
            let len = bytes.len().min(buf.len());
            buf[..len].copy_from_slice(&bytes[..len]);
            return Ok(len);
        }
        volume.read_at(&self.path, offset, buf)
    }
}
