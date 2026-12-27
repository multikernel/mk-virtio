// SPDX-License-Identifier: Apache-2.0
//! Starts a daemon that serves virtio devices of a multikernel instance
//!
//! It becomes the daemon, after it has left its privileges to a child. So the
//! caller has one process to deal with, which is the daemon. With --background
//! that is a child, and the caller gets its PID.

mod broker;
mod control;
mod netlink;

use broker::{detach, Broker};
use mkvirtio::protocol::{is_device_name, ENV_DEVICES, ENV_SOCKET, NAME_MAX};
use mkvirtio::Exit;
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use nix::sys::prctl::set_no_new_privs;
use nix::sys::signal::{signal, SigHandler, Signal};
use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
use nix::sys::wait::{waitpid, WaitStatus};
use nix::unistd::{
    dup2_stdin, dup2_stdout, execvp, fork, setgid, setgroups, setsid, setuid, ForkResult, Gid, Uid,
};
use std::convert::Infallible;
use std::ffi::{CString, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
usage: mk-virtio run --instance NAME --devices NAME[,NAME]... [--user UID:GID]
                     [--screen CARD] [--ready-fd N | --background]
                     [--] PROGRAM [ARGUMENT]...

PROGRAM serves the devices, and may create no others. With --user it runs
without privileges. \"ready\" is written to --ready-fd once it serves them.
With --background it is left running once it does, and its PID is printed.
With --screen it may show something on the machine's own screen, through a
display device such as /dev/dri/card0.";

#[derive(Debug)]
struct Options {
    instance: String,
    devices: Vec<String>,
    user: Option<(Uid, Gid)>,
    screen: Option<PathBuf>,
    ready_fd: Option<RawFd>,
    background: bool,
    program: Vec<CString>,
}

/// UID:GID, neither of them root's
fn parse_user(user: &str) -> Option<(Uid, Gid)> {
    let id = |s: &str| match s.bytes().all(|b| b.is_ascii_digit()) {
        true => s.parse().ok().filter(|id| *id != 0 && *id != u32::MAX),
        false => None,
    };
    let (uid, gid) = user.split_once(':')?;
    Some((Uid::from_raw(id(uid)?), Gid::from_raw(id(gid)?)))
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Options, String> {
    let mut args = args.into_iter().peekable();
    if args.next().is_none_or(|a| a != "run") {
        return Err("no command".into());
    }
    let (mut instance, mut devices, mut user, mut ready_fd) = (None, None, None, None);
    let mut screen = None;
    let mut background = false;
    while let Some(arg) = args.next_if(|a| a.as_encoded_bytes().starts_with(b"--")) {
        if arg == "--" {
            break;
        }
        let arg = arg.to_string_lossy().into_owned();
        if ![
            "--instance",
            "--devices",
            "--user",
            "--screen",
            "--ready-fd",
            "--background",
        ]
        .contains(&&arg[..])
        {
            return Err(format!("unknown option {arg}"));
        }
        if arg == "--background" {
            background = true;
            continue;
        }
        let value = args.next().ok_or(format!("{arg} needs a value"))?;
        let bad = || format!("bad {arg} {}", value.display());
        let value = value.to_str().ok_or_else(bad)?;
        match &arg[..] {
            // mk_vdpa splits the name of a device at its first dot
            "--instance" if is_device_name(value) && !value.contains('.') => {
                instance = Some(value.to_string());
            }
            "--devices" if value.split(',').all(is_device_name) => {
                devices = Some(value.split(',').map(str::to_string).collect());
            }
            "--user" => user = Some(parse_user(value).ok_or_else(bad)?),
            "--screen" => screen = Some(PathBuf::from(value)),
            "--ready-fd" => {
                let fd = value.parse().ok().filter(|fd| *fd > libc::STDERR_FILENO);
                ready_fd = Some(fd.ok_or_else(bad)?);
            }
            _ => return Err(bad()),
        }
    }
    let program: Result<Vec<_>, _> = args.map(|a| CString::new(a.into_vec())).collect();
    let options = Options {
        instance: instance.ok_or("no --instance")?,
        devices: devices.ok_or("no --devices")?,
        user,
        screen,
        ready_fd,
        background,
        program: program.map_err(|_| "bad argument")?,
    };
    if options.background && options.ready_fd.is_some() {
        return Err("--background and --ready-fd exclude each other".into());
    }
    let (instance, devices) = (&options.instance, &options.devices);
    if devices
        .iter()
        .any(|d| instance.len() + 1 + d.len() >= NAME_MAX)
    {
        return Err("too long a name".into());
    }
    match options.program.is_empty() {
        true => Err("no program".into()),
        false => Ok(options),
    }
}

/// Go on in a child, for which this returns None. The caller's process waits
/// until the daemon serves its devices or has failed
fn background(options: &mut Options) -> io::Result<Option<ExitCode>> {
    let (mut reader, writer) = io::pipe()?;
    // SAFETY: there are no threads
    let child = match unsafe { fork()? } {
        ForkResult::Parent { child } => child,
        ForkResult::Child => {
            setsid()?;
            let null = File::options().read(true).write(true).open("/dev/null")?;
            dup2_stdin(&null)?;
            // $(mk-virtio run --background ...) waits until nobody has it
            dup2_stdout(&null)?;
            options.ready_fd = Some(OwnedFd::from(writer).into_raw_fd());
            return Ok(None);
        }
    };
    drop(writer);
    let mut told = String::new();
    reader.read_to_string(&mut told)?;
    if told == "ready\n" {
        println!("{child}");
        return Ok(Some(Exit::Success.into()));
    }
    let code = match waitpid(child, None)? {
        // It has ended without being ready, whatever it says
        WaitStatus::Exited(_, 0) => Exit::Failure.into(),
        WaitStatus::Exited(_, code) => ExitCode::from(code as u8),
        status => {
            eprintln!("mk-virtio: the daemon did not get ready: {status:?}");
            Exit::Failure.into()
        }
    };
    Ok(Some(code))
}

fn run(options: &Options) -> io::Result<Infallible> {
    let context = |what: &str, e: nix::Error| {
        let e = io::Error::from(e);
        io::Error::new(e.kind(), format!("{what}: {e}"))
    };
    let ready = options.ready_fd.map(|fd| {
        // SAFETY: the caller has opened it for this and nothing else
        unsafe { OwnedFd::from_raw_fd(fd) }
    });
    if let Some(ready) = &ready {
        let flags = FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC);
        fcntl(ready, flags).map_err(|e| context("--ready-fd", e))?;
    }
    let (ours, theirs) = socketpair(
        AddressFamily::Unix,
        SockType::SeqPacket,
        None,
        SockFlag::SOCK_CLOEXEC,
    )?;
    // SAFETY: there are no threads
    if let ForkResult::Child = unsafe { fork()? } {
        let code = match detach(theirs, ready) {
            Ok((sock, ready)) => {
                let screen = options.screen.as_deref();
                Broker::new(&options.instance, &options.devices, screen, ready).run(&sock);
                0
            }
            Err(e) => {
                eprintln!("mk-virtio: broker: {e}");
                1
            }
        };
        // SAFETY: nothing of the other process must be cleaned up here
        unsafe { libc::_exit(code) }
    }

    if let Some((uid, gid)) = options.user {
        let drop_privileges = || {
            setgroups(&[])?;
            setgid(gid)?;
            setuid(uid)?;
            set_no_new_privs()
        };
        drop_privileges().map_err(|e| context("--user", e))?;
    }
    fcntl(&ours, FcntlArg::F_SETFD(FdFlag::empty()))?;
    std::env::set_var(ENV_SOCKET, ours.as_raw_fd().to_string());
    std::env::set_var(ENV_DEVICES, options.devices.join(","));
    // Ignored since Rust has started us, and that would be inherited
    // SAFETY: no handler of ours is involved
    unsafe { signal(Signal::SIGPIPE, SigHandler::SigDfl)? };
    let program = &options.program[0];
    execvp(program, &options.program).map_err(|e| context(&program.to_string_lossy(), e))
}

fn main() -> ExitCode {
    let mut options = match parse(std::env::args_os().skip(1)) {
        Ok(options) => options,
        Err(e) => {
            eprintln!("mk-virtio: {e}\n{USAGE}");
            return Exit::Usage.into();
        }
    };
    if options.background {
        match background(&mut options) {
            Ok(Some(code)) => return code,
            Ok(None) => {}
            Err(e) => {
                eprintln!("mk-virtio: --background: {e}");
                return Exit::Failure.into();
            }
        }
    }
    let Err(e) = run(&options);
    eprintln!("mk-virtio: {e}");
    Exit::Failure.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Result<Options, String> {
        parse(line.split_whitespace().map(OsString::from))
    }

    #[test]
    fn options_end_at_the_program() {
        for dashes in ["", "-- "] {
            let line = format!(
                "run --instance web --devices gpu,kbd --user 7:8 --screen /dev/dri/card0 --ready-fd 9 {dashes}prog --user x"
            );
            let o = parse_line(&line).unwrap();
            assert_eq!(
                (&o.instance[..], &o.devices[..]),
                ("web", &["gpu".into(), "kbd".into()][..])
            );
            assert_eq!(o.user, Some((Uid::from_raw(7), Gid::from_raw(8))));
            assert_eq!(o.screen, Some(PathBuf::from("/dev/dri/card0")));
            assert_eq!(o.ready_fd, Some(9));
            assert_eq!(o.program, [c"prog", c"--user", c"x"].map(CString::from));
        }
    }

    #[test]
    fn bad_options_are_refused() {
        let long = "n".repeat(252);
        for line in [
            "",
            "run",
            "web --instance web --devices rng prog",
            "run --devices rng prog",
            "run --instance web prog",
            "run --instance web --devices rng",
            "run --instance web --devices rng --",
            "run --instance web.x --devices rng prog",
            "run --instance ../web --devices rng prog",
            "run --instance web --devices rng, prog",
            "run --instance web --devices ../rng prog",
            "run --instance web --devices rng --ready-fd 2 prog",
            "run --instance web --devices rng --what 2 prog",
            "run --instance web --devices rng --ready-fd 9 --background prog",
            "run --instance web --devices rng --user",
            &format!("run --instance {long} --devices rng prog"),
        ] {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    #[test]
    fn root_is_no_user() {
        for user in [
            "",
            "1000",
            "a:b",
            "0:0",
            "1000:",
            "1000:1000x",
            "-1:1000",
            "1000:0",
            "+1:+1",
            "4294967295:1",
            "1:1:1",
        ] {
            assert_eq!(parse_user(user), None, "{user}");
        }
    }
}
