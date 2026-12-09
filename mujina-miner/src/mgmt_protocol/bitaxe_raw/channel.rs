//! Control channel for bitaxe-raw protocol.
//!
//! This module provides a control channel abstraction that handles
//! packet ID management and request/response correlation.
//!
//! The channel recovers from a broken exchange. A response that never
//! came, came late, or was misframed (a length field read from the
//! middle of a frame) leaves bytes in the receive path that belong to
//! no request. Before the next request the channel discards whatever is
//! waiting and starts a fresh decoder, so one bad frame costs one
//! request instead of every request after it. Late responses to earlier
//! requests are skipped by their ID.

use crate::tracing::prelude::*;
use crate::transport::serial::{SerialReader, SerialStream, SerialWriter};
use futures::SinkExt;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::time;
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, FramedWrite};

use super::{ControlCodec, Packet, Response, ResponseFormat};

/// How long a request waits for its response.
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(2500);

/// Resync: the line counts as quiet after this long without a byte...
const RESYNC_QUIET: Duration = Duration::from_millis(50);

/// ...and draining stops after this long even if it never goes quiet.
const RESYNC_MAX: Duration = Duration::from_millis(500);

/// Control channel for bitaxe-raw protocol communication.
///
/// This channel handles packet ID allocation and request/response matching.
/// It can be cloned to allow multiple components to share the same channel.
#[derive(Clone)]
pub struct ControlChannel {
    inner: Arc<Mutex<ControlChannelInner>>,
}

struct ControlChannelInner {
    writer: FramedWrite<SerialWriter, ControlCodec>,
    /// Taken out and rebuilt by a resync.
    reader: Option<FramedRead<SerialReader, ControlCodec>>,
    format: ResponseFormat,
    next_id: u8,
    /// The last exchange failed: stale or misframed bytes may be waiting.
    dirty: bool,
    /// Exchanges failed in a row (for logging recovery once).
    failures: u32,
}

impl ControlChannelInner {
    /// Discard whatever is waiting on the line and start a fresh decoder.
    async fn resync(&mut self) {
        let Some(framed) = self.reader.take() else {
            return;
        };
        let buffered = framed.read_buffer().len();
        let mut reader = framed.into_inner();
        let mut discarded = buffered;
        let mut buf = [0u8; 256];
        let started = time::Instant::now();
        while started.elapsed() < RESYNC_MAX {
            match time::timeout(RESYNC_QUIET, reader.read(&mut buf)).await {
                Ok(Ok(0)) | Err(_) => break, // closed, or quiet
                Ok(Ok(n)) => discarded += n,
                Ok(Err(e)) => {
                    debug!(error = %e, "Control resync: read failed");
                    break;
                }
            }
        }
        debug!(discarded, "Control channel resynchronized");
        self.reader = Some(FramedRead::new(reader, ControlCodec::new(self.format)));
        self.dirty = false;
    }

    /// Read until the response to `expected_id`, skipping late responses
    /// to earlier requests.
    async fn read_response(&mut self, expected_id: u8) -> io::Result<Response> {
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "Control stream closed"))?;
        loop {
            match reader.next().await {
                Some(Ok(resp)) if resp.id == expected_id => return Ok(resp),
                Some(Ok(resp)) => {
                    debug!(
                        expected_id,
                        got = resp.id,
                        "Control: skipping a late response"
                    );
                }
                Some(Err(e)) => return Err(e),
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Control stream closed",
                    ));
                }
            }
        }
    }
}

impl ControlChannel {
    /// Create a new control channel from a serial stream.
    ///
    /// The `format` parameter selects the response framing and error
    /// signaling variant. See [`ResponseFormat`] for details.
    pub fn new(stream: SerialStream, format: ResponseFormat) -> Self {
        let (reader, writer, _control) = stream.split();
        Self {
            inner: Arc::new(Mutex::new(ControlChannelInner {
                writer: FramedWrite::new(writer, ControlCodec::new(format)),
                reader: Some(FramedRead::new(reader, ControlCodec::new(format))),
                format,
                next_id: 0,
                dirty: false,
                failures: 0,
            })),
        }
    }

    /// Send a raw packet and wait for response.
    pub async fn send_packet(&self, mut packet: Packet) -> io::Result<Response> {
        let mut inner = self.inner.lock().await;

        if inner.dirty {
            inner.resync().await;
        }

        // Assign packet ID
        packet.id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);
        let expected_id = packet.id;

