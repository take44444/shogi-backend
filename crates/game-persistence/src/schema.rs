use sea_orm::sea_query::{
    Alias, ColumnDef, ColumnType, ConditionalStatement, Expr, ExprTrait, ForeignKey, Index,
    IndexOrder, Query, Table, TableCreateStatement,
};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, Statement,
    TransactionTrait,
};
use std::collections::BTreeSet;

pub(crate) enum SchemaError {
    Database(DbErr),
    Corrupt,
}

impl From<DbErr> for SchemaError {
    fn from(error: DbErr) -> Self {
        Self::Database(error)
    }
}

pub(crate) fn a(name: &str) -> Alias {
    Alias::new(name)
}

pub(crate) async fn initialize(db: &DatabaseConnection) -> Result<(), SchemaError> {
    let tx = db.begin().await?;
    tx.execute_unprepared("SELECT pg_advisory_xact_lock(6001133723959083848)")
        .await?;
    let tables = tx
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT table_name AS name FROM information_schema.tables WHERE table_schema = current_schema() AND table_type = 'BASE TABLE'",
        ))
        .await?;
    if tables.is_empty() {
        create_schema(&tx).await?;
    } else {
        let names = tables
            .iter()
            .map(|row| row.try_get::<String>("", "name"))
            .collect::<Result<Vec<_>, _>>()?;
        if ![
            "schema_version",
            "games",
            "journal",
            "outbox_events",
            "rating_states",
            "rated_games",
            "rating_slots",
            "rating_jobs",
            "rating_applications",
            "matchmaking_tickets",
        ]
        .iter()
        .all(|name| names.iter().any(|table| table == name))
        {
            return Err(SchemaError::Corrupt);
        }
        let columns = tx
            .query_all_raw(Statement::from_string(
                DbBackend::Postgres,
                "SELECT column_name AS name FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'schema_version'",
            ))
            .await?;
        if !["id", "version"].iter().all(|name| {
            columns.iter().any(|row| {
                row.try_get::<String>("", "name")
                    .is_ok_and(|column| column == *name)
            })
        }) {
            return Err(SchemaError::Corrupt);
        }
        let mut actual = schema_fingerprint(&tx).await?;
        for (table, prefix, column) in [
            (
                "outbox_events",
                "column|outbox_events|legal_moves|",
                outbox_legal_moves_column(),
            ),
            (
                "matchmaking_tickets",
                "column|matchmaking_tickets|display_name|",
                crate::matchmaking_schema::display_name_column(),
            ),
        ] {
            if !actual
                .iter()
                .any(|definition| definition.starts_with(prefix))
            {
                tx.execute(Table::alter().table(a(table)).add_column(column))
                    .await?;
                actual = schema_fingerprint(&tx).await?;
            }
        }
        let probe = tx.begin().await?;
        let expected_schema = format!("game_expected_{}", uuid::Uuid::new_v4().simple());
        probe
            .execute_raw(Statement::from_string(
                DbBackend::Postgres,
                format!("CREATE SCHEMA {expected_schema}"),
            ))
            .await?;
        probe
            .execute_raw(Statement::from_string(
                DbBackend::Postgres,
                format!("SET LOCAL search_path TO {expected_schema}"),
            ))
            .await?;
        create_schema(&probe).await?;
        let expected = schema_fingerprint(&probe).await?;
        probe.rollback().await?;
        if !expected.is_subset(&actual) {
            return Err(SchemaError::Corrupt);
        }
        let rows = tx
            .query_all(
                Query::select()
                    .columns([a("id"), a("version")])
                    .from(a("schema_version")),
            )
            .await?;
        if rows.len() != 1
            || rows[0]
                .try_get::<i64>("", "id")
                .map_err(|_| SchemaError::Corrupt)?
                != 0
            || rows[0]
                .try_get::<i64>("", "version")
                .map_err(|_| SchemaError::Corrupt)?
                != 9
        {
            return Err(SchemaError::Corrupt);
        }
    }
    tx.execute_unprepared("DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'shogi_reader') THEN GRANT SELECT ON public.schema_version, public.games, public.journal, public.rating_states TO shogi_reader; END IF; END $$").await?;
    tx.commit().await?;
    Ok(())
}

