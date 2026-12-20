//! Claude Agent SDK side of the attempt-owner adapter contract. The SDK
//! process is not a second authority for durable requests or run completion.
//! Only disposable fixtures can construct a candidate until both role gates
//! pass. This does not change the legacy Claude launcher or transcript reader.

use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use taskfleet_core::structured::delivery::{self, Answer, Dialog, Target};
use taskfleet_core::structured::{AttemptCandidate, AttemptSession, FixtureActivity};
use uuid::Uuid;

use super::duplex::{self, Writer};
use super::error;
use crate::error::CliError;

const VERSION: &str = "2.1.330";
const MODEL: &str = "fixture-model";

pub(super) fn candidate(executable: &str, digest: String) -> AttemptCandidate {
    AttemptCandidate {
        candidate_index: 0,
        harness: "claude".into(),
        executable: executable.into(),
        version: VERSION.into(),
        executable_digest: digest,
        adapter_revision: delivery::CLAUDE_SDK.into(),
        model: MODEL.into(),
        settings_sources: vec![],
        trust_policy: "fixture-only".into(),
        capabilities: vec!["correlated-delivery".into(), "typed-dialog".into()],
    }
}

pub(super) fn qualified(c: &AttemptCandidate) -> bool {
    *c == candidate(&c.executable, c.executable_digest.clone())
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum Frame {
    Ready {
        revision: String,
        session: Uuid,
    },
    Ack {
        session: Uuid,
        id: Uuid,
    },
    Dialog {
        session: Uuid,
        turn: Uuid,
        dialog: Uuid,
        timeout_ms: u32,
        detail: Detail,
    },
    Resolved {
        session: Uuid,
        turn: Uuid,
        dialog: Uuid,
    },
    Activity {
        session: Uuid,
        turn: Uuid,
        activity: Activity,
    },
    Settled {
        session: Uuid,
        turn: Uuid,
        outcome: Outcome,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Activity {
    ToolStarted,
    ToolFinished,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    Success,
    Error,
    Interrupted,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Question {
    question: String,
    multiple: bool,
    options: Vec<String>,
}

#[derive(Deserialize, serde::Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Detail {
    Permission {
        tool: String,
        input: serde_json::Map<String, Value>,
    },
    Question {
        tool: String,
        input: serde_json::Map<String, Value>,
        offered: Vec<Question>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrivateDialog {
    turn: Uuid,
    detail: Detail,
}

impl Detail {
    fn decode_answer(&self, bytes: &[u8]) -> Result<Value, CliError> {
        let invalid = || {
            CliError::user(
                "invalid_dialog_answer",
                "choose one of the offered Claude actions",
            )
        };
        let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        if value == json!({"deny": true}) {
            return Ok(value);
        }
        match self {
            Self::Permission { .. } if value == json!({"allow": true}) => Ok(value),
            Self::Question { offered, .. } => {
                let answers = value
                    .as_object()
                    .filter(|m| m.len() == 1)
                    .and_then(|m| m.get("answers"))
                    .and_then(Value::as_object)
                    .filter(|m| m.len() == offered.len())
                    .ok_or_else(invalid)?;
                for q in offered {
                    let choices = answers
                        .get(&q.question)
                        .and_then(Value::as_array)
                        .filter(|v| !v.is_empty() && (q.multiple || v.len() == 1))
                        .ok_or_else(invalid)?;
                    let mut unique = BTreeSet::new();
                    for c in choices {
                        if !c.as_str().is_some_and(|s| {
                            !s.contains(',') && q.options.iter().any(|o| o == s) && unique.insert(s)
                        }) {
                            return Err(invalid());
                        }
                    }
                }
                Ok(value)
            }
            Self::Permission { .. } => Err(invalid()),
        }
    }
}

pub(super) fn validate_reply(detail: &[u8], body: &[u8]) -> Result<(), CliError> {
    private(detail)?.detail.decode_answer(body).map(drop)
}

fn private(bytes: &[u8]) -> Result<PrivateDialog, CliError> {
    serde_json::from_slice(bytes).map_err(|_| error("invalid private Claude dialog"))
}

pub(super) fn dialog_view(bytes: &[u8]) -> Result<Value, CliError> {
    Ok(json!(private(bytes)?.detail))
}

pub(super) enum Incoming {
    Bound(AttemptSession),
    Ack(Uuid),
    Dialog(Dialog, Vec<u8>),
    Resolved(Uuid),
    Activity(FixtureActivity),
    Settled,
}

pub(super) struct Adapter {
    session: Uuid,
    ready: bool,
    turn: Option<Uuid>,
    accepted: bool,
    // One callback can be resolved once and only on its original turn.
    dialogs: BTreeSet<Uuid>,
}

impl Adapter {
    pub(super) fn start(
        cwd: &str,
        resume: Option<Uuid>,
        writer: &mut Writer,
    ) -> Result<Self, CliError> {
        let session = resume.unwrap_or_else(Uuid::new_v4);
        let start = json!({"type":"start", "revision":delivery::CLAUDE_SDK,
            "session":session, "resume":resume.is_some(), "cwd":cwd,
            "role":"worker", "subscription":false, "model": MODEL});
        writer.install(
            session,
            session,
            duplex::json_line(&start)?,
            std::time::Instant::now(),
        );
        Ok(Self {
            session,
            ready: false,
            turn: None,
            accepted: false,
            dialogs: BTreeSet::new(),
        })
    }

    pub(super) fn drained(&self) -> bool {
        self.ready && self.turn.is_none() && self.dialogs.is_empty()
    }

    pub(super) fn can_encode(&self, target: Target) -> bool {
        self.ready
            && match target {
                Target::Initial | Target::Message => self.turn.is_none(),
                Target::Reply { .. } => self.turn.is_some(),
                Target::FollowUp
                | Target::ConversationPrompt { .. }
                | Target::ConversationReply { .. } => false,
            }
    }

    pub(super) fn encode(
        &mut self,
        id: Uuid,
        target: Target,
        detail: Option<(Uuid, Answer, Vec<u8>)>,
        body: &[u8],
    ) -> Result<Vec<u8>, CliError> {
        if !self.can_encode(target) {
            return Err(error("Claude command is not available"));
        }
        let session = self.session;
        let payload = if let Some((dialog, _, bytes)) = detail {
            let private = private(&bytes)?;
            if self.turn != Some(private.turn) || !self.dialogs.contains(&dialog) {
                return Err(error("Claude permission has lost its action context"));
            }
            let answer = private.detail.decode_answer(body)?;
            json!({"type":"reply", "session":session, "id":id, "turn":private.turn,
                "dialog":dialog, "answer":answer})
        } else {
            let text = std::str::from_utf8(body).map_err(|_| error("invalid Claude prompt"))?;
            self.turn = Some(id);
            self.accepted = false;
            json!({"type":"prompt", "session":session, "id":id, "text":text})
        };
        duplex::json_line(&payload)
    }

    pub(super) fn interrupt(&self) -> Result<Option<Vec<u8>>, CliError> {
        self.turn
            .map(|turn| {
                duplex::json_line(&json!({"type":"interrupt", "session":self.session,
            "id":Uuid::new_v4(), "turn":turn}))
            })
            .transpose()
    }

    fn active(&self, session: Uuid, turn: Uuid) -> bool {
        self.ready && self.session == session && self.turn == Some(turn)
    }

    pub(super) fn receive(&mut self, bytes: &[u8]) -> Result<Incoming, CliError> {
        let record =
            serde_json::from_slice(bytes).map_err(|_| error("malformed Claude helper frame"))?;
        Ok(match record {
            Frame::Ready { revision, session }
                if !self.ready && revision == delivery::CLAUDE_SDK && session == self.session =>
            {
                self.ready = true;
                Incoming::Bound(AttemptSession {
                    session_id: session.to_string(),
                    resume_handle: session.to_string(),
                })
            }
            Frame::Ack { session, id } if self.active(session, id) && !self.accepted => {
                self.accepted = true;
                Incoming::Ack(id)
            }
            Frame::Dialog {
                session,
                turn,
                dialog,
                timeout_ms,
                detail,
            } if self.active(session, turn)
                && (100..=60_000).contains(&timeout_ms)
                && self.dialogs.len() < 32
                && self.dialogs.insert(dialog) =>
            {
                // The detail includes the action revision (immutable contents)
                // and turn; the outbox adds the attempt epoch and one-use ID.
                let deadline = jiff::Timestamp::now()
                    .checked_add(Duration::from_millis(timeout_ms.into()))
                    .map_err(error)?;
                let answer = match &detail {
                    Detail::Permission { .. } => Answer::Confirm,
                    Detail::Question { .. } => Answer::Questions,
                };
                let detail =
                    serde_json::to_vec(&json!({"turn":turn, "detail":detail})).map_err(error)?;
                Incoming::Dialog(
                    Dialog {
                        id: Uuid::new_v4(),
                        native: dialog,
                        answer,
                        deadline,
                    },
                    detail,
                )
            }
            Frame::Resolved {
                session,
                turn,
                dialog,
            } if self.active(session, turn) && self.dialogs.remove(&dialog) => {
                Incoming::Resolved(dialog)
            }
            Frame::Activity {
                session,
                turn,
                activity,
            } if self.active(session, turn) => Incoming::Activity(match activity {
                Activity::ToolStarted => FixtureActivity::ToolStarted,
                Activity::ToolFinished => FixtureActivity::ToolFinished,
            }),
            Frame::Settled {
                session,
                turn,
                outcome: Outcome::Success | Outcome::Error | Outcome::Interrupted,
            } if self.active(session, turn) && self.accepted && self.dialogs.is_empty() => {
                self.turn = None;
                Incoming::Settled
            }
            _ => return Err(error("uncorrelated Claude helper frame")),
        })
    }
}
