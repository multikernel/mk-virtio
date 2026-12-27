// SPDX-License-Identifier: Apache-2.0
//! What an instance does with the directory
//!
//! The instance is not trusted: it names files by the numbers it was given, or
//! by one name in a directory that it was given. No symbolic link is followed
//! here, as the instance follows them itself.

use mkvirtio::{Buffer, Chain};
use nix::errno::Errno;
use nix::fcntl::{
    fallocate, open, openat, readlinkat, renameat2, AtFlags, FallocateFlags, OFlag, RenameFlags,
};
use nix::sys::stat::{
    fchmodat, fstat, major, minor, mkdirat, mknodat, utimensat, FchmodatFlags, FileStat, Mode,
    SFlag, UtimensatFlags,
};
use nix::sys::time::TimeSpec;
use nix::unistd::{
    close, dup, fchownat, fdatasync, fsync, ftruncate, linkat, symlinkat, syncfs, truncate,
    unlinkat, Gid, Uid, UnlinkatFlags,
};
use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::nodes::{Node, Nodes};
use crate::wire::{self, attr, init, op, Args, Put};

type Result<T> = std::result::Result<T, Errno>;

const MAX_WRITE: u32 = 1 << 20;
const PAGE_SIZE: u32 = 4096;
/// Enough for the longest extended attribute with its name
const MAX_ARGS: usize = 128 << 10;
const MAX_XATTR: usize = 64 << 10;
const MAX_DIRENTS: usize = 64 << 10;
/// For how long the instance does not ask again, so for how long it may miss
/// what happens on the host
const VALID_SECONDS: u64 = 1;

const FEATURES: u32 = init::ASYNC_READ
    | init::ATOMIC_O_TRUNC
    | init::BIG_WRITES
    | init::AUTO_INVAL_DATA
    | init::DO_READDIRPLUS
    | init::READDIRPLUS_AUTO
    | init::ASYNC_DIO
    | init::PARALLEL_DIROPS
    | init::MAX_PAGES
    // The host's kernel clears the setuid bits when we write, as we are not
    // root. Without this the instance asks for an attribute before each write
    | init::HANDLE_KILLPRIV_V2;

struct Handle {
    fd: OwnedFd,
    /// Held while the position in a directory matters
    position: Mutex<()>,
}

enum Answer {
    Data(Vec<u8>),
    /// So much is in the buffers already
    InPlace(usize),
}

const NOTHING: Answer = Answer::Data(Vec::new());

/// The directory, as one driver sees it
pub struct Fs {
    nodes: Nodes,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    next_handle: AtomicU64,
    readonly: bool,
}

struct Request<'a> {
    opcode: u32,
    node: u64,
    args: Args<'a>,
    chain: &'a Chain,
}

impl Request<'_> {
    /// How much the instance has made room for
    fn room(&self) -> usize {
        self.chain.writable_len().saturating_sub(wire::OUT_HEADER)
    }

    fn changes_something(&self) -> bool {
        matches!(
            self.opcode,
            op::SETATTR
                | op::SYMLINK
                | op::MKNOD
                | op::MKDIR
                | op::UNLINK
                | op::RMDIR
                | op::RENAME
                | op::RENAME2
                | op::LINK
                | op::WRITE
                | op::SETXATTR
                | op::REMOVEXATTR
                | op::CREATE
                | op::FALLOCATE
                | op::COPY_FILE_RANGE
        )
    }
}

/// The parts of @buffers from @skip on, up to @len bytes
fn iovecs(buffers: &[Buffer], mut skip: usize, mut len: usize) -> Vec<libc::iovec> {
    let mut parts = Vec::with_capacity(buffers.len());
    for buffer in buffers {
        let from = skip.min(buffer.len());
        let n = len.min(buffer.len() - from);
        skip -= from;
        len -= n;
        if n > 0 {
            parts.push(libc::iovec {
                iov_base: buffer.as_ptr().wrapping_add(from).cast(),
                iov_len: n,
            });
        }
    }
    parts
}

