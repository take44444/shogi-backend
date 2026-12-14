use crate::{
    Error, SeaOrmStore, corrupt, decode_id, encode_id, result, result_values, schema::a, signed,
    storage, unsigned,
};
use async_trait::async_trait;
use game_application::{
    CommittedEvent, DomainEvent, EventOrigin, GameId, OutboxItem, OutboxRepository, RequestId,
    UserId,
};
use sea_orm::sea_query::{Expr, ExprTrait, Order, PostgresQueryBuilder, Query, Value};
use sea_orm::sqlx::{self, AssertSqlSafe, Connection, PgConnection, postgres::PgConnectOptions};
use sea_orm::{ConnectionTrait, DatabaseTransaction};
use sea_query_sqlx::SqlxBinder;

/// Failure opening a publisher's exclusive PostgreSQL queue.
#[derive(Debug)]
pub enum OutboxOpenError {
    /// Database connection, schema initialization, or validation failed.
    Database(Error),
    /// Another publisher owns this database's advisory lock.
    PublisherAlreadyRunning,
}
impl std::fmt::Display for OutboxOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(e) => write!(f, "outbox database: {e}"),
            Self::PublisherAlreadyRunning => f.write_str("another outbox publisher is running"),
        }
    }
}
impl std::error::Error for OutboxOpenError {}

/// Storage-owned queue cursor. It is not a public event identity.
pub struct PostgresCursor(i64);

/// Exclusive pending-event access through a dedicated PostgreSQL session.
/// The connection owns a session advisory lock and never reconnects. Queue reads
/// and acknowledgments use that same session, so losing it fails closed. No
/// transaction remains open while a caller publishes an event over the network.
pub struct PostgresOutbox {
    connection: PgConnection,
}
impl PostgresOutbox {
    /// Initializes or validates the database, then acquires its publisher lock.
    ///
    /// # Errors
    ///
    /// Returns an error for a competing publisher or a storage failure.
    pub async fn connect(url: &str) -> Result<Self, OutboxOpenError> {
        let store = SeaOrmStore::connect(url)
            .await
            .map_err(OutboxOpenError::Database)?;
        store.close().await.map_err(OutboxOpenError::Database)?;
        let options: PgConnectOptions = url
            .parse()
            .map_err(|_| OutboxOpenError::Database(Error::Unavailable))?;
        let mut connection = PgConnection::connect_with(
            &options
                .application_name("shogi-outbox-publisher")
                .options([("search_path", "public")]),
        )
        .await
        .map_err(|_| OutboxOpenError::Database(Error::Unavailable))?;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(6001133723894506836)")
            .fetch_one(&mut connection)
            .await
            .map_err(|_| OutboxOpenError::Database(Error::Unavailable))?;
        if !locked {
            return Err(OutboxOpenError::PublisherAlreadyRunning);
        }
        Ok(Self { connection })
    }
}

pub(crate) async fn enqueue(tx: &DatabaseTransaction, event: &CommittedEvent) -> Result<(), Error> {
    let (kind, version, usi, in_check, legal_moves, terminal) = match &event.event {
        DomainEvent::MoveCommitted {
            movement,
            in_check,
            legal_moves,
            result,
        } => (
            0,
            3,
            Some(movement.to_string()),
            Some(*in_check),
            Some(
                legal_moves
                    .as_ref()
                    .ok_or(Error::Corrupt)?
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            ),
            *result,
        ),
        DomainEvent::GameFinished { result } => (1, 2, None, None, None, Some(*result)),
    };
    let (winner, reason) = result_values(terminal);
    let (request_id, user_id) = match &event.origin {
        EventOrigin::User {
            request_id,
            user_id,
        } => (
            Some(encode_id(request_id.as_str())),
            Some(encode_id(user_id.as_str())),
        ),
        EventOrigin::System => (None, None),
    };
    let mut insert = Query::insert();
    insert.into_table(a("outbox_events")).columns(
        [
            "game_id",
            "seq",
            "event_kind",
            "encoding_version",
            "request_id",
            "user_id",
            "usi",
            "in_check",
            "legal_moves",
            "winner",
            "reason",
            "evaluated_at",
        ]
        .into_iter()
        .chain(crate::clock_columns())
        .map(a),
    );
    insert.values_panic(
        vec![
            encode_id(event.game_id.as_str()).into(),
            signed(event.seq)?.into(),
            kind.into(),
            version.into(),
            request_id.into(),
            user_id.into(),
            usi.into(),
            in_check.into(),
            legal_moves.into(),
            winner,
            reason,
            event.evaluated_at.get().into(),
        ]
        .into_iter()
        .chain(crate::encode_clock(event.clock))
        .map(Expr::from),
    );
    tx.execute(&insert).await.map_err(storage)?;
    Ok(())
}

