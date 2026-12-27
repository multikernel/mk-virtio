// SPDX-License-Identifier: Apache-2.0
mod common;

use common::{Driver, ARENA, AVAIL, DESC, INDIRECT, NEXT, USED, WRITE};
use mkvirtio::testing::Queue;
use mkvirtio::{Buffer, Chain, F_EVENT_IDX, F_INDIRECT_DESC, MAX_BUFFERS};

const NUM: u16 = 8;

fn with(features: u64) -> (Driver, Queue) {
    let d = Driver::new(NUM);
    let q = d.queue(features).unwrap();
    (d, q)
}

fn pop(d: &Driver, q: &mut Queue) -> Chain {
    q.pop(d).unwrap().expect("no request")
}

fn lens(buffers: &[Buffer]) -> Vec<usize> {
    buffers.iter().map(Buffer::len).collect()
}

/// The error for a request whose first descriptor is 0
fn error(d: &Driver, features: u64) -> String {
    d.publish(0);
    let result = d.queue(features).unwrap().pop(d);
    result.err().expect("the request was accepted").to_string()
}

#[test]
fn pop_gives_readable_then_writable() {
    let (d, mut q) = with(0);
    d.write(0x4100, b"to the device");
    d.desc(DESC, 0, (0x4100, 13, NEXT, 1));
    d.desc(DESC, 1, (0x4200, 32, WRITE, 0));
    d.publish(0);
    let c = pop(&d, &mut q);
    assert_eq!(
        (c.head(), lens(c.readable()), lens(c.writable())),
        (0, vec![13], vec![32])
    );
    assert_eq!(c.read(0, 100), b"to the device");
    c.write(30, b"abc");
    assert_eq!(d.read(0x4200 + 30, 3), b"ab\0");
}

#[test]
fn copies_cross_buffers() {
    let (d, mut q) = with(0);
    d.write(0x4000, b"abcdef");
    d.desc(DESC, 0, (0x4000, 3, NEXT, 1));
    d.desc(DESC, 1, (0x4003, 3, NEXT, 2));
    d.desc(DESC, 2, (0x5000, 2, WRITE | NEXT, 3));
    d.desc(DESC, 3, (0x5100, 2, WRITE, 0));
    d.publish(0);
    let c = pop(&d, &mut q);
    assert_eq!(c.read(2, 3), b"cde");
    assert_eq!(c.read(6, 1), b"");
    c.write(1, b"xyz!");
    assert_eq!(
        (d.read(0x5000, 2), d.read(0x5100, 3)),
        (b"\0x".to_vec(), b"yz\0".to_vec())
    );
}

#[test]
fn pop_indirect() {
    let (d, mut q) = with(F_INDIRECT_DESC);
    // The table needs no alignment
    let table = 0x4001;
    d.desc(table, 0, (0x5000, 8, NEXT, 1));
    d.desc(table, 1, (0x5100, 9, NEXT, 2));
    d.desc(table, 2, (0x5200, 10, WRITE, 0));
    d.desc(DESC, 3, (table as u64, 48, INDIRECT, 0));
    d.publish(3);
    let c = pop(&d, &mut q);
    assert_eq!(
        (c.head(), lens(c.readable()), lens(c.writable())),
        (3, vec![8, 9], vec![10])
    );
}

#[test]
fn pop_empty() {
    for features in [0, F_EVENT_IDX] {
        let (d, mut q) = with(features);
        assert!(q.pop(&d).unwrap().is_none());
        d.desc(DESC, 0, (0x4000, 16, 0, 0));
        d.publish(0);
        pop(&d, &mut q);
        assert!(q.pop(&d).unwrap().is_none());
        assert_eq!(q.position(), 1);
    }
}

#[test]
fn push_updates_used() {
    let (d, mut q) = with(0);
    d.desc(DESC, 5, (0x4000, 16, WRITE, 0));
    d.publish(5);
    let c = pop(&d, &mut q);
    q.push(&c, 7);
    assert_eq!(d.read(USED + 2, 10), [1, 0, 5, 0, 0, 0, 7, 0, 0, 0]);
}

#[test]
fn indices_wrap() {
    let (d, mut q) = with(F_EVENT_IDX);
    for i in 0..70000u32 {
        d.desc(DESC, (i % 8) as usize, (0x4000, 16, WRITE, 0));
        d.publish((i % 8) as u16);
        let c = pop(&d, &mut q);
        q.push(&c, i);
        // used_event asks for each
        d.write_u16(AVAIL + 4 + 2 * usize::from(NUM), i as u16);
        assert!(q.needs_interrupt());
    }
    assert_eq!(d.read_u16(USED + 2), (70000u32 % 65536) as u16);
}

