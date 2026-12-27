// SPDX-License-Identifier: Apache-2.0
//! The process that keeps the privileges: creates the devices of a daemon and
//! removes them, however it ends

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg};
use nix::spawn::{posix_spawnp, PosixSpawnAttr, PosixSpawnFileActions};
use nix::sys::signal::{signal, SigHandler, Signal};
use nix::sys::socket::{recv, sendmsg, ControlMessage, MsgFlags};
use nix::sys::wait::waitpid;
use nix::unistd::{dup2_stdin, dup2_stdout, setsid};
use std::ffi::CString;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::{self, IoSlice, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::control::{setup_queue, Control, DevConfig, F_REMOTE};
use crate::netlink::{vdpa_add, vdpa_remove};
use mkvirtio::protocol::{Create, Request, MAX_CONFIG, MAX_MESSAGE, NAME_MAX};

const CONTROL: &str = "/dev/vduse/control";
const DEVICES: &str = "/sys/bus/vdpa/devices";
const DRIVER: &str = "/sys/bus/vdpa/drivers/mk_vdpa";
const LOCKS: &str = "/run/mk-virtio";
const NAP: Duration = Duration::from_millis(20);
/// A daemon that has just ended may take a second to let its device go
const TAKEOVER: Duration = Duration::from_secs(5);
const REMOVAL: Duration = Duration::from_secs(1);

const F_VERSION_1: u64 = 1 << 32;
const F_ACCESS_PLATFORM: u64 = 1 << 33;

/// Keep stderr and what is given, and nothing else of the caller: not its
/// files, nor its locks
pub fn detach(sock: OwnedFd, ready: Option<OwnedFd>) -> io::Result<(OwnedFd, Option<OwnedFd>)> {
    const SOCK: RawFd = libc::STDERR_FILENO + 1;
    const READY: RawFd = SOCK + 1;
    const REST: RawFd = READY + 1;

    setsid()?;
    for s in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP] {
        // SAFETY: no handler of ours is involved
        unsafe { signal(s, SigHandler::SigIgn)? };
    }
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    dup2_stdin(&null)?;
    dup2_stdout(&null)?;
    let above = |fd: &OwnedFd| fcntl(fd, FcntlArg::F_DUPFD_CLOEXEC(REST));
    let new = [Some(above(&sock)?), ready.as_ref().map(above).transpose()?];
    let had_ready = ready.is_some();
    // SAFETY: the caller has no use for its descriptors in this process, and
    // ours are not dropped after they are closed here
    unsafe {
        std::mem::forget((null, sock, ready));
        libc::close(READY);
        for (to, from) in [SOCK, READY].into_iter().zip(new) {
            if let Some(from) = from {
                Errno::result(libc::dup3(from, to, libc::O_CLOEXEC))?;
            }
        }
        // libc::close_range() would need glibc 2.34
        Errno::result(libc::syscall(libc::SYS_close_range, REST, u32::MAX, 0))?;
        let ready = had_ready.then(|| OwnedFd::from_raw_fd(READY));
        Ok((OwnedFd::from_raw_fd(SOCK), ready))
    }
}

/// An error that is reported where it happens, and only its number after that
fn failed(name: &str, what: &str, error: impl Into<io::Error>) -> Errno {
    let error = error.into();
    eprintln!("mk-virtio: {name}: {what}: {error}");
    Errno::from_raw(error.raw_os_error().unwrap_or(libc::EIO))
}

/// A device of ours, and the lock on its name
struct Served {
    name: String,
    _lock: File,
}

pub struct Broker {
    instance: String,
    /// The daemon has less privileges than we do, and gets no other devices
    allowed: Vec<String>,
    ready: Option<File>,
    /// The display device the daemon may use, and what it is once that is open
    screen: Option<PathBuf>,
    card: Option<File>,
    control: Option<Control>,
    served: Vec<Served>,
}

impl Broker {
    pub fn new(
        instance: &str,
        allowed: &[String],
        screen: Option<&Path>,
        ready: Option<OwnedFd>,
    ) -> Broker {
        Broker {
            instance: instance.to_string(),
            allowed: allowed.to_vec(),
            ready: ready.map(File::from),
            screen: screen.map(Path::to_path_buf),
            card: None,
            control: None,
            served: Vec::new(),
        }
    }

