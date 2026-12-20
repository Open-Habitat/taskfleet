//! Bounded newline transport shared by the fixture path and future adapters.
//! A partial frame owns the pipe until completed or abandoned with the whole
//! stream; inserting a control frame into it would corrupt both requests.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use serde::Deserialize;
use taskfleet_core::structured::delivery::{self, Answer, Target};
use uuid::Uuid;

use super::error;
use crate::error::CliError;

pub(super) const MAX_FRAME: usize = 6 * delivery::MAX_BODY + 1024;
const WRITE_LIMIT: Duration = Duration::from_secs(3);
// Longer than the fixture's maximum dialog window: a prompt receipt
// may legitimately follow the associated control reply.
const ACK_LIMIT: Duration = Duration::from_mins(6);
const STDERR_LIMIT: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Incoming {
    Ack {
        id: Uuid,
        accepted: bool,
    },
    Dialog {
        id: Uuid,
        answer: Answer,
        timeout_ms: u32,
        detail: String,
    },
}

#[derive(Default)]
pub(super) struct Frames(Vec<u8>);

impl Frames {
    pub(super) fn receive(
        &mut self,
        bytes: &[u8],
        mut frame: impl FnMut(&[u8]) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        for &b in bytes {
            if b == b'\n' {
                let result = frame(&self.0);
                self.0.clear();
                result?;
            } else if self.0.len() < MAX_FRAME {
                self.0.push(b);
            } else {
                return Err(error("structured frame exceeds its bound"));
            }
        }
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<(), CliError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(error("fixture exited mid-frame"))
        }
    }
}

pub(super) fn encode(
    native: Uuid,
    target: Target,
    dialog: Option<Uuid>,
    body: &[u8],
) -> Result<Vec<u8>, CliError> {
    use serde_json::json;
    let text = || std::str::from_utf8(body).map_err(|_| error("invalid private text body"));
    let value = match target {
        Target::Initial => json!({"id": native, "kind": "initial", "text": text()?}),
        Target::FollowUp | Target::ConversationPrompt { .. } | Target::ConversationReply { .. } => {
            return Err(error("fixture does not support this input target"))
        }
        Target::Message => json!({"id": native, "kind": "message", "text": text()?}),
        Target::Reply { .. } => {
            let answer: serde_json::Value =
                serde_json::from_slice(body).map_err(|_| error("invalid private reply body"))?;
            json!({"id": native, "kind": "reply", "dialog": dialog.ok_or_else(|| error("no native dialog"))?, "answer": answer})
        }
    };
    json_line(&value)
}

pub(super) fn json_line(value: &serde_json::Value) -> Result<Vec<u8>, CliError> {
    let mut frame =
        serde_json::to_vec(value).map_err(|_| error("could not encode structured frame"))?;
    if frame.len() > MAX_FRAME {
        return Err(error("outgoing frame exceeds its bound"));
    }
    frame.push(b'\n');
    Ok(frame)
}

struct WriteFrame {
    id: Uuid,
    native: Uuid,
    deadline: Instant,
    offset: usize,
    bytes: Vec<u8>,
    acknowledged: bool,
    response_timeout: Option<Duration>,
}

#[derive(Default)]
pub(super) struct Writer {
    pending: Option<WriteFrame>,
    awaiting: BTreeMap<Uuid, (Uuid, Option<Instant>)>,
}

impl Writer {
    pub(super) fn writing(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn install(&mut self, id: Uuid, native: Uuid, bytes: Vec<u8>, now: Instant) {
        self.install_frame(id, native, bytes, now, true);
    }

    pub(super) fn install_frame(
        &mut self,
        id: Uuid,
        native: Uuid,
        bytes: Vec<u8>,
        now: Instant,
        acknowledged: bool,
    ) {
        assert!(self.pending.is_none());
        self.pending = Some(WriteFrame {
            id,
            native,
            bytes,
            offset: 0,
            deadline: now + WRITE_LIMIT,
            acknowledged,
            response_timeout: Some(ACK_LIMIT),
        });
    }

    // ACP replies only at turn end. Keep the write deadline, but do not
    // turn the generic delivery acknowledgement deadline into a turn timer.
    pub(super) fn install_turn_result(
        &mut self,
        id: Uuid,
        native: Uuid,
        bytes: Vec<u8>,
        now: Instant,
    ) {
        self.install(id, native, bytes, now);
        self.pending
            .as_mut()
            .expect("installed frame")
            .response_timeout = None;
    }

    // Return a write-only request once its entire frame was written (not accepted).
    pub(super) fn tick(
        &mut self,
        output: &mut impl Write,
        now: Instant,
    ) -> Result<Option<Uuid>, CliError> {
        if self
            .awaiting
            .values()
            .any(|(_, deadline)| deadline.is_some_and(|end| now >= end))
        {
            return Err(error("structured acknowledgement timed out"));
        }
        let Some(p) = self.pending.as_mut() else {
            return Ok(None);
        };
        if now >= p.deadline {
            return Err(error("structured pipe write timed out"));
        }
        match output.write(&p.bytes[p.offset..]) {
            Ok(0) => return Err(error("structured pipe closed during write")),
            Ok(n) => p.offset += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                return Ok(None)
            }
            Err(_) => return Err(error("structured write failed")),
        }
        if p.offset == p.bytes.len() {
            let p = self.pending.take().expect("completed frame");
            if p.acknowledged {
                self.awaiting.insert(
                    p.native,
                    (p.id, p.response_timeout.map(|limit| now + limit)),
                );
                return Ok(None);
            }
            return Ok(Some(p.id));
        }
        Ok(None)
    }

