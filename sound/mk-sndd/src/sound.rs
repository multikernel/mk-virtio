// SPDX-License-Identifier: Apache-2.0
//! The sound card, whose clock is ours: a message is over when its samples
//! would have been played, however soon the player took them

use mkvirtio::{Backend, Chain, Device, DeviceDesc, DeviceQueue, Event};
use mkvirtio::{F_EVENT_IDX, F_INDIRECT_DESC};
use nix::sys::time::TimeSpec;
use nix::sys::timerfd::{ClockId, Expiration, TimerFd, TimerFlags, TimerSetTimeFlags};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

use crate::player::{Player, PIPE_BYTES};

const VIRTIO_ID_SOUND: u32 = 25;
/// struct virtio_snd_config: jacks, streams, channel maps, controls
const CONFIG: [u8; 16] = [0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

const CONTROL: usize = 0;
const TX: usize = 2;
const QUEUES: usize = 4;

const R_PCM_INFO: u32 = 0x100;
const R_PCM_SET_PARAMS: u32 = 0x101;
const R_PCM_PREPARE: u32 = 0x102;
const R_PCM_RELEASE: u32 = 0x103;
const R_PCM_START: u32 = 0x104;
const R_PCM_STOP: u32 = 0x105;

const S_OK: u32 = 0x8000;
const S_BAD_MSG: u32 = 0x8001;
const S_NOT_SUPP: u32 = 0x8002;

const FORMAT_S16: u8 = 5;
const RATE_48000: u8 = 7;
const CHANNELS: u8 = 2;
const BYTES_PER_SECOND: u64 = 48000 * CHANNELS as u64 * 2;

const STATUS: usize = 4;
const PCM_INFO: usize = 32;
/// In front of the samples: the number of the stream
const XFER: usize = 4;

/// A stream this far behind its clock had a pause, and is not to catch up
const LATE: Duration = Duration::from_millis(100);

pub fn desc(name: &str) -> DeviceDesc<'_> {
    DeviceDesc {
        name,
        device_id: VIRTIO_ID_SOUND,
        features: F_EVENT_IDX | F_INDIRECT_DESC,
        num_queues: QUEUES,
        queue_size: 256,
        config: &CONFIG,
        ..Default::default()
    }
}

fn play_time(bytes: usize) -> Duration {
    Duration::from_nanos((bytes as u64).saturating_mul(1_000_000_000) / BYTES_PER_SECOND)
}

/// Give a message back, as played
fn complete(queue: &DeviceQueue, message: &Chain) {
    // struct virtio_snd_pcm_status: the status, and no latency
    let mut status = [0; 8];
    status[..STATUS].copy_from_slice(&S_OK.to_le_bytes());
    message.write(0, &status);
    queue.push(message, message.writable_len().min(status.len()) as u32);
    queue.notify();
}

/// The fields of a request, all of them u32
fn fields<const N: usize>(request: &Chain) -> Option<[u32; N]> {
    let bytes = request.read(0, 4 * N);
    let mut fields = [0; N];
    for (field, b) in fields.iter_mut().zip(bytes.chunks_exact(4)) {
        *field = u32::from_le_bytes(b.try_into().unwrap());
    }
    (bytes.len() == 4 * N).then_some(fields)
}

/// Returns the status, and what follows it in the answer
fn pcm_info(request: &Chain) -> (u32, Vec<u8>) {
    let [_, start, count, size] = fields(request).unwrap_or_default();
    let room = request.writable_len() >= STATUS + PCM_INFO;
    if (start, count) != (0, 1) || (size as usize) < PCM_INFO || !room {
        return (S_BAD_MSG, Vec::new());
    }
    // struct virtio_snd_pcm_info: a playback stream without features
    let mut info = vec![0; PCM_INFO];
    info[8..16].copy_from_slice(&(1u64 << FORMAT_S16).to_le_bytes());
    info[16..24].copy_from_slice(&(1u64 << RATE_48000).to_le_bytes());
    info[25..27].fill(CHANNELS);
    (S_OK, info)
}

fn set_params(request: &Chain) -> u32 {
    let Some([_, stream, _buffer, _period, features, format]) = fields(request) else {
        return S_BAD_MSG;
    };
    let [channels, format, rate, _] = format.to_le_bytes();
    if stream != 0 {
        S_BAD_MSG
    } else if (features, channels, format, rate) != (0, CHANNELS, FORMAT_S16, RATE_48000) {
        S_NOT_SUPP
    } else {
        S_OK
    }
}

