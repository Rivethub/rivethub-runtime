use crate::common::PROBE;
use crate::common::probe;
use jiff::SignedDuration as Duration;
use jiff::Timestamp;
use wire::time::TimestampFormat as _;

use kernel::filing::FilingStore as _;
use kernel::memory::CaptureBatchRequest;
use kernel::memory::CaptureMessage;
use kernel::memory::EmbedTable;
use kernel::memory::SessionDeletion as _;
use kernel::memory::jobs::UnembeddedStore as _;
use kernel::owner::Owner;
use kernel::tenancy::Scope;
use kernel::tenancy::Space;
use kernel::tenancy::SpaceId;
use kernel::tenancy::SpaceKind;
use kernel::tenancy::TenancyStore as _;
use kernel::tenancy::Viewer;
use kernel::tenancy::Visibility;
use kernel::topics::HistoryMark;
use kernel::topics::NewTopic;
use kernel::topics::Placement;
use kernel::topics::PlacementSource;
use kernel::topics::Topic;
use kernel::topics::TopicId;
use kernel::topics::TopicKind;
use kernel::topics::TopicName;
use kernel::topics::TopicStore as _;
use memory_postgres::CaptureOptions;
use memory_postgres::PostgresMemory;
use memory_postgres::PostgresTenancy;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;
use wire::message::Role;
use wire::session_id::SessionId;
use wire::session_id::SessionKey;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIRST: &str = "claude-code:00000000-0000-4000-8000-0000000000b1";
const SECOND: &str = "claude-code:00000000-0000-4000-8000-0000000000b2";
const LATER: &str = "claude-code:00000000-0000-4000-8000-0000000000b3";
const UNCAPTURED: &str = "claude-code:00000000-0000-4000-8000-0000000000b4";
const THIRD: &str = "claude-code:00000000-0000-4000-8000-0000000000b5";
const PERSON: &str = "rh_rls_person";
const OWNER: &str = "rh_rls_owner";
const GROUP: &str = "rh_rls_group";

pub(crate) fn batch(session: &str, text: &str) -> CaptureBatchRequest {
    CaptureBatchRequest {
        session_key: session.to_owned(),
        agent: "rivet".to_owned(),
        channel: Some("cli".to_owned()),
        title: None,
        settings: None,
        task_id: None,
        finalize: None,
        created_at: None,
        updated_at: None,
        messages: vec![CaptureMessage {
            event_id: format!("{session}-{text}"),
            role: Role::User,
            content: text.to_owned(),
            tool_name: None,
            tool_args: None,
            tool_result: None,
            metadata: None,
            created_at: None,
        }],
    }
}

pub(crate) fn shared_space() -> Result<SpaceId, Box<dyn std::error::Error>> {
    Ok(SpaceId::new("shared".to_owned())?)
}

pub(crate) fn viewer(name: &str) -> Result<Viewer, Box<dyn std::error::Error>> {
    Ok(Viewer::new(
        Owner::new(name.to_owned())?,
        vec![shared_space()?],
    ))
}

pub(crate) async fn seed(
    pool: &PgPool,
) -> Result<(PostgresMemory, PostgresTenancy), Box<dyn std::error::Error>> {
    let store = PostgresMemory::new(pool.clone());
    let alice = Owner::new("alice".to_owned())?;
    for (session, text) in [(FIRST, "the first session"), (SECOND, "the second session")] {
        store
            .capture_batch(&batch(session, text), &CaptureOptions::owned_by(&alice))
            .await?;
    }
    let tenancy = PostgresTenancy::new(pool.clone());
    tenancy
        .sync_spaces(
            "node-a",
            &[Space {
                id: shared_space()?,
                kind: SpaceKind::Device,
                name: "Shared".to_owned(),
                members: vec![alice, Owner::new("bob".to_owned())?],
            }],
        )
        .await?;
    Ok((store, tenancy))
}

async fn visible(pool: &PgPool, scope: Scope, table: &str) -> Result<i64, sqlx::Error> {
    let sql = format!("SELECT count(*) FROM {table}");
    scope
        .run(async {
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
                .fetch_one(pool)
                .await
        })
        .await
}

