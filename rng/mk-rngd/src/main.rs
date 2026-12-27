// SPDX-License-Identifier: Apache-2.0
//! Serves a virtio-rng device of a multikernel instance. The smallest user of
//! mkvirtio, and the test vehicle for it

use mkvirtio::{serve, Backend, Device, DeviceDesc, Exit, Instance, F_EVENT_IDX, F_INDIRECT_DESC};
use std::fs::File;
use std::io::{self, Read};
use std::process::ExitCode;

const USAGE: &str = "usage: mk-virtio run --instance NAME --devices rng mk-rngd";
const VIRTIO_ID_RNG: u32 = 4;
/// The driver takes less than it asked for, and asks again
const MAX_REPLY: usize = 1 << 16;

struct Rng(File);

impl Backend for Rng {
    fn run(&mut self, devices: &[Device]) -> io::Result<()> {
        let Some(queue) = devices[0].queue(0) else {
            return Ok(());
        };
        while let Some(chain) = queue.pop()? {
            let mut data = vec![0; chain.writable_len().min(MAX_REPLY)];
            self.0
                .read_exact(&mut data)
                .expect("/dev/urandom always has more");
            chain.write(0, &data);
            queue.push(&chain, data.len() as u32);
            queue.notify();
        }
        Ok(())
    }
}

fn desc(name: &str) -> DeviceDesc<'_> {
    DeviceDesc {
        name,
        device_id: VIRTIO_ID_RNG,
        features: F_EVENT_IDX | F_INDIRECT_DESC,
        num_queues: 1,
        queue_size: 256,
        ..Default::default()
    }
}

fn run() -> io::Result<Exit> {
    let instance = Instance::connect()?;
    let mut rng = Rng(File::open("/dev/urandom")?);
    let dev = match instance.create(desc(instance.only_device()?)) {
        Ok(dev) => dev,
        Err(e) => return Ok(Exit::not_created(&e)),
    };
    instance.ready()?;
    serve(&instance, &mut [dev], &mut rng)
}

fn main() -> ExitCode {
    if std::env::args_os().len() > 1 {
        eprintln!("{USAGE}");
        return Exit::Usage.into();
    }
    let exit = run().unwrap_or_else(|e| {
        eprintln!("mk-rngd: {e}");
        Exit::Failure
    });
    exit.into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mkvirtio::testing::Guest;

    #[test]
    fn requests_are_filled() {
        let (mut guest, dev) = Guest::new(desc("rng"));
        let mut devices = [dev];
        let mut rng = Rng(File::open("/dev/urandom").unwrap());
        guest.start();
        devices[0].next_event().unwrap();
        let small = guest.send(0, &[], &[40, 24]);
        let large = guest.send(0, &[], &[MAX_REPLY + 1]);
        rng.run(&devices).unwrap();
        let reply = guest.reply(0, small).unwrap();
        assert_eq!(reply.written, 64);
        assert!(reply.data.iter().any(|b| *b != 0));
        assert_eq!(guest.reply(0, large).unwrap().written, MAX_REPLY as u32);
        assert!(guest.interrupts(0) > 0);
    }
}
