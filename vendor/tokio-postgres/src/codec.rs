use bytes::{Buf, Bytes, BytesMut};
use fallible_iterator::FallibleIterator;
use postgres_protocol::message::backend;
use postgres_protocol::message::frontend::CopyData;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use tokio_util::codec::{Decoder, Encoder};

pub enum FrontendMessage {
    Raw(Bytes),
    CopyData(CopyData<Box<dyn Buf + Send>>),
}

pub enum BackendMessage {
    Normal {
        messages: BackendMessages,
        request_complete: bool,
    },
    Async(backend::Message),
}

pub struct BackendMessages(BytesMut);

impl BackendMessages {
    pub fn empty() -> BackendMessages {
        BackendMessages(BytesMut::new())
    }
}

impl FallibleIterator for BackendMessages {
    type Item = backend::Message;
    type Error = io::Error;

    fn next(&mut self) -> io::Result<Option<backend::Message>> {
        backend::Message::parse(&mut self.0)
    }
}

/// Frames backend messages, recording each ReadyForQuery's transaction status byte in a
/// shared atomic the `Client` reads.
pub struct PostgresCodec {
    status: Arc<AtomicU8>,
}

impl PostgresCodec {
    pub(crate) fn new(status: Arc<AtomicU8>) -> PostgresCodec {
        PostgresCodec { status }
    }
}

impl Encoder<FrontendMessage> for PostgresCodec {
    type Error = io::Error;

    fn encode(&mut self, item: FrontendMessage, dst: &mut BytesMut) -> io::Result<()> {
        match item {
            FrontendMessage::Raw(buf) => dst.extend_from_slice(&buf),
            FrontendMessage::CopyData(data) => data.write(dst),
        }

        Ok(())
    }
}

impl Decoder for PostgresCodec {
    type Item = BackendMessage;
    type Error = io::Error;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<BackendMessage>, io::Error> {
        let mut idx = 0;
        let mut request_complete = false;

        while let Some(header) = backend::Header::parse(&src[idx..])? {
            let len = header.len() as usize + 1;
            if src[idx..].len() < len {
                break;
            }

            match header.tag() {
                backend::NOTICE_RESPONSE_TAG
                | backend::NOTIFICATION_RESPONSE_TAG
                | backend::PARAMETER_STATUS_TAG => {
                    if idx == 0 {
                        let message = backend::Message::parse(src)?.unwrap();
                        return Ok(Some(BackendMessage::Async(message)));
                    } else {
                        break;
                    }
                }
                _ => {}
            }

            idx += len;

            if header.tag() == backend::READY_FOR_QUERY_TAG {
                // The status byte is the message's last; store it before the batch reaches the
                // request's channel, so a caller that saw its ReadyForQuery sees this status.
                self.status.store(src[idx - 1], Ordering::Release);
                request_complete = true;
                break;
            }
        }

        if idx == 0 {
            Ok(None)
        } else {
            Ok(Some(BackendMessage::Normal {
                messages: BackendMessages(src.split_to(idx)),
                request_complete,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut m = vec![tag];
        m.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
        m.extend_from_slice(body);
        m
    }

    fn codec(initial: u8) -> (PostgresCodec, Arc<AtomicU8>) {
        let status = Arc::new(AtomicU8::new(initial));
        (PostgresCodec::new(Arc::clone(&status)), status)
    }

    #[test]
    fn ready_for_query_records_its_status_byte() {
        let (mut codec, status) = codec(b'I');
        let mut src = BytesMut::new();
        src.extend_from_slice(&message(b'C', b"BEGIN\0"));
        src.extend_from_slice(&message(b'Z', b"T"));
        match codec.decode(&mut src).unwrap() {
            Some(BackendMessage::Normal { request_complete, .. }) => assert!(request_complete),
            _ => panic!("expected a complete request"),
        }
        assert_eq!(status.load(Ordering::Acquire), b'T');
    }

    #[test]
    fn a_ready_for_query_counts_only_once_it_is_whole() {
        let (mut codec, status) = codec(b'T');
        let whole = message(b'Z', b"E");
        let mut src = BytesMut::from(&whole[..5]);
        assert!(codec.decode(&mut src).unwrap().is_none());
        assert_eq!(status.load(Ordering::Acquire), b'T');
        src.extend_from_slice(&whole[5..]);
        assert!(codec.decode(&mut src).unwrap().is_some());
        assert_eq!(status.load(Ordering::Acquire), b'E');
    }

    #[test]
    fn two_requests_in_one_read_are_recorded_in_turn() {
        let (mut codec, status) = codec(b'I');
        let mut src = BytesMut::new();
        src.extend_from_slice(&message(b'C', b"BEGIN\0"));
        src.extend_from_slice(&message(b'Z', b"T"));
        src.extend_from_slice(&message(b'C', b"COMMIT\0"));
        src.extend_from_slice(&message(b'Z', b"I"));
        assert!(codec.decode(&mut src).unwrap().is_some());
        assert_eq!(status.load(Ordering::Acquire), b'T', "decode stops at the first request's end");
        assert!(codec.decode(&mut src).unwrap().is_some());
        assert_eq!(status.load(Ordering::Acquire), b'I');
    }
}