    /// Until the daemon is gone
    pub fn run(mut self, sock: &OwnedFd) {
        let mut message = [0; MAX_MESSAGE];
        loop {
            let n = match recv(sock.as_raw_fd(), &mut message, MsgFlags::empty()) {
                Err(Errno::EINTR) => continue,
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let (error, file) = match self.answer(&message[..n]) {
                Ok(file) => (0, file),
                Err(e) => (e as i32, None),
            };
            let fds: Vec<_> = file.iter().map(|f| f.as_raw_fd()).collect();
            let rights = [ControlMessage::ScmRights(&fds)];
            let rights = if fds.is_empty() { &[][..] } else { &rights };
            let error = error.to_ne_bytes();
            // A daemon that has gone meanwhile shows in recv()
            let iov = [IoSlice::new(&error)];
            let _ = sendmsg::<()>(sock.as_raw_fd(), &iov, rights, MsgFlags::MSG_NOSIGNAL, None);
        }
        if let Some(control) = &self.control {
            for device in self.served.iter().rev() {
                let _ = remove(control, &device.name);
            }
        }
    }

    fn answer(&mut self, message: &[u8]) -> Result<Option<File>, Errno> {
        match Request::decode(message) {
            Some(Request::Create(create)) => self.create(&create).map(Some),
            Some(Request::Ready) => {
                if let Some(mut ready) = self.ready.take() {
                    let told = ready.write_all(b"ready\n");
                    told.map_err(|e| failed(&self.instance, "--ready-fd", e))?;
                }
                Ok(None)
            }
            Some(Request::Screen) => self.open_screen().map(Some),
            Some(Request::Master(on)) => {
                let card = self.card.as_ref().ok_or(Errno::ENODEV)?;
                set_master(card, on)?;
                Ok(None)
            }
            None => Err(failed(&self.instance, "bad request", Errno::EINVAL)),
        }
    }

    fn open_screen(&mut self) -> Result<File, Errno> {
        let path = self.screen.as_ref().ok_or(Errno::ENODEV)?;
        let open = || {
            let card = OpenOptions::new().read(true).write(true).open(path)?;
            let copy = card.try_clone()?;
            Ok::<_, io::Error>((card, copy))
        };
        let name = path.display().to_string();
        let (card, copy) = open().map_err(|e| failed(&name, "--screen", e))?;
        // Whoever opens it while it has no master becomes that
        let _ = set_master(&card, false);
        self.card = Some(card);
        Ok(copy)
    }

    fn create(&mut self, request: &Create) -> Result<File, Errno> {
        let name = format!("{}.{}", self.instance, request.device);
        if !self.allowed.contains(&request.device) {
            return Err(failed(&name, "not one of --devices", Errno::EPERM));
        }
        if self.served.iter().any(|s| s.name == name) {
            return Err(failed(&name, "the daemon has it already", Errno::EEXIST));
        }
        if name.len() >= NAME_MAX {
            return Err(failed(&name, "too long a name", Errno::EINVAL));
        }
        let control = match &self.control {
            Some(control) => control,
            None => {
                load_modules();
                let file = OpenOptions::new().read(true).write(true).open(CONTROL);
                let file = file.map_err(|e| failed(&name, CONTROL, e))?;
                self.control.insert(Control(file))
            }
        };
        let lock = own_name(&name)?;
        let taken = match open_device(&name) {
            // Its daemon is gone, and was killed together with its broker
            Ok(_) => remove(control, &name).is_err(),
            Err(e) => is_busy(&e),
        };
        if taken {
            return Err(failed(&name, "another process holds it", Errno::EEXIST));
        }

        create_vduse(control, &name, request)?;
        let file = give_to_instance(&name, request).inspect_err(|_| {
            let _ = remove(control, &name);
        })?;
        self.served.push(Served { name, _lock: lock });
        Ok(file)
    }
}

/// The master is an open file, not a process: the daemon has the same one
fn set_master(card: &File, on: bool) -> Result<(), Errno> {
    let request = match on {
        true => nix::request_code_none!(b'd', 0x1e),
        false => nix::request_code_none!(b'd', 0x1f),
    };
    // SAFETY: neither takes an argument
    Errno::result(unsafe { libc::ioctl(card.as_raw_fd(), request) }).map(drop)
}

/// Both are modules on some hosts, and nothing else asks for them
fn load_modules() {
    if !Path::new(CONTROL).exists() || !Path::new(DRIVER).exists() {
        // std::process::Command would need glibc 2.39
        let args = [c"modprobe", c"-qa", c"vduse", c"mk_vdpa"];
        let env: Vec<_> = std::env::vars_os()
            .filter_map(|(k, v)| CString::new([k.as_bytes(), b"=", v.as_bytes()].concat()).ok())
            .collect();
        let (Ok(actions), Ok(attr)) = (PosixSpawnFileActions::init(), PosixSpawnAttr::init())
        else {
            return;
        };
        if let Ok(pid) = posix_spawnp(args[0], &actions, &attr, &args, &env) {
            let _ = waitpid(pid, None);
        }
    }
}

fn open_device(name: &str) -> io::Result<File> {
    let path = Path::new("/dev/vduse").join(name);
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

fn is_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::EBUSY)
}