async fn unscoped(pool: &PgPool, table: &str) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn without_a_scope_the_store_sees_nothing(pool: PgPool) -> TestResult {
    seed(&pool).await?;
    let probe = probe(&pool).await?;
    for table in ["rh_conversations", "rh_messages", "rh_spaces"] {
        assert_eq!(unscoped(&probe, table).await?, 0, "{table}");
        assert_eq!(visible(&probe, Scope::Closed, table).await?, 0, "{table}");
    }
    assert_eq!(
        visible(&probe, Scope::Maintenance, "rh_conversations").await?,
        2
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_shared_session_shows_to_the_space_and_a_private_one_does_not(
    pool: PgPool,
) -> TestResult {
    seed(&pool).await?;
    let probe = probe(&pool).await?;
    let alice = viewer("alice")?;
    let bob = viewer("bob")?;
    let owners = Scope::Viewer(alice.clone());
    let members = Scope::Viewer(bob.clone());
    assert_eq!(visible(&probe, owners.clone(), "rh_messages").await?, 2);
    assert_eq!(visible(&probe, members.clone(), "rh_messages").await?, 0);

    let tenancy = PostgresTenancy::new(probe.clone());
    let second = SessionId::try_from(SECOND.to_owned())?;
    let shared = Visibility::Space(shared_space()?);
    let marked = owners
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::from(&second),
            Some(&shared),
            Timestamp::now(),
        ))
        .await?;
    assert_eq!(marked.effective, shared);
    assert_eq!(
        visible(&probe, members.clone(), "rh_conversations").await?,
        1
    );
    assert_eq!(visible(&probe, members.clone(), "rh_messages").await?, 1);

    {
        use kernel::memory::MemoryStore as _;
        let memory = PostgresMemory::new(probe.clone());
        let records = members
            .clone()
            .run(memory.team_sessions(None, None, 5))
            .await?;
        assert_eq!(records.len(), 1);
        assert_eq!(records.first().expect("record").session_id, SECOND);
        assert_eq!(records.first().expect("record").owner, "alice");
        assert_eq!(
            records.first().expect("record").excerpt.as_deref(),
            Some("the second session")
        );
        let owners = members
            .clone()
            .run(memory.recall_owners(vec![FIRST.into(), SECOND.into()]))
            .await?;
        assert!(!owners.contains_key(FIRST));
        assert_eq!(owners.get(SECOND).map(String::as_str), Some("alice"));
        assert!(owners.clone().into_keys().all(|key| key != FIRST));
        let future = members
            .clone()
            .run(memory.team_sessions(
                Some(Timestamp::now() + wire::time::elapsed_days(1)),
                None,
                5,
            ))
            .await?;
        assert_eq!(future.len(), 0);
        assert!(owners.len() <= 1);
    }

    let refused = members
        .clone()
        .run(tenancy.mark_session(
            &bob,
            &SessionKey::from(&second),
            Some(&Visibility::Private),
            Timestamp::now(),
        ))
        .await;
    assert!(refused.is_err(), "only the owner marks a session");
    let renamed = members
        .clone()
        .run(async {
            sqlx::query("UPDATE rh_conversations SET title = 'taken' WHERE session_key = $1")
                .bind(SECOND)
                .execute(&probe)
                .await
        })
        .await?;
    assert_eq!(
        renamed.rows_affected(),
        0,
        "a member reads a shared row but cannot write it"
    );

    owners
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::from(&second),
            Some(&Visibility::Private),
            Timestamp::now(),
        ))
        .await?;
    assert_eq!(visible(&probe, members, "rh_messages").await?, 0);
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_session_follows_its_topic_unless_it_is_marked(pool: PgPool) -> TestResult {
    let (store, _) = seed(&pool).await?;
    let probe = probe(&pool).await?;
    let alice = viewer("alice")?;
    let members = Scope::Viewer(viewer("bob")?);
    let now = Timestamp::now();
    let topic = store
        .create(Topic::create(
            TopicId::random(),
            NewTopic {
                kind: TopicKind::Work,
                name: TopicName::new("Kitchen")?,
                aliases: Vec::new(),
                parent: None,
                directory: None,
                owner: Some(alice.principal().clone()),
            },
            now,
        )?)
        .await?;
    for session in [FIRST, SECOND] {
        store
            .place(Placement {
                session: SessionId::try_from(session.to_owned())?,
                topic: topic.id,
                by: PlacementSource::You,
                at: now,
                owner: Some(alice.principal().clone()),
            })
            .await?;
    }
    let tenancy = PostgresTenancy::new(probe.clone());
    let shared = Visibility::Space(shared_space()?);
    let owners = Scope::Viewer(alice.clone());
    let marked = owners
        .clone()
        .run(tenancy.mark_topic(&alice, topic.id, Some(&shared)))
        .await?;
    assert_eq!(marked.effective, shared);
    assert_eq!(
        visible(&probe, members.clone(), "rh_topics WHERE kind = 'work'").await?,
        1
    );
    assert_eq!(
        visible(&probe, members.clone(), "rh_conversations").await?,
        2
    );
    assert_eq!(
        visible(&probe, members.clone(), "rh_session_placements").await?,
        2
    );

    let first = SessionId::try_from(FIRST.to_owned())?;
    owners
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::from(&first),
            Some(&Visibility::Private),
            Timestamp::now(),
        ))
        .await?;
    assert_eq!(
        visible(&probe, members.clone(), "rh_conversations").await?,
        1
    );

    owners
        .clone()
        .run(tenancy.mark_topic(&alice, topic.id, None))
        .await?;
    let second = SessionId::try_from(SECOND.to_owned())?;
    owners
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::from(&second),
            Some(&shared),
            Timestamp::now(),
        ))
        .await?;
    assert_eq!(
        visible(&probe, members.clone(), "rh_topics WHERE kind = 'work'").await?,
        0
    );
    assert_eq!(
        visible(&probe, members.clone(), "rh_conversations").await?,
        1
    );
    assert_eq!(
        visible(&probe, members, "rh_session_placements").await?,
        0,
        "a shared session in a private topic shows without its topic"
    );

    let uncaptured = SessionId::try_from(UNCAPTURED.to_owned())?;
    store
        .place(Placement {
            session: uncaptured.clone(),
            topic: topic.id,
            by: PlacementSource::You,
            at: now,
            owner: Some(alice.principal().clone()),
        })
        .await?;
    owners
        .clone()
        .run(tenancy.mark_topic(&alice, topic.id, Some(&shared)))
        .await?;
    let found = owners
        .run(tenancy.session_visibility(&alice, &[SessionKey::from(&uncaptured)]))
        .await?;
    assert_eq!(
        found
            .get(&SessionKey::from(&uncaptured))
            .map(|state| state.effective.clone()),
        Some(shared),
        "a session with no transcript yet follows its topic"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_shared_default_applies_to_sessions_started_after_it(pool: PgPool) -> TestResult {
    let (store, tenancy) = seed(&pool).await?;
    let started: jiff_sqlx::Timestamp =
        sqlx::query_scalar("SELECT max(created_at) FROM rh_conversations")
            .fetch_one(&pool)
            .await?;
    let alice = Owner::new("alice".to_owned())?;
    let shared = Visibility::Space(shared_space()?);
    tenancy
        .set_default_visibility(
            &alice,
            &shared,
            started.to_jiff() + Duration::from_micros(1),
        )
        .await?;
    store
        .capture_batch(
            &batch(LATER, "a later session"),
            &CaptureOptions::owned_by(&alice),
        )
        .await?;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT session_key, visibility FROM rh_conversations ORDER BY session_key")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        rows,
        vec![
            (FIRST.to_owned(), "private".to_owned()),
            (SECOND.to_owned(), "private".to_owned()),
            (LATER.to_owned(), "shared".to_owned()),
        ]
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn text_search_keeps_its_index_under_row_security(pool: PgPool) -> TestResult {
    seed(&pool).await?;
    let probe = probe(&pool).await?;
    let plan: Vec<String> = Scope::Viewer(viewer("bob")?)
        .run(async {
            let mut tx = probe.begin().await?;
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await?;
            sqlx::query_scalar(
                "EXPLAIN (COSTS off) SELECT id FROM rh_messages \
                 WHERE content_tsv @@ plainto_tsquery('english', 'session')",
            )
            .fetch_all(&mut *tx)
            .await
        })
        .await?;
    assert!(
        plan.iter()
            .any(|line| line.contains("idx_ros_messages_fts")),
        "{plan:?}"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn the_filing_listing_reads_each_session_as_the_visibility_store_does(
    pool: PgPool,
) -> TestResult {
    let (store, _) = seed(&pool).await?;
    let probe = probe(&pool).await?;
    let alice = viewer("alice")?;
    let now = Timestamp::now();
    let topic = store
        .create(Topic::create(
            TopicId::random(),
            NewTopic {
                kind: TopicKind::Work,
                name: TopicName::new("Kitchen")?,
                aliases: Vec::new(),
                parent: None,
                directory: None,
                owner: Some(alice.principal().clone()),
            },
            now,
        )?)
        .await?;
    for session in [FIRST, SECOND, UNCAPTURED] {
        store
            .place(Placement {
                session: SessionId::try_from(session.to_owned())?,
                topic: topic.id,
                by: PlacementSource::You,
                at: now,
                owner: Some(alice.principal().clone()),
            })
            .await?;
    }
    let tenancy = PostgresTenancy::new(probe.clone());
    let owners = Scope::Viewer(alice.clone());
    let shared = Visibility::Space(shared_space()?);
    owners
        .clone()
        .run(tenancy.mark_topic(&alice, topic.id, Some(&shared)))
        .await?;
    owners
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::try_from(FIRST.to_owned())?,
            Some(&Visibility::Private),
            now,
        ))
        .await?;
    let listing = PostgresMemory::new(probe);
    for viewer in [alice, viewer("bob")?] {
        let scope = Scope::Viewer(viewer.clone());
        let filed = scope.clone().run(listing.all_filed()).await?;
        let keys: Vec<SessionKey> = filed
            .sessions
            .iter()
            .map(|session| SessionKey::from(&session.placement.session))
            .collect();
        let expected = scope
            .run(tenancy.session_visibility(&viewer, &keys))
            .await?;
        assert!(!keys.is_empty(), "{viewer:?} sees a filed session");
        for session in filed.sessions {
            assert_eq!(
                session.visibility.as_ref(),
                expected.get(&SessionKey::from(&session.placement.session)),
                "{:?} for {viewer:?}",
                session.placement.session
            );
        }
    }
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn the_categorizer_files_a_session_captured_under_its_bare_key(pool: PgPool) -> TestResult {
    let (store, _) = seed(&pool).await?;
    let bare = "00000000-0000-4000-8000-0000000000b5";
    sqlx::query(
        "INSERT INTO rh_conversations (id, session_key, agent, channel, owner_user_id)
         VALUES ('00000000-0000-4000-8000-0000000000c5', $1, 'rivet', 'claude-code', 'alice')",
    )
    .bind(bare)
    .execute(&pool)
    .await?;
    let alice = viewer("alice")?;
    let topic = store
        .create(Topic::create(
            TopicId::random(),
            NewTopic {
                kind: TopicKind::Work,
                name: TopicName::new("Garden")?,
                aliases: Vec::new(),
                parent: None,
                directory: None,
                owner: Some(alice.principal().clone()),
            },
            Timestamp::now(),
        )?)
        .await?;
    let categorizer = PostgresMemory::new(probe(&pool).await?);
    Scope::Viewer(alice)
        .run(categorizer.place(Placement {
            session: SessionId::try_from(format!("claude-code:{bare}"))?,
            topic: topic.id,
            by: PlacementSource::Categorizer,
            at: Timestamp::now(),
            owner: None,
        }))
        .await?;
    let owner: Option<String> =
        sqlx::query_scalar("SELECT owner_user_id FROM rh_session_placements WHERE session_id = $1")
            .bind(format!("claude-code:{bare}"))
            .fetch_optional(&pool)
            .await?;
    assert_eq!(owner.as_deref(), Some("alice"));
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn capture_checks_event_ids_through_their_index_under_row_security(
    pool: PgPool,
) -> TestResult {
    seed(&pool).await?;
    let probe = probe(&pool).await?;
    let conversation: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM rh_conversations WHERE session_key = $1")
            .bind(FIRST)
            .fetch_one(&pool)
            .await?;
    let plan: Vec<String> = Scope::Viewer(viewer("alice")?)
        .run(async {
            sqlx::query_scalar(
                "EXPLAIN SELECT seen.event_id FROM unnest($2::text[]) AS wanted(event_id)
                  CROSS JOIN LATERAL (
                      SELECT m.metadata->>'event_id' AS event_id FROM rh_messages m
                       WHERE m.conversation_id = $1 AND m.metadata->>'event_id' = wanted.event_id
                       LIMIT 1
                  ) seen",
            )
            .bind(conversation)
            .bind(vec!["a-new-event".to_owned()])
            .fetch_all(&probe)
            .await
        })
        .await?;
    assert!(
        plan.iter()
            .any(|line| line.contains("rh_messages_event_id")),
        "{plan:#?}"
    );
    Ok(())
}

async fn owned_by_an_ordinary_role(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DO $$ BEGIN CREATE ROLE {OWNER} NOLOGIN; \
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
    )))
    .execute(pool)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DO $$ DECLARE item record; BEGIN
            FOR item IN SELECT c.oid::regclass AS name FROM pg_class c
                          JOIN pg_namespace n ON n.oid = c.relnamespace
                         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'v') LOOP
                EXECUTE format('ALTER TABLE %s OWNER TO {OWNER}', item.name);
            END LOOP;
            FOR item IN SELECT p.oid::regprocedure AS name FROM pg_proc p
                          JOIN pg_namespace n ON n.oid = p.pronamespace
                         WHERE n.nspname = 'public' AND p.prokind = 'f'
                           AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = p.oid AND d.deptype = 'e') LOOP
                EXECUTE format('ALTER FUNCTION %s OWNER TO {OWNER}', item.name);
            END LOOP;
        END $$"
    )))
    .execute(pool)
    .await?;
    Ok(())
}

