// SPDX-License-Identifier: Apache-2.0
//! The main loop of a daemon

use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::io;
use std::os::fd::BorrowedFd;
use std::process::ExitCode;

use crate::device::{Device, Event};
use crate::instance::Instance;

/// What a daemon does with its devices
///
/// It may take its time: the kernel gets its answers from other threads.
pub trait Backend {
    /// More descriptors that run() is called for, when they are readable
    fn wake_fds(&self) -> Vec<BorrowedFd<'_>> {
        Vec::new()
    }

    /// Something has happened to `devices[index]`
    fn event(&mut self, _devices: &[Device], _index: usize, _event: Event) {}

    /// Look after all queues. An error means that the driver has broken one,
    /// and ends the daemon
    fn run(&mut self, devices: &[Device]) -> io::Result<()>;
}

/// How a daemon ends, as its exit code
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Exit {
    Success = 0,
    Failure = 1,
    Usage = 2,
    /// The instance uses the device through another backend
    Late = 3,
    /// The driver has broken a queue
    Broken = 4,
    /// The kernel has taken a device away
    Gone = 5,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> ExitCode {
        ExitCode::from(exit as u8)
    }
}

impl Exit {
    /// For an error of [`Instance::create`]
    pub fn not_created(error: &io::Error) -> Exit {
        match error.raw_os_error() {
            Some(libc::EBUSY) => return Exit::Late,
            // The broker has reported it
            Some(_) => {}
            None => eprintln!("mk-virtio: {error}"),
        }
        Exit::Failure
    }
}

/// Serve the devices until something ends that
pub fn serve(
    instance: &Instance,
    devices: &mut [Device],
    backend: &mut dyn Backend,
) -> io::Result<Exit> {
    loop {
        if wait(instance.stop_fd(), devices, backend)? {
            return Ok(Exit::Success);
        }
        if let Some(exit) = turn(devices, backend)? {
            return Ok(exit);
        }
    }
}

/// True if the daemon is to stop
fn wait(stop: BorrowedFd, devices: &[Device], backend: &dyn Backend) -> io::Result<bool> {
    let of_devices = devices.iter().flat_map(Device::fds);
    let mut fds: Vec<_> = std::iter::once(stop)
        .chain(of_devices)
        .chain(backend.wake_fds())
        .map(|fd| PollFd::new(fd, PollFlags::POLLIN))
        .collect();
    match poll(&mut fds, PollTimeout::NONE) {
        Err(Errno::EINTR) => return Ok(false),
        result => result?,
    };
    Ok(fds[0].any().unwrap_or(true))
}

fn turn(devices: &mut [Device], backend: &mut dyn Backend) -> io::Result<Option<Exit>> {
    for i in 0..devices.len() {
        while let Some(event) = devices[i].next_event()? {
            if event == Event::Gone {
                return Ok(Some(Exit::Gone));
            }
            backend.event(devices, i, event);
        }
        devices[i].clear_kicks();
    }
    if let Err(e) = backend.run(devices) {
        eprintln!("mk-virtio: bad virtqueue, giving the device up: {e}");
        return Ok(Some(Exit::Broken));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Guest;
    use crate::DeviceDesc;

    /// Answers each request of any device with the number of that device
    #[derive(Default)]
    struct Echo {
        events: Vec<(usize, Event)>,
    }

    impl Backend for Echo {
        fn event(&mut self, _: &[Device], index: usize, event: Event) {
            self.events.push((index, event));
        }

        fn run(&mut self, devices: &[Device]) -> io::Result<()> {
            for (i, dev) in devices.iter().enumerate() {
                let Some(queue) = dev.queue(0) else { continue };
                while let Some(chain) = queue.pop()? {
                    chain.write(0, &[i as u8]);
                    queue.push(&chain, 1);
                    queue.notify();
                }
            }
            Ok(())
        }
    }

    #[test]
    fn several_devices_are_served() {
        let desc = || DeviceDesc {
            name: "dev",
            device_id: 4,
            num_queues: 1,
            queue_size: 8,
            ..Default::default()
        };
        let (mut a, dev_a) = Guest::new(desc());
        let (mut b, dev_b) = Guest::new(desc());
        let mut devices = [dev_a, dev_b];
        let mut echo = Echo::default();
        b.start();
        let head = b.send(0, &[], &[1]);
        assert_eq!(turn(&mut devices, &mut echo).unwrap(), None);
        assert_eq!(b.reply(0, head).unwrap().data, [1]);
        a.start();
        let head = a.send(0, &[], &[1]);
        assert_eq!(turn(&mut devices, &mut echo).unwrap(), None);
        assert_eq!(a.reply(0, head).unwrap().data, [0]);
        b.stop();
        turn(&mut devices, &mut echo).unwrap();
        assert_eq!(
            echo.events,
            [
                (1, Event::Started),
                (0, Event::Started),
                (1, Event::Stopped)
            ]
        );
        // No device ID allows an empty buffer
        a.send(0, &[], &[0]);
        assert_eq!(turn(&mut devices, &mut echo).unwrap(), Some(Exit::Broken));
    }
}