#[test]
fn used_index_goes_on_from_the_ring() {
    let d = Driver::new(NUM);
    d.write_u16(USED + 2, 9);
    let mut q = d.queue(0).unwrap();
    d.desc(DESC, 0, (0x4000, 16, WRITE, 0));
    d.publish(0);
    let c = pop(&d, &mut q);
    q.push(&c, 0);
    assert_eq!(d.read_u16(USED + 2), 10);
}

#[test]
fn bad_buffers_break_the_queue() {
    for (addr, len) in [(ARENA as u64 - 8, 16), (0x4000, 0), (u64::MAX - 3, 8)] {
        let d = Driver::new(NUM);
        d.desc(DESC, 0, (addr, len, 0, 0));
        assert_eq!(error(&d, 0), "a buffer outside the memory");
    }
}

#[test]
fn bad_chains_break_the_queue() {
    let d = Driver::new(NUM);
    d.desc(DESC, 0, (0x4000, 16, NEXT, 1));
    d.desc(DESC, 1, (0x4000, 16, NEXT, 0));
    assert!(error(&d, 0).contains("does not end"));

    let d = Driver::new(NUM);
    d.desc(DESC, 0, (0x4000, 16, NEXT, NUM));
    assert!(error(&d, 0).contains("leaves its table"));

    let d = Driver::new(NUM);
    d.desc(DESC, 0, (0x4000, 16, WRITE | NEXT, 1));
    d.desc(DESC, 1, (0x4000, 16, 0, 0));
    assert_eq!(error(&d, 0), "a readable buffer after a writable one");

    let d = Driver::new(NUM);
    d.publish(NUM);
    assert!(d.queue(0).unwrap().pop(&d).is_err());

    let d = Driver::new(NUM);
    d.write_u16(AVAIL + 2, NUM + 1);
    let e = d.queue(0).unwrap().pop(&d).err().unwrap();
    assert_eq!(e.to_string(), "more requests than descriptors");
}

#[test]
fn a_request_has_at_most_max_buffers() {
    for (count, fits) in [(MAX_BUFFERS, true), (MAX_BUFFERS + 1, false)] {
        let d = Driver::new(512);
        for i in 0..count {
            let flags = if i + 1 < count { NEXT } else { 0 };
            d.desc(DESC, i, (0x5000, 1, flags, i as u16 + 1));
        }
        d.publish(0);
        let result = d.queue(0).unwrap().pop(&d);
        assert_eq!(result.is_ok(), fits);
    }
}

#[test]
fn bad_indirect_tables_break_the_queue() {
    let cases = [
        (0, 16, INDIRECT),
        (F_INDIRECT_DESC, 16, INDIRECT | NEXT),
        (F_INDIRECT_DESC, 17, INDIRECT),
        (F_INDIRECT_DESC, 16 * (u32::from(NUM) + 1), INDIRECT),
    ];
    for (features, len, flags) in cases {
        let d = Driver::new(NUM);
        d.desc(DESC, 0, (0x4000, len, flags, 0));
        d.desc(0x4000, 0, (0x5000, 16, 0, 0));
        assert_eq!(error(&d, features), "a bad indirect table");
    }
    let d = Driver::new(NUM);
    d.desc(DESC, 0, (0x4000, 0, INDIRECT, 0));
    assert_eq!(
        error(&d, F_INDIRECT_DESC),
        "an indirect table outside the memory"
    );

    let d = Driver::new(NUM);
    d.desc(DESC, 0, (0x4000, 16, INDIRECT, 0));
    d.desc(0x4000, 0, (0x4000, 16, INDIRECT, 0));
    assert_eq!(error(&d, F_INDIRECT_DESC), "a bad indirect table");
}

#[test]
fn the_driver_can_turn_interrupts_off() {
    let (d, mut q) = with(0);
    assert!(q.needs_interrupt());
    d.write_u16(AVAIL, 1);
    assert!(!q.needs_interrupt());
}

#[test]
fn event_idx() {
    let (d, mut q) = with(F_EVENT_IDX);
    for i in 0..3 {
        d.desc(DESC, i, (0x4000, 16, WRITE, 0));
        d.publish(i as u16);
    }
    // An interrupt once the second is used
    d.write_u16(AVAIL + 4 + 2 * usize::from(NUM), 1);
    let mut next = || {
        let c = pop(&d, &mut q);
        q.push(&c, 0);
        q.needs_interrupt()
    };
    // Nothing was signalled before the first, which always goes out
    assert_eq!([next(), next(), next()], [true, true, false]);
    // And a kick for the fourth
    assert_eq!(d.read_u16(USED + 4 + 8 * usize::from(NUM)), 3);
}
