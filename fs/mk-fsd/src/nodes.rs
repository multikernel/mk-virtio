// SPDX-License-Identifier: Apache-2.0
//! The files that the instance knows, by the numbers it knows them by

use nix::errno::Errno;
use nix::sys::stat::{fstat, FileStat};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::wire::ROOT_ID;

/// A file that was found, whatever its name is by now
pub struct Node {
    /// With O_PATH. While it is open, no other file gets the same key
    pub fd: OwnedFd,
    kind: libc::mode_t,
    key: (libc::dev_t, libc::ino_t),
}

impl Node {
    fn new(fd: OwnedFd) -> Result<(Node, FileStat), Errno> {
        let stat = fstat(&fd)?;
        let node = Node {
            fd,
            kind: stat.st_mode & libc::S_IFMT,
            key: (stat.st_dev, stat.st_ino),
        };
        Ok((node, stat))
    }

    pub fn is_file(&self) -> bool {
        self.kind == libc::S_IFREG
    }

    /// For the calls that take no O_PATH descriptor. It leads to this very
    /// file, even to a symbolic link
    pub fn path(&self) -> String {
        format!("/proc/self/fd/{}", self.fd.as_raw_fd())
    }
}

struct Known {
    node: Arc<Node>,
    /// How often the instance was told of it, which it gives back
    lookups: u64,
}

struct Table {
    by_id: HashMap<u64, Known>,
    by_key: HashMap<(libc::dev_t, libc::ino_t), u64>,
    next_id: u64,
}

pub struct Nodes(Mutex<Table>);

impl Nodes {
    pub fn new(root: OwnedFd) -> Result<Nodes, Errno> {
        let node = Arc::new(Node::new(root)?.0);
        Ok(Nodes(Mutex::new(Table {
            by_key: HashMap::from([(node.key, ROOT_ID)]),
            by_id: HashMap::from([(ROOT_ID, Known { node, lookups: 1 })]),
            next_id: ROOT_ID + 1,
        })))
    }

    fn table(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, id: u64) -> Result<Arc<Node>, Errno> {
        let table = self.table();
        let known = table.by_id.get(&id).ok_or(Errno::ESTALE)?;
        Ok(known.node.clone())
    }

    /// The number of a file that the instance is told of now
    pub fn add(&self, fd: OwnedFd) -> Result<(u64, FileStat), Errno> {
        let (node, stat) = Node::new(fd)?;
        let mut table = self.table();
        if let Some(id) = table.by_key.get(&node.key).copied() {
            if let Some(known) = table.by_id.get_mut(&id) {
                known.lookups += 1;
            }
            return Ok((id, stat));
        }
        let id = table.next_id;
        table.next_id += 1;
        table.by_key.insert(node.key, id);
        let node = Arc::new(node);
        table.by_id.insert(id, Known { node, lookups: 1 });
        Ok((id, stat))
    }

    pub fn forget(&self, id: u64, lookups: u64) {
        if id == ROOT_ID {
            return;
        }
        let mut table = self.table();
        let Some(known) = table.by_id.get_mut(&id) else {
            return;
        };
        known.lookups = known.lookups.saturating_sub(lookups);
        if known.lookups == 0 {
            let key = known.node.key;
            table.by_key.remove(&key);
            table.by_id.remove(&id);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.table().by_id.len()
    }
}