async fn create_schema(tx: &DatabaseTransaction) -> Result<(), SchemaError> {
    for table in [
        Table::create()
            .table(a("schema_version"))
            .col(
                ColumnDef::new(a("id"))
                    .big_integer()
                    .primary_key()
                    .not_null(),
            )
            .col(ColumnDef::new(a("version")).big_integer().not_null())
            .to_owned(),
        games(),
        journal(),
        outbox(),
    ] {
        tx.execute(&table).await?;
    }
    for table in crate::rating_schema::tables() {
        tx.execute(&table).await?;
    }
    crate::matchmaking_schema::create(tx).await?;
    for (name, column) in [
        ("rating_jobs_pending", "available_at"),
        ("rating_jobs_expired", "lease_until"),
    ] {
        tx.execute(
            Index::create()
                .name(name)
                .table(a("rating_jobs"))
                .col(a("state"))
                .col(a(column))
                .col(a("game_id")),
        )
        .await?;
    }
    tx.execute(
        Query::insert()
            .into_table(a("schema_version"))
            .columns([a("id"), a("version")])
            .values_panic([0_i64.into(), 9_i64.into()]),
    )
    .await?;
    tx.execute(
        Index::create()
            .name("outbox_pending")
            .table(a("outbox_events"))
            .col(a("published"))
            .col(a("id")),
    )
    .await?;
    for (name, participant) in [
        ("records_finished", None),
        ("records_black", Some("black")),
        ("records_white", Some("white")),
    ] {
        let mut index = Index::create();
        index.name(name).table(a("games"));
        if let Some(participant) = participant {
            index.col(a(participant));
        }
        index
            .col((a("finished_at"), IndexOrder::Desc))
            .col((Expr::cust("id COLLATE \"C\""), IndexOrder::Desc))
            .and_where(Expr::col(a("visibility")).eq("public"))
            .and_where(Expr::col(a("finished_at")).is_not_null());
        tx.execute(&index).await?;
    }
    tx.execute(
        Index::create()
            .name("games_deadlines")
            .table(a("games"))
            .col(a("clock_deadline"))
            .and_where(Expr::col(a("winner")).is_null()),
    )
    .await?;
    Ok(())
}

fn clock_columns(table: &mut TableCreateStatement) {
    for column in ["clock_black", "clock_white"] {
        table.col(
            ColumnDef::new(a(column))
                .big_integer()
                .not_null()
                .check(Expr::col(a(column)).gte(0)),
        );
    }
    for column in [
        "clock_started",
        "clock_deadline",
        "clock_stopped",
        "byoyomi_black",
        "byoyomi_white",
    ] {
        table.col(
            ColumnDef::new(a(column)).big_integer().check(
                Expr::col(a(column))
                    .is_null()
                    .or(Expr::col(a(column)).gte(0)),
            ),
        );
    }
    table.check(
        Expr::col(a("clock_started"))
            .is_not_null()
            .and(Expr::col(a("clock_deadline")).is_not_null())
            .and(Expr::col(a("clock_stopped")).is_null())
            .and(Expr::col(a("byoyomi_black")).is_null())
            .and(Expr::col(a("byoyomi_white")).is_null())
            .or(Expr::col(a("clock_started"))
                .is_null()
                .and(Expr::col(a("clock_deadline")).is_null())
                .and(Expr::col(a("clock_stopped")).is_not_null())
                .and(Expr::col(a("byoyomi_black")).is_not_null())
                .and(Expr::col(a("byoyomi_white")).is_not_null())),
    );
}

async fn schema_fingerprint(tx: &DatabaseTransaction) -> Result<BTreeSet<String>, SchemaError> {
    tx.query_all_raw(Statement::from_string(
        DbBackend::Postgres,
        r#"
        SELECT definition FROM (
            SELECT format('relation|%s|%s|%s|%s|%s', c.relname, c.relkind,
                          c.relpersistence, c.relrowsecurity, c.relforcerowsecurity) AS definition
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = current_schema()
                AND c.relname IN ('schema_version', 'games', 'journal', 'outbox_events', 'rating_states', 'rated_games', 'rating_slots', 'rating_jobs', 'rating_applications', 'matchmaking_tickets')
            UNION ALL
            SELECT format('column|%s|%s|%s|%s|%s|%s|%s|%s', c.relname,
                          a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull,
                          COALESCE(pg_get_expr(d.adbin, d.adrelid), ''),
                          a.attidentity, a.attgenerated, COALESCE(coll.collname, ''))
            FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            LEFT JOIN pg_attrdef d ON d.adrelid = c.oid AND d.adnum = a.attnum
            LEFT JOIN pg_collation coll ON coll.oid = a.attcollation
            WHERE n.nspname = current_schema() AND a.attnum > 0 AND NOT a.attisdropped
                AND c.relname IN ('schema_version', 'games', 'journal', 'outbox_events', 'rating_states', 'rated_games', 'rating_slots', 'rating_jobs', 'rating_applications', 'matchmaking_tickets')
            UNION ALL
            SELECT format('constraint|%s|%s|%s|%s|%s', c.relname,
                          replace(pg_get_constraintdef(k.oid), quote_ident(current_schema()) || '.', ''),
                          k.condeferrable, k.condeferred, k.convalidated)
            FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = current_schema()
                AND c.relname IN ('schema_version', 'games', 'journal', 'outbox_events', 'rating_states', 'rated_games', 'rating_slots', 'rating_jobs', 'rating_applications', 'matchmaking_tickets')
            UNION ALL
            SELECT format('index|%s|%s|%s|%s|%s', c.relname, i.indisunique,
                          substr(pg_get_indexdef(i.indexrelid), length(format('CREATE %sINDEX %I ON %I.%I ',
                              CASE WHEN i.indisunique THEN 'UNIQUE ' ELSE '' END,
                              idx.relname, current_schema(), c.relname)) + 1),
                          i.indisvalid, i.indisready)
            FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid
            JOIN pg_class idx ON idx.oid = i.indexrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = current_schema()
                AND c.relname IN ('schema_version', 'games', 'journal', 'outbox_events', 'rating_states', 'rated_games', 'rating_slots', 'rating_jobs', 'rating_applications', 'matchmaking_tickets')
        ) definitions
        "#,
    ))
    .await?
    .into_iter()
    .map(|row| row.try_get("", "definition").map_err(SchemaError::Database))
    .collect()
}

