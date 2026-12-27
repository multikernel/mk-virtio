// SPDX-License-Identifier: Apache-2.0
//! Serves a virtio-snd device of a multikernel instance: one playback stream,
//! 16 bit, 48 kHz, stereo

mod player;
mod sound;

use mkvirtio::{serve, Exit, Instance};
use std::ffi::{CString, OsString};
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::process::ExitCode;

use player::Player;
use sound::Sound;

const USAGE: &str = "\
usage: mk-virtio run --instance NAME --devices snd -- mk-sndd [PLAYER [ARGUMENT]...]

PLAYER is started for each stream, and gets its samples on standard input:
16 bit little endian, 48 kHz, stereo. Without one there is silence.";

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Vec<CString>, String> {
    let mut args = args.into_iter().peekable();
    if args.next_if(|a| a == "--").is_none() {
        if let Some(option) = args.next_if(|a| a.as_encoded_bytes().starts_with(b"-")) {
            return Err(format!("unknown option {}", option.display()));
        }
    }
    let player: Result<_, _> = args.map(|a| CString::new(a.into_vec())).collect();
    player.map_err(|_| "bad argument".into())
}

fn run(player: Vec<CString>) -> io::Result<Exit> {
    let instance = Instance::connect()?;
    let mut sound = Sound::new(Player::new(player)?)?;
    let dev = match instance.create(sound::desc(instance.only_device()?)) {
        Ok(dev) => dev,
        Err(e) => return Ok(Exit::not_created(&e)),
    };
    instance.ready()?;
    serve(&instance, &mut [dev], &mut sound)
}

fn main() -> ExitCode {
    let exit = match parse(std::env::args_os().skip(1)) {
        Ok(player) => run(player).unwrap_or_else(|e| {
            eprintln!("mk-sndd: {e}");
            Exit::Failure
        }),
        Err(e) => {
            eprintln!("mk-sndd: {e}\n{USAGE}");
            Exit::Usage
        }
    };
    exit.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_of_the_player_are_its_own() {
        let parse_line = |line: &str| parse(line.split_whitespace().map(OsString::from));
        for line in ["pw-cat --raw -", "-- pw-cat --raw -"] {
            let player = parse_line(line).unwrap();
            assert_eq!(player, [c"pw-cat", c"--raw", c"-"].map(CString::from));
        }
        assert!(parse_line("").unwrap().is_empty());
        assert!(parse_line("--user 1:1 pw-cat").is_err());
    }
}
