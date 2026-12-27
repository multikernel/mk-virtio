// SPDX-License-Identifier: Apache-2.0
//! Outputs of mk-gpud in windows on the desktop, for mk-viewer and for programs
//! that decide more than it does about their windows

mod connection;
mod sdl;

pub use connection::Connection;
pub use sdl::Window;

use mkgl::dmabuf::{DmaBuf, Plane, Sharing};
use mkgl::gl::{Frame, Gl};
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags};
use sdl::{Desktop, UserEvent};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;
use std::os::fd::{AsFd, OwnedFd};

/// How often the windows are asked for what the user does, in ms
const INTERVAL: u16 = 10;

/// What a window's owner has to decide about. Input goes to the instance
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The output is watched. What the instance shows from now on is seen
    Watched,
    /// It cannot be, and its window is closed
    Refused(String),
    /// The user wants that. The window is still open
    CloseRequested,
    /// By the user, in pixels
    Resized(u32, u32),
    Focused,
}

/// What an output shows
#[derive(Default)]
struct Shown {
    /// The request to watch it, until that is answered. Frames that come before
    /// the answer were for the window that was there before
    request: Option<u32>,
    /// By buffer
    textures: BTreeMap<u32, Frame>,
    buffer: Option<u32>,
    /// Buffers that the GPU may still read, and when it has done so
    leaving: Vec<(u32, OwnedFd)>,
    /// The newest frame, if it is not shown yet. None is black
    next: Option<Option<(u32, OwnedFd)>>,
}

fn number(value: &Value) -> io::Result<i32> {
    let n = value.as_i64().and_then(|n| i32::try_from(n).ok());
    n.ok_or_else(|| io::Error::other("a frame that makes no sense"))
}

impl Shown {
    fn import(
        &mut self,
        gl: &Gl,
        sharing: &Sharing,
        params: &Value,
        planes: impl Iterator<Item = OwnedFd>,
    ) -> io::Result<()> {
        let size = (number(&params["width"])?, number(&params["height"])?);
        let new = &params["new"];
        let modifier = new["modifier"].as_str().and_then(|m| m.parse().ok());
        let layout = new["planes"].as_array().into_iter().flatten();
        let planes = planes.zip(layout).map(|(fd, l)| {
            let (offset, stride) = (number(&l[0])?, number(&l[1])?);
            Ok(Plane { fd, offset, stride })
        });
        let buffer = DmaBuf {
            size,
            fourcc: new["fourcc"].as_u64().unwrap_or(0) as u32,
            modifier: modifier.ok_or_else(|| io::Error::other("no modifier"))?,
            planes: planes.collect::<io::Result<_>>()?,
        };
        // Those of another size do not come back
        self.textures.retain(|_, f| {
            if f.size != size {
                gl.delete_texture(f.texture);
            }
            f.size == size
        });
        let texture = sharing.import(gl, &buffer)?;
        let (w, h) = (size.0 as u32, size.1 as u32);
        let frame = Frame::new(texture, (w, h), true, [0, 0, w, h]);
        let frame = frame.ok_or_else(|| io::Error::other("an empty frame"))?;
        self.textures
            .insert(number(&params["buffer"])? as u32, frame);
        Ok(())
    }
}

/// Windows with the numbers of the outputs that they show
pub struct Viewer {
    connection: Connection,
    desktop: Desktop,
    sharing: Sharing,
    outputs: BTreeMap<usize, Shown>,
    requests: u32,
}

impl Viewer {
    pub fn new(connection: Connection) -> io::Result<Viewer> {
        Ok(Viewer {
            connection,
            desktop: Desktop::new()?,
            sharing: Sharing::new()?,
            outputs: BTreeMap::new(),
            requests: 0,
        })
    }

    pub fn has_windows(&self) -> bool {
        !self.outputs.is_empty()
    }

    /// The output has no window yet
    pub fn open(&mut self, output: usize, window: &Window) -> io::Result<()> {
        self.desktop.open(output, window)?;
        self.requests += 1;
        let shown = Shown {
            request: Some(self.requests),
            ..Shown::default()
        };
        self.outputs.insert(output, shown);
        let params = json!({"output": output});
        self.connection
            .send(Some(self.requests), "output.watch", params)
    }

    /// Give the window another size, title or application
    pub fn change(&mut self, output: usize, window: &Window) {
        self.desktop.change(output, window);
    }

    pub fn close(&mut self, output: usize) -> io::Result<()> {
        if !self.forget(output) {
            return Ok(());
        }
        let params = json!({"output": output});
        self.connection.send(None, "output.unwatch", params)
    }

    fn forget(&mut self, output: usize) -> bool {
        let Some(shown) = self.outputs.remove(&output) else {
            return false;
        };
        for frame in shown.textures.values() {
            self.desktop.gl().delete_texture(frame.texture);
        }
        self.desktop.close(output);
        true
    }

