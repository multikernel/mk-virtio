// SPDX-License-Identifier: Apache-2.0
use super::*;
use crate::wire::{attr, op, Args, Put, ENTRY_OUT, OUT_HEADER, ROOT_ID};
use mkvirtio::testing::Guest;
use nix::poll::{poll, PollFd, PollFlags};
use std::fs as host;
use std::os::unix::fs::{symlink, FileExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};

const REQUESTS: usize = 1;

/// A directory that goes away with the test
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("mk-fsd-{}-{n}", std::process::id()));
        host::create_dir(&path).unwrap();
        Dir(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = host::remove_dir_all(&self.0);
    }
}

/// An instance that has the directory mounted
struct Mount {
    dir: Dir,
    guest: Guest,
    devices: [Device; 1],
    server: Server,
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn longs(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn string(s: &str) -> Vec<u8> {
    [s.as_bytes(), b"\0"].concat()
}

fn read_args(handle: u64, offset: u64, size: u32) -> Vec<u8> {
    [longs(&[handle, offset]), words(&[size, 0, 0, 0, 0, 0])].concat()
}

fn write_args(handle: u64, offset: u64, size: u32, write_flags: u32, flags: i32) -> Vec<u8> {
    let sizes = words(&[size, write_flags, 0, 0, flags as u32, 0]);
    [longs(&[handle, offset]), sizes].concat()
}

/// struct fuse_setattr_in
#[derive(Default)]
struct SetAttr {
    valid: u32,
    handle: u64,
    size: u64,
    mtime: u64,
    mode: u32,
    uid: u32,
}

impl SetAttr {
    fn bytes(&self) -> Vec<u8> {
        [
            words(&[self.valid, 0]),
            longs(&[self.handle, self.size, 0, 0, self.mtime, 0]),
            words(&[0, 0, 0, self.mode, 0, self.uid, 0, 0]),
        ]
        .concat()
    }
}

fn u64_at(data: &[u8], at: usize) -> u64 {
    Args(&data[at..]).u64().unwrap()
}

fn u32_at(data: &[u8], at: usize) -> u32 {
    Args(&data[at..]).u32().unwrap()
}

impl Mount {
    fn new(readonly: bool) -> Mount {
        let dir = Dir::new();
        let options = Options {
            tag: "test".into(),
            readonly,
            directory: dir.0.clone(),
        };
        let server = Server::new(open_root(&options).unwrap(), readonly).unwrap();
        let (guest, dev) = Guest::new(desc("fs@0", &config("test")));
        let mut mount = Mount {
            dir,
            guest,
            devices: [dev],
            server,
        };
        mount.start();
        mount
    }

    fn start(&mut self) {
        self.guest.start();
        assert_eq!(self.devices[0].next_event().unwrap(), Some(Event::Started));
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.0.join(name)
    }

    fn header(opcode: u32, node: u64, len: usize) -> Vec<u8> {
        let mut header = Vec::new();
        header.u32((wire::IN_HEADER + len) as u32);
        header.u32(opcode);
        header.u64(77);
        header.u64(node);
        header.resize(wire::IN_HEADER, 0);
        header
    }

    /// The driver sends each argument and each part of the answer as a buffer
    fn send(&mut self, opcode: u32, node: u64, args: &[&[u8]], room: &[usize]) -> u16 {
        let header = Self::header(opcode, node, args.iter().map(|a| a.len()).sum());
        let mut readable = vec![&header[..]];
        // An empty buffer would break the queue
        readable.extend(args.iter().filter(|a| !a.is_empty()));
        self.guest.send(REQUESTS, &readable, room)
    }

    fn wait(&mut self, queue: usize, head: u16) -> mkvirtio::testing::Reply {
        loop {
            self.server.run(&self.devices).unwrap();
            if let Some(reply) = self.guest.reply(queue, head) {
                return reply;
            }
            let wake = self.server.results.wake.as_fd();
            let n = poll(&mut [PollFd::new(wake, PollFlags::POLLIN)], 10_000u16);
            assert_eq!(n, Ok(1), "no answer");
        }
    }

    fn call_with(
        &mut self,
        opcode: u32,
        node: u64,
        args: &[&[u8]],
        room: &[usize],
    ) -> Result<Vec<u8>, i32> {
        let sizes: Vec<_> = std::iter::once(OUT_HEADER)
            .chain(room.iter().copied().filter(|n| *n > 0))
            .collect();
        let head = self.send(opcode, node, args, &sizes);
        let reply = self.wait(REQUESTS, head);
        assert_eq!(u32_at(&reply.data, 0), reply.written);
        assert_eq!(u64_at(&reply.data, 8), 77);
        match u32_at(&reply.data, 4) as i32 {
            0 => Ok(reply.data[OUT_HEADER..reply.written as usize].to_vec()),
            error => {
                assert_eq!(reply.written as usize, OUT_HEADER);
                Err(-error)
            }
        }
    }

    fn call(&mut self, opcode: u32, node: u64, args: &[u8]) -> Result<Vec<u8>, i32> {
        self.call_with(opcode, node, &[args], &[8192])
    }

    fn lookup(&mut self, dir: u64, name: &str) -> Result<u64, i32> {
        let entry = self.call(op::LOOKUP, dir, &string(name))?;
        assert_eq!(entry.len(), ENTRY_OUT);
        Ok(u64_at(&entry, 0))
    }

    fn open(&mut self, node: u64, flags: i32) -> Result<u64, i32> {
        let out = self.call(op::OPEN, node, &words(&[flags as u32, 0]))?;
        assert_eq!(out.len(), 16);
        Ok(u64_at(&out, 0))
    }

    fn create(&mut self, dir: u64, name: &str, flags: i32, mode: u32) -> Result<(u64, u64), i32> {
        let args = [words(&[flags as u32, mode, 0, 0]), string(name)].concat();
        let out = self.call(op::CREATE, dir, &args)?;
        assert_eq!(out.len(), ENTRY_OUT + 16);
        Ok((u64_at(&out, 0), u64_at(&out, ENTRY_OUT)))
    }

    fn read(&mut self, handle: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let room = size as usize;
        let args = read_args(handle, offset, size);
        self.call_with(op::READ, 0, &[&args], &[room / 2, room - room / 2])
    }

    fn write(&mut self, handle: u64, offset: u64, data: &[u8]) -> Result<u32, i32> {
        let args = write_args(handle, offset, data.len() as u32, 0, 0);
        let (a, b) = data.split_at(data.len() / 2);
        let out = self.call_with(op::WRITE, 0, &[&args, a, b], &[8])?;
        Ok(u32_at(&out, 0))
    }

    /// Names, with the numbers of READDIRPLUS
    fn list(&mut self, dir: u64, plus: bool, size: u32) -> Vec<(String, u64)> {
        let out = self.call(op::OPENDIR, dir, &words(&[0, 0])).unwrap();
        let handle = u64_at(&out, 0);
        let opcode = if plus { op::READDIRPLUS } else { op::READDIR };
        let (mut names, mut offset) = (Vec::new(), 0);
        loop {
            let args = read_args(handle, offset, size);
            let room = [size as usize];
            let out = self.call_with(opcode, dir, &[&args], &room).unwrap();
            let mut rest = &out[..];
            if rest.is_empty() {
                break;
            }
            while !rest.is_empty() {
                let mut node = 0;
                if plus {
                    node = u64_at(rest, 0);
                    rest = &rest[ENTRY_OUT..];
                }
                offset = u64_at(rest, 8);
                let len = u32_at(rest, 16) as usize;
                let name = String::from_utf8(rest[24..24 + len].to_vec()).unwrap();
                names.push((name, node));
                rest = &rest[(24 + len).next_multiple_of(8)..];
            }
        }
        self.call(op::RELEASEDIR, dir, &longs(&[handle, 0, 0]))
            .unwrap();
        names.sort();
        names
    }
}

#[test]
fn the_driver_learns_what_is_supported() {
    let mut mount = Mount::new(false);
    let offered = u32::MAX;
    let args = [words(&[7, 45, 1 << 17, offered]), vec![0; 48]].concat();
    let out = mount.call_with(op::INIT, 0, &[&args], &[64]).unwrap();
    assert_eq!(out.len(), 64);
    assert_eq!((u32_at(&out, 0), u32_at(&out, 8)), (7, 1 << 17));
    let flags = u32_at(&out, 12);
    assert_ne!(flags & wire::init::DO_READDIRPLUS, 0);
    // Locks and the writeback cache would hide things from the host
    assert_eq!(flags & (1 << 1 | 1 << 16), 0);
    assert_eq!(u32_at(&out, 20), 1 << 20);
    let old = words(&[7, 30, 0, 0]);
    assert_eq!(mount.call(op::INIT, 0, &old), Err(libc::EPROTO));
    assert_eq!(mount.call(op::INIT, 0, &[7, 0]), Err(libc::EINVAL));
}

#[test]
fn files_are_shared_both_ways() {
    let mut mount = Mount::new(false);
    let (node, handle) = mount
        .create(ROOT_ID, "new", libc::O_RDWR | libc::O_EXCL, 0o640)
        .unwrap();
    let data: Vec<u8> = (0..100_000u32).map(|i| i as u8 ^ (i >> 8) as u8).collect();
    assert_eq!(mount.write(handle, 5, &data), Ok(100_000));
    let path = mount.path("new");
    let there = host::read(&path).unwrap();
    assert_eq!((&there[..5], &there[5..]), (&[0; 5][..], &data[..]));
    assert_eq!(host::metadata(&path).unwrap().mode() & 0o7777, 0o640);

    let file = host::File::options().write(true).open(&path).unwrap();
    file.write_all_at(b"host", 0).unwrap();
    assert_eq!(mount.read(handle, 0, 5).unwrap(), b"host\0");
    // Up to the end of the file, and beyond
    assert_eq!(mount.read(handle, 100_000, 4096).unwrap(), data[99_995..]);
    assert_eq!(mount.read(handle, 1 << 40, 4096).unwrap(), b"");
    assert_eq!(mount.read(handle, u64::MAX, 4096), Err(libc::EINVAL));
    for opcode in [op::FLUSH, op::FSYNC, op::RELEASE] {
        mount.call(opcode, node, &longs(&[handle, 0, 0])).unwrap();
    }
    assert_eq!(mount.read(handle, 0, 5), Err(libc::EBADF));
    let again = mount.create(ROOT_ID, "new", libc::O_RDWR | libc::O_EXCL, 0o640);
    assert_eq!(again, Err(libc::EEXIST));
}

#[test]
fn appending_goes_to_the_real_end() {
    let mut mount = Mount::new(false);
    host::write(mount.path("log"), "one ").unwrap();
    let node = mount.lookup(ROOT_ID, "log").unwrap();
    let flags = libc::O_WRONLY | libc::O_APPEND;
    let handle = mount.open(node, flags).unwrap();
    host::write(mount.path("log"), "one two ").unwrap();
    let args = write_args(handle, 4, 6, 0, flags);
    mount
        .call(op::WRITE, node, &[&args[..], b"three "].concat())
        .unwrap();
    // A page of a mapping has its place
    let args = write_args(handle, 0, 3, wire::WRITE_CACHE, flags);
    mount
        .call(op::WRITE, node, &[&args[..], b"ONE"].concat())
        .unwrap();
    assert_eq!(host::read(mount.path("log")).unwrap(), b"ONE two three ");
}

#[test]
fn directories_are_listed() {
    let mut mount = Mount::new(false);
    let mut names = vec![".".to_string(), "..".to_string()];
    for i in 0..300 {
        let name = format!("file-{i:03}-{}", "x".repeat(i % 40));
        host::write(mount.path(&name), "").unwrap();
        names.push(name);
    }
    names.sort();
    for size in [512, 4096, 1 << 17] {
        let plain = mount.list(ROOT_ID, false, size);
        assert_eq!(plain.into_iter().map(|e| e.0).collect::<Vec<_>>(), names);
        let plus = mount.list(ROOT_ID, true, size);
        for (name, node) in &plus {
            assert_eq!(*node == 0, name == "." || name == "..");
        }
        assert_eq!(plus.into_iter().map(|e| e.0).collect::<Vec<_>>(), names);
    }
}

#[test]
fn names_come_and_go() {
    let mut mount = Mount::new(false);
    let args = [words(&[0o750, 0]), string("dir")].concat();
    let out = mount.call(op::MKDIR, ROOT_ID, &args).unwrap();
    let dir = u64_at(&out, 0);
    host::write(mount.path("a"), "a").unwrap();
    let a = mount.lookup(ROOT_ID, "a").unwrap();
    let args = [longs(&[a]), string("b")].concat();
    let out = mount.call(op::LINK, dir, &args).unwrap();
    assert_eq!(u64_at(&out, 0), a);
    let args = [string("link"), string("dir/b")].concat();
    let out = mount.call(op::SYMLINK, ROOT_ID, &args).unwrap();
    let link = u64_at(&out, 0);
    assert_eq!(mount.call(op::READLINK, link, &[]).unwrap(), b"dir/b");
    assert_eq!(host::read(mount.path("link")).unwrap(), b"a");

    let rename = |flags: u32, old: &str, new: &str| {
        [longs(&[dir]), words(&[flags, 0]), string(old), string(new)].concat()
    };
    let args = rename(libc::RENAME_NOREPLACE, "a", "b");
    assert_eq!(mount.call(op::RENAME2, ROOT_ID, &args), Err(libc::EEXIST));
    let args = rename(0, "link", "moved");
    mount.call(op::RENAME2, ROOT_ID, &args).unwrap();
    assert!(mount.path("dir/moved").is_symlink());

    assert_eq!(
        mount.call(op::RMDIR, ROOT_ID, &string("dir")),
        Err(libc::ENOTEMPTY)
    );
    for name in ["b", "moved"] {
        mount.call(op::UNLINK, dir, &string(name)).unwrap();
    }
    mount.call(op::RMDIR, ROOT_ID, &string("dir")).unwrap();
    assert!(!mount.path("dir").exists());
    assert_eq!(mount.lookup(ROOT_ID, "dir"), Err(libc::ENOENT));

    let fifo = [words(&[libc::S_IFIFO | 0o600, 0, 0, 0]), string("fifo")].concat();
    let out = mount.call(op::MKNOD, ROOT_ID, &fifo).unwrap();
    assert_eq!(
        mount.open(u64_at(&out, 0), libc::O_RDONLY),
        Err(libc::EINVAL)
    );
    // Would block without a reader if it were opened as usual
    assert!(mount
        .create(ROOT_ID, "fifo", libc::O_WRONLY, 0o600)
        .is_err());
    let disk = [words(&[libc::S_IFBLK | 0o600, 0x800, 0, 0]), string("sda")].concat();
    assert_eq!(mount.call(op::MKNOD, ROOT_ID, &disk), Err(libc::EPERM));
}

#[test]
fn attributes_are_set() {
    let mut mount = Mount::new(false);
    host::write(mount.path("f"), "0123456789").unwrap();
    let node = mount.lookup(ROOT_ID, "f").unwrap();
    let handle = mount.open(node, libc::O_RDWR).unwrap();
    let uid = host::metadata(mount.path("f")).unwrap().uid();
    let set = SetAttr {
        valid: attr::MODE | attr::UID | attr::SIZE | attr::MTIME,
        size: 4,
        mtime: 1_000_000,
        mode: 0o400,
        uid,
        ..Default::default()
    };
    let out = mount.call(op::SETATTR, node, &set.bytes()).unwrap();
    assert_eq!((out.len(), u64_at(&out, 24)), (104, 4));
    let meta = host::metadata(mount.path("f")).unwrap();
    assert_eq!((meta.len(), meta.mtime()), (4, 1_000_000));
    assert_eq!(meta.permissions().mode() & 0o7777, 0o400);
    // It is read-only by now, but still open for writing
    let set = SetAttr {
        valid: attr::SIZE | attr::FH,
        handle,
        size: 2,
        ..Default::default()
    };
    mount.call(op::SETATTR, node, &set.bytes()).unwrap();
    assert_eq!(host::read(mount.path("f")).unwrap(), b"01");

    symlink("f", mount.path("link")).unwrap();
    let link = mount.lookup(ROOT_ID, "link").unwrap();
    let set = SetAttr {
        valid: attr::MTIME,
        mtime: 5,
        ..Default::default()
    };
    mount.call(op::SETATTR, link, &set.bytes()).unwrap();
    assert_eq!(
        host::symlink_metadata(mount.path("link")).unwrap().mtime(),
        5
    );
    assert_ne!(host::metadata(mount.path("f")).unwrap().mtime(), 5);
    assert_eq!(mount.call(op::STATFS, ROOT_ID, &[]).unwrap().len(), 80);
    mount.call(op::SYNCFS, ROOT_ID, &longs(&[0])).unwrap();
}

#[test]
fn only_attributes_of_users_are_shared() {
    let mut mount = Mount::new(false);
    host::write(mount.path("f"), "").unwrap();
    let node = mount.lookup(ROOT_ID, "f").unwrap();
    let set = |name: &str| [words(&[5, 0]), string(name), b"value".to_vec()].concat();
    let get = |size: u32| [words(&[size, 0]), string("user.x")].concat();
    match mount.call(op::SETXATTR, node, &set("user.x")) {
        Err(libc::EOPNOTSUPP) => return eprintln!("skipped: no attributes in this directory"),
        result => result.unwrap(),
    };
    assert_eq!(
        u32_at(&mount.call(op::GETXATTR, node, &get(0)).unwrap(), 0),
        5
    );
    assert_eq!(mount.call(op::GETXATTR, node, &get(100)).unwrap(), b"value");
    assert_eq!(mount.call(op::GETXATTR, node, &get(2)), Err(libc::ERANGE));
    let list = |size: u32| words(&[size, 0]);
    assert_eq!(
        mount.call(op::LISTXATTR, node, &list(100)).unwrap(),
        b"user.x\0"
    );
    assert_eq!(mount.call(op::LISTXATTR, node, &list(3)), Err(libc::ERANGE));
    mount
        .call(op::REMOVEXATTR, node, &string("user.x"))
        .unwrap();
    assert_eq!(
        mount.call(op::GETXATTR, node, &get(100)),
        Err(libc::ENODATA)
    );
    let capability = set("security.capability");
    assert_eq!(
        mount.call(op::SETXATTR, node, &capability),
        Err(libc::EOPNOTSUPP)
    );
}

#[test]
fn holes_and_copies() {
    let mut mount = Mount::new(false);
    let (_, from) = mount.create(ROOT_ID, "from", libc::O_RDWR, 0o600).unwrap();
    let (node, to) = mount.create(ROOT_ID, "to", libc::O_RDWR, 0o600).unwrap();
    mount.write(from, 0, b"copy me").unwrap();
    let args = longs(&[from, 5, node, to, 1, 100, 0]);
    let out = mount.call(op::COPY_FILE_RANGE, 0, &args).unwrap();
    assert_eq!(u32_at(&out, 0), 2);
    assert_eq!(host::read(mount.path("to")).unwrap(), b"\0me");
    let args = [longs(&[to, 0, 8192]), words(&[0, 0])].concat();
    mount.call(op::FALLOCATE, node, &args).unwrap();
    assert_eq!(host::metadata(mount.path("to")).unwrap().len(), 8192);
    let seek = |whence: i32| [longs(&[to, 0]), words(&[whence as u32, 0])].concat();
    let out = mount.call(op::LSEEK, node, &seek(libc::SEEK_HOLE)).unwrap();
    assert!(u64_at(&out, 0) > 0);
    assert_eq!(
        mount.call(op::LSEEK, node, &seek(libc::SEEK_END)),
        Err(libc::EINVAL)
    );
}

#[test]
fn nothing_leads_out_of_the_directory() {
    let outside = Dir::new();
    host::write(outside.0.join("secret"), "secret").unwrap();
    let mut mount = Mount::new(false);
    symlink(&outside.0, mount.path("out")).unwrap();
    symlink(outside.0.join("secret"), mount.path("secret")).unwrap();
    for name in ["", ".", "..", "../x", "out/secret", "/etc/passwd"] {
        assert_eq!(mount.lookup(ROOT_ID, name), Err(libc::EINVAL), "{name}");
        let args = [longs(&[ROOT_ID]), string("out"), string(name)].concat();
        assert_eq!(mount.call(op::RENAME, ROOT_ID, &args), Err(libc::EINVAL));
    }
    let out = mount.lookup(ROOT_ID, "out").unwrap();
    assert_eq!(mount.lookup(out, "secret"), Err(libc::ENOTDIR));
    assert_eq!(
        mount.create(out, "new", libc::O_RDWR, 0o600),
        Err(libc::ENOTDIR)
    );
    assert_eq!(
        mount.call(op::OPENDIR, out, &words(&[0, 0])),
        Err(libc::ENOTDIR)
    );
    let secret = mount.lookup(ROOT_ID, "secret").unwrap();
    assert_eq!(mount.open(secret, libc::O_RDONLY), Err(libc::EINVAL));
    let created = mount.create(ROOT_ID, "secret", libc::O_RDWR | libc::O_TRUNC, 0o600);
    assert_eq!(created, Err(libc::ELOOP));
    let set = SetAttr {
        valid: attr::SIZE,
        ..Default::default()
    };
    assert!(mount.call(op::SETATTR, secret, &set.bytes()).is_err());
    assert_eq!(host::read(outside.0.join("secret")).unwrap(), b"secret");
}

#[test]
fn a_readonly_directory_does_not_change() {
    let mut mount = Mount::new(true);
    host::write(mount.path("f"), "data").unwrap();
    let node = mount.lookup(ROOT_ID, "f").unwrap();
    for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
        assert_eq!(mount.open(node, flags), Err(libc::EROFS));
    }
    let handle = mount.open(node, libc::O_RDONLY).unwrap();
    assert_eq!(mount.read(handle, 0, 100).unwrap(), b"data");
    assert_eq!(mount.write(handle, 0, b"x"), Err(libc::EROFS));
    assert_eq!(
        mount.create(ROOT_ID, "g", libc::O_RDONLY, 0o600),
        Err(libc::EROFS)
    );
    assert_eq!(
        mount.call(op::UNLINK, ROOT_ID, &string("f")),
        Err(libc::EROFS)
    );
    assert_eq!(host::read(mount.path("f")).unwrap(), b"data");
}

#[test]
fn files_are_forgotten() {
    let mut mount = Mount::new(false);
    host::write(mount.path("f"), "").unwrap();
    let node = mount.lookup(ROOT_ID, "f").unwrap();
    assert_eq!(mount.lookup(ROOT_ID, "f"), Ok(node));
    assert_eq!(mount.server.fs.known_nodes(), 2);
    let forget = |mount: &mut Mount, opcode, node, args: Vec<u8>| {
        let header = Mount::header(opcode, node, args.len());
        let head = mount.guest.send(0, &[&header, &args], &[]);
        assert_eq!(mount.wait(0, head).written, 0);
    };
    forget(&mut mount, op::FORGET, node, longs(&[1]));
    mount.call(op::GETATTR, node, &[0; 16]).unwrap();
    let both = [words(&[2, 0]), longs(&[node, 1, ROOT_ID, 100])].concat();
    forget(&mut mount, op::BATCH_FORGET, 0, both);
    assert_eq!(mount.server.fs.known_nodes(), 1);
    assert_eq!(mount.call(op::GETATTR, node, &[0; 16]), Err(libc::ESTALE));
    mount.call(op::GETATTR, ROOT_ID, &[0; 16]).unwrap();
    // More than there are
    forget(&mut mount, op::BATCH_FORGET, 0, words(&[u32::MAX, 0]));
}

#[test]
fn the_next_driver_starts_afresh() {
    let mut mount = Mount::new(false);
    let (node, handle) = mount.create(ROOT_ID, "f", libc::O_RDWR, 0o600).unwrap();
    // Still on its way when the driver goes
    let args = read_args(handle, 0, 100);
    mount.send(op::READ, node, &[&args], &[OUT_HEADER, 100]);
    mount.server.run(&mount.devices).unwrap();
    mount.guest.stop();
    let event = mount.devices[0].next_event().unwrap().unwrap();
    assert_eq!(event, Event::Stopped);
    mount.server.event(&mount.devices, 0, event);
    mount.start();
    assert_eq!(mount.call(op::GETATTR, node, &[0; 16]), Err(libc::ESTALE));
    assert_eq!(mount.read(handle, 0, 1), Err(libc::EBADF));
    mount.lookup(ROOT_ID, "f").unwrap();
}

#[test]
fn nonsense_is_survived() {
    let mut mount = Mount::new(false);
    host::write(mount.path("f"), "data").unwrap();
    let node = mount.lookup(ROOT_ID, "f").unwrap();
    let handle = mount.open(node, libc::O_RDWR).unwrap();
    for opcode in 0..80 {
        for len in [1, 8, 15, 40, 88, 200] {
            for fill in [0, 1, 0xff] {
                if matches!(opcode, op::FORGET | op::BATCH_FORGET) {
                    continue;
                }
                let _ = mount.call(opcode, node, &vec![fill; len]);
            }
        }
    }
    // Claims more data than it brings
    let args = write_args(handle, 0, 1 << 20, 0, 0);
    assert_eq!(mount.call(op::WRITE, node, &args), Err(libc::EINVAL));
    // No room for the answer, or for its header, and no whole request
    let head = mount.send(op::GETATTR, ROOT_ID, &[&[0; 16]], &[OUT_HEADER, 8]);
    let reply = mount.wait(REQUESTS, head);
    assert_eq!(u32_at(&reply.data, 4) as i32, -libc::EIO);
    let head = mount.send(op::GETATTR, ROOT_ID, &[&[0; 16]], &[4]);
    assert_eq!(mount.wait(REQUESTS, head).written, 4);
    let head = mount.guest.send(REQUESTS, &[&[1, 2, 3]], &[16]);
    assert_eq!(mount.wait(REQUESTS, head).written, 0);
    assert!(Path::new(&mount.path("f")).exists());
}

#[test]
fn a_tag_and_a_directory_are_needed() {
    let line = |line: &str| parse(line.split_whitespace().map(OsString::from));
    let options = line("--tag home --readonly /home/me").unwrap();
    assert_eq!(
        options,
        Options {
            tag: "home".into(),
            readonly: true,
            directory: "/home/me".into()
        }
    );
    let long = format!("--tag {} /home", "t".repeat(37));
    for bad in [
        "",
        "/home",
        "--tag home",
        "--tag",
        "--tag a /b /c",
        "--tag a --what /b",
        &long,
    ] {
        assert!(line(bad).is_err(), "{bad}");
    }
    let config = config("home");
    assert_eq!(
        (&config[..5], &config[36..]),
        (&b"home\0"[..], &[1, 0, 0, 0][..])
    );
}