/// Repeat @transfer(done) until there are @len bytes or no more
fn transfer(len: usize, transfer: impl Fn(usize) -> Result<usize>) -> Result<usize> {
    let mut done = 0;
    while done < len {
        match transfer(done) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(Errno::EINTR) => {}
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
    }
    Ok(done)
}

fn position(offset: u64, done: usize) -> Result<libc::off_t> {
    let at = offset.checked_add(done as u64).ok_or(Errno::EINVAL)?;
    at.try_into().map_err(|_| Errno::EINVAL)
}

fn put_attr(out: &mut Vec<u8>, stat: &FileStat) {
    out.u64(stat.st_ino);
    out.u64(stat.st_size as u64);
    out.u64(stat.st_blocks as u64);
    for seconds in [stat.st_atime, stat.st_mtime, stat.st_ctime] {
        out.u64(seconds as u64);
    }
    for nanoseconds in [stat.st_atime_nsec, stat.st_mtime_nsec, stat.st_ctime_nsec] {
        out.u32(nanoseconds as u32);
    }
    out.u32(stat.st_mode);
    out.u32(stat.st_nlink as u32);
    out.u32(stat.st_uid);
    out.u32(stat.st_gid);
    let (major, minor) = (major(stat.st_rdev) as u32, minor(stat.st_rdev) as u32);
    out.u32((minor & 0xff) | (major << 8) | ((minor & !0xff) << 12));
    out.u32(stat.st_blksize as u32);
    out.u32(0);
}

fn attr_out(stat: &FileStat) -> Vec<u8> {
    let mut out = Vec::new();
    out.u64(VALID_SECONDS);
    out.u64(0);
    put_attr(&mut out, stat);
    out
}

fn put_entry(out: &mut Vec<u8>, id: u64, stat: &FileStat) {
    out.u64(id);
    out.u64(0);
    out.u64(VALID_SECONDS);
    out.u64(VALID_SECONDS);
    out.u64(0);
    put_attr(out, stat);
}

fn put_open(out: &mut Vec<u8>, handle: u64) {
    out.u64(handle);
    out.u64(0);
}

fn size_out(size: usize) -> Answer {
    let mut out = Vec::new();
    out.u32(size as u32);
    out.u32(0);
    Answer::Data(out)
}

/// Of the flags of the instance, those that are for us. Appending is up to
/// each write. A FIFO that has taken the place of a file must not block
fn open_flags(flags: u32) -> OFlag {
    let known = OFlag::O_ACCMODE | OFlag::O_TRUNC | OFlag::O_EXCL | OFlag::O_SYNC | OFlag::O_DSYNC;
    let flags = OFlag::from_bits_truncate(flags as i32) & known;
    flags | OFlag::O_NONBLOCK | OFlag::O_NOCTTY | OFlag::O_CLOEXEC
}

/// The others are about the security of the host, or need root
fn check_xattr(name: &CStr) -> Result<()> {
    match name.to_bytes().starts_with(b"user.") {
        true => Ok(()),
        false => Err(Errno::EOPNOTSUPP),
    }
}

struct Dirent<'a> {
    ino: u64,
    next: u64,
    kind: u8,
    name: &'a CStr,
}

/// The first of what getdents64() has returned, and the others
fn split_dirent(buf: &[u8]) -> Option<(Dirent<'_>, &[u8])> {
    let ino = u64::from_ne_bytes(*buf.first_chunk()?);
    let next = u64::from_ne_bytes(*buf.get(8..)?.first_chunk()?);
    let len = u16::from_ne_bytes(*buf.get(16..)?.first_chunk()?);
    let (entry, rest) = buf.split_at_checked(len.into())?;
    let dirent = Dirent {
        ino,
        next,
        kind: *entry.get(18)?,
        name: CStr::from_bytes_until_nul(entry.get(19..)?).ok()?,
    };
    Some((dirent, rest))
}

