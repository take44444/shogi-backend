use super::*;

#[test]
fn decoder_roundtrips_publisher_and_rejects_mismatches() {
    let original = event(
        "game",
        DomainEvent::MoveCommitted {
            movement: "7g7f".parse().unwrap(),
            in_check: false,
            legal_moves: Some(vec!["3c3d".parse().unwrap()]),
            result: None,
        },
    );
    let encoded = encode(&original).unwrap();
    assert_eq!(
        decode_notification(&encoded, &original.game_id).unwrap().0,
        original
    );
    assert!(decode_notification(&encoded, &GameId::new("another").unwrap()).is_err());
    let mut value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    for (field, changed) in [
        ("schema_version", json!(2)),
        ("schema_version", json!(99)),
        ("legal_moves", json!(null)),
        ("legal_moves", json!("3c3d")),
        ("legal_moves", json!([5])),
        ("legal_moves", json!(["not a move"])),
        ("event_id", json!("wrong")),
        ("movement", json!("not a move")),
        ("seq", json!(0)),
    ] {
        let prior = value[field].clone();
        value[field] = changed;
        assert!(
            decode_notification(&serde_json::to_vec(&value).unwrap(), &original.game_id).is_err(),
            "{field}"
        );
        value[field] = prior;
    }
    let mut legacy = value.clone();
    legacy["schema_version"] = json!(2);
    legacy.as_object_mut().unwrap().remove("legal_moves");
    let legacy = decode_notification(&serde_json::to_vec(&legacy).unwrap(), &original.game_id)
        .unwrap()
        .0;
    assert_eq!(legacy.seq, original.seq);
    assert!(matches!(
        legacy.event,
        DomainEvent::MoveCommitted {
            legal_moves: None,
            ..
        }
    ));
    let mut missing_moves = value.clone();
    missing_moves.as_object_mut().unwrap().remove("legal_moves");
    assert!(
        decode_notification(
            &serde_json::to_vec(&missing_moves).unwrap(),
            &original.game_id
        )
        .is_err()
    );

    value["unexpected"] = json!(true);
    assert!(decode_notification(&serde_json::to_vec(&value).unwrap(), &original.game_id).is_err());
}

#[test]
fn system_timeout_roundtrips_without_user_identity_and_rejects_fabricated_origins() {
    let event = CommittedEvent {
        clock: game_application::ClockState::start(
            game_application::TimeControl::for_pool(game_application::rating::Pool::TenMinute30),
            game_application::Timestamp::new(0).unwrap(),
        )
        .unwrap(),
        evaluated_at: game_application::Timestamp::new(0).unwrap(),
        game_id: GameId::new("clock").unwrap(),
        origin: EventOrigin::System,
        seq: 3,
        event: DomainEvent::GameFinished {
            result: GameResult {
                winner: Player::White,
                reason: FinishReason::Timeout,
            },
        },
    };
    let encoded = encode(&event).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(value["schema_version"], 2);
    assert_eq!(value["origin"], "system");
    assert!(value.get("request_id").is_none());
    assert!(value.get("user_id").is_none());
    assert_eq!(
        decode_notification(&encoded, &event.game_id).unwrap().0,
        event
    );
    value["legal_moves"] = json!([]);
    assert!(decode_notification(&serde_json::to_vec(&value).unwrap(), &event.game_id).is_err());
    value.as_object_mut().unwrap().remove("legal_moves");
    value["schema_version"] = json!(3);
    assert!(decode_notification(&serde_json::to_vec(&value).unwrap(), &event.game_id).is_err());
    value["schema_version"] = json!(2);
    value["origin"] = json!("user");
    value["request_id"] = json!("fake");
    value["user_id"] = json!("fake");
    assert!(decode_notification(&serde_json::to_vec(&value).unwrap(), &event.game_id).is_err());
}

#[test]
fn checkmating_move_roundtrips_an_empty_legal_move_array() {
    let original = event(
        "game",
        DomainEvent::MoveCommitted {
            movement: "2b3c+".parse().unwrap(),
            in_check: true,
            legal_moves: Some(vec![]),
            result: Some(GameResult {
                winner: Player::Black,
                reason: FinishReason::Checkmate,
            }),
        },
    );
    let encoded = encode(&original).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(value["legal_moves"], json!([]));
    assert_eq!(
        decode_notification(&encoded, &original.game_id).unwrap().0,
        original
    );
    value["legal_moves"] = json!(["3c3d"]);
    assert!(decode_notification(&serde_json::to_vec(&value).unwrap(), &original.game_id).is_err());
}

#[test]
fn version_three_can_carry_a_full_move_list_with_maximum_length_identifiers() {
    let id = "\0".repeat(128);
    let mut original = event(
        &id,
        DomainEvent::MoveCommitted {
            movement: "7g7f".parse().unwrap(),
            in_check: false,
            legal_moves: Some(vec!["2b3c+".parse().unwrap(); 600]),
            result: None,
        },
    );
    original.origin = EventOrigin::User {
        request_id: RequestId::new(&id).unwrap(),
        user_id: UserId::new(&id).unwrap(),
    };
    let mut encoded = encode(&original).unwrap();
    assert!(encoded.len() > 4096);
    assert_eq!(
        decode_notification(&encoded, &original.game_id).unwrap().0,
        original
    );
    encoded.resize(16 * 1024 + 1, b' ');
    assert!(decode_notification(&encoded, &original.game_id).is_err());
}
