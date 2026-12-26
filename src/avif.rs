//! Size check for AVIF files before decoding: the `image` crate decodes the
//! whole picture before its dimensions are known, with no limit.

use std::io::Cursor;

use crate::decode::Result;

/// Pixels to expect when decoding, or an error if there may be more than
/// `max_pixels`.
pub fn check_size(data: &[u8], max_pixels: usize) -> Result<usize> {
    let ctx = mp4parse::read_avif(&mut Cursor::new(data), mp4parse::ParseStrictness::Normal)
        .map_err(|e| format!("{e:?}"))?;
    let items = [ctx.primary_item_coded_data(), ctx.alpha_item_coded_data()];
    let mut pixels = 0;
    for item in items.into_iter().flatten() {
        pixels += match pixel_bound(item) {
            Some(n) if n <= max_pixels => n,
            _ => decode_limited(item, max_pixels)?,
        };
    }
    Ok(pixels)
}

/// The size from decoding with dav1d's own limit: for the rare streams whose
/// header allows larger frames than they contain.
fn decode_limited(item: &[u8], max_pixels: usize) -> Result<usize> {
    let mut settings = dav1d::Settings::new();
    settings.set_n_threads(1);
    settings.set_max_frame_delay(1);
    settings.set_frame_size_limit(max_pixels as u32);
    let error = |e: dav1d::Error| format!("image too large or broken ({e})");
    let mut decoder = dav1d::Decoder::with_settings(&settings).map_err(error)?;
    match decoder.send_data(item.to_vec(), None, None, None) {
        Ok(()) | Err(dav1d::Error::Again) => {}
        Err(e) => return Err(error(e)),
    }
    loop {
        match decoder.get_picture() {
            Ok(p) => return Ok(p.width() as usize * p.height() as usize),
            Err(dav1d::Error::Again) => match decoder.send_pending_data() {
                Ok(()) => return Err("no picture".into()),
                Err(dav1d::Error::Again) => {}
                Err(e) => return Err(error(e)),
            },
            Err(e) => return Err(error(e)),
        }
    }
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn get(&mut self, n: u32) -> Option<u32> {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.data.get(self.pos / 8)?;
            v = v << 1 | u32::from(byte >> (7 - self.pos % 8) & 1);
            self.pos += 1;
        }
        Some(v)
    }
    fn flag(&mut self) -> Option<bool> {
        Some(self.get(1)? == 1)
    }
}

/// Upper bound for the pixels of a frame, from the AV1 sequence headers.
fn pixel_bound(mut data: &[u8]) -> Option<usize> {
    let mut max = None;
    while let Some(&header) = data.first() {
        let extension = usize::from(header >> 2 & 1);
        data = data.get(1 + extension..)?;
        let mut size = data.len();
        if header & 2 != 0 {
            size = 0;
            let mut shift = 0;
            loop {
                let (&b, rest) = data.split_first()?;
                data = rest;
                size |= usize::from(b & 0x7f) << shift;
                shift += 7;
                if b & 0x80 == 0 {
                    break;
                }
                if shift > 28 {
                    return None;
                }
            }
        }
        let obu = data.get(..size)?;
        data = &data[size..];
        const SEQUENCE_HEADER: u8 = 1;
        if header >> 3 & 15 == SEQUENCE_HEADER {
            max = max.max(Some(sequence_pixels(obu)?));
        }
    }
    max
}

/// AV1 specification, 5.5.1 (`sequence_header_obu`).
fn sequence_pixels(obu: &[u8]) -> Option<usize> {
    let mut b = Bits { data: obu, pos: 0 };
    b.get(4)?; // seq_profile, still_picture
    let reduced = b.flag()?;
    if reduced {
        b.get(5)?; // seq_level_idx
    } else {
        let mut delay_bits = None;
        if b.flag()? {
            b.get(32)?; // num_units_in_display_tick
            b.get(32)?; // time_scale
            if b.flag()? {
                // num_ticks_per_picture_minus_1 (uvlc)
                let mut zeros = 0;
                while !b.flag()? {
                    zeros += 1;
                }
                if zeros < 32 {
                    b.get(zeros)?;
                }
            }
            if b.flag()? {
                delay_bits = Some(b.get(5)? + 1);
                b.get(32)?; // num_units_in_decoding_tick
                b.get(10)?; // buffer_removal_time, frame_presentation_time lengths
            }
        }
        let display_delay = b.flag()?;
        for _ in 0..=b.get(5)? {
            b.get(12)?; // operating_point_idc
            if b.get(5)? > 7 {
                b.get(1)?; // seq_tier
            }
            if let Some(n) = delay_bits
                && b.flag()?
            {
                b.get(n)?; // decoder_buffer_delay
                b.get(n)?; // encoder_buffer_delay
                b.get(1)?; // low_delay_mode
            }
            if display_delay && b.flag()? {
                b.get(4)?; // initial_display_delay_minus_1
            }
        }
    }
    let (w_bits, h_bits) = (b.get(4)? + 1, b.get(4)? + 1);
    let (w, h) = (b.get(w_bits)? as usize + 1, b.get(h_bits)? as usize + 1);
    Some(if reduced {
        w * h
    } else {
        // Frames can have their own size, limited only by the number of bits.
        1 << (w_bits + h_bits)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: &[u8] = include_bytes!("../tests/data/small.avif"); // 48 x 32
    const HUGE: &[u8] = include_bytes!("../tests/data/huge.avif"); // 12000 x 12000

    #[test]
    fn sizes() {
        assert_eq!(check_size(SMALL, 10_000), Ok(48 * 32));
        assert_eq!(check_size(HUGE, 200 << 20), Ok(12000 * 12000));
        assert!(check_size(HUGE, 128 << 20).is_err());
        assert!(check_size(&SMALL[..200], 10_000).is_err());
    }

    #[test]
    fn frame_size_not_in_sequence_header() {
        // Sequence header of an animation (48 x 32, so 6 and 5 bits).
        let obu = b"\x12\x00\x0a\x0d\x00\x00\x00\x02\xa5\xff\x36\xbe\x44\x04\x34\x18\x10";
        assert_eq!(pixel_bound(obu), Some(64 * 32));
        assert_eq!(pixel_bound(&obu[..10]), None);

        let item = |data| {
            let ctx =
                mp4parse::read_avif(&mut Cursor::new(data), mp4parse::ParseStrictness::Normal);
            ctx.unwrap().primary_item_coded_data().unwrap().to_vec()
        };
        assert_eq!(decode_limited(&item(SMALL), 10_000), Ok(48 * 32));
        assert!(decode_limited(&item(HUGE), 128 << 20).is_err());
    }
}
