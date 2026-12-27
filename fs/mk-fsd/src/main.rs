// SPDX-License-Identifier: Apache-2.0
//! Shares a directory of the host with a multikernel instance, over virtio-fs

mod fs;
mod nodes;
#[cfg(test)]
mod tests;
mod wire;

use mkvirtio::{
    serve, Backend, Chain, Device, DeviceDesc, Event, Exit, Instance, F_EVENT_IDX, F_INDIRECT_DESC,
};
use nix::fcntl::{open, OFlag};
use nix::sys::eventfd::{EfdFlags, EventFd};
use nix::sys::resource::{getrlimit, setrlimit, Resource};
use nix::sys::stat::{umask, Mode};
use std::ffi::OsString;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};

use crate::fs::Fs;

const USAGE: &str = "\
usage: mk-virtio run --instance NAME --devices fs@N --user UID:GID
           mk-fsd --tag TAG [--readonly] DIRECTORY

The instance mounts it with: mount -t virtiofs TAG MOUNTPOINT";
const VIRTIO_ID_FS: u32 = 26;
const TAG_SIZE: usize = 36;
/// One for urgent requests, which only forget files, and one for the others
const QUEUES: usize = 2;
const WORKERS: usize = 8;

#[derive(Debug, PartialEq)]
struct Options {
    tag: String,
    readonly: bool,
    directory: PathBuf,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let (mut tag, mut readonly, mut directory) = (None, false, None);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--tag") => {
                let value = args.next().ok_or("--tag needs a value")?;
                let value = value.into_string().map_err(|_| "bad --tag")?;
                if value.is_empty() || value.len() > TAG_SIZE {
                    return Err(format!("a tag has 1 to {TAG_SIZE} bytes"));
                }
                tag = Some(value);
            }
            Some("--readonly") => readonly = true,
            Some(a) if a.starts_with("--") => return Err(format!("unknown option {a}")),
            _ if directory.is_some() => return Err("more than one directory".into()),
            _ => directory = Some(PathBuf::from(arg)),
        }
    }
    Ok(Options {
        tag: tag.ok_or("no --tag")?,
        readonly,
        directory: directory.ok_or("no directory")?,
    })
}

struct Job {
    fs: Arc<Fs>,
    queue: usize,
    chain: Chain,
}

struct Done {
    queue: usize,
    chain: Chain,
    written: u32,
}

struct Results {
    done: Mutex<Vec<Done>>,
    wake: EventFd,
}

impl Results {
    fn work(&self, jobs: &Mutex<Receiver<Job>>) {
        loop {
            let next = jobs.lock().unwrap_or_else(PoisonError::into_inner).recv();
            let Ok(Job { fs, queue, chain }) = next else {
                return;
            };
            let written = fs.handle(&chain);
            // Before the answer: a file may be closed by it
            drop(fs);
            let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
            done.push(Done {
                queue,
                chain,
                written,
            });
            drop(done);
            let _ = self.wake.write(1);
        }
    }
}

struct Server {
    root: OwnedFd,
    readonly: bool,
    fs: Arc<Fs>,
    jobs: Sender<Job>,
    results: Arc<Results>,
}

impl Server {
    fn new(root: OwnedFd, readonly: bool) -> io::Result<Server> {
        let flags = EfdFlags::EFD_CLOEXEC | EfdFlags::EFD_NONBLOCK;
        let results = Arc::new(Results {
            done: Mutex::default(),
            wake: EventFd::from_flags(flags)?,
        });
        let (jobs, receiver) = channel();
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..WORKERS {
            let (results, receiver) = (results.clone(), receiver.clone());
            std::thread::Builder::new().spawn(move || results.work(&receiver))?;
        }
        Ok(Server {
            fs: Arc::new(Fs::new(root.try_clone()?, readonly)?),
            root,
            readonly,
            jobs,
            results,
        })
    }
}

impl Backend for Server {
    fn wake_fds(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.results.wake.as_fd()]
    }

    fn event(&mut self, _devices: &[Device], _index: usize, event: Event) {
        if event != Event::Stopped {
            return;
        }
        // The next driver knows none of the files of this one
        let new = self.root.try_clone();
        match new.and_then(|root| Ok(Fs::new(root, self.readonly)?)) {
            Ok(fs) => self.fs = Arc::new(fs),
            Err(e) => eprintln!("mk-fsd: cannot close the files of the last driver: {e}"),
        }
    }

    fn run(&mut self, devices: &[Device]) -> io::Result<()> {
        let _ = self.results.wake.read();
        let done = std::mem::take(
            &mut *self
                .results
                .done
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for index in 0..QUEUES {
            let Some(queue) = devices[0].queue(index) else {
                continue;
            };
            for done in done.iter().filter(|done| done.queue == index) {
                queue.push(&done.chain, done.written);
            }
            while let Some(chain) = queue.pop()? {
                let fs = self.fs.clone();
                let job = Job {
                    fs,
                    queue: index,
                    chain,
                };
                self.jobs.send(job).map_err(io::Error::other)?;
            }
            queue.notify();
        }
        Ok(())
    }
}

/// struct virtio_fs_config
fn config(tag: &str) -> [u8; TAG_SIZE + 4] {
    let mut config = [0; TAG_SIZE + 4];
    config[..tag.len()].copy_from_slice(tag.as_bytes());
    let request_queues = QUEUES as u32 - 1;
    config[TAG_SIZE..].copy_from_slice(&request_queues.to_le_bytes());
    config
}

fn desc<'a>(name: &'a str, config: &'a [u8]) -> DeviceDesc<'a> {
    DeviceDesc {
        name,
        device_id: VIRTIO_ID_FS,
        features: F_EVENT_IDX | F_INDIRECT_DESC,
        num_queues: QUEUES,
        queue_size: 256,
        config,
        ..Default::default()
    }
}

fn open_root(options: &Options) -> io::Result<OwnedFd> {
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    open(&options.directory, flags, Mode::empty()).map_err(|e| {
        let e = io::Error::from(e);
        io::Error::new(e.kind(), format!("{}: {e}", options.directory.display()))
    })
}

fn run(options: &Options) -> io::Result<Exit> {
    let instance = Instance::connect()?;
    let root = open_root(options)?;
    // Each file that the instance remembers is open here
    let (_, most) = getrlimit(Resource::RLIMIT_NOFILE)?;
    setrlimit(Resource::RLIMIT_NOFILE, most, most)?;
    // The instance has applied the umask of its process
    umask(Mode::empty());
    let mut server = Server::new(root, options.readonly)?;
    let config = config(&options.tag);
    let dev = match instance.create(desc(instance.only_device()?, &config)) {
        Ok(dev) => dev,
        Err(e) => return Ok(Exit::not_created(&e)),
    };
    instance.ready()?;
    serve(&instance, &mut [dev], &mut server)
}

fn main() -> ExitCode {
    let options = parse(std::env::args_os().skip(1)).and_then(|options| {
        // Root in the instance could then do as root what it likes to the
        // directory, such as leave setuid programs there
        match nix::unistd::geteuid().is_root() {
            true => Err("does not run as root, see mk-virtio run --user".into()),
            false => Ok(options),
        }
    });
    let exit = match options {
        Ok(options) => run(&options).unwrap_or_else(|e| {
            eprintln!("mk-fsd: {e}");
            Exit::Failure
        }),
        Err(e) => {
            eprintln!("mk-fsd: {e}\n{USAGE}");
            Exit::Usage
        }
    };
    exit.into()
}
