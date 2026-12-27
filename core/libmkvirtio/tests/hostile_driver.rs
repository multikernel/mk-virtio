// SPDX-License-Identifier: Apache-2.0
//! Queues full of nonsense, as a driver could write them
//!
//! MKVIRTIO_RUNS sets the number of them, MKVIRTIO_SEED where they start.

mod common;

use common::{Driver, ARENA, AVAIL, DESC, INDIRECT, NEXT, WRITE};
use mkvirtio::{Chain, F_EVENT_IDX, F_INDIRECT_DESC, MAX_BUFFERS};
use std::collections::BTreeMap;

/// splitmix64
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
}

/// Mostly plausible, or the first check would hide all others
fn fill_table(d: &Driver, r: &mut Random, table: usize, entries: usize) {
    for i in 0..entries {
        let addr = match r.below(40) {
            0 => r.next(),
            1 => ARENA as u64 - r.below(64),
            2 => r.below(ARENA as u64),
            _ => 0x4000 + r.below(0x8000),
        };
        let mut len = match r.below(40) {
            0 => r.next() as u32,
            1 => 0,
            _ => 1 + r.below(600) as u32,
        };
        let mut flags = if r.one_in(3) { 0 } else { NEXT };
        if r.one_in(3) || i > entries / 2 {
            flags |= WRITE;
        }
        if r.one_in(8) {
            flags = if r.one_in(8) {
                INDIRECT | NEXT
            } else {
                INDIRECT
            };
            len = 16 * r.below(entries as u64 + 2) as u32 + u32::from(r.one_in(16));
        }
        if r.one_in(50) {
            flags = r.next() as u16;
        }
        let next = match r.below(20) {
            0 => r.next() as u16,
            1 => r.below(entries as u64) as u16,
            _ => i as u16 + 1,
        };
        d.desc(table, i, (addr, len, flags, next));
    }
}

fn use_chain(chain: &Chain) -> u32 {
    let buffers = chain.readable().len() + chain.writable().len();
    assert!((1..=MAX_BUFFERS).contains(&buffers));
    assert_eq!(chain.read(0, usize::MAX).len(), chain.readable_len());
    chain.write(0, &vec![0xa5; chain.writable_len()]);
    chain.writable_len() as u32
}

fn run(seed: u64, outcomes: &mut BTreeMap<String, u64>) {
    let mut r = Random(seed);
    let r = &mut r;
    let size = 1u16 << r.below(10);
    let mut features = 0;
    if r.one_in(2) {
        features |= F_EVENT_IDX;
    }
    if !r.one_in(4) {
        features |= F_INDIRECT_DESC;
    }
    let d = Driver::new(size);
    for _ in 0..8 {
        let table = 0x4000 + 16 * r.below(0x780) as usize;
        let entries = 1 + r.below(size.into()) as usize;
        fill_table(&d, r, table, entries);
    }
    fill_table(&d, r, DESC, size.into());
    if r.one_in(20) {
        // Nonsense never makes a request that is too long, and nothing else
        for i in 0..size {
            let flags = if i + 1 < size { NEXT } else { 0 };
            d.desc(DESC, i.into(), (0x4000, 1, flags, i + 1));
        }
    }
    for i in 0..=usize::from(size) {
        let head = if r.one_in(50) {
            r.next()
        } else {
            r.below(size.into())
        };
        d.write_u16(AVAIL + 4 + 2 * i, head as u16);
    }
    let count = if r.one_in(20) {
        r.next()
    } else {
        1 + r.below(size.into())
    };
    d.write_u16(AVAIL + 2, count as u16);

    let mut q = d.queue(features).unwrap();
    for _ in 0..2 * u32::from(size) {
        let outcome = match q.pop(&d) {
            Ok(Some(chain)) => {
                let written = use_chain(&chain);
                q.push(&chain, written);
                "a request".to_string()
            }
            Ok(None) => "empty".to_string(),
            Err(e) => e.to_string(),
        };
        let go_on = outcome == "a request";
        *outcomes.entry(outcome).or_default() += 1;
        if !go_on {
            break;
        }
    }
    q.needs_interrupt();
}

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().expect("not a number"))
}

#[test]
fn nothing_a_driver_writes_gets_through() {
    let first = setting("MKVIRTIO_SEED", 1);
    let runs = setting("MKVIRTIO_RUNS", 20000);
    let mut outcomes = BTreeMap::new();
    for seed in first..first + runs {
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(seed, &mut outcomes)));
        assert!(result.is_ok(), "failed with MKVIRTIO_SEED={seed}");
    }
    println!("{outcomes:#?}");
    // Or the nonsense is not good enough to tell
    if runs >= 20000 {
        assert_eq!(outcomes.len(), 9, "{outcomes:#?}");
    }
}
