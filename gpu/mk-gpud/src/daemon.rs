// SPDX-License-Identifier: Apache-2.0
//! What the devices, the machine's own devices and the clients of the control
//! socket have to do with each other

use mkgl::gl::Image;
use mkvirtio::{Backend, Device, Event, Screen};
use nix::fcntl::{fcntl, FcntlArg, SealFlag};
use nix::sys::memfd::{memfd_create, MFdFlags};
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::ptr::null_mut;

use crate::control::{self, Method, Refusal, Request, Server};
use crate::gpu::Gpu;
use crate::host_input::{HostEvent, HostInput};
use crate::input::{Inputs, CLICK};
use crate::kms::Kms;

/// Of one client in one turn, so that the instance gets its turn, too
const REQUESTS: usize = 64;

pub struct Daemon {
    gpu: Gpu,
    /// Among the devices of the daemon
    gpu_index: usize,
    inputs: Inputs,
    host_input: HostInput,
    /// Of the machine, if we may have it
    screen: Option<Screen>,
    screen_taken: bool,
    server: Server,
    /// The clients that get the frames of outputs, by output
    viewers: BTreeMap<usize, u64>,
    timer: TimerFd,
}

/// A copy that the client can map, and we do not change any more
fn image_file(image: &Image) -> io::Result<File> {
    let flags = MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING;
    let mut file = File::from(memfd_create("capture", flags)?);
    file.write_all(&image.pixels)?;
    let seals = SealFlag::F_SEAL_WRITE
        | SealFlag::F_SEAL_GROW
        | SealFlag::F_SEAL_SHRINK
        | SealFlag::F_SEAL_SEAL;
    fcntl(&file, FcntlArg::F_ADD_SEALS(seals))?;
    Ok(file)
}

/// What a request leads to, and a descriptor that goes with it. An error
/// outside means that the driver has broken a queue
type Outcome = io::Result<Result<(Value, Option<File>), Refusal>>;

fn done(result: Result<(), Refusal>) -> Outcome {
    Ok(result.map(|()| (json!({}), None)))
}

impl Daemon {
    pub fn new(
        (gpu_index, gpu): (usize, Gpu),
        inputs: Inputs,
        host_input: HostInput,
        screen: Option<Screen>,
        server: Server,
    ) -> io::Result<Daemon> {
        let flags = TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK;
        Ok(Daemon {
            gpu,
            gpu_index,
            inputs,
            host_input,
            screen,
            screen_taken: false,
            server,
            viewers: BTreeMap::new(),
            timer: TimerFd::new(ClockId::CLOCK_MONOTONIC, flags)?,
        })
    }

    fn tell(&mut self, name: &str, params: Value) {
        self.server.tell(name, params);
    }

    fn serve_clients(&mut self, devices: &[Device]) -> io::Result<()> {
        for client in self.server.accept() {
            for _ in 0..REQUESTS {
                let Some(Request { id, method }) = self.server.receive(client) else {
                    break;
                };
                let outcome = match method {
                    Ok(method) => self.execute(devices, client, method)?,
                    Err(refusal) => Err(refusal),
                };
                let Some(id) = id else {
                    continue;
                };
                let (result, file) = match outcome {
                    Ok((value, file)) => (Ok(value), file),
                    Err(refusal) => (Err(refusal), None),
                };
                let files: Vec<_> = file.iter().map(|f| f.as_fd()).collect();
                self.server
                    .send(client, &control::answer(&id, result), &files);
            }
            // Before the next client, which may be the same program again and
            // want the same outputs
            self.drop_viewers();
        }
        Ok(())
    }

