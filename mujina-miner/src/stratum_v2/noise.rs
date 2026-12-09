//! Noise-encrypted Stratum V2 transport over TCP.
//!
//! Adapted from SRI's `stratum-apps` `network_helpers::noise_stream`
//! (sv2-apps v0.8.0, MIT OR Apache-2.0), cut down to what a mining client
//! needs and returning parsed [`AnyMessageOwned`] values instead of raw
//! frames.
//!
//! [`NoiseReader::read_message`] is not cancellation safe: a partially read
//! frame lives in the reader's buffer and is lost if the future is dropped
//! mid-read. Run it in its own task (as the SV2 job source does) rather than
//! in a `select!` arm.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use stratum_core::{
    codec_sv2::{
        Decoded, Decrypted, Handshake, HandshakeMessage, MessageFrame, NoiseDecoder, NoiseEncoder,
        Transport, TransportDecryptState, TransportEncryptState, state::ExpectsHandshakeMessage,
        state::InitiatorSent,
    },
    noise_sv2::{INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE, Initiator},
    parsers_sv2::{AnyMessage, AnyMessageOwned},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
};

#[cfg(test)]
use stratum_core::noise_sv2::{ELLSWIFT_ENCODING_SIZE, Responder};

/// Read half of an established Noise session.
pub struct NoiseReader {
    reader: OwnedReadHalf,
    decoder: NoiseDecoder,
    state: Option<TransportDecryptState>,
    buf: Vec<u8>,
}

/// Write half of an established Noise session.
pub struct NoiseWriter {
    writer: OwnedWriteHalf,
    encoder: NoiseEncoder,
    state: TransportEncryptState,
}

/// Run the Noise NX handshake as the initiator (miner side).
///
/// `authority_pubkey` is the pool's x-only authority key; the handshake fails
/// unless the pool presents a certificate signed by it.
pub async fn connect(
    stream: TcpStream,
    authority_pubkey: [u8; 32],
    timeout: Duration,
) -> Result<(NoiseReader, NoiseWriter)> {
    let initiator = Initiator::from_raw_k(authority_pubkey)
        .map_err(|e| anyhow!("invalid authority public key: {e:?}"))?;
    let (mut reader, mut writer) = stream.into_split();
    let mut decoder = NoiseDecoder::new();
    let mut encoder = NoiseEncoder::new();

    let (first, handshake) = Handshake::initiator(initiator)
        .step_0()
        .map_err(|e| anyhow!("noise step 0: {e:?}"))?;
    send_handshake(&mut writer, first, &mut encoder).await?;

    let second = receive_handshake::<InitiatorSent>(&mut reader, &mut decoder, timeout).await?;
    let payload: [u8; INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE] = second
        .payload()
        .try_into()
        .map_err(|_| anyhow!("pool sent a malformed handshake message"))?;
    let transport = handshake.step_2(payload).map_err(|e| {
        anyhow!("noise handshake rejected the pool's certificate (wrong authority key?): {e:?}")
    })?;

    Ok(split(reader, writer, decoder, encoder, transport))
}

/// Run the Noise NX handshake as the responder (pool side). Test mock only.
#[cfg(test)]
pub async fn accept(
    stream: TcpStream,
    responder: Box<Responder>,
    timeout: Duration,
) -> Result<(NoiseReader, NoiseWriter)> {
    let (mut reader, mut writer) = stream.into_split();
    let mut decoder = NoiseDecoder::new();
    let mut encoder = NoiseEncoder::new();

    let first = receive_handshake::<Responder>(&mut reader, &mut decoder, timeout).await?;
    let payload: [u8; ELLSWIFT_ENCODING_SIZE] = first
        .payload()
        .try_into()
        .map_err(|_| anyhow!("malformed first handshake message"))?;
    let (second, transport) = Handshake::responder(responder)
        .step_1(payload)
        .map_err(|e| anyhow!("noise step 1: {e:?}"))?;
    send_handshake(&mut writer, second, &mut encoder).await?;

    Ok(split(reader, writer, decoder, encoder, transport))
}

fn split(
    reader: OwnedReadHalf,
    writer: OwnedWriteHalf,
    decoder: NoiseDecoder,
    encoder: NoiseEncoder,
    transport: Transport,
) -> (NoiseReader, NoiseWriter) {
    let (encrypt, decrypt) = transport.split();
    (
        NoiseReader {
            reader,
            decoder,
            state: Some(decrypt),
            buf: Vec::new(),
        },
        NoiseWriter {
            writer,
            encoder,
            state: encrypt,
        },
    )
}

impl NoiseWriter {
    /// Frame, encrypt and send one message.
    pub async fn send(&mut self, message: AnyMessageOwned) -> Result<()> {
        let frame: MessageFrame<AnyMessageOwned> = message
            .try_into()
            .map_err(|e| anyhow!("failed to frame message: {e:?}"))?;
        let buf = self
            .encoder
            .encode_transport(frame, &mut self.state)
            .map_err(|e| anyhow!("failed to encrypt frame: {e:?}"))?;
        self.writer
            .write_all(buf.as_ref())
            .await
            .context("socket write failed")
    }
}

impl NoiseReader {
    /// Read, decrypt and parse the next message.
    pub async fn read_message(&mut self) -> Result<AnyMessageOwned> {
        loop {
            let expected = self.decoder.writable_len();
            self.buf.resize(expected, 0);
            self.reader
                .read_exact(&mut self.buf)
                .await
                .context("connection closed")?;
            self.decoder.writable().copy_from_slice(&self.buf);

            let state = self
                .state
                .take()
                .ok_or_else(|| anyhow!("noise transport state lost after an earlier error"))?;
            match self
                .decoder
                .next_transport_frame(state)
                .map_err(|e| anyhow!("failed to decrypt frame: {e:?}"))?
            {
                Decrypted::Frame(mut frame, state) => {
                    self.state = Some(state);
                    let header = frame.header();
                    let message = AnyMessage::try_from((header, frame.payload())).map_err(|e| {
                        anyhow!("unparseable message type {}: {e:?}", header.msg_type())
                    })?;
                    return Ok(message.into_owned());
                }
                Decrypted::Incomplete(_, state) => self.state = Some(state),
            }
        }
    }
}

async fn send_handshake(
    writer: &mut OwnedWriteHalf,
    frame: HandshakeMessage,
    encoder: &mut NoiseEncoder,
) -> Result<()> {
    let buf = encoder.encode_handshake(frame);
    writer
        .write_all(buf.as_ref())
        .await
        .context("socket write failed during handshake")
}

async fn receive_handshake<R: ExpectsHandshakeMessage>(
    reader: &mut OwnedReadHalf,
    decoder: &mut NoiseDecoder,
    timeout: Duration,
) -> Result<HandshakeMessage> {
    loop {
        let mut buf = vec![0u8; decoder.writable_len()];
        tokio::time::timeout(timeout, reader.read_exact(&mut buf))
            .await
            .map_err(|_| anyhow!("noise handshake timed out"))?
            .context("connection closed during handshake")?;
        decoder.writable().copy_from_slice(&buf);
        match decoder.next_handshake_frame::<R>() {
            Ok(Decoded::Frame(frame)) => return Ok(frame),
            Ok(Decoded::Incomplete(_)) => continue,
            Err(e) => bail!("bad handshake frame: {e:?}"),
        }
    }
}
