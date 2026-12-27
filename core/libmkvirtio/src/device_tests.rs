// SPDX-License-Identifier: Apache-2.0
use std::sync::atomic::Ordering;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use crate::testing::*;
use crate::{Device, DeviceDesc, Event, F_EVENT_IDX};

const NUM: u16 = 8;
const CONFIG: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

const GET_VQ_STATE: u32 = 0;
const SET_STATUS: u32 = 1;
const UPDATE_IOTLB: u32 = 2;

fn desc() -> DeviceDesc<'static> {
    DeviceDesc {
        name: "dev",
        device_id: 4,
        num_queues: 2,
        queue_size: NUM,
        config: &CONFIG,
        ..Default::default()
    }
}

/// Only the first of its queues is used
fn new(desc: DeviceDesc) -> (Guest, Device) {
    let (guest, dev) = Guest::new(desc);
    guest.host.layouts.lock().unwrap()[1].1 = 0;
    (guest, dev)
}

fn started() -> (Guest, Device) {
    let (mut guest, mut dev) = new(desc());
    guest.start();
    assert_eq!(dev.next_event().unwrap(), Some(Event::Started));
    (guest, dev)
}

/// How many regions the device has mapped
fn mapped(guest: &Guest) -> usize {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
    maps.lines()
        .filter(|l| l.contains(&guest.host.name))
        .count()
        - 1
}

fn byte(guest: &Guest, offset: u64) -> u8 {
    guest.host.read(offset, 1)[0]
}

#[test]
fn start_maps_the_memory() {
    let (guest, dev) = started();
    let kicks: Vec<_> = guest
        .host
        .kicks
        .lock()
        .unwrap()
        .iter()
        .map(|k| k.0)
        .collect();
    assert_eq!(kicks, [0, 1]);
    assert!(dev.queue(0).is_some());
    assert!(dev.queue(1).is_none() && dev.queue(2).is_none());
    dev.translate(LOW + 0x3f00, 1).unwrap().write(0, &[0x5a]);
    dev.translate(HIGH + 0x20, 1).unwrap().write(0, &[0xa5]);
    assert_eq!(
        (byte(&guest, 0x3f00), byte(&guest, LOW_SIZE + 0x20)),
        (0x5a, 0xa5)
    );
}

#[test]
fn translate_stays_within_a_region() {
    let (_guest, dev) = started();
    assert!(dev.translate(LOW, LOW_SIZE).is_some());
    for (addr, len) in [
        (LOW, 0),
        (LOW, LOW_SIZE + 1),
        (LOW + LOW_SIZE - 1, 2),
        (LOW - 1, 1),
        (HIGH, u64::MAX),
        (u64::MAX, 1),
    ] {
        assert!(dev.translate(addr, len).is_none(), "{addr:#x} {len:#x}");
    }
}

#[test]
fn start_refuses_a_bad_queue() {
    let (num, used) = (u32::from(NUM), LOW + USED);
    for layout in [
        (0, used),
        (6, used),
        (2 * num, used),
        (num, HIGH + HIGH_SIZE - 4),
        (num, used + 1),
    ] {
        let (mut guest, mut dev) = new(desc());
        guest.host.layouts.lock().unwrap()[0] = layout;
        assert!(!guest.try_start());
        assert_eq!(dev.next_event().unwrap(), None);
        assert!(dev.queue(0).is_none());
        assert_eq!(mapped(&guest), 0);
    }
}

#[test]
fn status_without_a_change_is_no_event() {
    let (mut guest, mut dev) = new(desc());
    for status in [0, 3] {
        assert_eq!(guest.ask(SET_STATUS, &[status]).0, 0);
        assert_eq!(dev.next_event().unwrap(), None);
    }
    let (mut guest, mut dev) = started();
    assert_eq!(guest.ask(SET_STATUS, &[7]).0, 0);
    assert_eq!(dev.next_event().unwrap(), None);
    assert!(dev.queue(0).is_some());
}