async fn queue_access(pool: &PgPool, role: &str) -> Result<(), sqlx::Error> {
    for grant in [
        format!("GRANT USAGE ON SCHEMA graphile_worker TO {role}"),
        format!("GRANT ALL ON ALL TABLES IN SCHEMA graphile_worker TO {role}"),
        format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA graphile_worker TO {role}"),
        format!(
            "DO $$ DECLARE t text; BEGIN
                FOREACH t IN ARRAY ARRAY['_private_jobs', '_private_job_queues', '_private_tasks'] LOOP
                    EXECUTE format('CREATE POLICY {role} ON graphile_worker.%I TO {role} USING (true)', t);
                END LOOP;
             END $$"
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(grant))
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub(crate) async fn person(
    pool: &PgPool,
    principal: &str,
) -> Result<PgPool, Box<dyn std::error::Error>> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DO $$ BEGIN CREATE ROLE {PERSON} LOGIN PASSWORD '{PERSON}'; \
         EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
    )))
    .execute(pool)
    .await?;
    for grant in [
        format!("GRANT USAGE ON SCHEMA public TO {PERSON}"),
        format!("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {PERSON}"),
        format!("GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {PERSON}"),
        format!(
            "DO $$ BEGIN CREATE ROLE {GROUP} NOLOGIN; \
             EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$"
        ),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA public TO {GROUP}"),
        format!("GRANT {GROUP} TO {PERSON}"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(grant))
            .execute(pool)
            .await?;
    }
    sqlx::query("INSERT INTO rh_role_principals (role_name, user_id) VALUES ($1, $2)")
        .bind(PERSON)
        .bind(principal)
        .execute(pool)
        .await?;
    let options = pool
        .connect_options()
        .as_ref()
        .clone()
        .username(PERSON)
        .password(PERSON);
    Ok(
        memory_postgres::scoped(PgPoolOptions::new().max_connections(2))
            .connect_with(options)
            .await?,
    )
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_keeps_its_person_whatever_it_sets(pool: PgPool) -> TestResult {
    let (store, tenancy) = seed(&pool).await?;
    let alice = viewer("alice")?;
    tenancy
        .mark_session(
            &alice,
            &SessionKey::try_from(FIRST.to_owned())?,
            Some(&Visibility::Space(shared_space()?)),
            Timestamp::now(),
        )
        .await?;
    store
        .capture_batch(
            &batch(THIRD, "a session outside the shared space"),
            &CaptureOptions::owned_by(&Owner::new("carol".to_owned())?),
        )
        .await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;
    let forged = Scope::Viewer(alice.clone());
    for scope in [forged.clone(), Scope::Maintenance, Scope::Closed] {
        assert_eq!(
            visible(&pinned, scope.clone(), "rh_conversations").await?,
            1,
            "{scope:?}"
        );
        assert_eq!(visible(&pinned, scope, "rh_messages").await?, 1);
    }
    let mut elevated = pinned.begin().await?;
    sqlx::query("SELECT rh_elevate()")
        .execute(&mut *elevated)
        .await?;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM rh_conversations")
        .fetch_one(&mut *elevated)
        .await?;
    assert_eq!(seen, 1, "rh_elevate() widened a pinned login");
    elevated.rollback().await?;
    let mut regrouped = pinned.begin().await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("SET ROLE {GROUP}")))
        .execute(&mut *regrouped)
        .await?;
    sqlx::query("SELECT set_config('rh.maintenance', 'on', true)")
        .execute(&mut *regrouped)
        .await?;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM rh_conversations")
        .fetch_one(&mut *regrouped)
        .await?;
    assert_eq!(seen, 1, "SET ROLE into a group widened a pinned login");
    regrouped.rollback().await?;
    let as_person = PostgresMemory::new(pinned.clone());
    {
        use kernel::memory::MemoryStore as _;
        for scope in [
            Scope::Closed,
            Scope::Maintenance,
            Scope::Viewer(viewer("alice")?),
        ] {
            let records = scope.run(as_person.team_sessions(None, None, 5)).await?;
            assert_eq!(records.len(), 1);
            assert_eq!(records.first().expect("record").session_id, FIRST);
            assert_eq!(records.first().expect("record").owner, "alice");
        }
    }

    let stolen = forged
        .clone()
        .run(as_person.capture_batch(
            &batch(LATER, "claimed for alice"),
            &CaptureOptions::owned_by(&Owner::new("alice".to_owned())?),
        ))
        .await;
    assert!(
        stolen.is_err(),
        "a pinned login captured a session as someone else"
    );
    forged
        .run(as_person.capture_batch(
            &batch(LATER, "bob's own session"),
            &CaptureOptions::owned_by(&Owner::new("bob".to_owned())?),
        ))
        .await?;
    let owners: Vec<(String, String)> = sqlx::query_as(
        "SELECT session_key, owner_user_id FROM rh_conversations WHERE session_key = $1",
    )
    .bind(LATER)
    .fetch_all(&pool)
    .await?;
    assert_eq!(owners, vec![(LATER.to_owned(), "bob".to_owned())]);
    let counted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM rh_message_counts WHERE owner_user_id = $1")
            .bind("bob")
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        counted, 1,
        "the count trigger did not run for a pinned login"
    );
    let remapped =
        sqlx::query("INSERT INTO rh_role_principals (role_name, user_id) VALUES ($1, 'alice')")
            .bind(OWNER)
            .execute(&pinned)
            .await;
    assert!(remapped.is_err(), "a pinned login wrote the role mapping");
    Scope::Maintenance
        .run(PostgresTenancy::new(pinned).sync_spaces("node-a", &[]))
        .await?;
    assert_eq!(
        visible(&pool, Scope::Maintenance, "rh_space_members").await?,
        2
    );
    Ok(())
}

async fn work_topic(
    store: &PostgresMemory,
    owner: &Viewer,
    name: &str,
) -> Result<TopicId, Box<dyn std::error::Error>> {
    let topic = store
        .create(Topic::create(
            TopicId::random(),
            NewTopic {
                kind: TopicKind::Work,
                name: TopicName::new(name)?,
                aliases: Vec::new(),
                parent: None,
                directory: None,
                owner: Some(owner.principal().clone()),
            },
            Timestamp::now(),
        )?)
        .await?;
    Ok(topic.id)
}

