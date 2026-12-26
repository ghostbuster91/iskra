//! Length-prefixed binary framing (`u32 LE` length + `postcard` payload) for non-blocking sockets.

use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Maximum single wire message size (32 MiB — generous for large viewports / future image chunks).
pub const MAX_FRAME_LEN: usize = 32 * 1024 * 1024;

struct VecExtend<'a> {
    out: &'a mut Vec<u8>,
    remaining: usize,
}

impl postcard::ser_flavors::Flavor for VecExtend<'_> {
    type Output = ();

    #[inline]
    fn try_push(&mut self, data: u8) -> postcard::Result<()> {
        if self.remaining == 0 {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.remaining -= 1;
        self.out.push(data);
        Ok(())
    }

    #[inline]
    fn try_extend(&mut self, data: &[u8]) -> postcard::Result<()> {
        if data.len() > self.remaining {
            return Err(postcard::Error::SerializeBufferFull);
        }
        self.remaining -= data.len();
        self.out.extend_from_slice(data);
        Ok(())
    }

    #[inline]
    fn finalize(self) -> postcard::Result<Self::Output> {
        Ok(())
    }
}

pub fn encode_frame<T: Serialize>(msg: &T, out: &mut Vec<u8>) -> io::Result<()> {
    let start = out.len();
    out.extend_from_slice(&[0u8; 4]);
    let flavor = VecExtend {
        out,
        remaining: MAX_FRAME_LEN,
    };
    if let Err(e) = postcard::serialize_with_flavor(msg, flavor) {
        out.truncate(start);
        let msg = if matches!(e, postcard::Error::SerializeBufferFull) {
            "frame exceeds MAX_FRAME_LEN".to_string()
        } else {
            e.to_string()
        };
        return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
    }
    let payload_len = out.len() - start - 4;
    out[start..start + 4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    Ok(())
}

/// Blocking read of one framed message (handy for short-lived CLI requests and tests).
pub fn read_frame_blocking<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    let mut got = 0usize;
    while got < len_buf.len() {
        match reader.read(&mut len_buf[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incoming frame exceeds MAX_FRAME_LEN",
        ));
    }
    // Grow incrementally rather than pre-allocating up to `MAX_FRAME_LEN` from an untrusted header.
    let mut payload = Vec::with_capacity(len.min(64 * 1024));
    reader.take(len as u64).read_to_end(&mut payload)?;
    if payload.len() < len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated frame payload",
        ));
    }
    let msg = postcard::from_bytes(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some(msg))
}

/// Blocking write of one framed message.
pub fn write_frame_blocking<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> io::Result<()> {
    let mut buf = Vec::new();
    encode_frame(msg, &mut buf)?;
    writer.write_all(&buf)?;
    writer.flush()
}

/// Outcome of a bounded non-blocking read step on [`FrameReader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStatus {
    /// Socket hit `WouldBlock`; no more bytes are immediately ready.
    WouldBlock,
    /// Internal read buffer reached `MAX_FRAME_LEN + 4`; drain complete messages via
    /// [`FrameReader::next_message`] / [`FrameReader::next_message_sized`] and call
    /// [`FrameReader::read_step`] again (required under edge-triggered epoll).
    BufferFull,
    /// Peer closed the connection (EOF or a reset). Complete messages may still be buffered.
    Eof,
}

const READER_INIT_BUF: usize = 64 * 1024;
const READER_MIN_TAIL: usize = 16 * 1024;
const BUF_SHRINK_THRESHOLD: usize = 256 * 1024;

