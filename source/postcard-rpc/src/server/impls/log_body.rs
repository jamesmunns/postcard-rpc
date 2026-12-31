//! Formatting of log messages directly into the outgoing frame

use core::fmt::Arguments;

/// Format `args` into `remaining` as a length prefixed string, truncating it with
/// `...` if it doesn't fit.
///
/// Returns the number of bytes used, or `None` if not even the length fits.
pub(crate) fn write_log_body(remaining: &mut [u8], args: Arguments<'_>) -> Option<usize> {
    let max_log_len = actual_varint_max_len(remaining.len());

    // Then, reserve space for non-canonical length fields
    // We also set all but the last bytes to be "continuation"
    // bytes
    if remaining.len() < max_log_len {
        return None;
    }

    let (len_field, body) = remaining.split_at_mut(max_log_len);
    for b in len_field.iter_mut() {
        *b = 0x80;
    }
    if let Some(b) = len_field.last_mut() {
        *b = 0x00;
    }

    // Then, do the formatting
    let body_len = body.len();
    let mut sw = SliceWriter(body);
    let res = core::fmt::write(&mut sw, args);

    // Calculate the number of bytes used *for formatting*.
    let mut used = body_len - sw.0.len();

    // If we had an error, that's probably because we ran out
    // of room. If we had an error, AND there is at least three
    // bytes, then replace those with '.'s like ...
    if res.is_err() && (body.len() >= 3) {
        let mut start = used.min(body.len() - 3);
        // Overwrite whole characters only
        while start > 0 && (body[start] & 0xC0) == 0x80 {
            start -= 1;
        }
        body[start..start + 3].copy_from_slice(b"...");
        used = start + 3;
    }

    // then go back and fill in the len - we write the len
    // directly to the reserved bytes, and if we DIDN'T use
    // the full space, we mark the end of the real length as
    // a continuation field. This will result in a non-canonical
    // "extended" length in postcard, and will "spill into" the
    // bytes we wrote previously above
    let mut len_bytes = [0u8; varint_max::<usize>()];
    let len_used = varint_usize(used, &mut len_bytes);
    if len_used.len() != len_field.len() {
        if let Some(b) = len_used.last_mut() {
            *b |= 0x80;
        }
    }
    len_field[..len_used.len()].copy_from_slice(len_used);

    Some(max_log_len + used)
}

struct SliceWriter<'a>(&'a mut [u8]);

impl<'a> core::fmt::Write for SliceWriter<'a> {
    fn write_str(&mut self, s: &str) -> Result<(), core::fmt::Error> {
        let sli = core::mem::take(&mut self.0);

        // If this write would overflow us, note that, but still take
        // as much as we possibly can here
        let bad = s.len() > sli.len();
        let mut to_write = s.len().min(sli.len());
        // Don't cut a multi-byte character in half, the host expects UTF-8
        while !s.is_char_boundary(to_write) {
            to_write -= 1;
        }
        let (now, later) = sli.split_at_mut(to_write);
        now.copy_from_slice(&s.as_bytes()[..to_write]);
        self.0 = later;

        // Now, report whether we overflowed or not
        if bad {
            Err(core::fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// Returns the maximum number of bytes required to encode T.
const fn varint_max<T: Sized>() -> usize {
    const BITS_PER_BYTE: usize = 8;
    const BITS_PER_VARINT_BYTE: usize = 7;

    // How many data bits do we need for this type?
    let bits = core::mem::size_of::<T>() * BITS_PER_BYTE;

    // We add (BITS_PER_VARINT_BYTE - 1), to ensure any integer divisions
    // with a remainder will always add exactly one full byte, but
    // an evenly divided number of bits will be the same
    let roundup_bits = bits + (BITS_PER_VARINT_BYTE - 1);

    // Apply division, using normal "round down" integer division
    roundup_bits / BITS_PER_VARINT_BYTE
}

#[inline]
fn varint_usize(n: usize, out: &mut [u8; varint_max::<usize>()]) -> &mut [u8] {
    let mut value = n;
    for i in 0..varint_max::<usize>() {
        out[i] = value.to_le_bytes()[0];
        if value < 128 {
            return &mut out[..=i];
        }

        out[i] |= 0x80;
        value >>= 7;
    }
    debug_assert_eq!(value, 0);
    &mut out[..]
}

fn actual_varint_max_len(largest: usize) -> usize {
    if largest < (1 << 7) {
        1
    } else if largest < (1 << 14) {
        2
    } else if largest < (1 << 21) {
        3
    } else if largest < (1 << 28) {
        4
    } else {
        varint_max::<usize>()
    }
}

#[cfg(test)]
mod test {
    use super::write_log_body;

    /// Returns what the host would decode
    fn log(buf: &mut [u8], msg: &str) -> String {
        let used = write_log_body(buf, format_args!("{msg}")).unwrap();
        let (text, rest) = postcard::take_from_bytes::<&str>(&buf[..used]).unwrap();
        assert!(rest.is_empty());
        text.into()
    }

    #[test]
    fn length_prefix_fits_around_varint_boundaries() {
        for size in [127usize, 128, 129, 200, 256, 16_385, 16_386, 20_000] {
            let mut buf = vec![0; size];
            for len in [0, 1, 125, 126, 127, 128, 129, size - 3] {
                if len + 3 > size {
                    continue;
                }
                let msg = "a".repeat(len);
                assert_eq!(log(&mut buf, &msg), msg, "buffer {size}, message {len}");
            }
        }
    }

    #[test]
    fn long_messages_are_truncated() {
        let mut buf = [0; 11];
        assert_eq!(log(&mut buf, "0123456789abcdef"), "0123456...");
        // Characters are never split
        assert!(log(&mut buf, "ééééééééé").ends_with("é..."));
        assert_eq!(log(&mut buf, "012345€€€"), "012345...");
    }
}
