// SPDX-License-Identifier: Apache-2.0
//! Shows an output of mk-gpud in a window on the desktop, and passes on what
//! the user does there. It can end and come back while the instance runs

use mkwindow::{Connection, Event, Viewer, Window};
use serde_json::json;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
usage: mk-viewer [--output N] [--size WxH] [--title TITLE] [--app-id ID] SOCKET

SOCKET is what mk-gpud was given as --control. In the window, Ctrl+Alt+G gives
all keys to the instance, and F11 fills the screen.";
const DEFAULT_SIZE: (u32, u32) = (1280, 720);
const MAX_WINDOW: u32 = 8192;

#[derive(Debug, Default, PartialEq)]
struct Options {
    socket: PathBuf,
    output: usize,
    size: Option<(u32, u32)>,
    title: Option<String>,
    app_id: String,
}

fn parse(args: impl IntoIterator<Item = String>) -> Option<Options> {
    let mut args = args.into_iter();
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        match &arg[..] {
            "--output" => options.output = args.next()?.parse().ok()?,
            "--size" => {
                let size = args.next()?;
                let (w, h) = size.split_once('x')?;
                let size = (w.parse().ok()?, h.parse().ok()?);
                let is_good = |n| (1..=MAX_WINDOW).contains(&n);
                options.size = Some(size).filter(|(w, h)| is_good(*w) && is_good(*h));
                options.size?;
            }
            "--title" => options.title = Some(args.next()?),
            "--app-id" => options.app_id = args.next()?,
            _ if arg.starts_with('-') || !options.socket.as_os_str().is_empty() => return None,
            _ => options.socket = arg.into(),
        }
    }
    (!options.socket.as_os_str().is_empty()).then_some(options)
}

fn run(options: Options) -> io::Result<()> {
    let output = options.output;
    let connection = Connection::new(&options.socket)?;
    connection.send(Some(0), "status", json!({}))?;
    let status = connection.wait_for(|m| m["id"] == 0)?;
    let of_output = &status["result"]["outputs"][output];
    let known = |side: &str| of_output[side].as_u64().map(|n| n as u32);
    let size = options.size.or(known("width").zip(known("height")));
    let (width, height) = size.unwrap_or(DEFAULT_SIZE);

    let window = Window {
        width,
        height,
        title: options.title.unwrap_or("mk-viewer".into()),
        app_id: options.app_id,
    };
    let mut viewer = Viewer::new(connection)?;
    viewer.open(output, &window)?;
    loop {
        viewer.wait()?;
        for (_, event) in viewer.run()? {
            match event {
                Event::CloseRequested => return Ok(()),
                Event::Refused(why) => return Err(io::Error::other(why)),
                Event::Watched | Event::Resized(..) | Event::Focused => {}
            }
        }
    }
}

fn main() -> ExitCode {
    let Some(options) = parse(std::env::args().skip(1)) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mk-viewer: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_understood() {
        let parse = |line: &str| super::parse(line.split(' ').map(str::to_string));
        let expected = Options {
            socket: "/tmp/s".into(),
            output: 2,
            size: Some((800, 600)),
            title: Some("a".into()),
            app_id: "b".into(),
        };
        let line = "--output 2 --size 800x600 /tmp/s --title a --app-id b";
        assert_eq!(parse(line), Some(expected));
        for line in [
            "",
            "--output 1",
            "a b",
            "a --size 0x5",
            "a --size 5",
            "a --what",
        ] {
            assert_eq!(parse(line), None, "{line}");
        }
    }
}