impl Fs {
    /// @root is open with O_PATH
    pub fn new(root: OwnedFd, readonly: bool) -> Result<Fs> {
        Ok(Fs {
            nodes: Nodes::new(root)?,
            handles: Mutex::default(),
            next_handle: AtomicU64::new(1),
            readonly,
        })
    }

    /// Do what a request asks for. Returns how much of its buffers is written
    pub fn handle(&self, chain: &Chain) -> u32 {
        let header = chain.read(0, wire::IN_HEADER);
        let mut fields = Args(&header);
        let mut parse = || -> Result<_> {
            let _len = fields.u32()?;
            Ok((fields.u32()?, fields.u64()?, fields.u64()?))
        };
        let Ok((opcode, unique, node)) = parse() else {
            return 0;
        };
        // The data of a write stays where it is
        let len = match opcode {
            op::WRITE => wire::WRITE_IN,
            _ => MAX_ARGS,
        };
        let args = chain.read(wire::IN_HEADER, len);
        let request = Request {
            opcode,
            node,
            args: Args(&args),
            chain,
        };
        if matches!(opcode, op::FORGET | op::BATCH_FORGET) {
            // Has no answer, not even for an error
            let _ = self.forget(request);
            return 0;
        }

        let room = request.room();
        let answer = match self.answer(request) {
            Ok(Answer::Data(data)) if data.len() > room => Err(Errno::EIO),
            answer => answer,
        };
        let (error, len) = match &answer {
            Ok(Answer::Data(data)) => {
                chain.write(wire::OUT_HEADER, data);
                (0, data.len())
            }
            Ok(Answer::InPlace(len)) => (0, *len),
            Err(e) => (-(*e as i32), 0),
        };
        let len = (wire::OUT_HEADER + len) as u32;
        let mut header = Vec::with_capacity(wire::OUT_HEADER);
        header.u32(len);
        header.u32(error as u32);
        header.u64(unique);
        chain.write(0, &header);
        len.min(chain.writable_len() as u32)
    }

    fn answer(&self, request: Request) -> Result<Answer> {
        if self.readonly && request.changes_something() {
            return Err(Errno::EROFS);
        }
        match request.opcode {
            op::INIT => self.init(request),
            op::DESTROY => Ok(NOTHING),
            op::LOOKUP => self.lookup(request),
            op::GETATTR => {
                let node = self.nodes.get(request.node)?;
                Ok(Answer::Data(attr_out(&fstat(&node.fd)?)))
            }
            op::SETATTR => self.set_attr(request),
            op::READLINK => {
                let target = readlinkat(&self.nodes.get(request.node)?.fd, c"")?;
                Ok(Answer::Data(target.as_bytes().to_vec()))
            }
            op::SYMLINK | op::MKNOD | op::MKDIR | op::LINK => self.make(request),
            op::UNLINK => self.remove(request, UnlinkatFlags::NoRemoveDir),
            op::RMDIR => self.remove(request, UnlinkatFlags::RemoveDir),
            op::RENAME | op::RENAME2 => self.rename(request),
            op::OPEN => self.open(request),
            op::CREATE => self.create(request),
            op::OPENDIR => self.open_dir(request),
            op::READ => self.read(request),
            op::WRITE => self.write(request),
            op::READDIR => self.read_dir(request, false),
            op::READDIRPLUS => self.read_dir(request, true),
            op::RELEASE | op::RELEASEDIR => self.release(request),
            op::FLUSH => self.flush(request),
            op::FSYNC | op::FSYNCDIR => self.fsync(request),
            op::SYNCFS => {
                let root = self.nodes.get(wire::ROOT_ID)?;
                let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
                syncfs(openat(&root.fd, c".", flags, Mode::empty())?)?;
                Ok(NOTHING)
            }
            op::STATFS => self.statfs(request),
            op::GETXATTR => self.get_xattr(request),
            op::LISTXATTR => self.list_xattrs(request),
            op::SETXATTR => self.set_xattr(request),
            op::REMOVEXATTR => self.remove_xattr(request),
            op::LSEEK => self.seek(request),
            op::FALLOCATE => self.allocate(request),
            op::COPY_FILE_RANGE => self.copy(request),
            // The instance then does without, and does not ask again
            _ => Err(Errno::ENOSYS),
        }
    }

