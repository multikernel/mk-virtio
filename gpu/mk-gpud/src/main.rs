// SPDX-License-Identifier: Apache-2.0
//! Serves the virtio-gpu device of a multikernel instance, and its keyboard and
//! pointers. What it shows goes to viewers such as mk-viewer, or onto the
//! machine's own screen

mod control;
mod daemon;
mod edid;
mod export;
mod gpu;
mod host_input;
mod input;
mod kms;
mod renderer;
#[cfg(test)]
mod testing;

use mkgl::headless::Headless;
use mkvirtio::{serve, Exit, Instance};
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::os::fd::{FromRawFd, RawFd};
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;

use control::Server;
use daemon::Daemon;
use export::Exports;
use gpu::{size_is_valid, Gpu};
use host_input::{Evdev, HostInput};
use input::{Inputs, Kind};
use renderer::Virgl;

const USAGE: &str = "\
usage: mk-virtio run --instance NAME --devices gpu[,keyboard][,pointer][,pointerN]... --
           mk-gpud --control SOCKET [--size WxH]
                   [--host-keyboard DEVICE]... [--host-input NAME=DEVICE]...
                   [--screen-keys CODE[+CODE]...]

The instance's output 0 has the given size, and each pointerN brings an output
N that a client can connect. mk-viewer shows them in windows. It is a client of
SOCKET, see PROTOCOL.md.

While the instance has the machine's screen it also has the input devices of
the machine given here, any but a keyboard as its own device NAME. Each is a
path, or fd:N for one that the caller has opened. --screen-keys, as Linux input
codes, give the screen back, and ask for it otherwise.";

/// All that a device can have, and an output each
const MAX_OUTPUTS: usize = 16;

#[derive(Debug, PartialEq)]
enum Source {
    Path(PathBuf),
    Fd(RawFd),
}

impl Source {
    fn parse(text: &str) -> Option<Source> {
        match text.strip_prefix("fd:") {
            Some(fd) => fd.parse().ok().filter(|fd| *fd > 2).map(Source::Fd),
            None => (!text.is_empty()).then(|| Source::Path(text.into())),
        }
    }

    fn open(&self) -> io::Result<Arc<Evdev>> {
        let file = match self {
            Source::Path(path) => File::open(path)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?,
            // SAFETY: the caller has opened it for this and nothing else
            Source::Fd(fd) => unsafe { File::from_raw_fd(*fd) },
        };
        Evdev::new(file).map(Arc::new)
    }
}

#[derive(Debug, PartialEq)]
struct Options {
    size: (u32, u32),
    control: PathBuf,
    host_keyboards: Vec<Source>,
    host_inputs: Vec<(String, Source)>,
    screen_keys: Vec<u16>,
}

fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let size = (w.parse().ok()?, h.parse().ok()?);
    size_is_valid(size.0, size.1).then_some(size)
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Options, String> {
    let mut args = args.into_iter();
    let mut options = Options {
        size: (1920, 1080),
        control: PathBuf::new(),
        host_keyboards: Vec::new(),
        host_inputs: Vec::new(),
        screen_keys: Vec::new(),
    };
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy().into_owned();
        let known = [
            "--size",
            "--control",
            "--host-keyboard",
            "--host-input",
            "--screen-keys",
        ];
        if !known.contains(&&arg[..]) {
            return Err(format!("unknown option {arg}"));
        }
        let value = args.next().ok_or(format!("{arg} needs a value"))?;
        let bad = || format!("bad {arg} {}", value.display());
        if arg == "--control" {
            options.control = value.into();
            continue;
        }
        let value = value.to_str().ok_or_else(bad)?;
        match &arg[..] {
            "--size" => options.size = parse_size(value).ok_or_else(bad)?,
            "--host-keyboard" => {
                let source = Source::parse(value).ok_or_else(bad)?;
                options.host_keyboards.push(source);
            }
            "--host-input" => {
                let (name, source) = value.split_once('=').ok_or_else(bad)?;
                let source = Source::parse(source).ok_or_else(bad)?;
                options.host_inputs.push((name.to_string(), source));
            }
            _ => {
                let codes: Result<_, _> = value.split('+').map(str::parse).collect();
                options.screen_keys = codes.map_err(|_| bad())?;
            }
        }
    }
    match options.control.as_os_str().is_empty() {
        true => Err("no --control".into()),
        false => Ok(options),
    }
}

#[derive(Debug, PartialEq)]
enum Role {
    Gpu,
    Keyboard,
    /// Of an output
    Pointer(usize),
    /// One of --host-input
    Host(usize),
}

/// What each device is there for, by its name
fn roles(devices: &[String], options: &Options) -> Result<Vec<Role>, String> {
    let role = |name: &String| {
        let hosts = &options.host_inputs;
        if let Some(i) = hosts.iter().position(|(host, _)| host == name) {
            return Ok(Role::Host(i));
        }
        let number = name.strip_prefix("pointer").map(|n| (n, n.parse()));
        match (&name[..], number) {
            ("gpu", _) => Ok(Role::Gpu),
            ("keyboard", _) => Ok(Role::Keyboard),
            ("pointer", _) => Ok(Role::Pointer(0)),
            (_, Some((text, Ok(n @ 1..MAX_OUTPUTS)))) if text == n.to_string() => {
                Ok(Role::Pointer(n))
            }
            _ => Err(format!("no use for a device {name}")),
        }
    };
    let roles: Vec<_> = devices.iter().map(role).collect::<Result<_, _>>()?;
    if !roles.contains(&Role::Gpu) {
        return Err("there is no device gpu".into());
    }
    if let Some(i) = (0..options.host_inputs.len()).find(|i| !roles.contains(&Role::Host(*i))) {
        return Err(format!(
            "{} is not one of the devices",
            options.host_inputs[i].0
        ));
    }
    Ok(roles)
}