    pub(super) fn ack(&mut self, native: Uuid, now: Instant) -> Option<Uuid> {
        let (id, deadline) = self.awaiting.get(&native).copied()?;
        if deadline.is_some_and(|end| now >= end) {
            return None;
        }
        self.awaiting.remove(&native);
        Some(id)
    }
}

/// Private in-memory tail; never printed or included in an observation. A
/// separate fixed read budget prevents stderr from starving stdin/stdout.
#[derive(Default)]
pub(super) struct StderrTail(VecDeque<u8>);

impl StderrTail {
    pub(super) fn push(&mut self, bytes: &[u8]) {
        let bytes = &bytes[bytes.len().saturating_sub(STDERR_LIMIT)..];
        let discard = (self.0.len() + bytes.len()).saturating_sub(STDERR_LIMIT);
        self.0.drain(..discard);
        self.0.extend(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Slow(Vec<u8>, usize);
    impl Write for Slow {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.1 == 0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let n = bytes.len().min(self.1);
            self.0.extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn partial_writes_resume_only_from_the_unwritten_offset() {
        let mut writer = Writer::default();
        let mut pipe = Slow(vec![], 2);
        let now = Instant::now();
        let id = Uuid::new_v4();
        writer.install(id, id, b"alpha\n".to_vec(), now);
        writer.tick(&mut pipe, now).unwrap();
        assert_eq!(writer.ack(id, now), None);
        pipe.1 = 0;
        writer.tick(&mut pipe, now).unwrap();
        assert_eq!(pipe.0, b"al");
        pipe.1 = 1024;
        writer.tick(&mut pipe, now).unwrap();
        assert_eq!(pipe.0, b"alpha\n");
        assert_eq!(writer.ack(id, now), Some(id));
        assert_eq!(writer.ack(id, now), None);
    }

    #[test]
    fn independent_write_and_receipt_deadlines() {
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut writer = Writer::default();
        let mut pipe = Slow(vec![], 0);
        writer.install(id, id, b"alpha\n".to_vec(), now);
        writer.tick(&mut pipe, now).unwrap();
        assert!(writer.tick(&mut pipe, now + WRITE_LIMIT).is_err());
        assert_eq!(pipe.0, [] as [u8; 0]);
        let mut writer = Writer::default();
        writer.install(id, id, b"alpha\n".to_vec(), now);
        pipe.1 = 1024;
        writer.tick(&mut pipe, now).unwrap();
        assert!(writer.tick(&mut pipe, now + ACK_LIMIT).is_err());
        assert_eq!(pipe.0, b"alpha\n");
        assert_eq!(writer.ack(id, now + ACK_LIMIT), None);
    }

    #[test]
    fn acp_final_result_outlives_the_receipt_deadline_but_not_the_write_deadline() {
        let now = Instant::now();
        let id = Uuid::new_v4();
        let mut writer = Writer::default();
        writer.install_turn_result(id, id, b"alpha\n".to_vec(), now);
        assert!(writer
            .tick(&mut Slow(vec![], 0), now + WRITE_LIMIT)
            .is_err());
        let mut writer = Writer::default();
        writer.install_turn_result(id, id, b"alpha\n".to_vec(), now);
        writer.tick(&mut Vec::new(), now).unwrap();
        let later = now + ACK_LIMIT + Duration::from_secs(10);
        assert!(writer.tick(&mut Vec::new(), later).unwrap().is_none());
        assert_eq!(writer.ack(id, later), Some(id));
    }

    #[test]
    fn framing_and_stderr_have_independent_hard_bounds() {
        let mut frames = Frames::default();
        frames.receive(b"abc", |_| unreachable!()).unwrap();
        assert!(frames.finish().is_err());
        let mut seen = vec![];
        frames
            .receive(b"def\nx\n", |b| {
                seen.push(b.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(seen, [b"abcdef".to_vec(), b"x".to_vec()]);
        frames.finish().unwrap();
        assert!(frames
            .receive(&vec![b'a'; MAX_FRAME + 1], |_| unreachable!())
            .is_err());
        let mut tail = StderrTail::default();
        tail.push(&vec![b'x'; 10 * STDERR_LIMIT]);
        tail.push(b"end");
        assert_eq!(tail.0.len(), STDERR_LIMIT);
        assert_eq!(
            tail.0.iter().rev().take(3).copied().collect::<Vec<_>>(),
            b"dne"
        );
    }
}