    fn execute(&mut self, devices: &[Device], client: u64, method: Method) -> Outcome {
        let dev = &devices[self.gpu_index];
        match method {
            Method::Status => Ok(Ok((self.status(), None))),
            Method::Connect(c) => done(self.gpu.connect(dev, c.output, c.width, c.height)),
            Method::Disconnect(d) => done(self.gpu.disconnect(dev, d.output)),
            Method::Capture(c) => Ok(self.capture(c.output)),
            Method::Watch(w) => {
                let watched = self.gpu.watch(w.output);
                if watched.is_ok() {
                    self.viewers.insert(w.output, client);
                }
                done(watched)
            }
            Method::Unwatch(w) => {
                self.viewers.remove(&w.output);
                done(self.gpu.unwatch(w.output))
            }
            Method::Release(r) if self.viewers.get(&r.output) != Some(&client) => done(Err(
                Refusal::absent("the output has another viewer or none"),
            )),
            Method::Release(r) => {
                self.gpu.release(r.output, r.buffer);
                done(Ok(()))
            }
            Method::TakeScreen => match self.take_screen() {
                Ok(()) => {
                    let events = self.host_input.take(true);
                    self.host_events(devices, events)?;
                    done(Ok(()))
                }
                refused => done(refused),
            },
            Method::ReleaseScreen if !self.screen_taken => {
                done(Err(Refusal::already("the screen is not taken")))
            }
            Method::ReleaseScreen => {
                let events = self.host_input.take(false);
                self.host_events(devices, events)?;
                done(self.release_screen())
            }
            Method::Key(_) if !self.inputs.has_keyboard() => {
                done(Err(Refusal::unsupported("there is no keyboard")))
            }
            Method::Key(k) => done(Ok(self.inputs.key(devices, k.code, k.pressed)?)),
            Method::Move(control::Move { output, .. })
            | Method::Button(control::Button { output, .. })
            | Method::Scroll(control::Scroll { output, .. })
            | Method::Leave(control::Output { output })
                if !self.inputs.has_pointer(output) =>
            {
                let why = format!("output {output} has no pointer");
                done(Err(Refusal::unsupported(why)))
            }
            Method::Move(m) => done(Ok(self.inputs.moved(devices, m.output, m.x, m.y)?)),
            Method::Leave(l) => done(Ok(self.inputs.left(devices, l.output)?)),
            Method::Button(b) => {
                self.inputs.button(devices, b.output, b.code, b.pressed)?;
                done(Ok(()))
            }
            Method::Scroll(s) => {
                let clicks = |n: i32| if s.fine { n } else { n.saturating_mul(CLICK) };
                self.inputs.scrolled(
                    devices,
                    s.output,
                    clicks(s.vertical),
                    clicks(s.horizontal),
                )?;
                done(Ok(()))
            }
        }
    }

    /// Forget the viewers that are gone
    fn drop_viewers(&mut self) {
        let gone = self.viewers.iter().filter(|(_, c)| !self.server.has(**c));
        for output in gone.map(|(n, _)| *n).collect::<Vec<_>>() {
            self.viewers.remove(&output);
            // It has one, or there would be none here
            let _ = self.gpu.unwatch(output);
        }
    }

    fn send_frames(&mut self) {
        for (output, frame) in self.gpu.exported() {
            let Some(viewer) = self.viewers.get(&output) else {
                continue;
            };
            let mut params = json!({"output": output});
            let mut files = Vec::new();
            if let Some(frame) = &frame {
                params["buffer"] = frame.buffer.into();
                params["width"] = frame.size.0.into();
                params["height"] = frame.size.1.into();
                files.push(frame.fence.as_fd());
                if let Some(new) = &frame.new {
                    let layout = new.planes.iter().map(|p| json!([p.offset, p.stride]));
                    params["new"] = json!({
                        "fourcc": new.fourcc,
                        "modifier": new.modifier.to_string(),
                        "planes": layout.collect::<Vec<_>>(),
                    });
                    files.extend(new.planes.iter().map(|p| p.fd.as_fd()));
                }
            }
            let event = control::event("output.frame", params);
            self.server.send(*viewer, &event, &files);
        }
    }

    fn status(&self) -> Value {
        let outputs = self.gpu.outputs().enumerate();
        let outputs = outputs.map(|(n, (size, watched))| match size {
            Some((w, h)) => json!({"output": n, "watched": watched, "connected": true,
                "width": w, "height": h}),
            None => json!({"output": n, "watched": watched, "connected": false}),
        });
        json!({
            "running": self.gpu.is_running(),
            "screen": self.screen_taken,
            "frames": self.gpu.frames(),
            "outputs": outputs.collect::<Vec<_>>(),
        })
    }

