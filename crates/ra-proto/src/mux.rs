use crate::error::ProtoError;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

/// Maximum payload length for a single mux frame (16 MiB).
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Maximum total size for a streamed local attachment upload (10 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;

/// Maximum chunk size for a single `StreamData` mux frame (256 KiB).
pub const MAX_STREAM_CHUNK_BYTES: usize = 256 * 1024;

/// Protocol magic version negotiated in `Hello` frames (v3 adds multiplexed data/broker channels).
pub const MUX_PROTOCOL_VERSION: u16 = 3;

/// Multiplexer frame discriminator byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum FrameType {
    Hello = 1,
    ControlRequest = 2,
    ControlResponse = 3,
    SessionEvent = 4,
    Ping = 5,
    Pong = 6,
    StreamOpen = 7,
    StreamData = 8,
    StreamClose = 9,
    StreamError = 10,
}

impl TryFrom<u8> for FrameType {
    type Error = ProtoError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Hello),
            2 => Ok(Self::ControlRequest),
            3 => Ok(Self::ControlResponse),
            4 => Ok(Self::SessionEvent),
            5 => Ok(Self::Ping),
            6 => Ok(Self::Pong),
            7 => Ok(Self::StreamOpen),
            8 => Ok(Self::StreamData),
            9 => Ok(Self::StreamClose),
            10 => Ok(Self::StreamError),
            other => Err(ProtoError::UnknownFrameType(other)),
        }
    }
}

/// Logical channel ownership derived from a `MuxFrame`'s `channel_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    /// Channel 0: Control RPC, heartbeats, and session event notifications.
    Control,
    /// Odd channels (1, 3, 5...): Client-initiated data streams (e.g., `AttachmentUpload`).
    ClientData,
    /// Even non-zero channels (2, 4, 6...): Daemon-initiated Model B `BrokerHttp` tunnels.
    DaemonBroker,
}

impl ChannelKind {
    /// Classify a mux `channel_id` per Stage 3 channel parity rules.
    #[must_use]
    pub const fn classify(channel_id: u32) -> Self {
        if channel_id == 0 {
            Self::Control
        } else if channel_id % 2 == 1 {
            Self::ClientData
        } else {
            Self::DaemonBroker
        }
    }
}

/// Metadata payload carried inside `FrameType::StreamOpen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamOpenMeta {
    /// Daemon -> Client: start an outbound Model B LLM HTTP call over an even `channel_id`.
    BrokerHttpRequest {
        session_id: Uuid,
        target_provider: String,
        method: String,
        path_and_query: String,
        headers: Vec<(String, String)>,
    },
    /// Client -> Daemon: HTTP response status/headers on the same even `channel_id`.
    BrokerHttpResponse {
        status: u16,
        headers: Vec<(String, String)>,
    },
    /// Client -> Daemon: bounded file/image upload over an odd `channel_id`.
    AttachmentUpload {
        session_id: Uuid,
        attachment_id: Uuid,
        filename: String,
        mime_type: String,
        size_bytes: u64,
    },
    /// Client -> Daemon: TCP port tunnel to remote `127.0.0.1:<remote_port>` over an odd `channel_id`
    /// (works even when `sshd_config` sets `AllowTcpForwarding no`).
    TcpTunnel {
        session_id: Option<Uuid>,
        remote_port: u16,
    },
    /// Client -> Daemon: interactive remote PTY I/O stream for `--teleport` terminal execution
    /// over an odd `channel_id`.
    RemotePty { pty_id: Uuid },
}

/// Binary framed message multiplexed over one SSH stdio or Unix domain socket stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxFrame {
    pub channel_id: u32,
    pub frame_type: FrameType,
    pub payload: Vec<u8>,
}

impl MuxFrame {
    /// Encode a serializable value as a `MuxFrame` payload using `postcard`.
    pub fn encode<T: Serialize>(
        channel_id: u32,
        frame_type: FrameType,
        value: &T,
    ) -> Result<Self, ProtoError> {
        let payload = postcard::to_allocvec(value)?;
        if payload.len() > MAX_FRAME_LEN {
            return Err(ProtoError::FrameTooLarge {
                size: payload.len(),
                max: MAX_FRAME_LEN,
            });
        }
        Ok(Self {
            channel_id,
            frame_type,
            payload,
        })
    }