    fn init(&self, mut request: Request) -> Result<Answer> {
        let args = &mut request.args;
        let (major, minor) = (args.u32()?, args.u32()?);
        if major != wire::MAJOR || minor < wire::MIN_MINOR {
            eprintln!("mk-fsd: the instance speaks FUSE {major}.{minor}, which is not supported");
            return Err(Errno::EPROTO);
        }
        let (max_readahead, offered) = (args.u32()?, args.u32()?);
        let mut out = Vec::new();
        out.u32(wire::MAJOR);
        out.u32(wire::MINOR);
        out.u32(max_readahead);
        out.u32(offered & FEATURES);
        // Requests in the background, and when there are many of them
        out.u16(64);
        out.u16(48);
        out.u32(MAX_WRITE);
        // Timestamps are exact to a nanosecond
        out.u32(1);
        out.u16((MAX_WRITE / PAGE_SIZE) as u16);
        out.resize(64, 0);
        Ok(Answer::Data(out))
    }

    fn forget(&self, mut request: Request) -> Result<()> {
        let args = &mut request.args;
        if request.opcode == op::FORGET {
            self.nodes.forget(request.node, args.u64()?);
            return Ok(());
        }
        let count = args.u32()?;
        args.u32()?;
        for _ in 0..count {
            let (node, lookups) = (args.u64()?, args.u64()?);
            self.nodes.forget(node, lookups);
        }
        Ok(())
    }

    fn find(&self, dir: &Node, name: &CStr) -> Result<(u64, FileStat)> {
        let flags = OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        self.nodes.add(openat(&dir.fd, name, flags, Mode::empty())?)
    }

    fn entry(&self, dir: &Node, name: &CStr) -> Result<Answer> {
        let (id, stat) = self.find(dir, name)?;
        let mut out = Vec::new();
        put_entry(&mut out, id, &stat);
        Ok(Answer::Data(out))
    }

    fn lookup(&self, mut request: Request) -> Result<Answer> {
        let dir = self.nodes.get(request.node)?;
        self.entry(&dir, request.args.name()?)
    }

    fn set_attr(&self, mut request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let args = &mut request.args;
        let valid = args.u32()?;
        args.u32()?;
        let (handle, size, _lock_owner) = (args.u64()?, args.u64()?, args.u64()?);
        let (atime, mtime, _ctime) = (args.u64()?, args.u64()?, args.u64()?);
        let (atime_ns, mtime_ns, _ctime_ns) = (args.u32()?, args.u32()?, args.u32()?);
        let mode = args.u32()?;
        args.u32()?;
        let (uid, gid) = (args.u32()?, args.u32()?);
        let has = |flag| valid & flag != 0;

        if has(attr::UID | attr::GID) {
            let uid = has(attr::UID).then_some(Uid::from_raw(uid));
            let gid = has(attr::GID).then_some(Gid::from_raw(gid));
            fchownat(&node.fd, c"", uid, gid, AtFlags::AT_EMPTY_PATH)?;
        }
        if has(attr::SIZE) {
            let size = position(size, 0)?;
            match has(attr::FH) {
                // Allowed even if the file has become read-only since
                true => ftruncate(&self.handle_of(handle)?.fd, size)?,
                false => truncate(&node.path()[..], size)?,
            }
        }
        let time = |set, now, seconds: u64, ns: u32| match (has(now), has(set)) {
            (true, _) => TimeSpec::UTIME_NOW,
            (false, true) => TimeSpec::new(seconds as i64, ns.into()),
            (false, false) => TimeSpec::UTIME_OMIT,
        };
        if has(attr::ATIME | attr::MTIME | attr::ATIME_NOW | attr::MTIME_NOW) {
            let atime = time(attr::ATIME, attr::ATIME_NOW, atime, atime_ns);
            let mtime = time(attr::MTIME, attr::MTIME_NOW, mtime, mtime_ns);
            let follow = UtimensatFlags::FollowSymlink;
            utimensat(
                nix::fcntl::AT_FDCWD,
                &node.path()[..],
                &atime,
                &mtime,
                follow,
            )?;
        }
        // Last, as a new owner clears some of it
        if has(attr::MODE) {
            let mode = Mode::from_bits_truncate(mode);
            let follow = FchmodatFlags::FollowSymlink;
            fchmodat(nix::fcntl::AT_FDCWD, &node.path()[..], mode, follow)?;
        }
        Ok(Answer::Data(attr_out(&fstat(&node.fd)?)))
    }

