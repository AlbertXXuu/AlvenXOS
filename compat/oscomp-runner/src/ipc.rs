//! Object tables and sysctls belonging to one System V IPC namespace.
use crate::{sysv_msg, sysv_sem, sysv_shm};
use alloc::sync::Arc;
use axstd::sync::Mutex;

pub struct Namespace {
    pub id: usize,
    pub msg: sysv_msg::Namespace,
    pub sem: Mutex<sysv_sem::Table>,
    pub shm: Mutex<sysv_shm::SegmentTable>,
}

impl Default for Namespace {
    fn default() -> Self {
        static NEXT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(1);
        Self {
            id: NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            msg: sysv_msg::Namespace::default(),
            sem: Mutex::new(sysv_sem::Table::default()),
            shm: Mutex::new(sysv_shm::SegmentTable::default()),
        }
    }
}

pub fn initial() -> Arc<Namespace> {
    static INITIAL: Mutex<Option<Arc<Namespace>>> = Mutex::new(None);
    INITIAL.lock().get_or_insert_with(Arc::default).clone()
}

pub fn current() -> Arc<Namespace> {
    crate::task::current_pcb().lock().ipc.clone()
}

impl core::fmt::Debug for Namespace {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        f.debug_struct("IpcNamespace")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