pub struct Sound {
    player: Player,
    running: bool,
    /// The message that is being played
    playing: Option<Chain>,
    /// When it is over, or when the last one was
    due: Instant,
    timer: TimerFd,
}

impl Sound {
    pub fn new(player: Player) -> io::Result<Sound> {
        let flags = TimerFlags::TFD_CLOEXEC | TimerFlags::TFD_NONBLOCK;
        Ok(Sound {
            player,
            running: false,
            playing: None,
            due: Instant::now(),
            timer: TimerFd::new(ClockId::CLOCK_MONOTONIC, flags)?,
        })
    }

    fn step(&mut self, dev: &Device, now: Instant) -> io::Result<()> {
        self.control(dev)?;
        self.play(dev, now)
    }

    fn control(&mut self, dev: &Device) -> io::Result<()> {
        let Some(queue) = dev.queue(CONTROL) else {
            return Ok(());
        };
        while let Some(request) = queue.pop()? {
            let [code] = fields(&request).unwrap_or_default();
            let mut info = Vec::new();
            let status = match code {
                R_PCM_INFO => {
                    let status;
                    (status, info) = pcm_info(&request);
                    status
                }
                R_PCM_SET_PARAMS => set_params(&request),
                R_PCM_PREPARE => S_OK,
                R_PCM_START => {
                    self.player.start();
                    self.running = true;
                    S_OK
                }
                R_PCM_STOP => {
                    self.running = false;
                    S_OK
                }
                R_PCM_RELEASE => {
                    self.release(dev)?;
                    S_OK
                }
                _ => S_NOT_SUPP,
            };
            let answer = [&status.to_le_bytes()[..], &info].concat();
            request.write(0, &answer);
            queue.push(&request, request.writable_len().min(answer.len()) as u32);
            queue.notify();
        }
        Ok(())
    }

    /// The driver waits for every message it has sent before it frees the stream
    fn release(&mut self, dev: &Device) -> io::Result<()> {
        self.running = false;
        self.player.stop();
        let Some(queue) = dev.queue(TX) else {
            return Ok(());
        };
        if let Some(message) = self.playing.take() {
            complete(&queue, &message);
        }
        while let Some(message) = queue.pop()? {
            complete(&queue, &message);
        }
        Ok(())
    }

    fn play(&mut self, dev: &Device, now: Instant) -> io::Result<()> {
        let Some(queue) = dev.queue(TX) else {
            return Ok(());
        };
        while self.running {
            let message = match self.playing.take() {
                Some(message) => message,
                None => {
                    let Some(message) = queue.pop()? else { break };
                    // The driver decides how long it is, the pipe how much counts
                    self.player.write(&message.read(XFER, PIPE_BYTES));
                    if self.due + LATE < now {
                        self.due = now;
                    }
                    self.due += play_time(message.readable_len().saturating_sub(XFER));
                    message
                }
            };
            if now < self.due {
                self.playing = Some(message);
                let left = Expiration::OneShot(TimeSpec::from_duration(self.due - now));
                self.timer.set(left, TimerSetTimeFlags::empty())?;
                break;
            }
            complete(&queue, &message);
        }
        Ok(())
    }
}