fn games() -> TableCreateStatement {
    let mut table = Table::create();
    table
        .table(a("games"))
        .col(
            ColumnDef::new(a("id"))
                .text()
                .extra("COLLATE \"C\"")
                .primary_key()
                .not_null(),
        )
        .col(ColumnDef::new(a("black")).text().not_null())
        .col(ColumnDef::new(a("white")).text().not_null())
        .col(
            ColumnDef::new(a("version"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("version")).gte(0)),
        )
        .col(ColumnDef::new(a("winner")).integer())
        .col(ColumnDef::new(a("reason")).integer())
        .col(
            ColumnDef::new(a("rule"))
                .text()
                .not_null()
                .check(Expr::col(a("rule")).eq("standard")),
        )
        .col(
            ColumnDef::new(a("visibility"))
                .text()
                .not_null()
                .check(Expr::col(a("visibility")).is_in(["public", "private"])),
        )
        .col(
            ColumnDef::new(a("finished_at")).big_integer().check(
                Expr::col(a("finished_at"))
                    .is_null()
                    .or(Expr::col(a("finished_at")).gte(0)),
            ),
        )
        .col(
            ColumnDef::new(a("final_move_ply"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("final_move_ply")).gte(0)),
        )
        .check(Expr::col(a("black")).ne(Expr::col(a("white"))))
        .check(
            Expr::col(a("winner"))
                .is_null()
                .and(Expr::col(a("reason")).is_null())
                .and(Expr::col(a("finished_at")).is_null())
                .or(Expr::col(a("winner"))
                    .is_not_null()
                    .and(Expr::col(a("reason")).is_not_null())
                    .and(Expr::col(a("finished_at")).is_not_null())
                    .and(Expr::col(a("winner")).is_in([1, 2]))
                    .and(Expr::col(a("reason")).is_in([1, 2, 3]))),
        )
        .col(
            ColumnDef::new(a("initial_main_ms"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("initial_main_ms")).is_in([0, 600000])),
        )
        .col(
            ColumnDef::new(a("byoyomi_ms"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("byoyomi_ms")).eq(30000)),
        )
        .col(
            ColumnDef::new(a("created_at"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("created_at")).gte(0)),
        );
    clock_columns(&mut table);
    table.to_owned()
}