    fn make(&self, mut request: Request) -> Result<Answer> {
        let dir = self.nodes.get(request.node)?;
        let args = &mut request.args;
        let name = match request.opcode {
            op::SYMLINK => {
                let name = args.name()?;
                symlinkat(args.string()?, &dir.fd, name)?;
                name
            }
            op::MKDIR => {
                let mode = Mode::from_bits_truncate(args.u32()?);
                args.u32()?;
                let name = args.name()?;
                mkdirat(&dir.fd, name, mode)?;
                name
            }
            op::MKNOD => {
                let mode = args.u32()?;
                let (_rdev, _umask, _padding) = (args.u32()?, args.u32()?, args.u32()?);
                let name = args.name()?;
                let kind = SFlag::from_bits_truncate(mode & libc::S_IFMT);
                if ![SFlag::S_IFREG, SFlag::S_IFIFO, SFlag::S_IFSOCK].contains(&kind) {
                    return Err(Errno::EPERM);
                }
                mknodat(&dir.fd, name, kind, Mode::from_bits_truncate(mode), 0)?;
                name
            }
            _ => {
                let old = self.nodes.get(args.u64()?)?;
                let name = args.name()?;
                let follow = AtFlags::AT_SYMLINK_FOLLOW;
                let from = nix::fcntl::AT_FDCWD;
                linkat(from, &old.path()[..], &dir.fd, name, follow)?;
                name
            }
        };
        self.entry(&dir, name)
    }

    fn remove(&self, mut request: Request, what: UnlinkatFlags) -> Result<Answer> {
        let dir = self.nodes.get(request.node)?;
        unlinkat(&dir.fd, request.args.name()?, what)?;
        Ok(NOTHING)
    }

    fn rename(&self, mut request: Request) -> Result<Answer> {
        let from = self.nodes.get(request.node)?;
        let args = &mut request.args;
        let to = self.nodes.get(args.u64()?)?;
        let mut flags = RenameFlags::empty();
        if request.opcode == op::RENAME2 {
            flags = RenameFlags::from_bits(args.u32()?).ok_or(Errno::EINVAL)?;
            args.u32()?;
        }
        if flags.contains(RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        let (old, new) = (args.name()?, args.name()?);
        renameat2(&from.fd, old, &to.fd, new, flags)?;
        Ok(NOTHING)
    }

    fn handles(&self) -> MutexGuard<'_, HashMap<u64, Arc<Handle>>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn handle_of(&self, id: u64) -> Result<Arc<Handle>> {
        self.handles().get(&id).cloned().ok_or(Errno::EBADF)
    }

    fn add_handle(&self, fd: OwnedFd) -> u64 {
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        let position = Mutex::new(());
        self.handles().insert(id, Arc::new(Handle { fd, position }));
        id
    }

    fn check_open(&self, flags: OFlag) -> Result<()> {
        let reads = flags & OFlag::O_ACCMODE == OFlag::O_RDONLY;
        match self.readonly && (!reads || flags.contains(OFlag::O_TRUNC)) {
            true => Err(Errno::EROFS),
            false => Ok(()),
        }
    }