/// Try something every now and then until it gives a result
fn retry<T>(limit: Duration, mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + limit;
    loop {
        let result = attempt();
        if result.is_some() || Instant::now() >= end {
            return result;
        }
        sleep(NAP);
    }
}

fn padded(name: &str) -> [u8; NAME_MAX] {
    let mut padded = [0; NAME_MAX];
    padded[..name.len()].copy_from_slice(name.as_bytes());
    padded
}

/// Remove a device whose daemon is gone or going
fn remove(control: &Control, name: &str) -> Result<(), Errno> {
    let _ = vdpa_remove(name);
    let removed = retry(REMOVAL, || match control.destroy(&padded(name)) {
        Err(Errno::EBUSY) => None,
        _ => Some(()),
    });
    removed.ok_or(Errno::EBUSY)
}

/// One broker at a time owns a name, or one that is still removing the device
/// of a daemon that ended would remove its successor's instead
fn own_name(name: &str) -> Result<File, Errno> {
    let locked = || -> io::Result<Option<File>> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(LOCKS)?;
        let path = Path::new(LOCKS).join(format!("{name}.lock"));
        let mut options = OpenOptions::new();
        let file = options
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(path)?;
        let locked = retry(TAKEOVER, || match file.try_lock() {
            Ok(()) => Some(Ok(true)),
            Err(TryLockError::Error(e)) => Some(Err(e)),
            // Its daemon is alive and well
            Err(_) if open_device(name).is_err_and(|e| is_busy(&e)) => Some(Ok(false)),
            Err(_) => None,
        });
        Ok(locked.transpose()?.unwrap_or(false).then_some(file))
    };
    match locked() {
        Ok(Some(file)) => Ok(file),
        Ok(None) => Err(failed(name, "another daemon serves it", Errno::EEXIST)),
        Err(e) => Err(failed(name, LOCKS, e)),
    }
}

fn create_vduse(control: &Control, name: &str, request: &Create) -> Result<(), Errno> {
    let version = control.set_api_version();
    version.map_err(|e| failed(name, "this kernel's VDUSE cannot serve instances", e))?;
    let mut config = DevConfig {
        name: padded(name),
        vendor_id: 0,
        device_id: request.device_id,
        features: request.features | F_VERSION_1 | F_ACCESS_PLATFORM,
        vq_num: request.num_queues,
        vq_align: 4096,
        ngroups: 1,
        nas: 1,
        flags: F_REMOTE,
        reserved: [0; 10],
        config_size: request.config.len() as u32,
        config: [0; MAX_CONFIG],
    };
    config.config[..request.config.len()].copy_from_slice(&request.config);
    let created = control.create(&config);
    created.map_err(|e| failed(name, "cannot create the device", e))
}

/// From a new VDUSE device to one that the instance has
fn give_to_instance(name: &str, request: &Create) -> Result<File, Errno> {
    let file = open_device(name).map_err(|e| failed(name, "cannot open the device", e))?;
    for index in 0..request.num_queues {
        let set_up = setup_queue(&file, index, request.queue_size as u16);
        set_up.map_err(|e| failed(name, "cannot set up a queue", e))?;
    }
    vdpa_add(name).map_err(|e| failed(name, "cannot add it to the vDPA bus", e))?;
    bind_driver(name).map_err(|e| {
        let what = match e.raw_os_error() {
            Some(libc::ENODEV) => "the instance does not exist or has no such device",
            Some(libc::EBUSY) => "the instance already uses it through another backend",
            _ => "cannot give the device to the instance",
        };
        failed(name, what, e)
    })?;
    Ok(file)
}

fn write_to(path: &Path, text: &str) -> io::Result<()> {
    // In one piece, and never creating it
    nix::unistd::write(OpenOptions::new().write(true).open(path)?, text.as_bytes())?;
    Ok(())
}

fn bind_driver(name: &str) -> io::Result<()> {
    let device = Path::new(DEVICES).join(name);
    let driver = fs::read_link(device.join("driver")).ok();
    if driver.as_ref().and_then(|d| d.file_name()) == Path::new(DRIVER).file_name() {
        return Ok(());
    }
    write_to(&device.join("driver_override"), "mk_vdpa")?;
    if driver.is_some() {
        let _ = write_to(&device.join("driver/unbind"), name);
    }
    // Unlike drivers_probe this tells why the probe failed
    write_to(&Path::new(DRIVER).join("bind"), name)
}
