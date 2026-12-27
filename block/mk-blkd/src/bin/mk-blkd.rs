// SPDX-License-Identifier: Apache-2.0
//! Serves a virtio-blk device of a multikernel instance from a disk image

use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::{BorrowedFd, FromRawFd, RawFd};
use std::path::PathBuf;
use std::process::ExitCode;

use blkd::disk::{self, Disk, Format};
use blkd::engine::Engine;
use mkvirtio::{serve, Backend, Device, DeviceDesc, Event, Exit, Instance};

const USAGE: &str = "\
usage: mk-virtio run --instance NAME --devices blk@N
           mk-blkd --format raw|qcow2 [--readonly] FILE | --image-fd N

--image-fd is for an image that the caller has opened, as mk-blkd may not.";
const VIRTIO_ID_BLOCK: u32 = 2;
const QUEUE_SIZE: u16 = 256;
const WORKERS: usize = 8;

#[derive(Debug, PartialEq)]
enum Image {
    Path(PathBuf),
    Fd(RawFd),
}

#[derive(Debug)]
struct Options {
    format: Format,
    readonly: bool,
    image: Image,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Options, String> {
    let (mut format, mut readonly, mut image) = (None, false, None);
    while let Some(arg) = args.next() {
        let mut value = || -> Result<String, String> {
            let v = args
                .next()
                .ok_or(format!("{} needs a value", arg.display()))?;
            v.into_string()
                .map_err(|v| format!("bad value {}", v.display()))
        };
        let new = match arg.to_str() {
            Some("--format") => {
                format = Some(value()?.parse()?);
                continue;
            }
            Some("--readonly") => {
                readonly = true;
                continue;
            }
            Some("--image-fd") => {
                let fd = value()?.parse().ok().filter(|fd| *fd >= 0);
                Image::Fd(fd.ok_or("bad --image-fd")?)
            }
            Some(a) if a.starts_with("--") => return Err(format!("unknown option {a}")),
            _ => Image::Path(PathBuf::from(arg)),
        };
        if image.replace(new).is_some() {
            return Err("more than one image".into());
        }
    }
    Ok(Options {
        format: format.ok_or("no --format")?,
        readonly,
        image: image.ok_or("no image")?,
    })
}

fn open(options: &Options) -> io::Result<Box<dyn Disk>> {
    match &options.image {
        Image::Path(path) => disk::open(path, options.format, options.readonly),
        Image::Fd(fd) => {
            // SAFETY: the caller has opened it for us and nothing else
            let file = unsafe { File::from_raw_fd(*fd) };
            disk::open_file(file, options.format, options.readonly)
        }
    }
}

struct Blk(Engine);

impl Backend for Blk {
    fn wake_fds(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.0.completion_fd()]
    }

    fn event(&mut self, _devices: &[Device], _index: usize, event: Event) {
        match event {
            Event::Started => self.0.started(),
            Event::Stopped => self.0.stopped(),
            Event::Gone => {}
        }
    }

    fn run(&mut self, devices: &[Device]) -> io::Result<()> {
        match devices[0].queue(0) {
            Some(queue) => self.0.run(&queue),
            None => {
                self.0.clear_completion();
                Ok(())
            }
        }
    }
}

fn run(options: &Options) -> io::Result<Exit> {
    let instance = Instance::connect()?;
    let name = instance.only_device()?;
    let in_image = |e: io::Error| io::Error::new(e.kind(), format!("{:?}: {e}", options.image));
    let disk = open(options)?;
    // The first flush also writes out what others have left in the page cache,
    // like a fresh copy of the image. The guest would have to wait for that
    disk.flush().map_err(in_image)?;
    let engine = Engine::new(disk.into(), options.readonly, name, WORKERS);
    let created = instance.create(DeviceDesc {
        name,
        device_id: VIRTIO_ID_BLOCK,
        features: engine.features(),
        num_queues: 1,
        queue_size: QUEUE_SIZE,
        config: &engine.config(),
        ..Default::default()
    });
    let dev = match created {
        Ok(dev) => dev,
        Err(e) => return Ok(Exit::not_created(&e)),
    };
    instance.ready()?;

    let mut blk = Blk(engine);
    let exit = serve(&instance, &mut [dev], &mut blk);
    blk.0.shutdown().map_err(in_image)?;
    exit
}

fn main() -> ExitCode {
    let exit = match parse(std::env::args_os().skip(1)) {
        Ok(options) => run(&options).unwrap_or_else(|e| {
            eprintln!("mk-blkd: {e}");
            Exit::Failure
        }),
        Err(e) => {
            eprintln!("mk-blkd: {e}\n{USAGE}");
            Exit::Usage
        }
    };
    exit.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Options, String> {
        parse(line.split_whitespace().map(OsString::from))
    }

    #[test]
    fn one_image_is_needed() {
        let o = parse_line("--format qcow2 a.img --readonly").unwrap();
        assert_eq!(o.image, Image::Path("a.img".into()));
        assert!(o.readonly && o.format == Format::Qcow2);
        let o = parse_line("--format raw --image-fd 5").unwrap();
        assert_eq!(o.image, Image::Fd(5));
        for line in [
            "",
            "a.img",
            "--format raw",
            "--format vmdk a.img",
            "--format raw a.img b.img",
            "--format raw a.img --image-fd 5",
            "--format raw --image-fd -1",
            "--format raw --what a.img",
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }
}