#[async_trait]
impl OutboxRepository for PostgresOutbox {
    type Cursor = PostgresCursor;
    async fn next_pending(&mut self) -> Result<Option<OutboxItem<PostgresCursor>>, Error> {
        let (sql, values) = Query::select()
            .columns([
                a("id"),
                a("game_id"),
                a("seq"),
                a("event_kind"),
                a("encoding_version"),
                a("request_id"),
                a("user_id"),
                a("usi"),
                a("in_check"),
                a("legal_moves"),
                a("winner"),
                a("reason"),
                a("evaluated_at"),
                a("clock_black"),
                a("clock_white"),
                a("clock_started"),
                a("clock_deadline"),
                a("clock_stopped"),
                a("byoyomi_black"),
                a("byoyomi_white"),
            ])
            .from(a("outbox_events"))
            .and_where(Expr::col(a("published")).eq(false))
            .order_by(a("id"), Order::Asc)
            .limit(1)
            .build_sqlx(PostgresQueryBuilder);
        let Some(row) = sqlx::query_with(AssertSqlSafe(sql), values)
            .fetch_optional(&mut self.connection)
            .await
            .map_err(|_| Error::Unavailable)?
        else {
            return Ok(None);
        };
        let row: sea_orm::QueryResult = row.into();
        let version: i32 = row.try_get("", "encoding_version").map_err(corrupt)?;
        let usi: Option<String> = row.try_get("", "usi").map_err(corrupt)?;
        let in_check: Option<bool> = row.try_get("", "in_check").map_err(corrupt)?;
        let terminal = result(&row, "")?;
        let legal_moves: Option<Vec<String>> = row.try_get("", "legal_moves").map_err(corrupt)?;
        let event = match (
            row.try_get::<i32>("", "event_kind").map_err(corrupt)?,
            usi,
            in_check,
            version,
            legal_moves,
        ) {
            (0, Some(usi), Some(in_check), version, legal_moves)
                if matches!((version, &legal_moves), (2, None) | (3, Some(_)))
                    && terminal.is_none_or(|r| {
                        r.reason == shogi_domain::FinishReason::Checkmate
                            && legal_moves.as_ref().is_none_or(Vec::is_empty)
                    }) =>
            {
                let legal_moves = legal_moves
                    .map(|moves| {
                        moves
                            .iter()
                            .map(|usi| usi.parse().map_err(corrupt))
                            .collect()
                    })
                    .transpose()?;
                DomainEvent::MoveCommitted {
                    movement: usi.parse().map_err(corrupt)?,
                    in_check,
                    legal_moves,
                    result: terminal,
                }
            }
            (1, None, None, 2, None) => DomainEvent::GameFinished {
                result: terminal.ok_or(Error::Corrupt)?,
            },
            _ => return Err(Error::Corrupt),
        };
        Ok(Some(OutboxItem {
            cursor: PostgresCursor(row.try_get("", "id").map_err(corrupt)?),
            event: CommittedEvent {
                clock: crate::decode_clock(&row, "")?,
                evaluated_at: game_application::Timestamp::new(
                    row.try_get("", "evaluated_at").map_err(corrupt)?,
                )?,
                game_id: GameId::new(decode_id(
                    &row.try_get::<String>("", "game_id").map_err(corrupt)?,
                )?)
                .map_err(corrupt)?,
                origin: match (
                    row.try_get::<Option<String>>("", "request_id")
                        .map_err(corrupt)?,
                    row.try_get::<Option<String>>("", "user_id")
                        .map_err(corrupt)?,
                ) {
                    (Some(r), Some(u))
                        if !terminal
                            .is_some_and(|r| r.reason == shogi_domain::FinishReason::Timeout) =>
                    {
                        EventOrigin::User {
                            request_id: RequestId::new(decode_id(&r)?).map_err(corrupt)?,
                            user_id: UserId::new(decode_id(&u)?).map_err(corrupt)?,
                        }
                    }
                    (None, None)
                        if terminal
                            .is_some_and(|r| r.reason == shogi_domain::FinishReason::Timeout) =>
                    {
                        EventOrigin::System
                    }
                    _ => return Err(Error::Corrupt),
                },
                seq: unsigned(row.try_get("", "seq").map_err(corrupt)?)?,
                event,
            },
        }))
    }
    async fn mark_published(&mut self, item: &OutboxItem<PostgresCursor>) -> Result<(), Error> {
        let (sql, values) = Query::update()
            .table(a("outbox_events"))
            .values([(a("published"), Value::Bool(Some(true)).into())])
            .and_where(Expr::col(a("id")).eq(item.cursor.0))
            .build_sqlx(PostgresQueryBuilder);
        sqlx::query_with(AssertSqlSafe(sql), values)
            .execute(&mut self.connection)
            .await
            .map_err(|_| Error::Unavailable)?;
        Ok(())
    }
}