/// Incremental non-blocking frame reader backed by a reusable initialized byte buffer.
/// Reads directly from the socket into `buf[write_pos..]` with zero per-call stack zeroing
/// and zero extra `extend_from_slice` copies.
#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
    read_pos: usize,
    write_pos: usize,
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            buf: vec![0u8; READER_INIT_BUF],
            read_pos: 0,
            write_pos: 0,
        }
    }

    #[inline]
    fn compact(&mut self) {
        if self.read_pos > 0 {
            let unread = self.write_pos - self.read_pos;
            if unread > 0 {
                self.buf.copy_within(self.read_pos..self.write_pos, 0);
            }
            self.read_pos = 0;
            self.write_pos = unread;
        }
    }

    /// Read available bytes from a non-blocking stream without letting unread bytes exceed
    /// `MAX_FRAME_LEN + 4`. Fails immediately if the next frame header declares more than
    /// `MAX_FRAME_LEN` bytes, while allowing valid pipelined bursts larger than `MAX_FRAME_LEN`
    /// by returning [`ReadStatus::BufferFull`] once the buffer cap is reached.
    pub fn read_step<R: Read>(&mut self, reader: &mut R) -> io::Result<ReadStatus> {
        if self.buf.len() < READER_INIT_BUF {
            self.buf.resize(READER_INIT_BUF, 0);
        }
        loop {
            let unread = self.write_pos - self.read_pos;
            let room = (MAX_FRAME_LEN + 4).saturating_sub(unread);
            if room == 0 {
                return Ok(ReadStatus::BufferFull);
            }

            if self.read_pos > 0
                && (self.buf.len() - self.write_pos < READER_MIN_TAIL
                    || self.read_pos >= READER_INIT_BUF)
            {
                self.compact();
            }

            if self.buf.len() - self.write_pos < READER_MIN_TAIL.min(room) {
                self.compact();
                let max_len = MAX_FRAME_LEN + 4;
                let grown = (self.buf.len() * 2)
                    .max(self.write_pos + READER_MIN_TAIL)
                    .min(max_len);
                if grown > self.buf.len() {
                    self.buf.resize(grown, 0);
                }
            }

            let avail_tail = self.buf.len() - self.write_pos;
            let to_read = avail_tail.min(room);
            match reader.read(&mut self.buf[self.write_pos..self.write_pos + to_read]) {
                Ok(0) => return Ok(ReadStatus::Eof),
                Ok(n) => {
                    self.write_pos += n;
                    if self.write_pos - self.read_pos >= 4 {
                        let len = u32::from_le_bytes([
                            self.buf[self.read_pos],
                            self.buf[self.read_pos + 1],
                            self.buf[self.read_pos + 2],
                            self.buf[self.read_pos + 3],
                        ]) as usize;
                        if len > MAX_FRAME_LEN {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "incoming frame exceeds MAX_FRAME_LEN",
                            ));
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(ReadStatus::WouldBlock);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // A peer that closes without having read everything it was sent. What it sent
                // itself has been read by now.
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return Ok(ReadStatus::Eof),
                Err(e) => return Err(e),
            }
        }
    }

    /// Convenience wrapper over [`Self::read_step`] for callers reading small slices/buffers.
    /// Returns `Ok(true)` on EOF.
    pub fn read_available<R: Read>(&mut self, reader: &mut R) -> io::Result<bool> {
        Ok(self.read_step(reader)? == ReadStatus::Eof)
    }

    /// Pop the next complete decoded message, if enough bytes have arrived.
    pub fn next_message<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        Ok(self.next_message_sized()?.map(|(msg, _)| msg))
    }

    /// Like [`Self::next_message`], also returning the payload length in bytes.
    pub fn next_message_sized<T: DeserializeOwned>(&mut self) -> io::Result<Option<(T, usize)>> {
        let avail = self.write_pos - self.read_pos;
        if avail < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes([
            self.buf[self.read_pos],
            self.buf[self.read_pos + 1],
            self.buf[self.read_pos + 2],
            self.buf[self.read_pos + 3],
        ]) as usize;
        if len > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incoming frame exceeds MAX_FRAME_LEN",
            ));
        }
        if avail < 4 + len {
            return Ok(None);
        }

        let start = self.read_pos + 4;
        let end = start + len;
        let msg = postcard::from_bytes(&self.buf[start..end])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.read_pos = end;

        if self.read_pos == self.write_pos {
            self.read_pos = 0;
            self.write_pos = 0;
            if self.buf.len() > BUF_SHRINK_THRESHOLD {
                self.buf.truncate(READER_INIT_BUF);
                self.buf.shrink_to(READER_INIT_BUF);
            }
        } else if self.read_pos > READER_INIT_BUF {
            self.compact();
        }
        Ok(Some((msg, len)))
    }
}

/// Incremental non-blocking frame writer.
#[derive(Default)]
pub struct FrameWriter {
    buf: Vec<u8>,
    offset: usize,
}

impl FrameWriter {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(16 * 1024),
            offset: 0,
        }
    }

    /// Pre-reserve additional output bytes (e.g. before streaming a large `ImageData` chunk).
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.buf.reserve(additional);
    }

    /// Queue one framed message. Returns its payload length in bytes.
    pub fn enqueue<T: Serialize>(&mut self, msg: &T) -> io::Result<usize> {
        let before = self.buf.len();
        encode_frame(msg, &mut self.buf)?;
        Ok(self.buf.len() - before - 4)
    }

    pub fn is_empty(&self) -> bool {
        self.offset >= self.buf.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.buf.len().saturating_sub(self.offset)
    }

    /// Flush as many queued bytes as possible without blocking.
    pub fn flush_nonblocking<W: Write>(&mut self, writer: &mut W) -> io::Result<()> {
        while self.offset < self.buf.len() {
            match writer.write(&self.buf[self.offset..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "socket closed during write",
                    ));
                }
                Ok(n) => self.offset += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if self.offset >= self.buf.len() {
            self.buf.clear();
            self.offset = 0;
            if self.buf.capacity() > BUF_SHRINK_THRESHOLD {
                self.buf.shrink_to(READER_INIT_BUF);
            }
        } else if self.offset > 64 * 1024 {
            self.buf.drain(..self.offset);
            self.offset = 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClientMsg;
    use std::os::unix::net::UnixStream;

    /// Linux reports a peer that closes with unread data as a reset, after what it wrote.
    #[test]
    fn what_a_peer_wrote_is_read_when_it_closes_without_reading() {
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        ours.write_all(b"never read").unwrap();
        write_frame_blocking(&mut theirs, &ClientMsg::ListSessions).unwrap();
        drop(theirs);

        let mut reader = FrameReader::new();
        // A child process another test forks just now holds the socket until it runs its program.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !matches!(reader.read_step(&mut ours).unwrap(), ReadStatus::Eof) {
            assert!(std::time::Instant::now() < deadline, "the socket stays");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(
            reader.next_message::<ClientMsg>().unwrap(),
            Some(ClientMsg::ListSessions)
        );
    }
}