    /// Until there may be something to do
    pub fn wait(&self) -> io::Result<()> {
        let leaving = self.outputs.values().flat_map(|s| &s.leaving);
        let fds = std::iter::once(self.connection.as_fd()).chain(leaving.map(|(_, f)| f.as_fd()));
        let mut fds: Vec<_> = fds.map(|fd| PollFd::new(fd, PollFlags::POLLIN)).collect();
        match poll(&mut fds, INTERVAL) {
            Err(Errno::EINTR) | Ok(_) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Show the newest frames, and pass on what the user does
    pub fn run(&mut self) -> io::Result<Vec<(usize, Event)>> {
        let mut events = Vec::new();
        self.release_unused()?;
        while let Some((message, files)) = self.connection.receive()? {
            self.message(&message, files, &mut events)?;
        }
        for output in self.outputs.keys().copied().collect::<Vec<_>>() {
            self.show_next(output)?;
        }
        self.user(&mut events)?;
        Ok(events)
    }

    fn message(
        &mut self,
        message: &Value,
        files: Vec<OwnedFd>,
        events: &mut Vec<(usize, Event)>,
    ) -> io::Result<()> {
        if let Some(id) = message["id"].as_u64() {
            let is_it = |s: &Shown| s.request.map(u64::from) == Some(id);
            let Some((output, shown)) = self.outputs.iter_mut().find(|(_, s)| is_it(s)) else {
                return Ok(());
            };
            let output = *output;
            shown.request = None;
            events.push(match &message["error"] {
                Value::Null => (output, Event::Watched),
                error => {
                    self.forget(output);
                    let why = error["message"].as_str().unwrap_or_default();
                    (output, Event::Refused(why.into()))
                }
            });
            return Ok(());
        }
        if message["method"] != "output.frame" {
            return Ok(());
        }
        let params = &message["params"];
        let output = number(&params["output"])? as usize;
        let shown = self.outputs.get_mut(&output);
        let Some(shown) = shown.filter(|s| s.request.is_none()) else {
            return Ok(());
        };
        let next = match params["buffer"].is_null() {
            true => None,
            false => {
                let mut files = files.into_iter();
                let fence = files.next().ok_or_else(|| io::Error::other("no fence"))?;
                if params["new"].is_object() {
                    shown.import(self.desktop.gl(), &self.sharing, params, files)?;
                }
                Some((number(&params["buffer"])? as u32, fence))
            }
        };
        if let Some(Some((skipped, _))) = shown.next.replace(next) {
            self.release(output, skipped)?;
        }
        Ok(())
    }

    fn show_next(&mut self, output: usize) -> io::Result<()> {
        let Some(shown) = self.outputs.get_mut(&output) else {
            return Ok(());
        };
        let Some(next) = shown.next.take() else {
            return Ok(());
        };
        let buffer = match next {
            Some((buffer, fence)) => {
                self.sharing.wait(fence)?;
                Some(buffer)
            }
            None => None,
        };
        // The one before stays until now, for a window that must be redrawn
        let before = std::mem::replace(&mut shown.buffer, buffer);
        self.show(output);
        if let Some(before) = before {
            let fence = self.sharing.fence(self.desktop.gl())?;
            if let Some(shown) = self.outputs.get_mut(&output) {
                shown.leaving.push((before, fence));
            }
        }
        Ok(())
    }

    fn show(&mut self, output: usize) {
        if let Some(shown) = self.outputs.get(&output) {
            let frame = shown.buffer.and_then(|b| shown.textures.get(&b));
            self.desktop.show(output, frame);
        }
    }

    fn release(&self, output: usize, buffer: u32) -> io::Result<()> {
        let params = json!({"output": output, "buffer": buffer});
        self.connection.send(None, "output.release", params)
    }

    fn release_unused(&mut self) -> io::Result<()> {
        let mut unused = Vec::new();
        for (output, shown) in &mut self.outputs {
            shown.leaving.retain(|(buffer, fence)| {
                let mut fds = [PollFd::new(fence.as_fd(), PollFlags::POLLIN)];
                let is_busy = poll(&mut fds, 0u16) == Ok(0);
                if !is_busy {
                    unused.push((*output, *buffer));
                }
                is_busy
            });
        }
        let release = |(output, buffer)| self.release(output, buffer);
        unused.into_iter().try_for_each(release)
    }

    fn user(&mut self, events: &mut Vec<(usize, Event)>) -> io::Result<()> {
        for (output, event) in self.desktop.events() {
            let (method, params) = match event {
                UserEvent::CloseRequested => {
                    events.push((output, Event::CloseRequested));
                    continue;
                }
                UserEvent::Resized(width, height) => {
                    events.push((output, Event::Resized(width, height)));
                    continue;
                }
                UserEvent::Focused => {
                    events.push((output, Event::Focused));
                    continue;
                }
                UserEvent::Redraw => {
                    self.show(output);
                    continue;
                }
                UserEvent::Key { code, pressed } => {
                    ("input.key", json!({"code": code, "pressed": pressed}))
                }
                UserEvent::Moved(x, y) => ("input.move", json!({"output": output, "x": x, "y": y})),
                UserEvent::Left => ("input.leave", json!({"output": output})),
                UserEvent::Button { code, pressed } => {
                    let params = json!({"output": output, "code": code, "pressed": pressed});
                    ("input.button", params)
                }
                UserEvent::Scrolled {
                    vertical,
                    horizontal,
                } => {
                    let params = json!({"output": output, "vertical": vertical,
                        "horizontal": horizontal, "fine": true});
                    ("input.scroll", params)
                }
            };
            self.connection.send(None, method, params)?;
        }
        Ok(())
    }
}