/// What goes wrong before there are any devices
enum Error {
    Usage(String),
    Io(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

fn run(options: Options) -> Result<Exit, Error> {
    let instance = Instance::connect()?;
    let roles = roles(instance.devices(), &options).map_err(Error::Usage)?;

    let mut host_input = HostInput::new(options.screen_keys);
    for source in &options.host_keyboards {
        host_input.add(source.open()?, None);
    }
    let open = |(_, source): &(String, Source)| source.open();
    let evdevs: Vec<_> = options
        .host_inputs
        .iter()
        .map(open)
        .collect::<Result<_, _>>()?;
    let server = Server::new(&options.control);
    let server = server.map_err(|e| io::Error::other(format!("--control: {e}")))?;

    let contexts = Rc::new(Headless::new()?);
    let viewers = Box::new(Exports::new(contexts.clone())?);
    let renderer = Box::new(Virgl::new(contexts)?);
    let outputs = roles.iter().map(|r| match r {
        Role::Pointer(n) => n + 1,
        _ => 1,
    });
    let gpu = Gpu::new(viewers, renderer, outputs.max().unwrap_or(1), options.size);
    let config = gpu.config();
    let mut inputs = Inputs::default();
    let mut gpu_index = 0;
    let mut devices = Vec::new();
    for (index, (name, role)) in instance.devices().iter().zip(roles).enumerate() {
        let kind = match role {
            Role::Gpu => None,
            Role::Keyboard => Some(Kind::Keyboard),
            Role::Pointer(output) => Some(Kind::Pointer(output)),
            Role::Host(i) => {
                host_input.add(evdevs[i].clone(), Some(index));
                Some(Kind::Machine(evdevs[i].clone()))
            }
        };
        let desc = match kind {
            None => {
                gpu_index = index;
                Gpu::desc(name, &config)
            }
            Some(kind) => {
                inputs.add(index, &kind);
                kind.desc(name)
            }
        };
        match instance.create(desc) {
            Ok(dev) => devices.push(dev),
            Err(e) => return Ok(Exit::not_created(&e)),
        }
    }
    let screen = instance.screen()?;
    let mut daemon = Daemon::new((gpu_index, gpu), inputs, host_input, screen, server)?;
    instance.ready()?;
    Ok(serve(&instance, &mut devices, &mut daemon)?)
}

fn main() -> ExitCode {
    let result = match parse(std::env::args_os().skip(1)) {
        Ok(options) => run(options),
        Err(e) => Err(Error::Usage(e)),
    };
    let exit = result.unwrap_or_else(|e| match e {
        Error::Usage(e) => {
            eprintln!("mk-gpud: {e}\n{USAGE}");
            Exit::Usage
        }
        Error::Io(e) => {
            eprintln!("mk-gpud: {e}");
            Exit::Failure
        }
    });
    exit.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Options, String> {
        parse(line.split_whitespace().map(OsString::from))
    }

    #[test]
    fn options_are_understood() {
        let o = parse_line(
            "--size 800x600 --control /tmp/s --host-keyboard fd:3 \
             --host-input pad=/dev/input/event5 --screen-keys 125+42+193",
        );
        let expected = Options {
            size: (800, 600),
            control: "/tmp/s".into(),
            host_keyboards: vec![Source::Fd(3)],
            host_inputs: vec![("pad".into(), Source::Path("/dev/input/event5".into()))],
            screen_keys: vec![125, 42, 193],
        };
        assert_eq!(o, Ok(expected));
        for line in [
            "--size 800",
            "--size 100x100",
            "--size 5000x1000",
            "--size",
            "--what",
            "window",
            "--host-input /dev/input/event5",
            "--host-keyboard fd:x",
            "--host-keyboard fd:1",
            "--screen-keys 1+",
        ] {
            assert!(
                parse_line(&format!("--control s {line}")).is_err(),
                "{line}"
            );
        }
        assert!(parse_line("--size 800x600").is_err());
    }

    #[test]
    fn devices_have_roles_by_their_names() {
        let roles = |names: &str, line: &str| {
            let names: Vec<_> = names.split(',').map(str::to_string).collect();
            super::roles(&names, &parse_line(&format!("--control s {line}")).unwrap())
        };
        let pad = "--host-input pad=fd:3";
        assert_eq!(
            roles("pad,gpu,keyboard,pointer,pointer15", pad).unwrap(),
            [
                Role::Host(0),
                Role::Gpu,
                Role::Keyboard,
                Role::Pointer(0),
                Role::Pointer(15)
            ]
        );
        assert!(roles("keyboard", "").is_err());
        assert!(roles("gpu", pad).is_err());
        for name in [
            "pad",
            "pointer0",
            "pointer16",
            "pointer01",
            "pointer+1",
            "blk@0",
        ] {
            assert!(roles(&format!("gpu,{name}"), "").is_err(), "{name}");
        }
    }
}