        // Send the packet (logging happens in encoder)
        if let Err(e) = inner.writer.send(packet).await {
            inner.dirty = true;
            return Err(e);
        }

        let result = match time::timeout(RESPONSE_TIMEOUT, inner.read_response(expected_id)).await {
            Ok(r) => r,
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Control command timeout",
            )),
        };
        let response = match result {
            Ok(r) => r,
            Err(e) => {
                inner.dirty = true;
                inner.failures += 1;
                if inner.failures == 1 {
                    warn!(error = %e, "Control link: exchange failed; resynchronizing before the next request");
                }
                return Err(e);
            }
        };
        if inner.failures > 0 {
            info!(failed = inner.failures, "Control link recovered");
            inner.failures = 0;
        }

        // Check for protocol errors
        if let Some(error) = response.error() {
            return Err(io::Error::other(format!(
                "Control protocol error: {:?}",
                error
            )));
        }

        Ok(response)
    }

    /// Send a packet without waiting for a response.
    ///
    /// Used for commands where the remote side will not (or cannot)
    /// reply, such as a reboot that resets the device immediately.
    pub async fn send_packet_no_reply(&self, mut packet: Packet) -> io::Result<()> {
        let mut inner = self.inner.lock().await;

        packet.id = inner.next_id;
        inner.next_id = inner.next_id.wrapping_add(1);

        inner.writer.send(packet).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mgmt_protocol::bitaxe_raw::Page;
    use crate::transport::serial::tests::test_support::create_virtual_pair;
    use tokio::io::AsyncWriteExt;

    /// A V0 response frame: length (data bytes), id, data.
    fn v0(id: u8, data: &[u8]) -> Vec<u8> {
        let mut f = (data.len() as u16).to_le_bytes().to_vec();
        f.push(id);
        f.extend_from_slice(data);
        f
    }

    /// Read one request from the device side; return its ID.
    async fn read_request(r: &mut SerialReader) -> u8 {
        let mut len = [0u8; 2];
        r.read_exact(&mut len).await.unwrap();
        let mut rest = vec![0u8; u16::from_le_bytes(len) as usize - 2];
        r.read_exact(&mut rest).await.unwrap();
        rest[0]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        feature = "skip-pty-tests",
        ignore = "PTY tests skipped via feature flag"
    )]
    async fn recovers_after_a_misframed_response() {
        let (host, device) = create_virtual_pair().await.unwrap();
        let channel = ControlChannel::new(host, ResponseFormat::V0);
        let (mut dev_r, mut dev_w, _c) = device.split();

        let dev = tokio::spawn(async move {
            // 1: garbage whose "length" is 18,946 bytes, as on 2026-11-11.
            let _ = read_request(&mut dev_r).await;
            dev_w
                .write_all(&[0x02, 0x4A, 0x99, 0x10, 0x20])
                .await
                .unwrap();
            // 2 and 3: proper answers.
            for value in [0x2Au8, 0x2B] {
                let id = read_request(&mut dev_r).await;
                dev_w.write_all(&v0(id, &[value])).await.unwrap();
            }
        });

        let p = || Packet::new(Page::I2C, 0x01, vec![0x48]);
        let e = channel.send_packet(p()).await.unwrap_err();
        assert!(e.to_string().contains("Packet too large"), "{e}");
        // Before the fix every later request failed ("Control stream closed").
        assert_eq!(channel.send_packet(p()).await.unwrap().data, [0x2A]);
        assert_eq!(channel.send_packet(p()).await.unwrap().data, [0x2B]);
        dev.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg_attr(
        feature = "skip-pty-tests",
        ignore = "PTY tests skipped via feature flag"
    )]
    async fn skips_a_late_response() {
        let (host, device) = create_virtual_pair().await.unwrap();
        let channel = ControlChannel::new(host, ResponseFormat::V0);
        let (mut dev_r, mut dev_w, _c) = device.split();

        let dev = tokio::spawn(async move {
            let id = read_request(&mut dev_r).await;
            // A stale answer to an earlier request first, then the real one.
            dev_w
                .write_all(&v0(id.wrapping_sub(1), &[0x01]))
                .await
                .unwrap();
            dev_w.write_all(&v0(id, &[0x02])).await.unwrap();
        });

        let r = channel
            .send_packet(Packet::new(Page::I2C, 0x01, vec![0x48]))
            .await
            .unwrap();
        assert_eq!(r.data, [0x02]);
        dev.await.unwrap();
    }
}