fn journal() -> TableCreateStatement {
    let mut table = Table::create();
    table
        .table(a("journal"))
        .col(ColumnDef::new(a("game_id")).text().not_null())
        .col(
            ColumnDef::new(a("seq"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("seq")).gt(0)),
        )
        .col(ColumnDef::new(a("request_id")).text())
        .col(ColumnDef::new(a("user_id")).text())
        .col(
            ColumnDef::new(a("expected_seq"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("expected_seq")).gte(0)),
        )
        .col(ColumnDef::new(a("action")).integer().not_null())
        .col(ColumnDef::new(a("usi")).text())
        .col(ColumnDef::new(a("in_check")).boolean().not_null())
        .col(ColumnDef::new(a("winner")).integer())
        .col(ColumnDef::new(a("reason")).integer())
        .primary_key(Index::create().col(a("game_id")).col(a("seq")))
        .index(
            Index::create()
                .unique()
                .col(a("game_id"))
                .col(a("request_id")),
        )
        .foreign_key(
            ForeignKey::create()
                .from(a("journal"), a("game_id"))
                .to(a("games"), a("id")),
        )
        .check(Expr::col(a("expected_seq")).eq(Expr::col(a("seq")).sub(1)))
        .check(
            Expr::col(a("action"))
                .eq(1)
                .and(Expr::col(a("usi")).is_not_null())
                .or(Expr::col(a("action"))
                    .is_in([2, 3])
                    .and(Expr::col(a("usi")).is_null())),
        )
        .check(result_pair())
        .col(
            ColumnDef::new(a("evaluated_at"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("evaluated_at")).gte(0)),
        )
        .col(ColumnDef::new(a("loser")).integer())
        .col(ColumnDef::new(a("deadline_at")).big_integer())
        .check(
            Expr::col(a("action"))
                .is_in([1, 2])
                .and(Expr::col(a("request_id")).is_not_null())
                .and(Expr::col(a("user_id")).is_not_null())
                .and(Expr::col(a("loser")).is_null())
                .and(Expr::col(a("deadline_at")).is_null())
                .or(Expr::col(a("action"))
                    .eq(3)
                    .and(Expr::col(a("request_id")).is_null())
                    .and(Expr::col(a("user_id")).is_null())
                    .and(Expr::col(a("loser")).is_in([1, 2]))
                    .and(Expr::col(a("deadline_at")).is_not_null())
                    .and(Expr::col(a("reason")).eq(3))),
        );
    clock_columns(&mut table);
    table.to_owned()
}

fn outbox_legal_moves_column() -> ColumnDef {
    ColumnDef::new(a("legal_moves"))
        .array(ColumnType::Text)
        .to_owned()
}

fn outbox() -> TableCreateStatement {
    let mut table = Table::create();
    table
        .table(a("outbox_events"))
        .col(
            ColumnDef::new(a("id"))
                .big_integer()
                .auto_increment()
                .primary_key(),
        )
        .col(ColumnDef::new(a("game_id")).text().not_null())
        .col(ColumnDef::new(a("seq")).big_integer().not_null())
        .col(
            ColumnDef::new(a("event_kind"))
                .integer()
                .not_null()
                .check(Expr::col(a("event_kind")).is_in([0, 1])),
        )
        .col(ColumnDef::new(a("encoding_version")).integer().not_null())
        .col(ColumnDef::new(a("request_id")).text())
        .col(ColumnDef::new(a("user_id")).text())
        .col(ColumnDef::new(a("usi")).text())
        .col(ColumnDef::new(a("in_check")).boolean())
        .col(ColumnDef::new(a("winner")).integer())
        .col(ColumnDef::new(a("reason")).integer())
        .col(
            ColumnDef::new(a("published"))
                .boolean()
                .not_null()
                .default(false),
        )
        .index(
            Index::create()
                .unique()
                .col(a("game_id"))
                .col(a("seq"))
                .col(a("event_kind")),
        )
        .foreign_key(
            ForeignKey::create()
                .from(a("outbox_events"), (a("game_id"), a("seq")))
                .to(a("journal"), (a("game_id"), a("seq"))),
        )
        .check(result_pair())
        .check(
            Expr::col(a("request_id"))
                .is_null()
                .and(Expr::col(a("user_id")).is_null())
                .and(Expr::col(a("reason")).eq(3))
                .or(Expr::col(a("request_id"))
                    .is_not_null()
                    .and(Expr::col(a("user_id")).is_not_null())
                    .and(
                        Expr::col(a("reason"))
                            .is_null()
                            .or(Expr::col(a("reason")).ne(3)),
                    )),
        )
        .check(
            Expr::col(a("event_kind"))
                .eq(0)
                .and(Expr::col(a("usi")).is_not_null())
                .and(Expr::col(a("in_check")).is_not_null())
                .and(
                    Expr::col(a("reason"))
                        .is_null()
                        .or(Expr::col(a("reason")).eq(1)),
                )
                .or(Expr::col(a("event_kind"))
                    .eq(1)
                    .and(Expr::col(a("usi")).is_null())
                    .and(Expr::col(a("in_check")).is_null())
                    .and(Expr::col(a("winner")).is_not_null())),
        )
        .col(
            ColumnDef::new(a("evaluated_at"))
                .big_integer()
                .not_null()
                .check(Expr::col(a("evaluated_at")).gte(0)),
        );
    clock_columns(&mut table);
    table.col(outbox_legal_moves_column());
    table.to_owned()
}

fn result_pair() -> Expr {
    Expr::col(a("winner"))
        .is_null()
        .and(Expr::col(a("reason")).is_null())
        .or(Expr::col(a("winner"))
            .is_not_null()
            .and(Expr::col(a("reason")).is_not_null())
            .and(Expr::col(a("winner")).is_in([1, 2]))
            .and(Expr::col(a("reason")).is_in([1, 2, 3])))
}
