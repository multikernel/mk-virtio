// SPDX-License-Identifier: Apache-2.0
//! What an output says it is: a monitor with one size, at 60 Hz

pub const SIZE: usize = 128;

const VENDOR: &[u8; 3] = b"MKV";
const HBLANK: u32 = 160;
const VBLANK: u32 = 45;

/// About 96 pixels per inch
fn millimeters(pixels: u32) -> u32 {
    pixels / 4
}

fn detailed_timing(width: u32, height: u32) -> [u8; 18] {
    // In units of 10 kHz
    let clock = (width + HBLANK) * (height + VBLANK) * 60 / 10000;
    let clock = clock.min(u16::MAX.into()).to_le_bytes();
    let (w_mm, h_mm) = (millimeters(width), millimeters(height));
    let high = |a: u32, b: u32| ((a >> 8) << 4 | b >> 8) as u8;
    let mut d = [0; 18];
    d[..2].copy_from_slice(&clock[..2]);
    d[2..5].copy_from_slice(&[width as u8, HBLANK as u8, high(width, HBLANK)]);
    d[5..8].copy_from_slice(&[height as u8, VBLANK as u8, high(height, VBLANK)]);
    // Offsets and widths of the two syncs
    d[8..11].copy_from_slice(&[48, 32, 3 << 4 | 5]);
    d[12..15].copy_from_slice(&[w_mm as u8, h_mm as u8, high(w_mm, h_mm)]);
    // Digital, separate and positive syncs
    d[17] = 0x1e;
    d
}

fn descriptor(tag: u8, text: &str) -> [u8; 18] {
    let mut d = [b' '; 18];
    d[..5].copy_from_slice(&[0, 0, 0, tag, 0]);
    d[5..5 + text.len()].copy_from_slice(text.as_bytes());
    if text.len() < 13 {
        d[5 + text.len()] = b'\n';
    }
    d
}

/// For @output, which a guest recognizes by the product code
pub fn edid(output: usize, width: u32, height: u32) -> [u8; SIZE] {
    let product = output as u16 + 1;
    let letters = VENDOR.iter().map(|c| u16::from(c - b'@'));
    let vendor = letters.fold(0, |v, letter| v << 5 | letter);
    let mut e = [0; SIZE];
    e[..8].copy_from_slice(&[0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0]);
    e[8..10].copy_from_slice(&vendor.to_be_bytes());
    e[10..12].copy_from_slice(&product.to_le_bytes());
    // The serial number, and week 1 of 2026
    e[12] = product as u8;
    e[16..18].copy_from_slice(&[1, 36]);
    // Version 1.4, and a DisplayPort with 8 bits per color
    e[18..21].copy_from_slice(&[1, 4, 0xa5]);
    let centimeters = |pixels| (millimeters(pixels) / 10) as u8;
    e[21..23].copy_from_slice(&[centimeters(width), centimeters(height)]);
    // Gamma 2.2, and RGB with the preferred size in the first timing
    e[23..25].copy_from_slice(&[120, 0x06]);
    // No standard timings
    e[38..54].fill(1);
    e[54..72].copy_from_slice(&detailed_timing(width, height));
    e[72..90].copy_from_slice(&descriptor(0xfc, &format!("mk-gpud {output}")));
    // Two that are unused
    (e[93], e[111]) = (0x10, 0x10);
    let sum = e.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    e[SIZE - 1] = sum.wrapping_neg();
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_describes_the_output() {
        for (output, w, h) in [
            (0, 1920, 1080),
            (1, 1280, 800),
            (13, 320, 240),
            (5, 3840, 2160),
        ] {
            let e = edid(output, w, h);
            assert_eq!(e.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)), 0);
            let vendor = u16::from_be_bytes([e[8], e[9]]);
            let letters = [10, 5, 0].map(|shift| b'@' + (vendor >> shift & 31) as u8);
            assert_eq!(&letters, VENDOR);
            assert_eq!(u16::from_le_bytes([e[10], e[11]]), output as u16 + 1);

            let d = e[54..72].iter().map(|b| u32::from(*b)).collect::<Vec<_>>();
            assert_eq!((d[2] | (d[4] >> 4) << 8, d[5] | (d[7] >> 4) << 8), (w, h));
            let across = w + (d[3] | (d[4] & 15) << 8);
            let down = h + (d[6] | (d[7] & 15) << 8);
            let rate = (d[0] | d[1] << 8) * 10000 / (across * down);
            assert!((59..=60).contains(&rate), "{rate} Hz");
        }
        assert_ne!(edid(1, 1280, 800), edid(2, 1280, 800));
    }
}