    fn open(&self, mut request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let flags = open_flags(request.args.u32()?);
        self.check_open(flags)?;
        if !node.is_file() {
            return Err(Errno::EINVAL);
        }
        let fd = open(&node.path()[..], flags, Mode::empty())?;
        let mut out = Vec::new();
        put_open(&mut out, self.add_handle(fd));
        Ok(Answer::Data(out))
    }

    fn create(&self, mut request: Request) -> Result<Answer> {
        let dir = self.nodes.get(request.node)?;
        let args = &mut request.args;
        let flags = open_flags(args.u32()?) | OFlag::O_CREAT | OFlag::O_NOFOLLOW;
        let mode = Mode::from_bits_truncate(args.u32()?);
        let (_umask, _open_flags) = (args.u32()?, args.u32()?);
        let fd = openat(&dir.fd, args.name()?, flags, mode)?;
        // Not by its name, which may be another file's by now
        let path = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let same = open(&path[..], OFlag::O_PATH | OFlag::O_CLOEXEC, Mode::empty())?;
        if fstat(&same)?.st_mode & libc::S_IFMT != libc::S_IFREG {
            return Err(Errno::EEXIST);
        }
        let (id, stat) = self.nodes.add(same)?;
        let mut out = Vec::new();
        put_entry(&mut out, id, &stat);
        put_open(&mut out, self.add_handle(fd));
        Ok(Answer::Data(out))
    }

    fn open_dir(&self, request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let fd = openat(&node.fd, c".", flags, Mode::empty())?;
        let mut out = Vec::new();
        put_open(&mut out, self.add_handle(fd));
        Ok(Answer::Data(out))
    }

    fn read(&self, mut request: Request) -> Result<Answer> {
        let args = &mut request.args;
        let handle = self.handle_of(args.u64()?)?;
        let (offset, size) = (args.u64()?, args.u32()? as usize);
        let buffers = request.chain.writable();
        let len = size.min(request.room());
        let read = |done| {
            let parts = iovecs(buffers, wire::OUT_HEADER + done, len - done);
            let at = position(offset, done)?;
            // SAFETY: the buffers stay valid memory as long as the chain is
            // there, and only the kernel writes to them
            let n = unsafe {
                libc::preadv(
                    handle.fd.as_raw_fd(),
                    parts.as_ptr(),
                    parts.len() as i32,
                    at,
                )
            };
            Errno::result(n).map(|n| n as usize)
        };
        transfer(len, read).map(Answer::InPlace)
    }

    fn write(&self, mut request: Request) -> Result<Answer> {
        let args = &mut request.args;
        let handle = self.handle_of(args.u64()?)?;
        let (offset, len) = (args.u64()?, args.u32()? as usize);
        let (write_flags, _lock_owner, flags) = (args.u32()?, args.u64()?, args.u32()?);
        let buffers = request.chain.readable();
        let skip = wire::IN_HEADER + wire::WRITE_IN;
        if request.chain.readable_len() < skip.saturating_add(len) {
            return Err(Errno::EINVAL);
        }
        // The host may have made the file longer. Pages from the cache have
        // their place in the file, however it was opened
        let append = flags & libc::O_APPEND as u32 != 0 && write_flags & wire::WRITE_CACHE == 0;
        let how = if append { libc::RWF_APPEND } else { 0 };
        let write = |done| {
            let parts = iovecs(buffers, skip + done, len - done);
            let at = position(offset, done)?;
            // SAFETY: as in read(), and the kernel only reads them
            let n = unsafe {
                libc::pwritev2(
                    handle.fd.as_raw_fd(),
                    parts.as_ptr(),
                    parts.len() as i32,
                    at,
                    how,
                )
            };
            Errno::result(n).map(|n| n as usize)
        };
        transfer(len, write).map(size_out)
    }