    fn capture(&mut self, output: usize) -> Result<(Value, Option<File>), Refusal> {
        let image = self.gpu.capture(output)?;
        let file = image_file(&image).map_err(Refusal::failed)?;
        let result = json!({
            "width": image.width,
            "height": image.height,
            "stride": 4 * image.width,
            "format": "RGBX8888",
        });
        Ok((result, Some(file)))
    }

    fn take_screen(&mut self) -> Result<(), Refusal> {
        if self.screen_taken {
            return Err(Refusal::already("the screen is taken"));
        }
        let none = || Refusal::unsupported("mk-virtio run was given no --screen");
        let screen = self.screen.as_ref().ok_or_else(none)?;
        screen.take().map_err(|e| match e.raw_os_error() {
            Some(libc::EBUSY) => Refusal::already("somebody else has the screen"),
            _ => Refusal::failed(e),
        })?;
        let contexts = self.gpu.contexts();
        contexts.make_current(null_mut());
        let kms = Kms::new(screen.as_fd(), contexts.is_gles()).and_then(|mut kms| {
            kms.start()?;
            Ok(kms)
        });
        match kms {
            Ok(kms) => self.gpu.set_panel(Some(Box::new(kms))),
            Err(e) => {
                let _ = screen.leave();
                return Err(Refusal::failed(e));
            }
        }
        self.screen_taken = true;
        Ok(())
    }

    fn release_screen(&mut self) -> Result<(), Refusal> {
        self.screen_taken = false;
        self.gpu.set_panel(None);
        match &self.screen {
            Some(screen) => screen.leave().map_err(Refusal::failed),
            None => Ok(()),
        }
    }

    fn host_events(&mut self, devices: &[Device], events: Vec<HostEvent>) -> io::Result<()> {
        for event in events {
            match event {
                HostEvent::Key(code, pressed) => self.inputs.key(devices, code, pressed)?,
                HostEvent::Input(to, kind, code, value) => {
                    self.inputs.add_event(to, kind, code, value);
                }
                HostEvent::Sync(to) => self.inputs.sync(devices, to)?,
                HostEvent::Requested => self.tell("screen.requested", json!({})),
                HostEvent::Released => {
                    // Whoever listens may be gone, and the user must not be
                    // stuck on this screen
                    if let Err(e) = self.release_screen() {
                        eprintln!("mk-gpud: the screen: {}", e.message);
                    }
                    self.tell("screen.released", json!({}));
                }
            }
        }
        Ok(())
    }
}

impl Backend for Daemon {
    fn wake_fds(&self) -> Vec<BorrowedFd<'_>> {
        let fds = self.server.fds().chain(self.host_input.fds());
        fds.chain([self.timer.as_fd()]).collect()
    }

    fn event(&mut self, devices: &[Device], index: usize, event: Event) {
        if index != self.gpu_index {
            return self.inputs.event(index, event);
        }
        if let Err(e) = self.gpu.event(&devices[index], event) {
            eprintln!("mk-gpud: {e}");
        }
        match event {
            Event::Started => self.tell("instance.started", json!({})),
            _ => self.tell("instance.stopped", json!({})),
        }
    }

    fn run(&mut self, devices: &[Device]) -> io::Result<()> {
        // Or it stays readable
        self.timer.unset()?;
        self.gpu.run(&devices[self.gpu_index])?;
        self.send_frames();
        self.inputs.run(devices)?;
        let events = self.host_input.read();
        self.host_events(devices, events)?;
        self.serve_clients(devices)?;
        self.send_frames();
        // An event may have been too much for a client
        self.drop_viewers();
        if let Some(interval) = self.gpu.interval() {
            let next = Expiration::OneShot(TimeSpec::from_duration(interval));
            self.timer.set(next, TimerSetTimeFlags::empty())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
