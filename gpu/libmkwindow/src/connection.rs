// SPDX-License-Identifier: Apache-2.0
//! The control socket of mk-gpud, see gpu/mk-gpud/PROTOCOL.md

use mkgl::dmabuf::PLANES;
use nix::cmsg_space;
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::sys::socket::{
    connect, recvmsg, send, socket, AddressFamily, ControlMessageOwned, MsgFlags, SockFlag,
    SockType, UnixAddr,
};
use serde_json::{json, Value};
use std::io::{self, IoSliceMut};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

const PROTOCOL: u32 = 2;
const MAX_MESSAGE: usize = 65536;

pub struct Connection(OwnedFd);

impl AsFd for Connection {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Connection {
    /// Fails if mk-gpud speaks another version of the protocol
    pub fn new(path: &Path) -> io::Result<Connection> {
        let flags = SockFlag::SOCK_CLOEXEC;
        let socket = socket(AddressFamily::Unix, SockType::SeqPacket, flags, None)?;
        connect(socket.as_raw_fd(), &UnixAddr::new(path)?)?;
        let connection = Connection(socket);
        let hello = connection.wait_for(|m| m["method"] == "hello")?;
        let spoken = &hello["params"]["protocol"];
        if *spoken != PROTOCOL {
            let e = format!("mk-gpud speaks version {spoken} of its protocol, not {PROTOCOL}");
            return Err(io::Error::other(e));
        }
        Ok(connection)
    }

    /// The next message, however long it takes
    pub fn wait(&self) -> io::Result<Value> {
        self.wait_for(|_| true)
    }

    /// Skip messages until there is the one that is wanted
    pub fn wait_for(&self, wanted: impl Fn(&Value) -> bool) -> io::Result<Value> {
        loop {
            let mut fds = [PollFd::new(self.0.as_fd(), PollFlags::POLLIN)];
            match poll(&mut fds, PollTimeout::NONE) {
                Err(Errno::EINTR) => continue,
                ready => ready?,
            };
            match self.receive()? {
                Some((message, _)) if wanted(&message) => return Ok(message),
                _ => {}
            }
        }
    }

    /// None if there is no message now
    pub fn receive(&self) -> io::Result<Option<(Value, Vec<OwnedFd>)>> {
        let mut data = vec![0; MAX_MESSAGE];
        let mut space = cmsg_space!([RawFd; PLANES + 1]);
        let mut iov = [IoSliceMut::new(&mut data)];
        let flags = MsgFlags::MSG_DONTWAIT | MsgFlags::MSG_CMSG_CLOEXEC;
        let got = recvmsg::<()>(self.0.as_raw_fd(), &mut iov, Some(&mut space), flags);
        let message = match got {
            Err(Errno::EAGAIN | Errno::EINTR) => return Ok(None),
            message => message?,
        };
        let mut files = Vec::new();
        for control in message.cmsgs()? {
            if let ControlMessageOwned::ScmRights(fds) = control {
                // SAFETY: they have just become ours
                files.extend(fds.iter().map(|fd| unsafe { OwnedFd::from_raw_fd(*fd) }));
            }
        }
        match message.bytes {
            0 => Err(io::Error::other("mk-gpud has ended the connection")),
            n => Ok(Some((serde_json::from_slice(&data[..n])?, files))),
        }
    }

    /// Without an id there is no answer, not even if it is refused
    pub fn send(&self, id: Option<u32>, method: &str, params: Value) -> io::Result<()> {
        let mut message = json!({"jsonrpc": "2.0", "method": method, "params": params});
        if let Some(id) = id {
            message["id"] = id.into();
        }
        let flags = MsgFlags::MSG_NOSIGNAL;
        send(self.0.as_raw_fd(), message.to_string().as_bytes(), flags)?;
        Ok(())
    }
}