    /// Construct a raw binary `MuxFrame` (used for `StreamData` byte chunks).
    pub fn raw(
        channel_id: u32,
        frame_type: FrameType,
        payload: Vec<u8>,
    ) -> Result<Self, ProtoError> {
        if payload.len() > MAX_FRAME_LEN {
            return Err(ProtoError::FrameTooLarge {
                size: payload.len(),
                max: MAX_FRAME_LEN,
            });
        }
        Ok(Self {
            channel_id,
            frame_type,
            payload,
        })
    }

    /// Decode the payload of this frame using `postcard`.
    pub fn decode<T: for<'de> Deserialize<'de>>(&self) -> Result<T, ProtoError> {
        Ok(postcard::from_bytes(&self.payload)?)
    }
}

/// Write a single length-prefixed `MuxFrame` and flush the stream.
///
/// Wire layout: `[u32 payload_len_be][u32 channel_id_be][u8 frame_type][payload bytes]`
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &MuxFrame,
) -> Result<(), ProtoError> {
    let len = frame.payload.len();
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge {
            size: len,
            max: MAX_FRAME_LEN,
        });
    }
    let mut header = [0u8; 9];
    header[0..4].copy_from_slice(&(len as u32).to_be_bytes());
    header[4..8].copy_from_slice(&frame.channel_id.to_be_bytes());
    header[8] = frame.frame_type as u8;
    writer.write_all(&header).await?;
    if !frame.payload.is_empty() {
        writer.write_all(&frame.payload).await?;
    }
    writer.flush().await?;
    Ok(())
}

/// Read a single length-prefixed `MuxFrame`, returning `Ok(None)` on clean EOF at a frame boundary.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<MuxFrame>, ProtoError> {
    let mut first = [0u8; 1];
    match reader.read_exact(&mut first).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let mut rest_header = [0u8; 8];
    reader.read_exact(&mut rest_header).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::UnexpectedEof {
            ProtoError::UnexpectedEof
        } else {
            ProtoError::Io(err)
        }
    })?;

    let len_bytes = [first[0], rest_header[0], rest_header[1], rest_header[2]];
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge {
            size: len,
            max: MAX_FRAME_LEN,
        });
    }

    let channel_id = u32::from_be_bytes([
        rest_header[3],
        rest_header[4],
        rest_header[5],
        rest_header[6],
    ]);
    let frame_type = FrameType::try_from(rest_header[7])?;

    let mut payload = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut payload).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                ProtoError::UnexpectedEof
            } else {
                ProtoError::Io(err)
            }
        })?;
    }

    Ok(Some(MuxFrame {
        channel_id,
        frame_type,
        payload,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn round_trip_mux_frame() {
        let (mut tx, mut rx) = duplex(1024);
        let msg = vec!["hello".to_string(), "world".to_string()];
        let frame = MuxFrame::encode(7, FrameType::ControlRequest, &msg).unwrap();
        write_frame(&mut tx, &frame).await.unwrap();
        drop(tx);

        let decoded = read_frame(&mut rx).await.unwrap().unwrap();
        assert_eq!(decoded.channel_id, 7);
        assert_eq!(decoded.frame_type, FrameType::ControlRequest);
        let payload: Vec<String> = decoded.decode().unwrap();
        assert_eq!(payload, msg);
        assert!(read_frame(&mut rx).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn rejects_oversized_frame_header() {
        let (mut tx, mut rx) = duplex(64);
        use tokio::io::AsyncWriteExt;
        let bad_len = (MAX_FRAME_LEN as u32 + 1).to_be_bytes();
        tx.write_all(&bad_len).await.unwrap();
        tx.write_all(&0u32.to_be_bytes()).await.unwrap();
        tx.write_all(&[FrameType::Ping as u8]).await.unwrap();
        let err = read_frame(&mut rx).await.unwrap_err();
        assert!(matches!(err, ProtoError::FrameTooLarge { .. }));
    }

    #[test]
    fn classifies_channel_parity() {
        assert_eq!(ChannelKind::classify(0), ChannelKind::Control);
        assert_eq!(ChannelKind::classify(1), ChannelKind::ClientData);
        assert_eq!(ChannelKind::classify(2), ChannelKind::DaemonBroker);
        assert_eq!(ChannelKind::classify(3), ChannelKind::ClientData);
        assert_eq!(ChannelKind::classify(4), ChannelKind::DaemonBroker);
    }
}