    fn read_dir(&self, mut request: Request, plus: bool) -> Result<Answer> {
        let dir = self.nodes.get(request.node)?;
        let args = &mut request.args;
        let handle = self.handle_of(args.u64()?)?;
        let (offset, size) = (args.u64()?, args.u32()? as usize);
        let size = size.min(request.room());
        let _position = handle
            .position
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let fd = handle.fd.as_raw_fd();
        // SAFETY: the descriptor is open. Positions are the host's cookies,
        // which may be negative numbers
        Errno::result(unsafe { libc::lseek(fd, offset as i64, libc::SEEK_SET) })?;

        let mut out = Vec::new();
        let mut buf = vec![0u8; size.clamp(4 << 10, MAX_DIRENTS)];
        loop {
            // SAFETY: the kernel writes at most the size of the buffer
            let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) };
            let mut rest = match Errno::result(n) {
                Ok(0) => break,
                Ok(n) => &buf[..n as usize],
                Err(e) if out.is_empty() => return Err(e),
                Err(_) => break,
            };
            while let Some((entry, others)) = split_dirent(rest) {
                rest = others;
                let name = entry.name.to_bytes();
                let len = (wire::DIRENT + name.len()).next_multiple_of(8);
                let end = out.len() + len + if plus { wire::ENTRY_OUT } else { 0 };
                if end > size {
                    return match out.is_empty() {
                        true => Err(Errno::EINVAL),
                        false => Ok(Answer::Data(out)),
                    };
                }
                if plus {
                    let found = match name {
                        b"." | b".." => None,
                        // Gone, or not for us: the instance will look itself
                        _ => self.find(&dir, entry.name).ok(),
                    };
                    match found {
                        Some((id, stat)) => put_entry(&mut out, id, &stat),
                        None => out.resize(out.len() + wire::ENTRY_OUT, 0),
                    }
                }
                out.u64(entry.ino);
                out.u64(entry.next);
                out.u32(name.len() as u32);
                out.u32(entry.kind.into());
                out.extend(name);
                out.resize(end, 0);
            }
        }
        Ok(Answer::Data(out))
    }

    fn release(&self, mut request: Request) -> Result<Answer> {
        let handle = self.handles().remove(&request.args.u64()?);
        drop(handle);
        Ok(NOTHING)
    }

    /// Some filesystems tell only a close() that data was lost
    fn flush(&self, mut request: Request) -> Result<Answer> {
        let handle = self.handle_of(request.args.u64()?)?;
        close(dup(&handle.fd)?)?;
        Ok(NOTHING)
    }

    fn fsync(&self, mut request: Request) -> Result<Answer> {
        let handle = self.handle_of(request.args.u64()?)?;
        match request.args.u32()? & wire::FSYNC_DATA {
            0 => fsync(&handle.fd)?,
            _ => fdatasync(&handle.fd)?,
        }
        Ok(NOTHING)
    }

    fn statfs(&self, request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let stat = nix::sys::statvfs::fstatvfs(&node.fd)?;
        let mut out = Vec::new();
        for v in [
            stat.blocks(),
            stat.blocks_free(),
            stat.blocks_available(),
            stat.files(),
            stat.files_free(),
        ] {
            out.u64(v);
        }
        out.u32(stat.block_size() as u32);
        out.u32(stat.name_max() as u32);
        out.u32(stat.fragment_size() as u32);
        out.resize(80, 0);
        Ok(Answer::Data(out))
    }

    fn get_xattr(&self, mut request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let size = request.args.u32()? as usize;
        request.args.u32()?;
        let name = request.args.string()?;
        check_xattr(name)?;
        let path = c_path(&node);
        let mut value = vec![0u8; size.min(MAX_XATTR)];
        // SAFETY: both strings end, and the size is the buffer's
        let n = Errno::result(unsafe {
            let to = value.as_mut_ptr().cast();
            libc::getxattr(path.as_ptr(), name.as_ptr(), to, value.len())
        })?;
        if size == 0 {
            return Ok(size_out(n as usize));
        }
        value.truncate(n as usize);
        Ok(Answer::Data(value))
    }

    fn list_xattrs(&self, mut request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let size = request.args.u32()? as usize;
        let path = c_path(&node);
        let mut names = vec![0u8; MAX_XATTR];
        // SAFETY: the path ends, and the size is the buffer's
        let n = Errno::result(unsafe {
            libc::listxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len())
        })?;
        let ours = names[..n as usize]
            .split_inclusive(|b| *b == 0)
            .filter(|name| name.starts_with(b"user."));
        let ours: Vec<u8> = ours.flatten().copied().collect();
        match size {
            0 => Ok(size_out(ours.len())),
            _ if ours.len() > size => Err(Errno::ERANGE),
            _ => Ok(Answer::Data(ours)),
        }
    }

    fn set_xattr(&self, mut request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let args = &mut request.args;
        let (size, flags) = (args.u32()? as usize, args.u32()?);
        let name = args.string()?;
        check_xattr(name)?;
        let value = args.0.get(..size).ok_or(Errno::EINVAL)?;
        let path = c_path(&node);
        // SAFETY: both strings end, and the size is the value's
        Errno::result(unsafe {
            let from = value.as_ptr().cast();
            libc::setxattr(path.as_ptr(), name.as_ptr(), from, size, flags as i32)
        })?;
        Ok(NOTHING)
    }

    fn remove_xattr(&self, mut request: Request) -> Result<Answer> {
        let node = self.nodes.get(request.node)?;
        let name = request.args.string()?;
        check_xattr(name)?;
        let path = c_path(&node);
        // SAFETY: both strings end
        Errno::result(unsafe { libc::removexattr(path.as_ptr(), name.as_ptr()) })?;
        Ok(NOTHING)
    }

    fn seek(&self, mut request: Request) -> Result<Answer> {
        let args = &mut request.args;
        let handle = self.handle_of(args.u64()?)?;
        let (offset, whence) = (position(args.u64()?, 0)?, args.u32()? as i32);
        if ![libc::SEEK_DATA, libc::SEEK_HOLE].contains(&whence) {
            return Err(Errno::EINVAL);
        }
        // SAFETY: the descriptor is open. Nothing uses the position of a file
        let at = unsafe { libc::lseek(handle.fd.as_raw_fd(), offset, whence) };
        let mut out = Vec::new();
        out.u64(Errno::result(at)? as u64);
        Ok(Answer::Data(out))
    }

    fn allocate(&self, mut request: Request) -> Result<Answer> {
        let args = &mut request.args;
        let handle = self.handle_of(args.u64()?)?;
        let (offset, len) = (position(args.u64()?, 0)?, position(args.u64()?, 0)?);
        let mode = FallocateFlags::from_bits(args.u32()? as i32).ok_or(Errno::EOPNOTSUPP)?;
        fallocate(&handle.fd, mode, offset, len)?;
        Ok(NOTHING)
    }

    fn copy(&self, mut request: Request) -> Result<Answer> {
        let args = &mut request.args;
        let from = self.handle_of(args.u64()?)?;
        let mut from_at = position(args.u64()?, 0)?;
        let _node = args.u64()?;
        let to = self.handle_of(args.u64()?)?;
        let mut to_at = position(args.u64()?, 0)?;
        // The answer has 32 bits for it
        let len = args.u64()?.min(1 << 30) as usize;
        // SAFETY: the descriptors are open, and the positions are ours
        let n = Errno::result(unsafe {
            libc::copy_file_range(
                from.fd.as_raw_fd(),
                &mut from_at,
                to.fd.as_raw_fd(),
                &mut to_at,
                len,
                0,
            )
        })?;
        Ok(size_out(n as usize))
    }

    #[cfg(test)]
    pub fn known_nodes(&self) -> usize {
        self.nodes.len()
    }
}

fn c_path(node: &Node) -> CString {
    CString::new(node.path()).expect("a path of digits and slashes")
}
