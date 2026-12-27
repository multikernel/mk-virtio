// SPDX-License-Identifier: Apache-2.0
//! The daemon's end of the socket to `mk-virtio run`

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nix::sys::socket::{recv, recvmsg, send, shutdown, ControlMessageOwned, MsgFlags, Shutdown};
use std::fs::File;
use std::io::{self, IoSliceMut};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;

use crate::device::{Device, DeviceDesc};
use crate::protocol::{Create, Request, ENV_DEVICES, ENV_SOCKET};

/// The instance that the daemon was started for
///
/// Its devices are removed before it is gone, so that another daemon can
/// create them.
pub struct Instance {
    broker: Arc<Broker>,
    devices: Vec<String>,
    stop: SignalFd,
}

/// The devices keep it, as the broker removes them once the socket is closed
pub(crate) struct Broker(OwnedFd);

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = shutdown(self.0.as_raw_fd(), Shutdown::Write);
        while matches!(
            recv(self.0.as_raw_fd(), &mut [0; 4], MsgFlags::empty()),
            Ok(1..) | Err(Errno::EINTR)
        ) {}
    }
}

impl Broker {
    fn ask(&self, request: &Request) -> io::Result<Option<OwnedFd>> {
        let sock = self.0.as_raw_fd();
        let mut error = [0; 4];
        let mut iov = [IoSliceMut::new(&mut error)];
        let mut space = nix::cmsg_space!(RawFd);

        send(sock, &request.encode(), MsgFlags::MSG_NOSIGNAL)?;
        let (n, fd) = loop {
            let flags = MsgFlags::MSG_CMSG_CLOEXEC;
            let message = match recvmsg::<()>(sock, &mut iov, Some(&mut space), flags) {
                Err(Errno::EINTR) => continue,
                message => message?,
            };
            let fd = message.cmsgs()?.find_map(|c| match c {
                ControlMessageOwned::ScmRights(fds) => fds.first().copied(),
                _ => None,
            });
            // SAFETY: the message has made it ours
            let fd = fd.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) });
            break (message.bytes, fd);
        };
        match (n, i32::from_ne_bytes(error)) {
            (4, 0) => Ok(fd),
            (4, e) => Err(io::Error::from_raw_os_error(e)),
            _ => Err(io::Error::other("the broker is gone")),
        }
    }
}

/// A display device of the machine
///
/// Only its DRM master can show anything on it. To become that takes
/// privileges, which the broker has.
pub struct Screen {
    card: OwnedFd,
    broker: Arc<Broker>,
}

impl Screen {
    /// EBUSY: somebody else is the master
    pub fn take(&self) -> io::Result<()> {
        self.broker.ask(&Request::Master(true)).map(drop)
    }

    pub fn leave(&self) -> io::Result<()> {
        self.broker.ask(&Request::Master(false)).map(drop)
    }
}

impl AsFd for Screen {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.card.as_fd()
    }
}

impl Instance {
    /// Call it before any thread starts. SIGTERM and SIGINT end [`crate::serve`]
    /// from here on
    pub fn connect() -> io::Result<Instance> {
        let from_env = || {
            let fd: RawFd = std::env::var(ENV_SOCKET).ok()?.parse().ok()?;
            Some((fd, std::env::var(ENV_DEVICES).ok()?))
        };
        let (fd, devices) = from_env()
            .filter(|(fd, _)| *fd > libc::STDERR_FILENO)
            .ok_or_else(|| io::Error::other("not started by mk-virtio run"))?;
        // SAFETY: whoever set the variable passed the descriptor for us alone
        let sock = unsafe { OwnedFd::from_raw_fd(fd) };
        // A child of ours must not keep the devices
        fcntl(&sock, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;

        let signals = SigSet::from_iter([Signal::SIGTERM, Signal::SIGINT]);
        signals.thread_block()?;
        let flags = SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK;
        Ok(Instance {
            broker: Arc::new(Broker(sock)),
            devices: devices.split(',').map(str::to_string).collect(),
            stop: SignalFd::with_flags(&signals, flags)?,
        })
    }

    /// The names of the devices that the daemon is there for
    pub fn devices(&self) -> &[String] {
        &self.devices
    }

    /// For a daemon that serves one
    pub fn only_device(&self) -> io::Result<&str> {
        match &self.devices[..] {
            [device] => Ok(device),
            _ => Err(io::Error::other("it takes exactly one device")),
        }
    }

    /// Create a device and give it to the instance, which can use it at once.
    /// The broker has said why on stderr if that fails. EBUSY: the instance
    /// uses the device through another backend, ENODEV: it has no such device,
    /// EEXIST: another daemon serves it
    pub fn create(&self, desc: DeviceDesc) -> io::Result<Device> {
        let request = Create {
            device: desc.name.to_string(),
            device_id: desc.device_id,
            features: desc.features,
            num_queues: desc.num_queues.try_into().unwrap_or(u32::MAX),
            queue_size: desc.queue_size.into(),
            config: desc.config.to_vec(),
        };
        if !request.is_valid() {
            return Err(io::Error::other("bad device description"));
        }
        let fd = self.broker.ask(&Request::Create(request))?;
        let file = File::from(fd.ok_or_else(|| io::Error::other("the broker sent no device"))?);
        let flags = OFlag::from_bits_retain(fcntl(&file, FcntlArg::F_GETFL)?);
        fcntl(&file, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
        let kernel = Box::new(file.try_clone()?);
        Device::new(kernel, file, desc, Some(self.broker.clone()))
    }

    /// Tell whoever started the daemon that all of its devices are served
    pub fn ready(&self) -> io::Result<()> {
        self.broker.ask(&Request::Ready).map(drop)
    }

    /// The display device that the daemon may use, if there is one
    pub fn screen(&self) -> io::Result<Option<Screen>> {
        match self.broker.ask(&Request::Screen) {
            Ok(Some(card)) => Ok(Some(Screen {
                card,
                broker: self.broker.clone(),
            })),
            Ok(None) => Err(io::Error::other("the broker sent no display device")),
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn stop_fd(&self) -> BorrowedFd<'_> {
        self.stop.as_fd()
    }
}
