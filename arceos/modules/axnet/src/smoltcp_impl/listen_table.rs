use alloc::{collections::{BTreeMap, VecDeque}, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering};

use axerrno::{AxError, AxResult};
use axsync::Mutex;
use smoltcp::iface::{SocketHandle, SocketSet};
use smoltcp::socket::{Socket, tcp::{self, State}};
use smoltcp::time::Duration;
use smoltcp::wire::{IpEndpoint, IpListenEndpoint};

use super::{LISTEN_QUEUE_SIZE, SOCKET_SET, SocketSetWrapper};

const MAX_LISTEN_SOCKETS: usize = 128;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct ListenKey {
    port: u16,
    generation: u64,
    read_epoch: Arc<AtomicU64>,
}

impl ListenKey {
    pub(super) fn read_epoch(&self) -> u64 {
        self.read_epoch.load(Ordering::Acquire)
    }
}

struct ListenEntry {
    key: ListenKey,
    endpoint: IpListenEndpoint,
    passive: Option<SocketHandle>,
    pending: VecDeque<SocketHandle>,
    readable: bool,
}

impl ListenEntry {
    fn refresh(&mut self, sockets: &mut SocketSet<'_>, count: &mut usize) {
        if let Some(handle) = self.passive {
            if sockets.get::<tcp::Socket>(handle).state() != State::Listen {
                self.passive = None;
                self.pending.push_back(handle);
            }
        }

        self.pending.retain(|&handle| {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            match socket.state() {
                State::SynReceived => true,
                State::Established | State::CloseWait => {
                    // The handshake timeout no longer applies once accept can pick the connection.
                    socket.set_timeout(None);
                    true
                }
                _ => {
                    sockets.remove(handle);
                    *count -= 1;
                    false
                }
            }
        });
        self.update_readable(sockets);
    }

    fn replenish(&mut self, sockets: &mut SocketSet<'_>, count: &mut usize) -> AxResult {
        if self.passive.is_some()
            || self.pending.len() >= LISTEN_QUEUE_SIZE
            || *count >= MAX_LISTEN_SOCKETS
        {
            return Ok(());
        }

        let mut socket = SocketSetWrapper::new_tcp_socket();
        socket.listen(self.endpoint).map_err(|_| AxError::InvalidInput)?;
        socket.set_timeout(Some(HANDSHAKE_TIMEOUT));
        self.passive = Some(add_passive_after_connections(sockets, socket, self.endpoint));
        *count += 1;
        Ok(())
    }

    fn ready(&self, sockets: &SocketSet<'_>) -> Option<(usize, IpEndpoint, IpEndpoint)> {
        self.pending.iter().enumerate().find_map(|(index, &handle)| {
            let socket = sockets.get::<tcp::Socket>(handle);
            if matches!(socket.state(), State::Established | State::CloseWait) {
                Some((index, socket.local_endpoint()?, socket.remote_endpoint()?))
            } else {
                None
            }
        })
    }

    fn update_readable(&mut self, sockets: &SocketSet<'_>) {
        let readable = self.ready(sockets).is_some();
        if self.readable && !readable {
            self.key.read_epoch.fetch_add(1, Ordering::Release);
        }
        self.readable = readable;
    }

    fn matches(&self, key: &ListenKey) -> bool {
        self.key.generation == key.generation
    }
}


fn add_passive_after_connections<'a>(
    sockets: &mut SocketSet<'a>,
    socket: tcp::Socket<'a>,
    endpoint: IpListenEndpoint,
) -> SocketHandle {
    let last_connection = sockets.iter().filter_map(|(handle, socket)| {
        let Socket::Tcp(connection) = socket else {
            return None;
        };
        if matches!(connection.state(), State::Closed | State::Listen) {
            return None;
        }
        let local = connection.local_endpoint()?;
        (local.port == endpoint.port
            && endpoint.addr.is_none_or(|addr| addr == local.addr))
            .then_some(handle)
    }).max();

    let Some(last_connection) = last_connection else {
        return sockets.add(socket);
    };

    // smoltcp 0.12 uses the first accepting slot and inserts into the first
    // vacant slot. Keep exact TCP connections ahead of this endpoint listener
    // so a retransmitted SYN goes to its existing connection. Temporarily
    // occupy lower holes with closed sockets that cannot match any packet.
    let mut placeholders = Vec::new();
    let handle = loop {
        let empty = tcp::SocketBuffer::new(Vec::<u8>::new());
        let placeholder = sockets.add(tcp::Socket::new(empty, tcp::SocketBuffer::new(Vec::<u8>::new())));
        if placeholder > last_connection {
            *sockets.get_mut::<tcp::Socket>(placeholder) = socket;
            break placeholder;
        }
        placeholders.push(placeholder);
    };
    for placeholder in placeholders {
        sockets.remove(placeholder);
    }
    handle
}

