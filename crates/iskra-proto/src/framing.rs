//! Length-prefixed binary framing (`u32 LE` length + `postcard` payload) for non-blocking sockets.

use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Maximum single wire message size (32 MiB — generous for large viewports / future image chunks).
pub const MAX_FRAME_LEN: usize = 32 * 1024 * 1024;

pub fn encode_frame<T: Serialize>(msg: &T, out: &mut Vec<u8>) -> io::Result<()> {
    let start = out.len();
    out.extend_from_slice(&[0u8; 4]);
    if let Err(e) = postcard::to_io(msg, &mut *out) {
        out.truncate(start);
        return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
    }
    let payload_len = out.len() - start - 4;
    if payload_len > MAX_FRAME_LEN {
        out.truncate(start);
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds MAX_FRAME_LEN",
        ));
    }
    out[start..start + 4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    Ok(())
}

/// Blocking read of one framed message (handy for short-lived CLI requests and tests).
pub fn read_frame_blocking<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<Option<T>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incoming frame exceeds MAX_FRAME_LEN",
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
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
    /// Peer closed the connection (EOF).
    Eof,
}

/// Incremental non-blocking frame reader backed by a reusable byte buffer.
#[derive(Default)]
pub struct FrameReader {
    buf: Vec<u8>,
    offset: usize,
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            buf: Vec::with_capacity(16 * 1024),
            offset: 0,
        }
    }

    /// Read available bytes from a non-blocking stream without letting unread bytes exceed
    /// `MAX_FRAME_LEN + 4`. Fails immediately if the next frame header declares more than
    /// `MAX_FRAME_LEN` bytes, while allowing valid pipelined bursts larger than `MAX_FRAME_LEN`
    /// by returning [`ReadStatus::BufferFull`] once the buffer cap is reached.
    pub fn read_step<R: Read>(&mut self, reader: &mut R) -> io::Result<ReadStatus> {
        let mut tmp = [0u8; 16 * 1024];
        loop {
            if self.offset > 0 && (self.buf.len() - self.offset) + tmp.len() > MAX_FRAME_LEN + 4 {
                self.buf.drain(..self.offset);
                self.offset = 0;
            }
            let unread = self.buf.len() - self.offset;
            let room = (MAX_FRAME_LEN + 4).saturating_sub(unread);
            if room == 0 {
                return Ok(ReadStatus::BufferFull);
            }
            let to_read = tmp.len().min(room);
            match reader.read(&mut tmp[..to_read]) {
                Ok(0) => return Ok(ReadStatus::Eof),
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    if self.buf.len() - self.offset >= 4 {
                        let len = u32::from_le_bytes([
                            self.buf[self.offset],
                            self.buf[self.offset + 1],
                            self.buf[self.offset + 2],
                            self.buf[self.offset + 3],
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
        let avail = self.buf.len() - self.offset;
        if avail < 4 {
            return Ok(None);
        }
        let len = u32::from_le_bytes([
            self.buf[self.offset],
            self.buf[self.offset + 1],
            self.buf[self.offset + 2],
            self.buf[self.offset + 3],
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

        let start = self.offset + 4;
        let end = start + len;
        let msg = postcard::from_bytes(&self.buf[start..end])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.offset = end;

        if self.offset == self.buf.len() {
            self.buf.clear();
            self.offset = 0;
        } else if self.offset > 64 * 1024 {
            self.buf.drain(..self.offset);
            self.offset = 0;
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
        } else if self.offset > 64 * 1024 {
            self.buf.drain(..self.offset);
            self.offset = 0;
        }
        Ok(())
    }
}
