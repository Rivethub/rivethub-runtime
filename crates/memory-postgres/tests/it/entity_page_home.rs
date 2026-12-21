use jiff::SignedDuration;
use jiff::Timestamp;
use kernel::owner::Owner;
use kernel::tenancy::Scope;
use kernel::tenancy::SpaceId;
use kernel::tenancy::Viewer;
use kernel::topics::SweepOwners;
use kernel::topics::SyncTopicPage;
use kernel::topics::TopicId;
use kernel::topics::TopicPageStore as _;
use kernel::topics::sync_topic_page;
use kernel::wiki::entity_pass::EntityPage;
use kernel::wiki::entity_pass::EntityStore as _;
use kernel::wiki::entity_pass::EntityView;
use kernel::wiki::entity_pass::PreparedHistory;
use kernel::wiki::entity_pass::PublishOutcome;
use kernel::wiki::entity_pass::StoredRewrite;
use kernel::wiki::page::WikiSlug;
use memory_postgres::PostgresMemory;
use memory_postgres::time::PgTimestamp;
use sqlx::PgPool;
use testkit::wiki_files::RacingEntity;
use uuid::Uuid;
use wire::time::TimestampFormat as _;

use crate::common;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct PageRow {
    slug: String,
    owner_user_id: Option<String>,
    scope: Option<String>,
    local_slug: Option<String>,
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct StoredPage {
    slug: String,
    owner_user_id: Option<String>,
    current_state: String,
    topic_id: Option<Uuid>,
}

struct SeededPage<'a> {
    key: &'a str,
    local: &'a str,
    owner: &'a str,
    topic: Option<Uuid>,
    state: &'a str,
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn entity_pages_in_a_shared_store_live_in_their_owners_wiki(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = PostgresMemory::new(common::probe(&pool).await?)
        .with_wiki_directory(directory.path().to_path_buf())
        .with_wiki_owner(Owner::new("phil".to_owned())?);
    let mut seeded = Vec::new();
    for (owner, home, key) in [
        ("phil", "", "philbox"),
        ("coco", "users/coco", "coco-cocobox"),
    ] {
        let entity = Uuid::new_v4();
        let slug = format!("{owner}box");
        let (conversation, leaf) = seed_session(&pool, owner).await?;
        seed_entity(&pool, entity, &slug, owner).await?;
        seeded.push((
            owner,
            home,
            key,
            entity,
            slug,
            rewrite(leaf, conversation, owner),
        ));
    }
    for (owner, home, key, entity, slug, body) in seeded {
        apply(&memory, entity, &body).await?;

        let row = sqlx::query_as::<_, PageRow>(
            "SELECT slug, owner_user_id, scope, local_slug FROM rh_wiki_topics WHERE topic_id = $1",
        )
        .bind(entity)
        .fetch_one(&pool)
        .await?;
        assert_eq!(
            row,
            PageRow {
                slug: key.to_owned(),
                owner_user_id: Some(owner.to_owned()),
                scope: Some(owner.to_owned()),
                local_slug: Some(slug.clone()),
            }
        );
        let file = directory
            .path()
            .join(home)
            .join(format!("topics/{slug}.md"));
        assert!(file.exists(), "{owner}'s page file is in {home:?}");

        let viewer = Scope::Viewer(Viewer::new(Owner::new(owner.to_owned())?, Vec::new()));
        let you = Owner::new(owner.to_owned())?;
        viewer
            .clone()
            .run(sync_topic_page(
                &memory,
                &memory,
                &memory,
                &SyncTopicPage::topic(TopicId::from_uuid(entity)),
                SweepOwners::All,
                at("2026-11-07T02:00:00Z"),
            ))
            .await?;
        let failures = viewer
            .clone()
            .run(sync_topic_page(
                &memory,
                &memory,
                &memory,
                &SyncTopicPage::every_topic(),
                SweepOwners::Only(Some(&you)),
                at("2026-11-07T02:00:00Z"),
            ))
            .await?;
        assert!(failures.is_empty(), "{owner}'s sweep failed: {failures:?}");
        let page = viewer
            .run(memory.topic_page(&WikiSlug::try_from(key.to_owned())?))
            .await?
            .ok_or("the owner reads the entity page")?;
        assert_eq!(page.summary, "GPU host.");
    }
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn an_entity_keeps_writing_to_the_numbered_page_it_is_bound_to(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "phil").await?;
    seed_entity(&pool, entity, "phil-memory", "phil").await?;
    seed_page(
        &pool,
        &SeededPage {
            key: "phil-memory",
            local: "phil-memory",
            owner: "phil",
            topic: None,
            state: "Work notes.",
        },
    )
    .await?;
    seed_page(
        &pool,
        &SeededPage {
            key: "phil-memory-2",
            local: "phil-memory-2",
            owner: "phil",
            topic: Some(entity),
            state: "Old summary.",
        },
    )
    .await?;

    apply(&memory, entity, &rewrite(leaf, conversation, "phil")).await?;

    assert_eq!(
        pages(&pool).await?,
        vec![
            stored("phil-memory", "phil", "Work notes.", None),
            stored("phil-memory-2", "phil", "GPU host.", Some(entity)),
        ]
    );
    assert!(directory.path().join("topics/phil-memory-2.md").exists());
    assert!(!directory.path().join("topics/phil-memory.md").exists());
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn an_entity_named_like_another_owners_page_leaves_that_page_alone(
    pool: PgPool,
) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "coco").await?;
    seed_entity(&pool, entity, "phil", "coco").await?;
    seed_page(
        &pool,
        &SeededPage {
            key: "phil",
            local: "phil",
            owner: "phil",
            topic: None,
            state: "Phil's own page.",
        },
    )
    .await?;

    apply(&memory, entity, &rewrite(leaf, conversation, "coco")).await?;

    assert_eq!(
        pages(&pool).await?,
        vec![
            stored("coco-phil", "coco", "GPU host.", Some(entity)),
            stored("phil", "phil", "Phil's own page.", None),
        ]
    );
    let row = sqlx::query_as::<_, PageRow>(
        "SELECT slug, owner_user_id, scope, local_slug FROM rh_wiki_topics WHERE topic_id = $1",
    )
    .bind(entity)
    .fetch_one(&pool)
    .await?;
    assert_eq!(row.scope.as_deref(), Some("coco"));
    assert_eq!(row.local_slug.as_deref(), Some("phil"));
    assert!(directory.path().join("users/coco/topics/phil.md").exists());
    assert!(!directory.path().join("topics/phil.md").exists());
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_merge_leaves_another_owners_pages_alone(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
    ids.sort_unstable();
    let [survivor, absorbed] = ids;
    seed_entity(&pool, survivor, "box_a", "coco").await?;
    seed_entity(&pool, absorbed, "g9", "coco").await?;
    for (key, local, owner, topic, state) in [
        ("box_a", "box_a", "phil", None, "Phil's box."),
        ("g9", "g9", "phil", None, "Phil's g9."),
        ("coco-box_a", "box_a", "coco", Some(survivor), "Coco's box."),
        ("coco-g9", "g9", "coco", Some(absorbed), "Coco's g9."),
    ] {
        seed_page(
            &pool,
            &SeededPage {
                key,
                local,
                owner,
                topic,
                state,
            },
        )
        .await?;
    }

    let merged = Scope::Maintenance
        .run(memory.merge_entities(absorbed, survivor, at("2026-11-12T00:00:00Z")))
        .await?
        .ok_or("merge returned nothing")?;

    assert_eq!(merged.survivor, survivor);
    assert_eq!(
        pages(&pool).await?,
        vec![
            stored("box_a", "phil", "Phil's box.", None),
            stored("coco-box_a", "coco", "Coco's box.", Some(survivor)),
            stored("g9", "phil", "Phil's g9.", None),
        ]
    );
    let redirects: Vec<(String, String)> =
        sqlx::query_as("SELECT from_slug, to_slug FROM rh_wiki_redirects ORDER BY from_slug")
            .fetch_all(&pool)
            .await?;
    assert_eq!(
        redirects,
        vec![("coco-g9".to_owned(), "coco-box_a".to_owned())]
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_shared_entity_keeps_private_session_prose_out_of_the_space(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    sqlx::query("INSERT INTO rh_spaces (id, kind, name) VALUES ('crew', 'team', 'Crew')")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO rh_space_members (space_id, user_id) VALUES ('crew', 'phil'), ('crew', 'coco')",
    )
    .execute(&pool)
    .await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "phil").await?;
    seed_entity(&pool, entity, "gpubox", "phil").await?;
    sqlx::query("UPDATE rh_topics SET visibility_mark = 'crew' WHERE id = $1")
        .bind(entity)
        .execute(&pool)
        .await?;

    Scope::Maintenance
        .run(sync_topic_page(
            &memory,
            &memory,
            &memory,
            &SyncTopicPage::topic(TopicId::from_uuid(entity)),
            SweepOwners::All,
            at("2026-11-07T00:30:00Z"),
        ))
        .await?;
    apply(&memory, entity, &rewrite(leaf, conversation, "phil")).await?;

    let visibility: String =
        sqlx::query_scalar("SELECT visibility FROM rh_wiki_topics WHERE topic_id = $1")
            .bind(entity)
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        visibility, "private",
        "the page stays in phil's private wiki"
    );
    assert!(directory.path().join("topics/gpubox.md").exists());
    assert!(
        !directory
            .path()
            .join("spaces/crew/topics/gpubox.md")
            .exists()
    );
    let crewmate = Scope::Viewer(Viewer::new(
        Owner::new("coco".to_owned())?,
        vec![SpaceId::new("crew".to_owned())?],
    ));
    let seen: i64 = crewmate
        .run(
            sqlx::query_scalar("SELECT count(*) FROM rh_wiki_topics WHERE topic_id = $1")
                .bind(entity)
                .fetch_one(memory.pool()),
        )
        .await?;
    assert_eq!(
        seen, 0,
        "a crew member does not read the private session's prose"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_space_page_bound_to_an_entity_stays_in_the_space(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    crew_scope(&pool).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "phil").await?;
    seed_entity(&pool, entity, "gpubox", "phil").await?;
    apply(&memory, entity, &rewrite(leaf, conversation, "phil")).await?;
    sqlx::query(
        "UPDATE rh_wiki_topics
            SET slug = 'crew-gpubox', scope = 'crew', owner_user_id = 'crew', visibility = 'crew'
          WHERE topic_id = $1",
    )
    .bind(entity)
    .execute(&pool)
    .await?;
    let space_file = directory.path().join("spaces/crew/topics/gpubox.md");
    std::fs::create_dir_all(directory.path().join("spaces/crew/topics"))?;
    std::fs::rename(directory.path().join("topics/gpubox.md"), &space_file)?;
    let before = std::fs::read_to_string(&space_file)?;
    let mut newer = rewrite(leaf, conversation, "phil");
    newer.summary = "Private note.".to_owned();

    let written = apply(&memory, entity, &newer).await;

    assert!(
        !directory.path().join("topics/gpubox.md").exists(),
        "nothing is written into phil's wiki"
    );
    assert!(written.is_err(), "the write is refused, got {written:?}");
    assert_eq!(
        bound_row(&pool, entity).await?,
        PageRow {
            slug: "crew-gpubox".to_owned(),
            owner_user_id: Some("crew".to_owned()),
            scope: Some("crew".to_owned()),
            local_slug: Some("gpubox".to_owned()),
        }
    );
    assert_eq!(std::fs::read_to_string(&space_file)?, before);
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn an_entity_page_in_a_space_leaves_another_owners_unscoped_file_alone(
    pool: PgPool,
) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    crew_scope(&pool).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "phil").await?;
    seed_entity(&pool, entity, "gpubox", "phil").await?;
    let mut cocos = rewrite(leaf, conversation, "phil");
    cocos.summary = "Coco's notes.".to_owned();
    apply(&memory, entity, &cocos).await?;
    sqlx::query(
        "UPDATE rh_wiki_topics
            SET scope = NULL, local_slug = NULL, owner_user_id = 'coco', topic_id = NULL
          WHERE topic_id = $1",
    )
    .bind(entity)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO rh_wiki_topics
            (slug, title, current_state, topic_id, owner_user_id, scope, local_slug, visibility)
         VALUES ('crew-gpubox', 'gpubox', '', $1, 'crew', 'crew', 'gpubox', 'crew')",
    )
    .bind(entity)
    .execute(&pool)
    .await?;
    let cocos_file = directory.path().join("topics/gpubox.md");
    let before = std::fs::read_to_string(&cocos_file)?;
    let mut private = rewrite(leaf, conversation, "phil");
    private.summary = "Phil's private note.".to_owned();

    let written = apply(&memory, entity, &private).await;

    assert_eq!(
        std::fs::read_to_string(&cocos_file)?,
        before,
        "coco's file keeps coco's page"
    );
    assert!(written.is_err(), "the write is refused, got {written:?}");
    assert_eq!(
        pages(&pool).await?,
        vec![
            StoredPage {
                slug: "crew-gpubox".to_owned(),
                owner_user_id: Some("crew".to_owned()),
                current_state: String::new(),
                topic_id: Some(entity),
            },
            stored("gpubox", "coco", "Coco's notes.", None),
        ]
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn reading_a_misplaced_entity_page_moves_nothing(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "coco").await?;
    seed_entity(&pool, entity, "cocobox", "coco").await?;
    sqlx::query(
        "INSERT INTO rh_wiki_topics (slug, title, current_state, topic_id, owner_user_id, visibility)
         VALUES ('cocobox', 'cocobox', 'Old summary.', $1, 'coco', 'private')",
    )
    .bind(entity)
    .execute(&pool)
    .await?;

    let read = read_page(&memory, entity).await;
    let after_read = bound_row(&pool, entity).await?;
    let written = apply(&memory, entity, &rewrite(leaf, conversation, "coco")).await;

    let legacy = PageRow {
        slug: "cocobox".to_owned(),
        owner_user_id: Some("coco".to_owned()),
        scope: None,
        local_slug: None,
    };
    assert_eq!(after_read, legacy, "the prose read leaves the binding");
    assert!(read.is_err(), "the read is refused, got {read:?}");
    assert!(written.is_err(), "the write is refused, got {written:?}");
    assert_eq!(bound_row(&pool, entity).await?, legacy);
    assert_eq!(
        pages(&pool).await?,
        vec![stored("cocobox", "coco", "Old summary.", Some(entity))]
    );
    assert!(
        !directory
            .path()
            .join("users/coco/topics/cocobox.md")
            .exists()
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn an_owners_unscoped_page_shared_to_a_space_takes_no_private_prose(
    pool: PgPool,
) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let (conversation, leaf) = seed_session(&pool, "phil").await?;
    let entity = Uuid::new_v4();
    seed_entity(&pool, entity, "crewbox", "phil").await?;
    sqlx::query(
        "INSERT INTO rh_wiki_topics
            (slug, title, current_state, article, topic_id, owner_user_id, visibility)
         VALUES ('crewbox', 'crewbox', 'Shared notes.', 'Shared article.', $1, 'phil', 'crew')",
    )
    .bind(entity)
    .execute(&pool)
    .await?;

    let written = apply(&memory, entity, &rewrite(leaf, conversation, "phil")).await;

    assert!(written.is_err(), "the write is refused, got {written:?}");
    let (state, visibility): (String, String) = sqlx::query_as(
        "SELECT current_state, visibility FROM rh_wiki_topics WHERE slug = 'crewbox'",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        (state.as_str(), visibility.as_str()),
        ("Shared notes.", "crew")
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_legacy_page_of_another_or_no_owner_stays_out_of_the_entity(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let (conversation, leaf) = seed_session(&pool, "phil").await?;
    for (slug, owner) in [("cocobox", Some("coco")), ("nobox", None)] {
        let entity = Uuid::new_v4();
        seed_entity(&pool, entity, slug, "phil").await?;
        sqlx::query(
            "INSERT INTO rh_wiki_topics
                (slug, title, current_state, article, topic_id, owner_user_id, visibility)
             VALUES ($1, $1, 'Their secret.', 'Their article.', $2, 'coco', 'private')",
        )
        .bind(slug)
        .bind(entity)
        .execute(&pool)
        .await?;
        sqlx::query("UPDATE rh_wiki_topics SET owner_user_id = $2 WHERE slug = $1")
            .bind(slug)
            .bind(owner)
            .execute(&pool)
            .await?;

        let read = read_page(&memory, entity).await;
        let written = apply(&memory, entity, &rewrite(leaf, conversation, "phil")).await;

        assert!(
            read.is_err(),
            "{slug}: the read is refused, got {:?}",
            read.map(|page| page.summary)
        );
        assert!(
            written.is_err(),
            "{slug}: the write is refused, got {written:?}"
        );
        assert_eq!(
            bound_row(&pool, entity).await?,
            PageRow {
                slug: slug.to_owned(),
                owner_user_id: owner.map(str::to_owned),
                scope: None,
                local_slug: None,
            }
        );
        let state: String =
            sqlx::query_scalar("SELECT current_state FROM rh_wiki_topics WHERE slug = $1")
                .bind(slug)
                .fetch_one(&pool)
                .await?;
        assert_eq!(state, "Their secret.");
    }
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_merge_with_a_misplaced_legacy_page_keeps_both(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let mut ids = [Uuid::new_v4(), Uuid::new_v4()];
    ids.sort_unstable();
    let [survivor, absorbed] = ids;
    let (conversation, leaf) = seed_session(&pool, "coco").await?;
    seed_entity(&pool, survivor, "box_a", "coco").await?;
    seed_entity(&pool, absorbed, "g9", "coco").await?;
    apply(&memory, survivor, &rewrite(leaf, conversation, "coco")).await?;
    apply(&memory, absorbed, &rewrite(leaf, conversation, "coco")).await?;
    sqlx::query(
        "UPDATE rh_wiki_topics SET slug = 'g9', scope = NULL, local_slug = NULL, owner_user_id = NULL
          WHERE topic_id = $1",
    )
    .bind(absorbed)
    .execute(&pool)
    .await?;
    std::fs::create_dir_all(directory.path().join("topics"))?;
    std::fs::rename(
        directory.path().join("users/coco/topics/g9.md"),
        directory.path().join("topics/g9.md"),
    )?;
    let before = pages(&pool).await?;

    let merged = Scope::Maintenance
        .run(memory.merge_entities(absorbed, survivor, at("2026-11-12T00:00:00Z")))
        .await;

    assert!(merged.is_err(), "the merge is refused, got {merged:?}");
    assert_eq!(pages(&pool).await?, before);
    assert!(directory.path().join("topics/g9.md").exists());
    assert!(directory.path().join("users/coco/topics/box_a.md").exists());
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn an_entity_write_names_the_page_key_it_wrote(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "coco").await?;
    seed_entity(&pool, entity, "cocobox", "coco").await?;

    let outcome = apply(&memory, entity, &rewrite(leaf, conversation, "coco")).await?;

    let PublishOutcome::Stored { slug, .. } = outcome else {
        return Err("the rewrite was stale".into());
    };
    assert_eq!(slug, "coco-cocobox");
    let bound = Scope::Maintenance
        .run(async {
            let mut lease = memory.lease_entity(entity).await?;
            let view = EntityView {
                id: entity,
                name: "cocobox".to_owned(),
                slug: "cocobox".to_owned(),
                type_name: String::new(),
                type_slug: String::new(),
                aliases: Vec::new(),
                facts: Vec::new(),
                history: Vec::new(),
                snapshot: String::new(),
                owner: Some("coco".to_owned()),
            };
            let bound = lease.page_slug(&view).await;
            lease.release().await?;
            bound
        })
        .await?;
    assert_eq!(bound.as_deref(), Some("coco-cocobox"));
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_late_sweep_keeps_another_scopes_entity_page(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    let entity = Uuid::new_v4();
    let (conversation, leaf) = seed_session(&pool, "coco").await?;
    seed_entity(&pool, entity, "cocobox", "coco").await?;
    let racing = RacingEntity::new(
        &memory,
        entity,
        rewrite(leaf, conversation, "coco"),
        at("2026-11-07T01:00:00Z"),
    );

    Scope::Maintenance
        .run(sync_topic_page(
            &memory,
            &racing,
            &memory,
            &SyncTopicPage::topic(TopicId::from_uuid(entity)),
            SweepOwners::All,
            at("2026-11-07T02:00:00Z"),
        ))
        .await?;

    assert!(racing.fired(), "the entity builder ran inside the sweep");
    assert_eq!(
        pages(&pool).await?,
        vec![stored("coco-cocobox", "coco", "GPU host.", Some(entity))]
    );
    let file = std::fs::read_to_string(directory.path().join("users/coco/topics/cocobox.md"))?;
    assert!(
        file.contains("GPU host."),
        "the sweep blanked the file: {file}"
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_work_page_steps_past_a_scoped_page_with_its_name(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    seed_page(
        &pool,
        &SeededPage {
            key: "coco-mesh",
            local: "mesh",
            owner: "coco",
            topic: None,
            state: "Coco's mesh.",
        },
    )
    .await?;
    let work = Uuid::new_v4();
    seed_topic(&pool, work, "work", "mesh", "coco").await?;

    let failures = Scope::Maintenance
        .run(sync_topic_page(
            &memory,
            &memory,
            &memory,
            &SyncTopicPage::topic(TopicId::from_uuid(work)),
            SweepOwners::All,
            at("2026-11-07T02:00:00Z"),
        ))
        .await?;

    assert!(failures.is_empty(), "the sweep failed: {failures:?}");
    assert_eq!(
        pages(&pool).await?,
        vec![
            stored("coco-mesh", "coco", "Coco's mesh.", None),
            stored("mesh-2", "coco", "", Some(work)),
        ]
    );
    Ok(())
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_work_page_steps_past_a_key_its_owner_cannot_see(pool: PgPool) -> TestResult {
    steps_past_a_hidden_key(&pool, false).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_steps_past_a_key_it_cannot_see(pool: PgPool) -> TestResult {
    steps_past_a_hidden_key(&pool, true).await
}

#[sqlx::test(migrator = "migrate::POSTGRES")]
async fn a_pinned_login_refused_a_page_row_commits_no_file(pool: PgPool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(&pool, directory.path()).await?;
    seed_page(
        &pool,
        &SeededPage {
            key: "mesh",
            local: "mesh",
            owner: "coco",
            topic: None,
            state: "Coco's mesh.",
        },
    )
    .await?;
    let work = Uuid::new_v4();
    seed_topic(&pool, work, "work", "mesh", "phil").await?;
    sqlx::query("INSERT INTO rh_role_principals (role_name, user_id) VALUES ($1, 'phil')")
        .bind(common::PROBE)
        .execute(&pool)
        .await?;
    let phil = Scope::Viewer(Viewer::new(Owner::new("phil".to_owned())?, Vec::new()));
    let page = kernel::topics::TopicPage::empty(WikiSlug::try_from("mesh".to_owned())?, "mesh");

    let saved = phil
        .run(memory.save_topic_page(TopicId::from_uuid(work), &page, at("2026-11-07T02:00:00Z")))
        .await;

    assert!(saved.is_err(), "the pinned login overwrote a hidden page");
    assert!(
        !directory.path().join("topics/mesh.md").exists(),
        "the refused write left a committed file"
    );
    assert_eq!(
        pages(&pool).await?,
        vec![stored("mesh", "coco", "Coco's mesh.", None)]
    );
    Ok(())
}

async fn steps_past_a_hidden_key(pool: &PgPool, pinned: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let memory = shared_memory(pool, directory.path()).await?;
    if pinned {
        sqlx::query("INSERT INTO rh_role_principals (role_name, user_id) VALUES ($1, 'phil')")
            .bind(common::PROBE)
            .execute(pool)
            .await?;
    }
    seed_page(
        pool,
        &SeededPage {
            key: "mesh",
            local: "mesh",
            owner: "coco",
            topic: None,
            state: "Coco's mesh.",
        },
    )
    .await?;
    let work = Uuid::new_v4();
    seed_topic(pool, work, "work", "mesh", "phil").await?;
    let phil = Scope::Viewer(Viewer::new(Owner::new("phil".to_owned())?, Vec::new()));

    let failures = phil
        .run(sync_topic_page(
            &memory,
            &memory,
            &memory,
            &SyncTopicPage::topic(TopicId::from_uuid(work)),
            SweepOwners::All,
            at("2026-11-07T02:00:00Z"),
        ))
        .await?;

    assert!(failures.is_empty(), "the sweep failed: {failures:?}");
    assert_eq!(
        pages(pool).await?,
        vec![
            stored("mesh", "coco", "Coco's mesh.", None),
            stored("mesh-2", "phil", "", Some(work)),
        ]
    );
    assert!(
        !directory.path().join("topics/mesh.md").exists(),
        "the sweep wrote a file for a key it could not claim"
    );
    Ok(())
}

async fn shared_memory(
    pool: &PgPool,
    directory: &std::path::Path,
) -> Result<PostgresMemory, Box<dyn std::error::Error>> {
    for (scope, prefix, home) in [("phil", "", ""), ("coco", "coco-", "users/coco")] {
        sqlx::query(
            "INSERT INTO rh_wiki_scopes (scope, owner_user_id, visibility, key_prefix, directory)
             VALUES ($1, $1, 'private', $2, $3)",
        )
        .bind(scope)
        .bind(prefix)
        .bind(home)
        .execute(pool)
        .await?;
    }
    Ok(PostgresMemory::new(common::probe(pool).await?)
        .with_wiki_directory(directory.to_path_buf())
        .with_wiki_owner(Owner::new("phil".to_owned())?))
}

async fn apply(
    memory: &PostgresMemory,
    entity: Uuid,
    body: &StoredRewrite,
) -> Result<PublishOutcome, kernel::wiki::entity_pass::EntityStoreError> {
    Scope::Maintenance
        .run(async {
            let mut lease = memory.lease_entity(entity).await?;
            let applied = lease.apply(body, at("2026-11-07T01:00:00Z")).await;
            lease.release().await?;
            applied
        })
        .await
}

async fn crew_scope(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rh_wiki_scopes (scope, owner_user_id, visibility, key_prefix, directory)
         VALUES ('crew', 'crew', 'crew', 'crew-', 'spaces/crew')",
    )
    .execute(pool)
    .await
    .map(drop)
}

async fn bound_row(pool: &PgPool, entity: Uuid) -> Result<PageRow, sqlx::Error> {
    sqlx::query_as::<_, PageRow>(
        "SELECT slug, owner_user_id, scope, local_slug FROM rh_wiki_topics WHERE topic_id = $1",
    )
    .bind(entity)
    .fetch_one(pool)
    .await
}

async fn read_page(
    memory: &PostgresMemory,
    entity: Uuid,
) -> Result<EntityPage, kernel::wiki::entity_pass::EntityStoreError> {
    Scope::Maintenance
        .run(async {
            let mut lease = memory.lease_entity(entity).await?;
            let page = lease.page().await;
            lease.release().await?;
            page
        })
        .await
}

async fn seed_page(pool: &PgPool, page: &SeededPage<'_>) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('rivet.defer_embed_enqueue', 'on', true)")
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO rh_wiki_topics
            (slug, title, current_state, topic_id, owner_user_id, scope, local_slug, visibility)
         VALUES ($1, $2, $3, $4, $5, $5, $2, 'private')",
    )
    .bind(page.key)
    .bind(page.local)
    .bind(page.state)
    .bind(page.topic)
    .bind(page.owner)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

async fn pages(pool: &PgPool) -> Result<Vec<StoredPage>, sqlx::Error> {
    sqlx::query_as::<_, StoredPage>(
        "SELECT slug, owner_user_id, current_state, topic_id FROM rh_wiki_topics ORDER BY slug",
    )
    .fetch_all(pool)
    .await
}

fn stored(slug: &str, owner: &str, state: &str, topic: Option<Uuid>) -> StoredPage {
    StoredPage {
        slug: slug.to_owned(),
        owner_user_id: Some(owner.to_owned()),
        current_state: state.to_owned(),
        topic_id: topic,
    }
}

async fn seed_session(pool: &PgPool, owner: &str) -> Result<(Uuid, Uuid), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('rivet.defer_embed_enqueue', 'on', true)")
        .execute(&mut *tx)
        .await?;
    let conversation: Uuid = sqlx::query_scalar(
        "INSERT INTO rh_conversations (session_key, agent, channel, title, owner_user_id)
         VALUES ($1, 'rivet', 'cli', 'entity home', $2) RETURNING id",
    )
    .bind(format!("claude-code:entity-home-{owner}"))
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    let start = at("2026-11-07T00:00:00Z");
    let leaf = sqlx::query_scalar(
        "INSERT INTO rh_summaries (conversation_id, content, kind, earliest_at, latest_at, owner_user_id)
         VALUES ($1, 'leaf', 'leaf', $2, $3, $4) RETURNING id",
    )
    .bind(conversation)
    .bind(PgTimestamp::from(start))
    .bind(PgTimestamp::from(start + SignedDuration::from_hours(1)))
    .bind(owner)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((conversation, leaf))
}

async fn seed_entity(pool: &PgPool, id: Uuid, slug: &str, owner: &str) -> Result<(), sqlx::Error> {
    seed_topic(pool, id, "entity", slug, owner).await
}

async fn seed_topic(
    pool: &PgPool,
    id: Uuid,
    kind: &str,
    slug: &str,
    owner: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rh_topics (id, kind, slug, name, created_at, updated_at, owner_user_id)
         VALUES ($1, $2, $3, $3, $4, $4, $5)",
    )
    .bind(id)
    .bind(kind)
    .bind(slug)
    .bind(PgTimestamp::from(at("2026-11-01T00:00:00Z")))
    .bind(owner)
    .execute(pool)
    .await
    .map(drop)
}

fn rewrite(leaf: Uuid, conversation: Uuid, owner: &str) -> StoredRewrite {
    let session_at = at("2026-11-07T00:00:00Z");
    StoredRewrite {
        seen: None,
        summary: "GPU host.".to_owned(),
        article: "Lead.".to_owned(),
        facts: Vec::new(),
        history: Some(PreparedHistory {
            summary_id: leaf,
            conversation_id: Some(conversation),
            session_on: session_at.utc_date(),
            sentence: "Seen.".to_owned(),
        }),
        owner: owner.to_owned(),
        session_at,
        session_id: leaf,
        evidence: "Seen.".to_owned(),
    }
}

fn at(text: &str) -> Timestamp {
    wire::time::parse_rfc3339(text).unwrap_or(Timestamp::UNIX_EPOCH)
}
