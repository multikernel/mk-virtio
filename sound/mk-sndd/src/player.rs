// SPDX-License-Identifier: Apache-2.0
//! The process that plays what it reads from its standard input

use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::spawn::{posix_spawnp, PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags};
use nix::sys::signal::{signal, SigHandler, SigSet, Signal};
use std::ffi::CString;
use std::io::{self, pipe, PipeWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;

/// What waits in the pipe is heard that much later: 85 ms
pub const PIPE_BYTES: usize = 16384;

pub struct Player {
    /// Empty for none
    command: Vec<CString>,
    input: Option<PipeWriter>,
    /// The guest decides how often it is tried
    has_failed: bool,
}

impl Player {
    pub fn new(command: Vec<CString>) -> io::Result<Player> {
        // Nobody waits for a player that has ended
        // SAFETY: no handler of ours is involved
        unsafe { signal(Signal::SIGCHLD, SigHandler::SigIgn)? };
        Ok(Player {
            command,
            input: None,
            has_failed: false,
        })
    }

    pub fn start(&mut self) {
        if self.command.is_empty() || self.input.is_some() {
            return;
        }
        match self.spawn() {
            Ok(input) => self.input = Some(input),
            Err(e) if !self.has_failed => {
                self.has_failed = true;
                eprintln!("mk-sndd: {}: {e}", self.command[0].to_string_lossy());
            }
            Err(_) => {}
        }
    }

    /// std::process::Command would need glibc 2.39
    fn spawn(&self) -> io::Result<PipeWriter> {
        let (theirs, ours) = pipe()?;
        fcntl(&ours, FcntlArg::F_SETPIPE_SZ(PIPE_BYTES as i32))?;
        fcntl(&ours, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;

        let mut actions = PosixSpawnFileActions::init()?;
        actions.add_dup2(theirs.as_raw_fd(), 0)?;
        // The signals that we ignore, or block to read them from a descriptor
        let mut attr = PosixSpawnAttr::init()?;
        attr.set_flags(
            PosixSpawnFlags::POSIX_SPAWN_SETSIGDEF | PosixSpawnFlags::POSIX_SPAWN_SETSIGMASK,
        )?;
        attr.set_sigdefault(&SigSet::from_iter([Signal::SIGCHLD, Signal::SIGPIPE]))?;
        attr.set_sigmask(&SigSet::empty())?;
        let env: Vec<_> = std::env::vars_os()
            .filter_map(|(k, v)| CString::new([k.as_bytes(), b"=", v.as_bytes()].concat()).ok())
            .collect();
        posix_spawnp(&self.command[0], &actions, &attr, &self.command, &env)?;
        Ok(ours)
    }

    /// What there is no room for is lost
    pub fn write(&mut self, samples: &[u8]) {
        let Some(input) = &mut self.input else { return };
        match input.write(samples) {
            Err(e) if e.raw_os_error() != Some(Errno::EAGAIN as i32) => self.input = None,
            _ => {}
        }
    }

    /// It ends once it has read the rest
    pub fn stop(&mut self) {
        self.input = None;
    }
}