#[test]
fn stop_does_not_wait_for_the_daemon() {
    let (mut guest, mut dev) = started();
    let old = guest.send(0, &[], &[16]);
    let chain = dev.queue(0).unwrap().pop().unwrap().unwrap();
    guest.stop();
    assert_eq!(mapped(&guest), 0);
    assert!(dev.queue(0).is_none());
    // The daemon was not told yet, and goes on
    chain.write(0, &[0x77; 16]);
    assert_eq!(byte(&guest, LOW_SIZE), 0);

    guest.start();
    let new = guest.send(0, &[], &[16]);
    assert_eq!(old, new);
    assert!(dev.queue(0).is_none(), "a queue before its event");
    assert_eq!(dev.next_event().unwrap(), Some(Event::Stopped));
    assert_eq!(dev.next_event().unwrap(), Some(Event::Started));
    assert_eq!(dev.next_event().unwrap(), None);
    let queue = dev.queue(0).unwrap();
    queue.push(&chain, 16);
    assert_eq!(guest.reply(0, new), None, "an answer of the last driver");
    let chain = queue.pop().unwrap().unwrap();
    queue.push(&chain, 3);
    assert_eq!(guest.reply(0, new).unwrap().written, 3);
    // A reset takes them from the queues
    assert_eq!(guest.host.kicks.lock().unwrap().len(), 4);
}

#[test]
fn a_restart_that_is_over_is_not_told() {
    let (mut guest, mut dev) = new(desc());
    for _ in 0..3 {
        guest.start();
        guest.stop();
    }
    assert_eq!(dev.next_event().unwrap(), None);
}

#[test]
fn requests_reach_the_instance() {
    let (mut guest, dev) = started();
    let head = guest.send(0, &[b"to the ", b"device"], &[3, 2]);
    let queue = dev.queue(0).unwrap();
    let chain = queue.pop().unwrap().unwrap();
    assert!(queue.pop().unwrap().is_none());
    assert_eq!(chain.read(0, 100), b"to the device");
    chain.write(0, b"back!");
    queue.push(&chain, 5);
    assert_eq!(guest.interrupts(0), 0);
    queue.notify();
    assert_eq!(guest.interrupts(0), 1);
    let reply = guest.reply(0, head).unwrap();
    assert_eq!((reply.written, &reply.data[..]), (5, &b"back!"[..]));
}

/// The kernel takes them only after it has heard that the device has started
#[test]
fn early_interrupts_are_not_lost() {
    let config = |c: &mut [u8]| c[0] = 9;
    let (mut guest, mut dev) = new(DeviceDesc {
        features: F_EVENT_IDX,
        ..desc()
    });
    // The part of start() before the kernel has heard it
    assert_eq!(guest.ask(SET_STATUS, &[4]).0, 0);
    assert_eq!(dev.next_event().unwrap(), Some(Event::Started));
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(2));
            guest.host.set_running();
        });
        dev.queue(0).unwrap().notify();
        dev.update_config(config).unwrap();
    });
    assert_eq!((guest.interrupts(0), guest.config_interrupts()), (1, 1));
}

#[test]
fn queue_state_comes_from_the_ring() {
    let (mut guest, dev) = started();
    for _ in 0..5 {
        guest.send(0, &[], &[1]);
    }
    for _ in 0..3 {
        assert!(dev.queue(0).unwrap().pop().unwrap().is_some());
    }
    for (index, position) in [(0u32, 3u16), (1, 0), (1000, 0)] {
        let (result, m) = guest.ask(GET_VQ_STATE, &[index]);
        assert_eq!(result, 0);
        assert_eq!(m[24..28], index.to_le_bytes());
        assert_eq!(m[28..30], position.to_le_bytes());
    }
}

#[test]
fn a_lost_region_is_taken_from_running_requests() {
    let (mut guest, dev) = started();
    let low = dev.translate(LOW + 0x3f00, 1).unwrap();
    let high = dev.translate(HIGH, 1).unwrap();
    guest.host.there[1].store(false, Ordering::SeqCst);
    assert_eq!(guest.ask(UPDATE_IOTLB, &[]).0, 0);
    assert!(dev.translate(HIGH, 1).is_none());
    high.write(0, &[0x77]);
    assert_eq!(byte(&guest, LOW_SIZE), 0);
    // What stays is not even mapped again
    low.write(0, &[0x33]);
    assert_eq!(byte(&guest, 0x3f00), 0x33);
    assert_eq!(mapped(&guest), 1);

    guest.host.there[1].store(true, Ordering::SeqCst);
    assert_eq!(guest.ask(UPDATE_IOTLB, &[]).0, 0);
    dev.translate(HIGH, 1).unwrap().write(0, &[0x12]);
    assert_eq!(byte(&guest, LOW_SIZE), 0x12);
    high.write(0, &[0x77]);
    assert_eq!(byte(&guest, LOW_SIZE), 0x12);
}

