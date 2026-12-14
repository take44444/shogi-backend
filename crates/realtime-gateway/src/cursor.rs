use game_application::{CommittedEvent, DomainEvent};
use game_messaging::Notification;
use serde_json::Value;

#[derive(Clone)]
pub(crate) struct Cursor {
    boundary: u64,
    last_seq: u64,
    move_event: Option<CommittedEvent>,
    finish_event: Option<CommittedEvent>,
    terminal: bool,
}

pub(crate) enum Decision {
    Deliver,
    Ignore,
    Resync,
}

impl Cursor {
    pub(crate) fn new(seq: u64, terminal: bool) -> Self {
        Self {
            boundary: seq,
            last_seq: seq,
            move_event: None,
            finish_event: None,
            terminal,
        }
    }

    pub(crate) fn accept(&mut self, notification: &Notification) -> Decision {
        let event = &notification.0;
        if event.seq <= self.boundary || event.seq < self.last_seq {
            return Decision::Ignore;
        }
        if event.seq == self.last_seq {
            let prior = match event.event {
                DomainEvent::MoveCommitted { .. } => self.move_event.as_ref(),
                DomainEvent::GameFinished { .. } => self.finish_event.as_ref(),
            };
            if let Some(prior) = prior {
                return if prior == event {
                    Decision::Ignore
                } else {
                    Decision::Resync
                };
            }
            if let (
                Some(
                    prior @ CommittedEvent {
                        event:
                            DomainEvent::MoveCommitted {
                                result: Some(result),
                                ..
                            },
                        ..
                    },
                ),
                DomainEvent::GameFinished { result: finish },
            ) = (&self.move_event, &event.event)
                && result == finish
                && prior.origin == event.origin
            {
                self.finish_event = Some(event.clone());
                self.terminal = true;
                return Decision::Deliver;
            }
            return Decision::Resync;
        }
        if self.terminal || event.seq != self.last_seq + 1 {
            return Decision::Resync;
        }
        if matches!(&event.event, DomainEvent::GameFinished { result } if !matches!(result.reason, shogi_domain::FinishReason::Resignation | shogi_domain::FinishReason::Timeout))
        {
            return Decision::Resync;
        }
        self.last_seq = event.seq;
        self.move_event = None;
        self.finish_event = None;
        match &event.event {
            DomainEvent::MoveCommitted { result, .. } => {
                self.move_event = Some(event.clone());
                self.terminal = result.is_some();
            }
            DomainEvent::GameFinished { .. } => {
                self.finish_event = Some(event.clone());
                self.terminal = true;
            }
        }
        Decision::Deliver
    }
}

pub(crate) fn event_json(notification: &Notification) -> Value {
    let event = &notification.0;
    let base = serde_json::json!({
        "type": "event", "event_id": format!("{}:{}:{}", hex(event.game_id.as_str()), event.seq, match event.event { DomainEvent::MoveCommitted { .. } => "move_committed", DomainEvent::GameFinished { .. } => "game_finished" }),
        "game_id": event.game_id.as_str(), "seq": event.seq.to_string(),
    });
    let mut object = base.as_object().unwrap().clone();
    object.insert(
        "origin".into(),
        match &event.origin {
            game_application::EventOrigin::User { .. } => "user",
            game_application::EventOrigin::System => "system",
        }
        .into(),
    );
    object.insert("clock".into(), super::game::domain_clock_json(event.clock));
    object.insert("evaluated_at_ms".into(), event.evaluated_at.get().into());
    match &event.event {
        DomainEvent::MoveCommitted {
            movement,
            in_check,
            legal_moves,
            result,
        } => {
            object.insert("kind".into(), "move_committed".into());
            object.insert("usi".into(), movement.to_string().into());
            object.insert("in_check".into(), (*in_check).into());
            if let Some(moves) = legal_moves {
                object.insert(
                    "legal_moves".into(),
                    Value::Array(
                        moves
                            .iter()
                            .map(|movement| movement.to_string().into())
                            .collect(),
                    ),
                );
            }
            object.insert("result".into(), result_json(*result));
        }
        DomainEvent::GameFinished { result } => {
            object.insert("kind".into(), "game_finished".into());
            object.insert("result".into(), result_json(Some(*result)));
        }
    }
    Value::Object(object)
}

fn hex(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len() * 2);
    for byte in value.bytes() {
        write!(&mut out, "{byte:02x}").unwrap();
    }
    out
}

pub(crate) fn result_json(result: Option<shogi_domain::GameResult>) -> Value {
    match result {
        None => Value::Null,
        Some(result) => serde_json::json!({
            "winner": match result.winner { shogi_domain::Player::Black => "black", shogi_domain::Player::White => "white" },
            "reason": match result.reason { shogi_domain::FinishReason::Checkmate => "checkmate", shogi_domain::FinishReason::Resignation => "resignation", shogi_domain::FinishReason::Timeout => "timeout" },
        }),
    }
}

#[cfg(test)]
mod tests;