struct ListenState {
    entries: BTreeMap<u16, ListenEntry>,
    next_generation: u64,
    socket_count: usize,
}

pub(super) struct ListenTable(Mutex<ListenState>);

impl ListenTable {
    pub fn new() -> Self {
        Self(Mutex::new(ListenState {
            entries: BTreeMap::new(),
            next_generation: 0,
            socket_count: 0,
        }))
    }

    /// Install the first passive socket before returning from listen.
    pub fn listen(&self, endpoint: IpListenEndpoint) -> AxResult<ListenKey> {
        if endpoint.port == 0 {
            return Err(AxError::InvalidInput);
        }

        // The interface poll already holds the socket set. Every table operation
        // takes the same socket-set -> listener-table lock order.
        let mut sockets = SOCKET_SET.0.lock();
        let mut state = self.0.lock();
        if state.entries.contains_key(&endpoint.port) {
            return Err(AxError::AddrInUse);
        }
        if state.entries.len() >= MAX_LISTEN_SOCKETS || state.socket_count >= MAX_LISTEN_SOCKETS {
            return Err(AxError::NoMemory);
        }

        let key = ListenKey {
            port: endpoint.port,
            generation: state.next_generation,
            read_epoch: Arc::new(AtomicU64::new(0)),
        };
        let next_generation = state.next_generation.checked_add(1).ok_or(AxError::BadState)?;
        let mut entry = ListenEntry {
            key: key.clone(),
            endpoint,
            passive: None,
            pending: VecDeque::new(),
            readable: false,
        };
        entry.replenish(&mut sockets, &mut state.socket_count)?;
        state.entries.insert(key.port, entry);
        state.next_generation = next_generation;
        Ok(key)
    }

    pub fn unlisten(&self, key: ListenKey) {
        let mut sockets = SOCKET_SET.0.lock();
        let mut state = self.0.lock();
        if !state.entries.get(&key.port).is_some_and(|entry| entry.matches(&key)) {
            return;
        }
        if let Some(entry) = state.entries.remove(&key.port) {
            for handle in entry.pending.into_iter().chain(entry.passive) {
                sockets.remove(handle);
                state.socket_count -= 1;
            }
        }
    }

    pub fn can_accept(&self, key: &ListenKey) -> AxResult<bool> {
        let sockets = SOCKET_SET.0.lock();
        let state = self.0.lock();
        let entry = state.entries.get(&key.port)
            .filter(|entry| entry.matches(key))
            .ok_or(AxError::InvalidInput)?;
        Ok(entry.ready(&sockets).is_some())
    }

    pub fn accept(
        &self,
        key: &ListenKey,
    ) -> AxResult<(SocketHandle, (IpEndpoint, IpEndpoint))> {
        let mut sockets = SOCKET_SET.0.lock();
        let mut state = self.0.lock();
        let ListenState { entries, socket_count, .. } = &mut *state;
        let entry = entries.get_mut(&key.port)
            .filter(|entry| entry.matches(key))
            .ok_or(AxError::InvalidInput)?;
        entry.refresh(&mut sockets, socket_count);
        let (index, local, peer) = entry.ready(&sockets).ok_or(AxError::WouldBlock)?;
        let handle = entry.pending.remove(index).ok_or(AxError::BadState)?;
        *socket_count -= 1;
        entry.update_readable(&sockets);
        if let Err(error) = entry.replenish(&mut sockets, socket_count) {
            warn!("TCP listener on {} could not replenish: {:?}", key.port, error);
        }
        Ok((handle, (local, peer)))
    }

    /// Move handled SYNs into the pending queue, prune failed handshakes, and
    /// leave one passive socket ready for the next SYN when capacity permits.
    pub fn maintain(&self, sockets: &mut SocketSet<'_>) {
        let mut state = self.0.lock();
        let ListenState { entries, socket_count, .. } = &mut *state;
        for entry in entries.values_mut() {
            entry.refresh(sockets, socket_count);
        }
        for entry in entries.values_mut() {
            if let Err(error) = entry.replenish(sockets, socket_count) {
                warn!("TCP listener on {} could not replenish: {:?}", entry.key.port, error);
            }
        }
    }
}