impl Backend for Sound {
    fn wake_fds(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.timer.as_fd()]
    }

    fn event(&mut self, _devices: &[Device], _index: usize, event: Event) {
        if event != Event::Started {
            self.running = false;
            self.playing = None;
            self.player.stop();
        }
    }

    fn run(&mut self, devices: &[Device]) -> io::Result<()> {
        // Or it stays readable. play() sets it again
        self.timer.unset()?;
        self.step(&devices[0], Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mkvirtio::testing::{Guest, Reply};
    use nix::poll::{poll, PollFd, PollFlags};
    use nix::sys::signal::{SigSet, Signal};
    use std::ffi::CString;

    /// 10 ms
    const PERIOD: usize = BYTES_PER_SECOND as usize / 100;

    struct Card {
        guest: Guest,
        dev: Device,
        sound: Sound,
        now: Instant,
    }

    fn sh(script: &str) -> Vec<CString> {
        [c"sh", c"-c", &CString::new(script).unwrap()]
            .map(CString::from)
            .into()
    }

    impl Card {
        fn new(player: Vec<CString>) -> Card {
            let (mut guest, mut dev) = Guest::new(desc("snd"));
            guest.start();
            dev.next_event().unwrap();
            Card {
                guest,
                dev,
                sound: Sound::new(Player::new(player).unwrap()).unwrap(),
                now: Instant::now(),
            }
        }

        fn step(&mut self) {
            self.sound.step(&self.dev, self.now).unwrap();
        }

        fn ask(&mut self, request: &[u32], room: usize) -> Reply {
            let request: Vec<u8> = request.iter().flat_map(|v| v.to_le_bytes()).collect();
            let head = self.guest.send(CONTROL, &[&request], &[room]);
            self.step();
            self.guest.reply(CONTROL, head).expect("no answer")
        }

        /// The status of a request that has no other answer
        fn command(&mut self, request: &[u32]) -> u32 {
            let reply = self.ask(request, STATUS);
            assert_eq!(reply.written, 4);
            u32::from_le_bytes(reply.data.try_into().unwrap())
        }

        fn send(&mut self, samples: &[u8]) -> u16 {
            self.guest.send(TX, &[&[0; XFER], samples], &[8])
        }

        fn is_over(&mut self, head: u16) -> bool {
            let reply = self.guest.reply(TX, head);
            if let Some(reply) = &reply {
                assert_eq!(reply.written, 8);
                assert_eq!(reply.data, [0, 0x80, 0, 0, 0, 0, 0, 0]);
            }
            reply.is_some()
        }
    }

    fn params(stream: u32, features: u32, format: [u8; 4]) -> [u32; 6] {
        let format = u32::from_le_bytes(format);
        [R_PCM_SET_PARAMS, stream, 15360, 3840, features, format]
    }

    #[test]
    fn the_stream_is_described() {
        let mut card = Card::new(vec![]);
        let reply = card.ask(&[R_PCM_INFO, 0, 1, 32], STATUS + PCM_INFO);
        assert_eq!(reply.written, 36);
        let mut info = [0; 36];
        info[1] = 0x80;
        (info[12], info[20]) = (1 << 5, 1 << 7);
        (info[29], info[30]) = (2, 2);
        assert_eq!(reply.data, info);
        for bad in [
            &[R_PCM_INFO, 1, 1, 32][..],
            &[R_PCM_INFO, 0, 2, 32],
            &[R_PCM_INFO, 0, 1, 31],
            &[R_PCM_INFO, 0, 1],
        ] {
            let reply = card.ask(bad, STATUS + PCM_INFO);
            assert_eq!((reply.written, reply.data[0]), (4, 1), "{bad:?}");
        }
        assert_eq!(card.command(&[R_PCM_INFO, 0, 1, 32]), S_BAD_MSG);
    }

    #[test]
    fn only_one_format_is_taken() {
        let mut card = Card::new(vec![]);
        let good = [CHANNELS, FORMAT_S16, RATE_48000, 0];
        assert_eq!(card.command(&params(0, 0, good)), S_OK);
        assert_eq!(card.command(&params(1, 0, good)), S_BAD_MSG);
        assert_eq!(card.command(&params(0, 0, good)[..5]), S_BAD_MSG);
        assert_eq!(card.command(&params(0, 1, good)), S_NOT_SUPP);
        for (at, value) in [(0, 1), (1, FORMAT_S16 + 1), (2, RATE_48000 - 1)] {
            let mut bad = good;
            bad[at] = value;
            assert_eq!(card.command(&params(0, 0, bad)), S_NOT_SUPP, "{bad:?}");
        }
        assert_eq!(card.command(&[0x200]), S_NOT_SUPP);
    }

    #[test]
    fn messages_take_as_long_as_their_samples() {
        let mut card = Card::new(vec![]);
        let start = card.now;
        let heads: Vec<_> = (0..3).map(|_| card.send(&[1; PERIOD])).collect();
        card.step();
        assert!(!card.is_over(heads[0]), "it was not started");
        card.command(&[R_PCM_START, 0]);
        for (ms, over) in [(9, vec![]), (10, vec![0]), (19, vec![]), (31, vec![1, 2])] {
            card.now = start + Duration::from_millis(ms);
            card.step();
            let now_over: Vec<_> = (0..3).filter(|i| card.is_over(heads[*i])).collect();
            assert_eq!(now_over, over, "after {ms} ms");
        }
        // After a pause the next one takes its time again
        card.now += Duration::from_secs(1);
        let late = card.send(&[1; PERIOD]);
        card.step();
        assert!(!card.is_over(late));
        card.now += Duration::from_millis(10);
        card.step();
        assert!(card.is_over(late));
    }

    #[test]
    fn the_timer_tells_when_a_message_is_over() {
        let mut card = Card::new(vec![]);
        card.command(&[R_PCM_START, 0]);
        // Long enough for a busy machine
        let heads: Vec<_> = (0..20).map(|_| card.send(&[1; PERIOD])).collect();
        let devices = [card.dev];
        card.sound.run(&devices).unwrap();
        assert!(card.guest.reply(TX, heads[19]).is_none());
        while card.guest.reply(TX, heads[19]).is_none() {
            let fds = card.sound.wake_fds();
            let mut fds = [PollFd::new(fds[0], PollFlags::POLLIN)];
            assert_eq!(poll(&mut fds, 1000u16).unwrap(), 1);
            card.sound.run(&devices).unwrap();
        }
        let fds = card.sound.wake_fds();
        let mut fds = [PollFd::new(fds[0], PollFlags::POLLIN)];
        assert_eq!(poll(&mut fds, 0u16).unwrap(), 0, "it is still readable");
    }

    #[test]
    fn stop_holds_messages_and_release_returns_them() {
        let mut card = Card::new(vec![]);
        card.command(&[R_PCM_START, 0]);
        let heads = [card.send(&[1; PERIOD]), card.send(&[1; PERIOD])];
        card.step();
        assert_eq!(card.command(&[R_PCM_STOP, 0]), S_OK);
        card.now += Duration::from_secs(1);
        card.step();
        assert!(!heads.iter().any(|h| card.is_over(*h)));
        assert_eq!(card.command(&[R_PCM_RELEASE, 0]), S_OK);
        assert!(heads.iter().all(|h| card.is_over(*h)));
    }

    #[test]
    fn a_reset_forgets_the_stream() {
        let mut card = Card::new(vec![]);
        card.command(&[R_PCM_START, 0]);
        card.send(&[1; PERIOD]);
        card.step();
        card.guest.stop();
        let event = card.dev.next_event().unwrap().unwrap();
        card.sound.event(&[], 0, event);
        card.guest.start();
        card.dev.next_event().unwrap();
        let head = card.send(&[1; PERIOD]);
        card.now += Duration::from_secs(1);
        card.step();
        assert!(!card.is_over(head), "nobody has started it");
    }

    /// What a player writes to a file, once it is there
    fn output(path: &std::path::Path) -> Vec<u8> {
        let end = Instant::now() + Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now() < end, "the player has not ended");
            std::thread::sleep(Duration::from_millis(5));
        }
        let data = std::fs::read(path).unwrap();
        std::fs::remove_file(path).unwrap();
        data
    }

    fn output_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("mk-sndd-{}-{name}", std::process::id()))
    }

    #[test]
    fn the_player_gets_the_samples_and_then_the_end() {
        let path = output_path("samples");
        let p = path.display();
        let mut card = Card::new(sh(&format!("cat > {p}.new; mv {p}.new {p}")));
        let samples: Vec<u8> = (0..2 * PERIOD).map(|i| (i / 7) as u8).collect();
        for _ in 0..2 {
            card.command(&[R_PCM_START, 0]);
            for period in samples.chunks(PERIOD) {
                card.send(period);
                card.step();
                card.now += Duration::from_millis(10);
                card.step();
            }
            card.command(&[R_PCM_RELEASE, 0]);
            assert_eq!(output(&path), samples);
        }
    }

    #[test]
    fn a_player_that_does_not_play_holds_up_nothing() {
        for script in ["sleep 1", "exit 0"] {
            let mut card = Card::new(sh(script));
            card.command(&[R_PCM_START, 0]);
            for _ in 0..50 {
                let head = card.send(&[1; PERIOD]);
                card.step();
                card.now += Duration::from_millis(10);
                card.step();
                assert!(card.is_over(head));
            }
        }
        let mut card = Card::new(vec![c"/nonexistent".into()]);
        assert_eq!(card.command(&[R_PCM_START, 0]), S_OK);
    }

    #[test]
    fn the_player_has_its_signals() {
        let path = output_path("signals");
        let p = path.display();
        let script = format!("grep -E 'Sig(Blk|Ign)' /proc/$$/status > {p}.new; mv {p}.new {p}");
        let blocked = SigSet::from_iter([Signal::SIGTERM, Signal::SIGINT]);
        blocked.thread_block().unwrap();
        let mut card = Card::new(sh(&script));
        card.command(&[R_PCM_START, 0]);
        let text = String::from_utf8(output(&path)).unwrap();
        let masks = text.lines().map(|l| l.split_whitespace().last().unwrap());
        let masks: Vec<_> = masks.map(|m| u64::from_str_radix(m, 16).unwrap()).collect();
        let bit = |s: Signal| 1u64 << (s as i32 - 1);
        assert_eq!(masks[0] & (bit(Signal::SIGTERM) | bit(Signal::SIGINT)), 0);
        assert_eq!(masks[1] & (bit(Signal::SIGPIPE) | bit(Signal::SIGCHLD)), 0);
    }
}
