//! The socket reader charges wire storage before reading a body. The owned
//! event carries both the queue reservation and the resident memory credit.
use super::{Budget, Event, budget, codec, invalid};
use std::{
    io::{self, BufRead, BufReader, Read},
    sync::{Arc, mpsc::Sender},
};

enum Wire<'a> {
    /// Value bytes only.
    Plain(&'a [u8]),
    /// Both compression formats need the original IPC header.
    Compressed(&'a [u8]),
}

/// Bound the lifetime of the frame bytes to the decoding call.
fn with_wire<T>(
    stream: &mut BufReader<impl Read>,
    header: [u8; 8],
    len: usize,
    decode: impl FnOnce(Wire<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let remaining = len - header.len();
    if header[2] == 0
        && let Some(body) = stream.buffer().get(..remaining)
    {
        let result = decode(Wire::Plain(body));
        stream.consume(remaining);
        return result;
    }
    let mut small = [0; 256];
    let initial = len.min(small.len());
    small[..8].copy_from_slice(&header);
    stream.read_exact(&mut small[8..initial])?;
    let large;
    let message = if len <= small.len() {
        &small[..len]
    } else {
        large = read_large(stream, &small, len)?;
        &large[..]
    };
    if header[2] == 0 {
        decode(Wire::Plain(&message[8..]))
    } else {
        decode(Wire::Compressed(message))
    }
}

fn read_large(stream: &mut impl Read, prefix: &[u8; 256], len: usize) -> io::Result<Vec<u8>> {
    /*
     * A header alone must not trigger a frame-sized allocation. Grow only
     * after receiving the previous chunk and cap each read at the reserved
     * space so the final growth cannot overshoot the wire charge.
     */
    let mut target = len.min(8192);
    let mut message = Vec::new();
    message
        .try_reserve_exact(target)
        .map_err(|_| io::ErrorKind::OutOfMemory)?;
    message.extend_from_slice(prefix);
    loop {
        let wanted = target - message.len();
        let received = stream.take(wanted as u64).read_to_end(&mut message)?;
        if received != wanted {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if target == len {
            return Ok(message);
        }
        target = target.saturating_mul(4).min(len);
        message
            .try_reserve_exact(target - message.len())
            .map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
}

/// Decode frames in order until the connection ends or admission fails.
pub(super) fn read_frames(
    mut stream: BufReader<impl Read>,
    handle: i32,
    events: &Sender<Event>,
    max_frame: usize,
    capability: u8,
) -> io::Result<()> {
    let budget = Arc::new(Budget::new(max_frame));
    let limit = codec::frame_limit(max_frame, capability);
    loop {
        let mut header = [0; 8];
        stream.read_exact(&mut header)?;
        let len = codec::frame_length(&header).map_err(invalid)?;
        if !(9..=limit).contains(&len) {
            return Err(invalid("invalid frame length"));
        }
        let kind = header[1];
        let little = header[0] == 1;
        let pool = if kind == 2 {
            &budget::REPLIES
        } else {
            &budget::INPUT
        };
        let mut resident = pool.take(len)?;
        let event = with_wire(&mut stream, header, len, |wire| {
            let plain;
            let (body, permit) = match wire {
                Wire::Plain(body) => (body, budget.reserve(len, true)?),
                Wire::Compressed(message) => {
                    let (expanded, _) = codec::expanded_length(message)
                        .ok_or_else(|| invalid("invalid compressed frame"))?;
                    if !(9..=limit).contains(&expanded) {
                        return Err(invalid("invalid expanded frame length"));
                    }
                    let permit = budget.reserve(expanded, true)?;
                    resident.grow(expanded)?;
                    plain = codec::decompress(message)
                        .ok_or_else(|| invalid("invalid compressed frame"))?;
                    (&plain[8..], permit)
                }
            };
            let body = match codec::decode_charged(
                body,
                little,
                Some(&mut |n| resident.grow(n).is_ok()),
            ) {
                Ok(message) => message,
                Err(codec::DecodeError::Invalid("wsfull")) => {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                Err(codec::DecodeError::Invalid(text)) => Err(text.to_owned()),
                Err(codec::DecodeError::Truncated) => Err("length".to_owned()),
            };
            Ok(Event::Message {
                handle,
                kind,
                body,
                _capacity: permit,
                _resident: resident,
            })
        })?;
        if events.send(event).is_err() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_frames_stop_at_the_admitted_length() {
        let mut bytes = vec![0; 2_100_000];
        fastrand::Rng::with_seed(513).fill(&mut bytes);
        let prefix: &[u8; 256] = bytes[..256].try_into().unwrap();
        for len in [
            257, 8191, 8192, 8193, 32767, 32768, 32769, 1_000_014, 2_097_153,
        ] {
            let mut reader = &bytes[prefix.len()..];
            let message = read_large(&mut reader, prefix, len).unwrap();
            assert_eq!(message.len(), len);
            assert_eq!(message.capacity(), len);
            assert!(message == bytes[..len]);
            assert_eq!(reader.len(), bytes.len() - len);
        }
        let mut reader = &bytes[..1024];
        let error = read_large(&mut reader, prefix, usize::MAX).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn large_reads_retry_interrupts_and_stop_on_transport_errors() {
        struct Fragments(usize);
        impl Read for Fragments {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 | 19 => Err(io::ErrorKind::Interrupted.into()),
                    47 => Err(io::ErrorKind::ConnectionReset.into()),
                    _ => {
                        let n = 1234.min(out.len());
                        out[..n].fill(42);
                        Ok(n)
                    }
                }
            }
        }
        let mut stream = Fragments(0);
        let error = read_large(&mut stream, &[0; 256], 1_000_000).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(stream.0, 47);
    }

    #[test]
    fn complete_plain_frames_borrow_exactly_the_buffered_body() {
        let all = [2, 4, 6, 8, 10, 12, 14, 16];
        let mut reader = BufReader::new(&all[..]);
        let mut header = [0; 8];
        reader.read_exact(&mut header[..1]).unwrap();
        let start = reader.buffer().as_ptr();
        let result = with_wire(&mut reader, header, 12, |wire| {
            let Wire::Plain(body) = wire else {
                panic!("expected plain body")
            };
            assert_eq!(body, &[4, 6, 8, 10]);
            assert_eq!(body.as_ptr(), start);
            Err::<(), _>(io::ErrorKind::InvalidData.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.buffer(), &[12, 14, 16]);
    }

    #[test]
    fn fragmented_wire_boundaries_keep_compressed_headers_and_the_next_message() {
        let mut rng = fastrand::Rng::with_seed(519);
        for len in [9usize, 127, 255, 256, 257, 1024, 8192, 8193] {
            let mut input = vec![0; len + 5];
            rng.fill(&mut input);
            for compressed in [0, 1, 2] {
                input[2] = compressed;
                for capacity in [1, 7, 9, 64, 256, 8192, 16384] {
                    let mut reader = BufReader::with_capacity(capacity, input.as_slice());
                    let mut header = [0; 8];
                    reader.read_exact(&mut header).unwrap();
                    with_wire(&mut reader, header, len, |wire| {
                        match wire {
                            Wire::Plain(bytes) => {
                                assert_eq!(compressed, 0);
                                assert_eq!(bytes, &input[8..len]);
                            }
                            Wire::Compressed(bytes) => {
                                assert_ne!(compressed, 0);
                                assert_eq!(bytes, &input[..len]);
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
                    let mut rest = Vec::new();
                    reader.read_to_end(&mut rest).unwrap();
                    assert_eq!(rest, &input[len..]);
                }
            }
        }
    }
}