#[test]
fn memory_of_a_stopped_device_is_left_alone() {
    let (mut guest, _dev) = new(desc());
    assert_eq!(guest.ask(UPDATE_IOTLB, &[]).0, 0);
    assert_eq!(mapped(&guest), 0);
}

#[test]
fn config_writes_are_merged() {
    let (mut guest, dev) = new(desc());
    guest.write_config(2, &[0xaa, 0xbb]);
    assert_eq!(dev.config(), [1, 2, 0xaa, 0xbb, 5, 6, 7, 8]);
    assert_eq!(guest.config_interrupts(), 0);
}

/// As virtio-input does: the driver selects something, and reads what it is
#[test]
fn config_handler_answers_the_write() {
    let (mut guest, dev) = new(DeviceDesc {
        on_config_write: Some(Box::new(|c| c[4] = c[0] + 100)),
        ..desc()
    });
    for select in 5..50 {
        guest.write_config(0, &[select]);
        assert_eq!(
            guest.read_config(),
            [select, 2, 3, 4, select + 100, 6, 7, 8]
        );
    }
    assert_eq!(dev.config(), guest.read_config());
}

#[test]
fn bad_config_writes_are_refused() {
    let (mut guest, dev) = new(desc());
    for (offset, len) in [
        (7, 2),
        (9, 0),
        (u32::MAX, 1),
        (0, 9),
        (0, 121),
        (0, u32::MAX),
    ] {
        assert_eq!(guest.ask_config(offset, len, &[]), 1);
    }
    assert_eq!(dev.config(), CONFIG);
}

#[test]
fn update_config_interrupts_each_time() {
    let (guest, dev) = started();
    dev.update_config(|c| c[..2].fill(9)).unwrap();
    dev.update_config(|c| c[..2].fill(9)).unwrap();
    assert_eq!(guest.read_config(), [9, 9, 3, 4, 5, 6, 7, 8]);
    assert_eq!(dev.config(), guest.read_config());
    assert_eq!(guest.config_interrupts(), 2);
}

#[test]
fn features_hide_access_platform() {
    let (mut guest, mut dev) = new(DeviceDesc {
        features: 1 << 5,
        ..desc()
    });
    guest.start();
    dev.next_event().unwrap();
    assert_eq!(dev.features(), 1 << 32 | 1 << 5);
}

#[test]
fn a_busy_daemon_does_not_hold_up_the_kernel() {
    let (mut guest, dev) = started();
    let (done, wait) = channel::<()>();
    let daemon = std::thread::spawn(move || {
        // In the middle of a request
        wait.recv().unwrap();
        dev
    });
    let t = Instant::now();
    guest.stop();
    guest.start();
    assert_eq!(guest.ask(UPDATE_IOTLB, &[]).0, 0);
    assert!(t.elapsed() < Duration::from_millis(500));
    done.send(()).unwrap();
    daemon.join().unwrap();
}

#[test]
fn the_end_of_the_kernel_shows() {
    let (guest, mut dev) = started();
    drop(guest);
    let end = Instant::now() + Duration::from_secs(5);
    while dev.next_event().unwrap() != Some(Event::Gone) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_panic_of_the_handler_shows() {
    let (mut guest, mut dev) = new(DeviceDesc {
        on_config_write: Some(Box::new(|_| panic!("on purpose"))),
        ..desc()
    });
    let writer = std::thread::spawn(move || guest.write_config(0, &[1]));
    let end = Instant::now() + Duration::from_secs(5);
    while dev.next_event().is_ok() {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(1));
    }
    drop(dev);
    assert!(writer.join().is_err());
}
