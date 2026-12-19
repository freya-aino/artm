//! A PNG encoder with no dependencies.
//!
//! Sixty lines, because this crate exists to let somebody *look* at a frame and
//! a picture viewer is the only thing that can show them one — and because the
//! workspace manifest says nothing enters the dependency list to save an
//! afternoon. `png` plus `miniz_oxide` plus a font rasterizer plus a font would
//! be four crates and a licence question, to write a file whose only hard part
//! is a checksum.
//!
//! ## Why the compression is "stored"
//!
//! A PNG's `IDAT` is a zlib stream, and zlib permits **stored** (uncompressed)
//! deflate blocks: a three-byte header per block and the bytes verbatim. So the
//! file is roughly `3 * width * height` bytes plus five per 65 535, which for a
//! 200x50 screen at scale 2 is about 7 MB — large for a web page and nothing at
//! all for a file that is written, looked at once, and deleted. Implementing
//! Huffman coding to save six megabytes of scratch space would be the kind of
//! afternoon this module is avoiding.
//!
//! The two checksums are the whole of the arithmetic: CRC-32 over each chunk,
//! which PNG requires, and Adler-32 over the uncompressed bytes, which zlib
//! requires. Both are twelve lines and both are pinned by a test against a
//! published value, because a wrong checksum produces a file that every viewer
//! rejects with a message about corruption rather than about a checksum.

/// An image in 8-bit RGB, row-major from the top left.
#[derive(Debug, Clone)]
pub(crate) struct Rgb {
    pub width: u32,
    pub height: u32,
    /// `3 * width * height` bytes.
    pub pixels: Vec<u8>,
}

impl Rgb {
    /// A new image filled with one colour.
    #[must_use]
    pub(crate) fn filled(width: u32, height: u32, (r, g, b): (u8, u8, u8)) -> Self {
        let n = (width as usize) * (height as usize);
        let mut pixels = Vec::with_capacity(n * 3);
        for _ in 0..n {
            pixels.extend_from_slice(&[r, g, b]);
        }
        Self { width, height, pixels }
    }

    /// Set one pixel. Out-of-bounds coordinates are dropped rather than
    /// wrapping onto the next row, which is the bug that makes a rasteriser
    /// look like it is drawing diagonal lines.
    pub(crate) fn set(&mut self, x: u32, y: u32, (r, g, b): (u8, u8, u8)) {
        if x >= self.width || y >= self.height {
            return;
        }
        let i = ((y as usize) * (self.width as usize) + (x as usize)) * 3;
        if let Some(px) = self.pixels.get_mut(i..i + 3) {
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
    }

    /// Fill a rectangle, clipped.
    pub(crate) fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, colour: (u8, u8, u8)) {
        for yy in y..y.saturating_add(h) {
            for xx in x..x.saturating_add(w) {
                self.set(xx, yy, colour);
            }
        }
    }

    /// The whole file, ready to be written.
    #[must_use]
    pub(crate) fn to_png(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&self.width.to_be_bytes());
        ihdr.extend_from_slice(&self.height.to_be_bytes());
        // 8 bits per channel, colour type 2 (truecolour), deflate, no filter,
        // no interlace.
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);

        // Scanlines, each prefixed with filter type 0 ("None"). A real encoder
        // picks a filter per row to help the compressor; there is no
        // compressor here, so the filter would cost a pass and save nothing.
        let stride = (self.width as usize) * 3;
        let mut raw = Vec::with_capacity((stride + 1) * (self.height as usize));
        for row in 0..self.height as usize {
            raw.push(0);
            let start = row * stride;
            if let Some(line) = self.pixels.get(start..start + stride) {
                raw.extend_from_slice(line);
            }
        }
        chunk(&mut out, b"IDAT", &zlib_stored(&raw));
        chunk(&mut out, b"IEND", &[]);
        out
    }
}

/// Length, type, payload, CRC of type+payload.
fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = Crc::new();
    crc.push(kind);
    crc.push(data);
    out.extend_from_slice(&crc.finish().to_be_bytes());
}