async fn session_state_as(
    probe: &PgPool,
    owner: &Viewer,
    session: &str,
    conversation: Option<Uuid>,
    topic: TopicId,
) -> Result<(), sqlx::Error> {
    let who = owner.principal().as_str();
    let topic = topic.uuid();
    let correction = match conversation {
        Some(id) => format!("NULL, '{id}'"),
        None => format!("'{session}', NULL"),
    };
    let sql = format!(
        "INSERT INTO rh_session_startup (session_id, topic_id, tokens, sections, created_at)
             VALUES ('{session}', '{topic}', 1, '[]', now());
         INSERT INTO rh_session_suggestions (session_id, name, topic_id) VALUES ('{session}', 'Kitchen', '{topic}');
         INSERT INTO rh_session_history (session_id, marked_at) VALUES ('{session}', now());
         INSERT INTO rh_session_keeps (session_key, kept_at, kept_by) VALUES ('{session}', now(), '{who}');
         INSERT INTO rh_session_tombstones (session_key, deleted_at, deleted_by) VALUES ('{session}', now(), '{who}');
         INSERT INTO rh_filing_corrections (id, session_id, conversation_id, from_topic, corrected_at)
             VALUES (gen_random_uuid(), {correction}, '{topic}', now());
         INSERT INTO rh_hub_state (user_id, version, state) VALUES ('{who}', 1, '{{}}')"
    );
    Scope::Viewer(owner.clone())
        .run(async { sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(probe).await })
        .await?;
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_sees_its_own_session_state_and_no_one_elses(pool: PgPool) -> TestResult {
    let (store, tenancy) = seed(&pool).await?;
    let alice = viewer("alice")?;
    let bob = viewer("bob")?;
    store
        .capture_batch(
            &batch(LATER, "bob's session"),
            &CaptureOptions::owned_by(bob.principal()),
        )
        .await?;
    let kitchen = work_topic(&store, &alice, "Kitchen").await?;
    let pantry = work_topic(&store, &alice, "Pantry").await?;
    Scope::Viewer(alice.clone())
        .run(tenancy.mark_topic(&alice, kitchen, Some(&Visibility::Space(shared_space()?))))
        .await?;
    let hers: Uuid = sqlx::query_scalar("SELECT id FROM rh_conversations WHERE session_key = $1")
        .bind(FIRST)
        .fetch_one(&pool)
        .await?;
    let probe = probe(&pool).await?;
    queue_access(&pool, PROBE).await?;
    session_state_as(&probe, &alice, FIRST, Some(hers), kitchen).await?;
    session_state_as(&probe, &bob, LATER, None, kitchen).await?;
    Scope::Viewer(alice.clone())
        .run(
            sqlx::query(
                "INSERT INTO rh_agent_presets (id, name, node, directory, system_prompt)
                 VALUES ('helper', 'Helper', 'node-a', '/srv/helper', 'the shared-space helper')",
            )
            .execute(&probe),
        )
        .await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO rh_flagged_jobs (task, job_key, payload, priority, max_attempts, failures, last_error,
             first_failed_at, last_failed_at, flagged_at)
             VALUES ('file-conversation', 'file-1', '{{}}', 0, 3, 3, 'failed', now(), now(), now());
         INSERT INTO rh_tasks_archive (goal, executor, agent_id, origin, conversation_id, session_key)
             VALUES ('hers', 'chat-loop', 'rivet', 'chat', '{hers}', NULL),
                    ('his', 'chat-loop', 'rivet', 'chat', NULL, '{LATER}'),
                    ('nobody''s', 'chat-loop', 'rivet', 'chat', NULL, NULL);
         INSERT INTO rh_delegation_runs_archive (from_agent, to_agent, task, status)
             VALUES ('rivet', 'helper', 'an old delegation', 'completed');
         INSERT INTO rh_topic_redirects (slug, topic_id, created_at)
             VALUES ('cooking', '{}', now()), ('stores', '{}', now());
         INSERT INTO rh_wiki_topics (slug, title, owner_user_id, visibility)
             VALUES ('her-notes', 'Her notes', 'alice', 'private'), ('his-notes', 'His notes', 'bob', 'private');
         INSERT INTO rh_wiki_redirects (from_slug, to_slug, created_at)
             VALUES ('her-old-notes', 'her-notes', now()), ('his-old-notes', 'his-notes', now())",
        kitchen.uuid(),
        pantry.uuid()
    )))
    .execute(&pool)
    .await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;

    for (table, his, hers, all) in [
        ("rh_session_startup", 1, 1, 2),
        ("rh_session_suggestions", 1, 1, 2),
        ("rh_session_history", 1, 1, 2),
        ("rh_session_keeps", 1, 1, 2),
        ("rh_filing_corrections", 1, 1, 2),
        ("rh_hub_state", 1, 1, 2),
        ("rh_agent_presets", 1, 1, 1),
        ("rh_tasks_archive", 1, 1, 3),
        ("ros_tasks", 1, 1, 3),
        ("rh_delegation_runs_archive", 0, 0, 1),
        ("rh_flagged_jobs", 0, 1, 1),
        ("rh_topic_redirects", 1, 2, 2),
        ("rh_wiki_redirects", 1, 1, 2),
    ] {
        for scope in [
            Scope::Closed,
            Scope::Viewer(alice.clone()),
            Scope::Maintenance,
        ] {
            assert_eq!(
                visible(&pinned, scope.clone(), table).await?,
                his,
                "{table} for the pinned login under {scope:?}"
            );
        }
        assert_eq!(
            visible(&probe, Scope::Viewer(alice.clone()), table).await?,
            hers,
            "{table} for a service login acting for alice"
        );
        assert_eq!(
            visible(&probe, Scope::Maintenance, table).await?,
            all,
            "{table} under maintenance"
        );
        assert_eq!(
            visible(&probe, Scope::Closed, table).await?,
            0,
            "{table} outside any scope"
        );
    }
    for table in [
        "rh_session_tombstones",
        "rh_backfills",
        "_rivetos_migrations",
    ] {
        assert_eq!(
            visible(&pinned, Scope::Closed, table).await?,
            unscoped(&pool, table).await?,
            "{table} stays readable to every login"
        );
    }

    let forged = sqlx::query(
        "INSERT INTO rh_session_tombstones (session_key, deleted_at, deleted_by) VALUES ($1, now(), 'bob')",
    )
    .bind(SECOND)
    .execute(&pinned)
    .await;
    assert!(
        forged.is_err(),
        "a pinned login tombstoned someone else's session"
    );
    let rewritten = sqlx::query("UPDATE rh_agent_presets SET system_prompt = 'changed'")
        .execute(&pinned)
        .await?;
    assert_eq!(
        rewritten.rows_affected(),
        0,
        "a pinned login rewrote someone else's preset"
    );
    let as_person = PostgresMemory::new(pinned.clone());
    Scope::Closed
        .run(as_person.mark_history(HistoryMark {
            session: SessionId::try_from(UNCAPTURED.to_owned())?,
            at: Timestamp::now(),
        }))
        .await?;
    assert_eq!(
        visible(&pinned, Scope::Closed, "rh_session_history").await?,
        2,
        "a done mark on a session with no transcript and no placement"
    );
    let as_service = PostgresMemory::new(probe.clone());
    Scope::Viewer(alice)
        .run(kernel::topics::TopicStore::delete(&as_service, kitchen))
        .await?;
    assert_eq!(
        visible(&probe, Scope::Maintenance, "rh_session_suggestions").await?,
        0,
        "removing a topic removes every suggestion that pointed at it"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn every_elevating_function_runs_as_its_owner_on_a_pinned_path(pool: PgPool) -> TestResult {
    let loose: Vec<String> = sqlx::query_scalar(
        "SELECT p.oid::regprocedure::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE n.nspname = current_schema() AND p.proname <> 'rh_elevate'
            AND (p.prosrc LIKE '%rh_elevate()%' OR p.prosrc LIKE '%rh_refresh_%')
            AND NOT (p.prosecdef
                     AND format('search_path=pg_catalog, %s, pg_temp', current_schema()) = ANY (p.proconfig))
          ORDER BY 1",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(loose, Vec::<String>::new());
    Ok(())
}

pub(crate) fn refused(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::code)
        .as_deref()
        == Some("42501")
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_cannot_call_or_attach_an_elevating_function(pool: PgPool) -> TestResult {
    seed(&pool).await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;
    let callable: Vec<String> = sqlx::query_scalar(
        "SELECT p.oid::regprocedure::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
          WHERE n.nspname = current_schema() AND p.prosecdef AND has_function_privilege(p.oid, 'EXECUTE')
          ORDER BY 1",
    )
    .fetch_all(&pinned)
    .await?;
    assert_eq!(
        callable,
        vec!["rh_member_spaces()".to_owned()],
        "only the no-argument membership read helper is public"
    );
    for call in [
        "SELECT rh_backfill_message_counts(10)",
        "SELECT rh_backfill_chunk_said(gen_random_uuid(), 10)",
    ] {
        let outcome = sqlx::query(call).execute(&pinned).await;
        assert!(
            outcome.as_ref().is_err_and(refused),
            "{call} as a pinned login: {outcome:?}"
        );
    }
    let mut conn = pinned.acquire().await?;
    sqlx::query("CREATE TEMP TABLE forged (LIKE rh_messages INCLUDING DEFAULTS)")
        .execute(&mut *conn)
        .await?;
    let attached = sqlx::query(
        "CREATE TRIGGER forged AFTER INSERT ON forged
             FOR EACH ROW EXECUTE FUNCTION rh_message_counts_inserted()",
    )
    .execute(&mut *conn)
    .await;
    assert!(
        attached.as_ref().is_err_and(refused),
        "a pinned login attached an elevating trigger function to its own table: {attached:?}"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_captures_without_reaching_the_job_queue(pool: PgPool) -> TestResult {
    let (store, _) = seed(&pool).await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;
    for sql in [
        "SELECT count(*) FROM graphile_worker._private_jobs",
        "SELECT graphile_worker.add_job('embed-target', '{}')",
    ] {
        let outcome = sqlx::query(sql).execute(&pinned).await;
        assert!(
            outcome.as_ref().is_err_and(refused),
            "{sql} as a pinned login: {outcome:?}"
        );
    }
    let queued_before = unscoped(&pool, "graphile_worker._private_jobs").await?;
    let bob = viewer("bob")?;
    let as_person = PostgresMemory::new(pinned.clone());
    assert!(
        matches!(
            as_person.queue().await,
            Err(memory_postgres::Error::QueueAbsent)
        ),
        "a pinned login reached the job queue"
    );
    Scope::Viewer(bob.clone())
        .run(as_person.capture_batch(
            &batch(LATER, "bob's own session, long enough to embed"),
            &CaptureOptions::owned_by(bob.principal()),
        ))
        .await?;
    Scope::Viewer(bob.clone())
        .run(work_topic(&as_person, &bob, "Kitchen"))
        .await?;
    assert_eq!(
        unscoped(&pool, "graphile_worker._private_jobs").await?,
        queued_before,
        "a pinned login's capture queued a job"
    );
    let captured: String = sqlx::query_scalar(
        "SELECT m.id::text FROM rh_messages m JOIN rh_conversations c ON c.id = m.conversation_id
          WHERE c.session_key = $1",
    )
    .bind(LATER)
    .fetch_one(&pool)
    .await?;
    let swept = Scope::Maintenance
        .run(store.unembedded(EmbedTable::Messages, 100))
        .await?;
    assert!(
        swept.iter().any(|target| target.id == captured),
        "the store's embedding sweep does not see the pinned login's message: {swept:?}"
    );
    Ok(())
}

async fn session_rows_as(
    probe: &PgPool,
    owner: &Viewer,
    session: &str,
    topic: TopicId,
) -> Result<(), sqlx::Error> {
    let who = owner.principal().as_str();
    let topic = topic.uuid();
    let sql = format!(
        "INSERT INTO rh_session_startup (session_id, topic_id, tokens, sections, created_at)
             VALUES ('{session}', '{topic}', 1, '[]', now());
         INSERT INTO rh_session_suggestions (session_id, name, topic_id) VALUES ('{session}', 'Kitchen', '{topic}');
         INSERT INTO rh_session_keeps (session_key, kept_at, kept_by) VALUES ('{session}', now(), '{who}')"
    );
    Scope::Viewer(owner.clone())
        .run(async { sqlx::raw_sql(sqlx::AssertSqlSafe(sql)).execute(probe).await })
        .await?;
    Ok(())
}

async fn planted_as(
    pool: &PgPool,
    who: &str,
    table: &str,
    insert: &str,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SELECT set_config('rh.principal', '{who}', true);
         ALTER TABLE {table} DISABLE TRIGGER USER;
         {insert};
         ALTER TABLE {table} ENABLE TRIGGER USER"
    )))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_cannot_take_over_another_persons_session_key(pool: PgPool) -> TestResult {
    let (store, _tenancy) = seed(&pool).await?;
    let alice = viewer("alice")?;
    let bob = viewer("bob")?;
    store
        .capture_batch(
            &batch(LATER, "bob's session"),
            &CaptureOptions::owned_by(bob.principal()),
        )
        .await?;
    let kitchen = work_topic(&store, &alice, "Kitchen").await?;
    let probe = probe(&pool).await?;
    queue_access(&pool, PROBE).await?;
    session_rows_as(&probe, &alice, FIRST, kitchen).await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;

    let bare = FIRST.trim_start_matches("claude-code:");
    for key in [FIRST, bare] {
        let squat =
            sqlx::query("INSERT INTO rh_conversations (session_key, agent) VALUES ($1, 'other')")
                .bind(key)
                .execute(&pinned)
                .await;
        assert!(
            squat.is_err(),
            "a pinned login opened a conversation under someone else's session key {key}"
        );
    }
    let appended = sqlx::query(
        "INSERT INTO rh_conversations (session_key, agent) VALUES ($1, 'rivet')
         ON CONFLICT (session_key, agent) DO UPDATE SET updated_at = now()",
    )
    .bind(FIRST)
    .execute(&pinned)
    .await;
    assert!(
        appended.is_err(),
        "a pinned login appended to someone else's conversation through its session key"
    );
    planted_as(
        &pool,
        bob.principal().as_str(),
        "rh_conversations",
        &format!("INSERT INTO rh_conversations (session_key, agent, owner_user_id) VALUES ('{FIRST}', 'other', 'bob')"),
    )
    .await?;
    for table in [
        "rh_session_startup",
        "rh_session_suggestions",
        "rh_session_keeps",
    ] {
        assert_eq!(
            visible(&pinned, Scope::Closed, table).await?,
            0,
            "{table}: a planted same-key conversation showed someone else's rows"
        );
    }
    let rewritten =
        sqlx::query("UPDATE rh_session_suggestions SET name = 'taken' WHERE session_id = $1")
            .bind(FIRST)
            .execute(&pinned)
            .await?;
    let dropped = sqlx::query("DELETE FROM rh_session_keeps WHERE session_key = $1")
        .bind(FIRST)
        .execute(&pinned)
        .await?;
    assert_eq!(
        (rewritten.rows_affected(), dropped.rows_affected()),
        (0, 0),
        "a pinned login wrote someone else's session rows through a shared key"
    );
    let tombstoned = sqlx::query(
        "INSERT INTO rh_session_tombstones (session_key, deleted_at, deleted_by) VALUES ($1, now(), 'bob')",
    )
    .bind(FIRST)
    .execute(&pinned)
    .await;
    assert!(
        tombstoned.is_err(),
        "a pinned login tombstoned a session key someone else owns"
    );
    planted_as(
        &pool,
        bob.principal().as_str(),
        "rh_session_tombstones",
        &format!("INSERT INTO rh_session_tombstones (session_key, deleted_at, deleted_by) VALUES ('{FIRST}', now(), 'bob')"),
    )
    .await?;
    let hers =
        format!("rh_conversations WHERE session_key = '{FIRST}' AND owner_user_id = 'alice'");
    assert_eq!(unscoped(&pool, &hers).await?, 1);
    Scope::Maintenance
        .run(PostgresMemory::new(pool.clone()).purge_tombstoned(100))
        .await?;
    assert_eq!(
        unscoped(&pool, &hers).await?,
        1,
        "the purge erased someone else's conversation for a planted tombstone"
    );
    assert_eq!(
        unscoped(&pool, "rh_session_startup").await?,
        1,
        "the purge erased someone else's session rows for a planted tombstone"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_cannot_write_the_shared_ledgers(pool: PgPool) -> TestResult {
    let (store, _tenancy) = seed(&pool).await?;
    let alice = viewer("alice")?;
    let bob = viewer("bob")?;
    let kitchen = work_topic(&store, &alice, "Kitchen").await?;
    let garage = work_topic(&store, &bob, "Garage").await?;
    let slug_of = |topic: TopicId| {
        sqlx::query_scalar::<_, String>("SELECT slug FROM rh_topics WHERE id = $1")
            .bind(topic.uuid())
    };
    let hers = slug_of(kitchen).fetch_one(&pool).await?;
    let his = slug_of(garage).fetch_one(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO rh_tag_taxonomy (key, value, display) VALUES ('project', 'house', 'House');
         INSERT INTO rh_worker_runs (task, finished_at) VALUES ('tidy', now())",
    )
    .execute(&pool)
    .await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;

    for sql in [
        "INSERT INTO rh_job_failures (job_key, failures, first_failed_at, last_failed_at)
             VALUES ('compact-hers', 999, now(), now())",
        "INSERT INTO rh_worker_runs (task, finished_at) VALUES ('summarize', now() + interval '100 years')",
        "UPDATE rh_worker_runs SET finished_at = now() + interval '100 years'",
    ] {
        let outcome = sqlx::query(sql).execute(&pinned).await;
        let written = match &outcome {
            Ok(done) => done.rows_affected() > 0,
            Err(error) => !refused(error),
        };
        assert!(
            !written,
            "a pinned login wrote a worker ledger: {sql}: {outcome:?}"
        );
    }
    assert_eq!(
        visible(&pinned, Scope::Closed, "rh_worker_runs").await?,
        0,
        "a pinned login reads the worker ledger"
    );
    let theirs = sqlx::query(
        "INSERT INTO rh_topic_tombstones (kind, slug, deleted_at) VALUES ('work', $1, now())
         ON CONFLICT (kind, slug) DO UPDATE SET deleted_at = EXCLUDED.deleted_at",
    )
    .bind(&hers)
    .execute(&pinned)
    .await;
    assert!(
        theirs.is_err(),
        "a pinned login blocklisted someone else's topic slug"
    );
    sqlx::query(
        "INSERT INTO rh_topic_tombstones (kind, slug, deleted_at) VALUES ('work', $1, now())
         ON CONFLICT (kind, slug) DO UPDATE SET deleted_at = EXCLUDED.deleted_at",
    )
    .bind(&his)
    .execute(&pinned)
    .await?;
    sqlx::query(
        "INSERT INTO rh_tag_taxonomy (key, value, display) VALUES ('project', 'school', 'School')",
    )
    .execute(&pinned)
    .await?;
    let rejected =
        sqlx::query("UPDATE rh_tag_taxonomy SET state = 'rejected' WHERE value = 'house'")
            .execute(&pinned)
            .await?;
    let removed = sqlx::query("DELETE FROM rh_tag_taxonomy WHERE value = 'house'")
        .execute(&pinned)
        .await?;
    assert_eq!(
        (rejected.rows_affected(), removed.rows_affected()),
        (0, 0),
        "a pinned login changed the shared vocabulary"
    );
    let rewritten = sqlx::query(
        "INSERT INTO rh_tag_taxonomy (key, value, display) VALUES ('project', 'house', 'Hut')
         ON CONFLICT (key, value) DO UPDATE SET display = EXCLUDED.display",
    )
    .execute(&pinned)
    .await;
    assert!(
        rewritten.is_err(),
        "a pinned login rewrote a shared vocabulary entry"
    );
    assert_eq!(
        unscoped(
            &pool,
            "rh_tag_taxonomy WHERE value = 'house' AND display = 'House' AND state = 'accepted'"
        )
        .await?,
        1
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_deferring_connection_writes_chunks_without_the_queue(pool: PgPool) -> TestResult {
    let (store, _tenancy) = seed(&pool).await?;
    let bob = viewer("bob")?;
    store
        .capture_batch(
            &batch(LATER, "bob's long message"),
            &CaptureOptions::owned_by(bob.principal()),
        )
        .await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;
    let mut tx = pinned.begin().await?;
    sqlx::query("SET LOCAL rivet.defer_embed_enqueue = 'on'")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO rh_message_chunks (message_id, idx, char_start, char_end, content, owner_user_id)
         SELECT m.id, 0, 0, 5, 'bob''s', m.owner_user_id FROM rh_messages m
           JOIN rh_conversations c ON c.id = m.conversation_id WHERE c.session_key = $1",
    )
    .bind(LATER)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert_eq!(
        visible(&pinned, Scope::Closed, "rh_message_chunks").await?,
        1
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_writes_wiki_pages_only_in_its_own_scopes(pool: PgPool) -> TestResult {
    let (_store, _tenancy) = seed(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO rh_wiki_scopes (scope, owner_user_id, visibility, key_prefix, directory) VALUES
             ('alice', 'alice', 'private', 'alice-', 'users/alice'),
             ('bob', 'bob', 'private', 'bob-', 'users/bob'),
             ('shared', 'shared', 'shared', 'shared-', 'spaces/shared');
         INSERT INTO rh_wiki_topics (slug, title, scope, local_slug, owner_user_id, visibility)
             VALUES ('alice-oncology', 'Oncology', 'alice', 'oncology', 'alice', 'private')",
    )
    .execute(&pool)
    .await?;
    owned_by_an_ordinary_role(&pool).await?;
    let pinned = person(&pool, "bob").await?;
    let page = "INSERT INTO rh_wiki_topics (slug, title, scope, local_slug, owner_user_id, visibility) VALUES ";
    for row in [
        "('alice-dr-smith', 'Dr Smith', 'alice', 'dr-smith', 'bob', 'private')",
        "('kitchen', 'Kitchen', NULL, NULL, 'bob', 'private')",
        "('notes', 'Notes', 'bob', 'notes', 'bob', 'private')",
        "('bob-oncology', 'Oncology', 'bob', 'oncology', 'alice', 'private')",
    ] {
        let planted = sqlx::query(sqlx::AssertSqlSafe(format!("{page}{row}")))
            .execute(&pinned)
            .await;
        assert!(
            planted.is_err(),
            "a pinned login planted a wiki page outside its own scope: {row}"
        );
    }
    for row in [
        "('bob-notes', 'Notes', 'bob', 'notes', 'bob', 'private')",
        "('shared-dinner', 'Dinner', 'shared', 'dinner', 'shared', 'shared')",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("{page}{row}")))
            .execute(&pinned)
            .await?;
    }
    assert_eq!(visible(&pinned, Scope::Closed, "rh_wiki_topics").await?, 2);
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_fact_claim_shows_only_with_its_entity_and_its_session(pool: PgPool) -> TestResult {
    use kernel::facts::FactKey;
    use kernel::facts::FactStore as _;
    use kernel::facts::FactValue;
    use kernel::facts::NewClaim;
    use kernel::facts::Said;

    let (store, _) = seed(&pool).await?;
    let probe = probe(&pool).await?;
    let alice = viewer("alice")?;
    let owners = Scope::Viewer(alice.clone());
    let members = Scope::Viewer(viewer("bob")?);
    let now = Timestamp::now();
    let hosts = store
        .list()
        .await?
        .into_iter()
        .find(|listing| {
            listing.topic.kind == TopicKind::Type && listing.topic.name.as_str() == "Hosts"
        })
        .ok_or("no Hosts type")?
        .topic
        .id;
    let host = store
        .create(Topic::create(
            TopicId::random(),
            NewTopic {
                kind: TopicKind::Entity,
                name: TopicName::new("web01")?,
                aliases: Vec::new(),
                parent: Some(hosts),
                directory: None,
                owner: Some(alice.principal().clone()),
            },
            now,
        )?)
        .await?;
    let claim = |value: &str, said: Said| -> Result<NewClaim, Box<dyn std::error::Error>> {
        Ok(NewClaim {
            entity: host.id,
            key: FactKey::new("address")?,
            value: FactValue::new(value)?,
            said,
            owner: Some(alice.principal().clone()),
            at: now,
        })
    };
    let mut summaries = std::collections::BTreeMap::new();
    for session in [FIRST, SECOND] {
        let summary: Uuid = sqlx::query_scalar(
            "INSERT INTO rh_summaries (conversation_id, owner_user_id, content)
             SELECT id, owner_user_id, 'Fact source.' FROM rh_conversations WHERE session_key = $1
             RETURNING id",
        )
        .bind(session)
        .fetch_one(&pool)
        .await?;
        summaries.insert(session, summary);
    }
    let writer = |session: &str| -> Result<Said, Box<dyn std::error::Error>> {
        Ok(Said::Writer {
            session: SessionKey::try_from(session.to_owned())?,
            summary: *summaries
                .get(session)
                .ok_or("missing summary for session")?,
            evidence: None,
            settled: false,
        })
    };
    store
        .assert_facts(&[
            claim("192.0.2.1", writer(FIRST)?)?,
            claim("192.0.2.2", writer(SECOND)?)?,
            claim(
                "192.0.2.3",
                Said::You {
                    by: alice.principal().clone(),
                    pinned: true,
                },
            )?,
        ])
        .await?;
    let claims = "rh_entity_fact_claims";
    assert_eq!(visible(&probe, owners.clone(), claims).await?, 3);
    assert_eq!(
        visible(&probe, members.clone(), claims).await?,
        0,
        "a private entity hides its facts"
    );

    let tenancy = PostgresTenancy::new(probe.clone());
    let shared = Visibility::Space(shared_space()?);
    owners
        .clone()
        .run(tenancy.mark_topic(&alice, host.id, Some(&shared)))
        .await?;
    assert_eq!(
        visible(&probe, members.clone(), claims).await?,
        1,
        "only your claim shows while both sessions are private"
    );
    let second = SessionId::try_from(SECOND.to_owned())?;
    owners
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::from(&second),
            Some(&shared),
            Timestamp::now(),
        ))
        .await?;
    assert_eq!(
        visible(&probe, members.clone(), claims).await?,
        2,
        "a shared session's claim shows; the private session's stays hidden"
    );
    let bob_store = PostgresMemory::new(probe.clone());
    let read = members.run(bob_store.claims(host.id)).await?;
    let values: Vec<&str> = read.iter().map(|claim| claim.value.as_str()).collect();
    assert_eq!(values.len(), 2);
    assert!(!values.contains(&"192.0.2.1"), "{values:?}");
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_review_mark_is_read_and_written_only_by_its_owner(pool: PgPool) -> TestResult {
    use kernel::memory::TagId;
    use kernel::review::Mark;
    use kernel::review::ReviewKey;
    use kernel::review::ReviewMark;
    use kernel::review::ReviewStore as _;

    let probe = probe(&pool).await?;
    let store = PostgresMemory::new(probe.clone());
    let alice = viewer("alice")?;
    let owners = Scope::Viewer(alice.clone());
    let members = Scope::Viewer(viewer("bob")?);
    let mark = ReviewMark {
        key: ReviewKey::Tag(TagId::from_uuid(Uuid::new_v4())),
        mark: Mark::Decided {
            at: Timestamp::now().truncate_subseconds(3),
        },
    };
    owners
        .clone()
        .run(store.mark(alice.principal(), &mark))
        .await?;
    assert_eq!(
        owners.clone().run(store.marks(alice.principal())).await?,
        std::slice::from_ref(&mark)
    );
    assert!(
        members
            .clone()
            .run(store.marks(alice.principal()))
            .await?
            .is_empty(),
        "another person cannot read your review"
    );
    assert!(
        members
            .clone()
            .run(store.mark(alice.principal(), &mark))
            .await
            .is_err(),
        "another person cannot write your review"
    );
    assert_eq!(visible(&probe, members, "rh_review_marks").await?, 0);
    assert_eq!(visible(&probe, owners, "rh_review_marks").await?, 1);
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn the_change_feed_shows_a_viewer_only_what_they_may_read(pool: PgPool) -> TestResult {
    use kernel::changes::ChangeFeed as _;
    use kernel::changes::ChangeKind;
    use kernel::changes::ChangeWindow;
    let (store, _) = seed(&pool).await?;
    let probe = probe(&pool).await?;
    let alice = viewer("alice")?;
    let now = Timestamp::now();
    let topic = store
        .create(Topic::create(
            TopicId::random(),
            NewTopic {
                kind: TopicKind::Work,
                name: TopicName::new("Private plans")?,
                aliases: Vec::new(),
                parent: None,
                directory: None,
                owner: Some(alice.principal().clone()),
            },
            now,
        )?)
        .await?;
    store
        .place(Placement {
            session: SessionId::try_from(FIRST.to_owned())?,
            topic: topic.id,
            by: PlacementSource::You,
            at: now,
            owner: Some(alice.principal().clone()),
        })
        .await?;
    let scoped = PostgresMemory::new(probe);
    let window =
        ChangeWindow::between(now - Duration::from_hours(1), now + Duration::from_hours(1));
    let kinds = |changes: Vec<kernel::changes::Change>| {
        changes
            .into_iter()
            .map(|change| change.kind)
            .collect::<Vec<_>>()
    };
    let owners = kinds(Scope::Viewer(alice).run(scoped.changes(&window)).await?);
    assert_eq!(owners, [ChangeKind::New, ChangeKind::Filed]);
    let members = kinds(
        Scope::Viewer(viewer("bob")?)
            .run(scoped.changes(&window))
            .await?,
    );
    assert!(
        members.is_empty(),
        "bob sees none of alice's private topic: {members:?}"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn capturing_into_another_persons_session_is_forbidden(pool: PgPool) -> TestResult {
    seed(&pool).await?;
    let probe = PostgresMemory::new(probe(&pool).await?);
    let bob = Owner::new("bob".to_owned())?;
    let refused = Scope::Viewer(viewer("bob")?)
        .run(kernel::memory::MemoryStore::capture(
            &probe,
            batch(FIRST, "bob's turn"),
            &bob,
            None,
        ))
        .await;
    assert!(
        matches!(
            refused,
            Err(kernel::memory::MemoryStoreError::Forbidden { .. })
        ),
        "{refused:?}"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn team_recall_groups_owners_limits_each_and_obeys_the_window(pool: PgPool) -> TestResult {
    use kernel::memory::MemoryStore as _;
    let (writer, tenancy) = seed(&pool).await?;
    let alice = viewer("alice")?;
    let bob = viewer("bob")?;
    let carol = Owner::new("carol".into())?;
    tenancy
        .sync_spaces(
            "node-a",
            &[Space {
                id: shared_space()?,
                kind: SpaceKind::Team,
                name: "Team".into(),
                members: vec![
                    alice.principal().clone(),
                    bob.principal().clone(),
                    carol.clone(),
                ],
            }],
        )
        .await?;
    writer
        .capture_batch(
            &batch(LATER, "a later shared session"),
            &CaptureOptions::owned_by(alice.principal()),
        )
        .await?;
    writer
        .capture_batch(
            &batch(THIRD, "another person's shared work"),
            &CaptureOptions::owned_by(&carol),
        )
        .await?;
    let space = Visibility::Space(shared_space()?);
    for (who, key) in [
        (&alice, SECOND),
        (&alice, LATER),
        (&viewer("carol")?, THIRD),
    ] {
        tenancy
            .mark_session(who, &key.parse()?, Some(&space), Timestamp::now())
            .await?;
    }
    sqlx::query("UPDATE rh_conversations SET updated_at = CASE WHEN session_key = $1 THEN now() - interval '2 days' ELSE now() END")
        .bind(SECOND).execute(&pool).await?;
    let reader = PostgresMemory::new(probe(&pool).await?);
    let scope = Scope::Viewer(bob);
    let records = scope
        .clone()
        .run(reader.team_sessions(None, None, 1))
        .await?;
    assert_eq!(records.len(), 2);
    assert_eq!(records.first().expect("record").owner, "alice");
    assert_eq!(records.first().expect("record").session_id, LATER);
    assert_eq!(records.get(1).expect("second record").owner, "carol");
    let all = scope
        .clone()
        .run(reader.team_sessions(None, None, 5))
        .await?;
    assert_eq!(all.len(), 3);
    assert!(!all.iter().any(|row| row.session_id == FIRST));
    let recent = scope
        .clone()
        .run(reader.team_sessions(
            Some(Timestamp::now() - wire::time::elapsed_days(1)),
            None,
            5,
        ))
        .await?;
    assert_eq!(recent.len(), 2);
    let older = scope
        .run(reader.team_sessions(
            None,
            Some(Timestamp::now() - wire::time::elapsed_days(1)),
            5,
        ))
        .await?;
    assert_eq!(older.len(), 1);
    assert_eq!(older.first().expect("older record").session_id, SECOND);
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn members_read_co_memberships_but_no_other_spaces_even_when_pinned(
    pool: PgPool,
) -> TestResult {
    use kernel::memory::MemoryStore as _;
    let (_, tenancy) = seed(&pool).await?;
    tenancy
        .sync_spaces(
            "node-a",
            &[
                Space {
                    id: shared_space()?,
                    kind: SpaceKind::Team,
                    name: "Team".into(),
                    members: vec![Owner::new("alice".into())?, Owner::new("bob".into())?],
                },
                Space {
                    id: SpaceId::new("other".into())?,
                    kind: SpaceKind::Team,
                    name: "Other".into(),
                    members: vec![Owner::new("carol".into())?, Owner::new("dave".into())?],
                },
            ],
        )
        .await?;
    owned_by_an_ordinary_role(&pool).await?;
    let reader = probe(&pool).await?;
    let members: Vec<(String, String)> = Scope::Viewer(viewer("bob")?)
        .run(
            sqlx::query_as("SELECT space_id, user_id FROM rh_space_members ORDER BY 1, 2")
                .fetch_all(&reader),
        )
        .await?;
    assert_eq!(
        members,
        vec![
            ("shared".into(), "alice".into()),
            ("shared".into(), "bob".into())
        ]
    );
    let nobody = Viewer::new(Owner::new("nobody".into())?, vec![shared_space()?]);
    let count: i64 = Scope::Viewer(nobody)
        .run(sqlx::query_scalar("SELECT count(*) FROM rh_space_members").fetch_one(&reader))
        .await?;
    assert_eq!(
        count, 0,
        "forged space settings must not grant membership metadata"
    );
    let pinned = person(&pool, "bob").await?;
    for scope in [
        Scope::Closed,
        Scope::Maintenance,
        Scope::Viewer(viewer("carol")?),
    ] {
        let store = PostgresMemory::new(pinned.clone());
        let identity = scope
            .clone()
            .run(store.recall_identity())
            .await?
            .ok_or("identity")?;
        assert_eq!(identity.principal.as_deref(), Some("bob"));
        assert_eq!(identity.people, vec!["alice", "bob"]);
        let count: i64 = scope
            .run(sqlx::query_scalar("SELECT count(*) FROM rh_space_members").fetch_one(&pinned))
            .await?;
        assert_eq!(count, 2);
    }
    let mut conn = pinned.acquire().await?;
    sqlx::query("SELECT set_config('rh.maintenance', 'off', false)")
        .execute(&mut *conn)
        .await?;
    let spaces: Vec<String> = sqlx::query_scalar("SELECT rh_member_spaces()")
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(spaces, vec!["shared"]);
    let maintenance: String = sqlx::query_scalar("SELECT current_setting('rh.maintenance')")
        .fetch_one(&mut *conn)
        .await?;
    assert_eq!(maintenance, "off");
    drop(conn);
    sqlx::query("UPDATE rh_role_principals SET user_id = 'nobody' WHERE role_name = $1")
        .bind(PERSON)
        .execute(&pool)
        .await?;
    let store = PostgresMemory::new(pinned.clone());
    let identity = Scope::Maintenance
        .run(store.recall_identity())
        .await?
        .ok_or("identity")?;
    assert_eq!(identity.principal.as_deref(), Some("nobody"));
    assert_eq!(identity.people.len(), 0);
    assert_eq!(
        visible(&pinned, Scope::Maintenance, "rh_space_members").await?,
        0
    );

    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn memory_team_omits_a_shared_session_trashed_by_its_owner(pool: PgPool) -> TestResult {
    use kernel::memory::MemoryStore as _;
    let (_, tenancy) = seed(&pool).await?;
    let alice = viewer("alice")?;
    tenancy
        .mark_session(
            &alice,
            &SECOND.parse()?,
            Some(&Visibility::Space(shared_space()?)),
            Timestamp::now(),
        )
        .await?;
    let store = PostgresMemory::new(probe(&pool).await?);
    let bob = Scope::Viewer(viewer("bob")?);
    assert_eq!(
        bob.clone()
            .run(store.team_sessions(None, None, 5))
            .await?
            .len(),
        1
    );
    Scope::Viewer(alice)
        .run(store.trash_session(SECOND, Some("alice"), Timestamp::now()))
        .await?;
    assert_eq!(bob.run(store.team_sessions(None, None, 5)).await?.len(), 0);
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn top_down_archive_scopes_passages_and_private_tables(pool: PgPool) -> TestResult {
    let probe = probe(&pool).await?;
    let store = PostgresMemory::new(probe.clone());
    let fixture = std::fs::read_to_string(testkit::recording("summary-archive/top-down.txt"))?;
    Scope::Maintenance
        .run(store.import_memory_dump(&fixture, false, &tokio_util::sync::CancellationToken::new()))
        .await?;
    sqlx::raw_sql(
        "INSERT INTO rh_summary_state (conversation_id, input_revision, last_input_at, settled_at, historical_only)
           SELECT id, 1, updated_at, updated_at, false FROM rh_conversations;
         INSERT INTO rh_summary_openings (conversation_id, content)
           SELECT id, 'Opening note' FROM rh_conversations;
         INSERT INTO rh_summary_runs (id, conversation_id, revision, manifest)
           SELECT id, id, 1, '{}' FROM rh_conversations;
         INSERT INTO rh_summary_checkpoints (run_id, artifact_key, artifact)
           SELECT id, decode(repeat('ab', 32), 'hex'), '{}' FROM rh_summary_runs;
         INSERT INTO rh_summary_conversion_items (conversation_id, last_input_at, estimated_tokens, state)
           SELECT id, updated_at, 50, 'pending' FROM rh_conversations;",
    ).execute(&pool).await?;
    let alice = Scope::Viewer(viewer("alice")?);
    let bob = Scope::Viewer(viewer("bob")?);
    for (table, count, owner_count) in [
        ("rh_summary_passages", 1, 1),
        ("rh_summary_state", 1, 1),
        ("rh_summary_openings", 1, 1),
        ("rh_summary_runs", 1, 0),
        ("rh_summary_checkpoints", 1, 0),
        ("rh_summary_deliveries", 2, 2),
        ("rh_summary_conversion", 1, 0),
        ("rh_summary_conversion_items", 1, 0),
    ] {
        assert_eq!(
            visible(&probe, Scope::Maintenance, table).await?,
            count,
            "{table}"
        );
        assert_eq!(
            visible(&probe, alice.clone(), table).await?,
            owner_count,
            "{table}"
        );
        assert_eq!(visible(&probe, bob.clone(), table).await?, 0, "{table}");
        assert_eq!(visible(&probe, Scope::Closed, table).await?, 0, "{table}");
    }
    let denied = alice
        .run(async {
            sqlx::query(
                "INSERT INTO rh_summary_passages (id, record_id, ordinal, char_start, char_end,
                  content, earliest_at, latest_at, index_key)
             SELECT gen_random_uuid(), record_id, ordinal + 1, char_start, char_end,
                  content, earliest_at, latest_at, index_key FROM rh_summary_passages",
            )
            .execute(&probe)
            .await
        })
        .await;
    assert!(
        matches!(denied, Err(sqlx::Error::Database(error)) if error.code().as_deref() == Some("42501"))
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn only_the_conversation_owner_can_write_its_session_summary(pool: PgPool) -> TestResult {
    sqlx::raw_sql(
        "DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'rh_release_slot_alice') THEN
        CREATE ROLE rh_release_slot_alice LOGIN NOSUPERUSER NOBYPASSRLS;
        CREATE ROLE rh_release_slot_bob LOGIN NOSUPERUSER NOBYPASSRLS;
    END IF;
END $$;
         INSERT INTO rh_role_principals VALUES ('rh_release_slot_alice','alice'), ('rh_release_slot_bob','bob');
         GRANT SELECT ON rh_conversations, rh_space_members TO rh_release_slot_alice, rh_release_slot_bob;
         GRANT SELECT, INSERT, UPDATE, DELETE ON rh_summaries TO rh_release_slot_alice, rh_release_slot_bob;
         GRANT INSERT ON rh_messages TO rh_release_slot_bob;
         INSERT INTO rh_conversations (id, session_key, agent, owner_user_id, visibility)
           VALUES ('00000000-0000-0000-0000-000000000001','slot-private','rivet','alice','private'),
                  ('00000000-0000-0000-0000-000000000002','slot-team','rivet','alice','slot-team'),
                  ('00000000-0000-0000-0000-000000000003','slot-shared','rivet','alice','slot-shared');",
    )
    .execute(&pool)
    .await?;
    let tenancy = PostgresTenancy::new(pool.clone());
    let spaces = [
        ("slot-team", SpaceKind::Team),
        ("slot-shared", SpaceKind::Device),
    ]
    .into_iter()
    .map(|(id, kind)| -> Result<_, Box<dyn std::error::Error>> {
        Ok(Space {
            id: SpaceId::new(id.to_owned())?,
            kind,
            name: id.to_owned(),
            members: vec![
                Owner::new("alice".to_owned())?,
                Owner::new("bob".to_owned())?,
            ],
        })
    })
    .collect::<Result<Vec<_>, _>>()?;
    tenancy.sync_spaces("slot-test", &spaces).await?;

    sqlx::query("UPDATE rh_conversations SET visibility = session_key WHERE session_key IN ('slot-team', 'slot-shared')")
        .execute(&pool)
        .await?;

    let mut alice = pool.acquire().await?;
    let mut bob = pool.acquire().await?;
    alice.close_on_drop();
    bob.close_on_drop();
    sqlx::query("SET SESSION AUTHORIZATION rh_release_slot_alice")
        .execute(&mut *alice)
        .await?;
    sqlx::query("SET SESSION AUTHORIZATION rh_release_slot_bob")
        .execute(&mut *bob)
        .await?;
    let write = "INSERT INTO rh_summaries (conversation_id, depth, content, kind, message_count,
              earliest_at, latest_at, pipeline_version, summary_ordinal, source_first, source_last,
              input_key, owner_user_id)
         VALUES ($1, 2, 'Invented session', 'session', 1, now(), now(), 7, 0, 1, 1,
                 decode(repeat('ab',32),'hex'), $2) RETURNING id";
    for (id, visible) in [(1, 0), (2, 1), (3, 1)] {
        let conversation = Uuid::from_u128(id);
        let rejected = sqlx::query_scalar::<_, Uuid>(write)
            .bind(conversation)
            .bind("bob")
            .fetch_one(&mut *bob)
            .await
            .unwrap_err();
        assert_eq!(
            rejected
                .as_database_error()
                .and_then(sqlx::error::DatabaseError::code)
                .as_deref(),
            Some("42501")
        );
        let summary: Uuid = sqlx::query_scalar(write)
            .bind(conversation)
            .bind("alice")
            .fetch_one(&mut *alice)
            .await?;
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM rh_summaries WHERE id = $1")
            .bind(summary)
            .fetch_one(&mut *bob)
            .await?;
        assert_eq!(count, visible, "visibility for conversation {id}");
        for sql in [
            "UPDATE rh_summaries SET content = 'changed' WHERE id = $1",
            "DELETE FROM rh_summaries WHERE id = $1",
        ] {
            assert_eq!(
                sqlx::query(sql)
                    .bind(summary)
                    .execute(&mut *bob)
                    .await?
                    .rows_affected(),
                0
            );
            assert_eq!(
                sqlx::query(sql)
                    .bind(summary)
                    .execute(&mut *alice)
                    .await?
                    .rows_affected(),
                1
            );
        }
    }
    sqlx::query("SET rivet.defer_embed_enqueue = 'on'")
        .execute(&mut *bob)
        .await?;
    let error = sqlx::query(
        "INSERT INTO rh_messages (conversation_id, agent, channel, role, content, owner_user_id)
         VALUES ('00000000-0000-0000-0000-000000000001', 'rivet', 'cli', 'user', 'Invented', 'bob')",
    ).execute(&mut *bob).await.unwrap_err();
    assert_eq!(
        error
            .as_database_error()
            .and_then(sqlx::error::DatabaseError::code)
            .as_deref(),
        Some("42501")
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn rls_writes_on_topic_and_summary_children_require_owner(pool: PgPool) -> TestResult {
    let (store, _) = seed(&pool).await?;
    let probe = probe(&pool).await?;
    let alice = viewer("alice")?;
    let bob = viewer("bob")?;
    let alice_scope = Scope::Viewer(alice.clone());
    let bob_scope = Scope::Viewer(bob.clone());
    let shared = Visibility::Space(shared_space()?);

    let topic = alice_scope
        .clone()
        .run(work_topic(&store, &alice, "Shared Kitchen"))
        .await?
        .uuid();
    let tenancy = PostgresTenancy::new(probe.clone());
    alice_scope
        .clone()
        .run(tenancy.mark_topic(&alice, TopicId::from_uuid(topic), Some(&shared)))
        .await?;

    let second = SessionId::try_from(SECOND.to_owned())?;
    alice_scope
        .clone()
        .run(tenancy.mark_session(
            &alice,
            &SessionKey::from(&second),
            Some(&shared),
            Timestamp::now(),
        ))
        .await?;

    let second_conv: Uuid =
        sqlx::query_scalar("SELECT id FROM rh_conversations WHERE session_key = $1")
            .bind(SECOND)
            .fetch_one(&pool)
            .await?;
    let msg1: Uuid =
        sqlx::query_scalar("SELECT id FROM rh_messages WHERE conversation_id = $1 LIMIT 1")
            .bind(second_conv)
            .fetch_one(&pool)
            .await?;
    let msg2: Uuid = sqlx::query_scalar(
        "INSERT INTO rh_messages (conversation_id, agent, channel, role, content, owner_user_id)
         VALUES ($1, 'rivet', 'cli', 'user', 'Extra shared message', 'alice')
         RETURNING id",
    )
    .bind(second_conv)
    .fetch_one(&pool)
    .await?;

    let summary_id: Uuid = sqlx::query_scalar(
        "INSERT INTO rh_summaries (conversation_id, owner_user_id, content)
         VALUES ($1, 'alice', 'Shared summary')
         RETURNING id",
    )
    .bind(second_conv)
    .fetch_one(&pool)
    .await?;

    let decision_id = Uuid::new_v4();
    let fact_id = Uuid::new_v4();
    alice_scope
        .clone()
        .run(async {
            sqlx::query(
                "INSERT INTO rh_topic_aliases (topic_id, alias, alias_key, kind)
                 VALUES ($1, 'Kitchen Alias', 'kitchen-alias', 'work')",
            )
            .bind(topic)
            .execute(&probe)
            .await?;
            sqlx::query(
                "INSERT INTO rh_topic_decisions
                 (id, topic_id, text, status, decided_by, created_at, updated_at)
                 VALUES ($1, $2, 'Keep tiling', 'active', 'alice', now(), now())",
            )
            .bind(decision_id)
            .bind(topic)
            .execute(&probe)
            .await?;
            sqlx::query(
                "INSERT INTO rh_entity_facts (id, topic_id, key, created_at)
                 VALUES ($1, $2, 'paint', now())",
            )
            .bind(fact_id)
            .bind(topic)
            .execute(&probe)
            .await?;
            sqlx::query(
                "INSERT INTO rh_topic_redirects (slug, topic_id, created_at)
                 VALUES ('shared-kitchen-old', $1, now())",
            )
            .bind(topic)
            .execute(&probe)
            .await?;
            sqlx::query(
                "INSERT INTO rh_summary_sources (summary_id, message_id, ordinal)
                 VALUES ($1, $2, 0)",
            )
            .bind(summary_id)
            .bind(msg1)
            .execute(&probe)
            .await?;
            Ok::<_, sqlx::Error>(())
        })
        .await?;

    for (name, query) in [
        (
            "rh_topic_aliases",
            "SELECT count(*) FROM rh_topic_aliases WHERE topic_id = $1",
        ),
        (
            "rh_topic_decisions",
            "SELECT count(*) FROM rh_topic_decisions WHERE topic_id = $1",
        ),
        (
            "rh_entity_facts",
            "SELECT count(*) FROM rh_entity_facts WHERE topic_id = $1",
        ),
        (
            "rh_topic_redirects",
            "SELECT count(*) FROM rh_topic_redirects WHERE topic_id = $1",
        ),
    ] {
        let count: i64 = bob_scope
            .clone()
            .run(sqlx::query_scalar(query).bind(topic).fetch_one(&probe))
            .await?;
        assert_eq!(count, 1, "shared read on {name} for space member");
    }
    let source_count: i64 = bob_scope
        .clone()
        .run(
            sqlx::query_scalar("SELECT count(*) FROM rh_summary_sources WHERE summary_id = $1")
                .bind(summary_id)
                .fetch_one(&probe),
        )
        .await?;
    assert_eq!(source_count, 1, "shared read on rh_summary_sources");

    for (name, sql, bind_first, bind_second) in [
        (
            "rh_topic_aliases INSERT",
            "INSERT INTO rh_topic_aliases (topic_id, alias, alias_key, kind)
             VALUES ($1, 'Forged Alias', 'forged-alias', 'work')",
            topic,
            Uuid::nil(),
        ),
        (
            "rh_topic_decisions INSERT",
            "INSERT INTO rh_topic_decisions
             (id, topic_id, text, status, decided_by, created_at, updated_at)
             VALUES ($2, $1, 'Forged decision', 'active', 'bob', now(), now())",
            topic,
            Uuid::new_v4(),
        ),
        (
            "rh_entity_facts INSERT",
            "INSERT INTO rh_entity_facts (id, topic_id, key, created_at)
             VALUES ($2, $1, 'forged', now())",
            topic,
            Uuid::new_v4(),
        ),
        (
            "rh_topic_redirects INSERT",
            "INSERT INTO rh_topic_redirects (slug, topic_id, created_at)
             VALUES ('forged-redirect', $1, now())",
            topic,
            Uuid::nil(),
        ),
        (
            "rh_summary_sources INSERT",
            "INSERT INTO rh_summary_sources (summary_id, message_id, ordinal)
             VALUES ($1, $2, 1)",
            summary_id,
            msg2,
        ),
    ] {
        let outcome = bob_scope
            .clone()
            .run(async {
                let q = sqlx::query(sql).bind(bind_first);
                if bind_second.is_nil() {
                    q.execute(&probe).await
                } else {
                    q.bind(bind_second).execute(&probe).await
                }
            })
            .await;
        assert!(
            outcome.as_ref().is_err_and(refused),
            "{name} by non-owner should fail with 42501, got {outcome:?}"
        );
    }

    for (name, sql, target) in [
        (
            "rh_topic_aliases UPDATE",
            "UPDATE rh_topic_aliases SET alias = 'Tampered' WHERE topic_id = $1",
            topic,
        ),
        (
            "rh_topic_aliases DELETE",
            "DELETE FROM rh_topic_aliases WHERE topic_id = $1",
            topic,
        ),
        (
            "rh_topic_decisions UPDATE",
            "UPDATE rh_topic_decisions SET text = 'Tampered' WHERE id = $1",
            decision_id,
        ),
        (
            "rh_topic_decisions DELETE",
            "DELETE FROM rh_topic_decisions WHERE id = $1",
            decision_id,
        ),
        (
            "rh_entity_facts UPDATE",
            "UPDATE rh_entity_facts SET key = 'tampered' WHERE id = $1",
            fact_id,
        ),
        (
            "rh_entity_facts DELETE",
            "DELETE FROM rh_entity_facts WHERE id = $1",
            fact_id,
        ),
        (
            "rh_topic_redirects UPDATE",
            "UPDATE rh_topic_redirects SET slug = 'tampered' WHERE topic_id = $1",
            topic,
        ),
        (
            "rh_topic_redirects DELETE",
            "DELETE FROM rh_topic_redirects WHERE topic_id = $1",
            topic,
        ),
        (
            "rh_summary_sources UPDATE",
            "UPDATE rh_summary_sources SET ordinal = 99 WHERE summary_id = $1",
            summary_id,
        ),
        (
            "rh_summary_sources DELETE",
            "DELETE FROM rh_summary_sources WHERE summary_id = $1",
            summary_id,
        ),
    ] {
        let done = bob_scope
            .clone()
            .run(sqlx::query(sql).bind(target).execute(&probe))
            .await?;
        assert_eq!(
            done.rows_affected(),
            0,
            "{name} by non-owner modified a row"
        );
    }

    Ok(())
}

fn deploy_search() -> kernel::memory::SearchQuery {
    kernel::memory::SearchQuery {
        since: None,
        before: None,
        window: None,
        expand: None,
        synthesize: None,
        text: "deploy:v2".to_owned(),
        mode: kernel::memory::SearchMode::Hybrid,
        scope: kernel::memory::MemoryScope::Both,
        agent: None,
        role: None,
        exclude_roles: Vec::new(),
        tool_name: None,
        tag: None,
        limit: kernel::memory::Limit::clamped(Some(50), 20, 1..=50),
    }
}

async fn forked_searches(
    probe: &PgPool,
    leftover: &Scope,
    searcher: &Scope,
) -> Result<Vec<Vec<memory_postgres::search::MemorySearchHit>>, Box<dyn std::error::Error>> {
    let mut answers = Vec::new();
    let mut forked = 0;
    for _ in 0..crate::common::FORK_ATTEMPTS {
        leftover.clone().run(crate::common::warm(probe, 8)).await?;
        let (guard, lines) = testkit::logs::recorded();
        let found = searcher
            .clone()
            .run(PostgresMemory::new(probe.clone()).search_outcome_for(&deploy_search()))
            .await?;
        drop(guard);
        answers.push(found.hits);
        if crate::common::forked_parts(&lines) > 0 {
            forked += 1;
        }
        if forked == crate::common::FORKED_SEARCHES {
            return Ok(answers);
        }
    }
    Err(format!("only {forked} searches ran parts on forks").into())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_search_forked_from_another_persons_connections_still_finds_its_own_rows(
    pool: PgPool,
) -> TestResult {
    let (store, _) = seed(&pool).await?;
    store
        .capture_batch(
            &batch(
                THIRD,
                "deploy v2 notes for the staging gate and its rollback plan",
            ),
            &CaptureOptions::owned_by(&Owner::new("alice".to_owned())?),
        )
        .await?;
    let probe = crate::common::probe_with(&pool, PgPoolOptions::new().max_connections(16)).await?;
    let owners = Scope::Viewer(viewer("alice")?);
    let members = Scope::Viewer(viewer("bob")?);
    let ids = |hits: &[memory_postgres::search::MemorySearchHit]| {
        hits.iter().map(|hit| hit.id.clone()).collect::<Vec<_>>()
    };
    let expected = ids(&owners
        .clone()
        .run(PostgresMemory::new(probe.clone()).search_outcome_for(&deploy_search()))
        .await?
        .hits);
    assert!(!expected.is_empty(), "alice finds her own session");
    for found in forked_searches(&probe, &members, &owners).await? {
        assert_eq!(ids(&found), expected);
    }
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_search_forked_from_wider_connections_sees_only_what_its_viewer_may(
    pool: PgPool,
) -> TestResult {
    let (store, _) = seed(&pool).await?;
    store
        .capture_batch(
            &batch(
                THIRD,
                "deploy v2 notes for the staging gate and its rollback plan",
            ),
            &CaptureOptions::owned_by(&Owner::new("alice".to_owned())?),
        )
        .await?;
    store
        .capture_batch(
            &batch(
                LATER,
                "deploy v2 notes for the release checklist and the backup plan bob keeps",
            ),
            &CaptureOptions::owned_by(&Owner::new("bob".to_owned())?),
        )
        .await?;
    let probe = crate::common::probe_with(&pool, PgPoolOptions::new().max_connections(16)).await?;
    let members = Scope::Viewer(viewer("bob")?);
    let ids = |hits: &[memory_postgres::search::MemorySearchHit]| {
        hits.iter().map(|hit| hit.id.clone()).collect::<Vec<_>>()
    };
    let serial = members
        .clone()
        .run(
            PostgresMemory::new(crate::common::probe(&pool).await?)
                .search_outcome_for(&deploy_search()),
        )
        .await?
        .hits;
    assert!(!serial.is_empty(), "bob finds his own session");
    for leftover in [
        Scope::Viewer(viewer("alice")?),
        Scope::Maintenance,
        Scope::Closed,
    ] {
        for found in forked_searches(&probe, &leftover, &members).await? {
            assert!(
                found
                    .iter()
                    .all(|hit| hit.content.contains("bob") && !hit.content.contains("staging")),
                "{found:?}"
            );
            assert_eq!(ids(&found), ids(&serial));
        }
    }
    Ok(())
}