/// A zlib stream of stored deflate blocks.
///
/// `0x78 0x01` is "deflate, 32 KiB window, fastest" — the window size is
/// irrelevant when nothing refers backwards, and the compression level is
/// advisory. Each block is `BFINAL`, `BTYPE=00`, then `LEN` and its one's
/// complement, little-endian, then the bytes.
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut rest = raw;
    loop {
        let take = rest.len().min(0xffff);
        let (block, tail) = rest.split_at(take);
        let last = u8::from(tail.is_empty());
        out.push(last);
        let n = u16::try_from(take).unwrap_or(u16::MAX);
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&(!n).to_le_bytes());
        out.extend_from_slice(block);
        rest = tail;
        if last == 1 {
            break;
        }
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

/// CRC-32 as PNG specifies it: the reflected polynomial, pre- and
/// post-inverted.
struct Crc(u32);

impl Crc {
    const fn new() -> Self {
        Self(0xffff_ffff)
    }

    fn push(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u32::from(b);
            for _ in 0..8 {
                let mask = (self.0 & 1).wrapping_neg();
                self.0 = (self.0 >> 1) ^ (0xedb8_8320 & mask);
            }
        }
    }

    const fn finish(self) -> u32 {
        self.0 ^ 0xffff_ffff
    }
}

/// Adler-32, as zlib specifies it.
fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in bytes {
        // 5552 is the most bytes that cannot overflow `b` before a reduction,
        // and reducing every byte instead would be two divisions per pixel.
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published check value for CRC-32: `"123456789"` is `0xcbf43926`. A
    /// wrong CRC produces a file every viewer calls corrupt, with no mention of
    /// a checksum, so this is the test that distinguishes "my colours are wrong"
    /// from "my file is not a PNG".
    #[test]
    fn the_crc_matches_the_published_check_value() {
        let mut crc = Crc::new();
        crc.push(b"123456789");
        assert_eq!(crc.finish(), 0xcbf4_3926);
    }

    /// Adler-32 of `"Wikipedia"` is `0x11E60398`, which is the example in the
    /// RFC.
    #[test]
    fn the_adler_checksum_matches_the_rfc_example() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn a_png_starts_with_the_signature_and_ends_with_iend() {
        let png = Rgb::filled(3, 2, (10, 20, 30)).to_png();
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    /// The IHDR has to say the size the pixels actually are, or a viewer reads
    /// the rows at the wrong stride and shows a sheared image.
    #[test]
    fn the_header_declares_the_images_own_size() {
        let img = Rgb::filled(7, 5, (0, 0, 0));
        let png = img.to_png();
        // 8 signature + 4 length + 4 type, then width and height.
        assert_eq!(&png[16..20], &7u32.to_be_bytes());
        assert_eq!(&png[20..24], &5u32.to_be_bytes());
        assert_eq!(img.pixels.len(), 7 * 5 * 3);
    }

    /// More than one stored block, so the loop's `BFINAL` handling is exercised
    /// rather than assumed: a stream whose last block is not marked final is
    /// truncated by every decoder.
    #[test]
    fn an_image_larger_than_one_stored_block_still_terminates_the_stream() {
        // 300x100 RGB is 90 300 bytes of pixels plus 100 filter bytes, so more
        // than one 65 535-byte block.
        let raw = vec![7u8; 90_400];
        let z = zlib_stored(&raw);
        assert_eq!(&z[..2], &[0x78, 0x01]);
        // Two blocks: the first not final, the second final.
        assert_eq!(z[2], 0, "the first block must not be final");
        let second = 2 + 5 + 0xffff;
        assert_eq!(z[second], 1, "the last block must be final");
        assert_eq!(z.len(), 2 + (5 + 0xffff) + (5 + (90_400 - 0xffff)) + 4);
    }

    #[test]
    fn a_pixel_outside_the_image_is_dropped_rather_than_wrapping() {
        let mut img = Rgb::filled(2, 2, (0, 0, 0));
        img.set(5, 0, (255, 255, 255));
        img.set(0, 5, (255, 255, 255));
        assert!(img.pixels.iter().all(|&b| b == 0), "nothing may have been written");
    }
}
