use std::pin::pin;
use std::time::Duration;

use kernel::wiki::entity_pass::EntityStoreError;
use kernel::wiki::entity_pass::MentionNote;
use kernel::wiki::entity_pass::PublishOutcome;
use tokio::time::timeout;

use super::{EntityScenarioStore, at, commit, conversation, history, leaf_at, rewrite};
use crate::topics::Outcome;

const BLOCKED_WINDOW: Duration = Duration::from_millis(150);
const RELEASE_WINDOW: Duration = Duration::from_secs(5);

pub async fn rewrite_waits_for_page(
    holder: &impl EntityScenarioStore,
    waiter: &impl EntityScenarioStore,
) -> Outcome {
    let conversation = conversation(holder).await?;
    let leaf = leaf_at(holder, conversation, "rewrite", at("2026-11-01T00:00:00Z")?).await?;
    let entity = commit(holder, &leaf, "host-a", "Hosts", &[], None).await?;
    let mut first = holder.lease_entity(entity.id).await?;
    assert_eq!(first.page().await?.summary, "");
    let mut waiting = pin!(waiter.lease_entity(entity.id));
    assert!(timeout(BLOCKED_WINDOW, waiting.as_mut()).await.is_err());
    let body = rewrite::body(&leaf, "First rewrite.", &[], "Observed the host.");
    let written = first.apply(&body, leaf.start).await?;
    assert!(matches!(written, PublishOutcome::Stored { .. }));
    first.release().await?;
    let mut second = timeout(RELEASE_WINDOW, waiting).await??;
    assert_eq!(second.page().await?.summary, "First rewrite.");
    second.release().await?;
    Ok(())
}

pub async fn merge_waits_for_both_entities(
    holder: &impl EntityScenarioStore,
    waiter: &impl EntityScenarioStore,
) -> Outcome {
    let conversation = conversation(holder).await?;
    let older = leaf_at(holder, conversation, "older", at("2026-10-01T00:00:00Z")?).await?;
    let newer = leaf_at(holder, conversation, "newer", at("2026-11-01T00:00:00Z")?).await?;
    let keep = commit(holder, &older, "host-a", "Hosts", &[], None).await?;
    let absorb = commit(holder, &newer, "host-b", "Hosts", &[], None).await?;
    let mut first = holder.lease_entity(keep.id.min(absorb.id)).await?;
    let mut waiting = pin!(waiter.merge_entities(keep.id, absorb.id, newer.start));
    assert!(timeout(BLOCKED_WINDOW, waiting.as_mut()).await.is_err());
    let mut second = timeout(RELEASE_WINDOW, holder.lease_entity(keep.id.max(absorb.id))).await??;
    first.release().await?;
    assert!(timeout(BLOCKED_WINDOW, waiting.as_mut()).await.is_err());
    second.page().await?;
    second.release().await?;
    let merged = timeout(RELEASE_WINDOW, waiting)
        .await??
        .ok_or("merge missing")?;
    assert!(merged.performed);
    assert_eq!((merged.survivor, merged.absorbed), (keep.id, absorb.id));
    Ok(())
}

pub async fn rewrites_read_side_by_side(store: &impl EntityScenarioStore) -> Outcome {
    let conversation = conversation(store).await?;
    let first_leaf = leaf_at(store, conversation, "first", at("2026-11-01T00:00:00Z")?).await?;
    let second_leaf = leaf_at(store, conversation, "second", at("2026-11-02T00:00:00Z")?).await?;
    let entity = commit(store, &first_leaf, "host-a", "Hosts", &[], None).await?;
    let mut first = store.lease_entity(entity.id).await?;
    let seen_first = first.page().await?.seen;
    let mut second = timeout(RELEASE_WINDOW, store.lease_entity(entity.id)).await??;
    let seen_second = timeout(RELEASE_WINDOW, second.page()).await??.seen;
    let mut body = rewrite::body(&first_leaf, "First rewrite.", &[], "Observed the host.");
    body.seen = Some(seen_first);
    let written = first.apply(&body, first_leaf.start).await?;
    assert!(matches!(written, PublishOutcome::Stored { .. }));
    first.release().await?;
    let mut late = rewrite::body(&second_leaf, "Second rewrite.", &[], "Saw it again.");
    late.seen = Some(seen_second);
    let refused = second.apply(&late, second_leaf.start).await?;
    assert!(matches!(refused, PublishOutcome::Stale(_)));
    let fresh = second.page().await?;
    assert_eq!(fresh.summary, "First rewrite.");
    late.seen = Some(fresh.seen);
    let written = second.apply(&late, second_leaf.start).await?;
    assert!(matches!(written, PublishOutcome::Stored { .. }));
    assert_eq!(second.page().await?.summary, "Second rewrite.");
    second.release().await?;
    Ok(())
}

pub async fn merge_runs_beside_an_open_rewrite(store: &impl EntityScenarioStore) -> Outcome {
    let conversation = conversation(store).await?;
    let older = leaf_at(store, conversation, "older", at("2026-10-01T00:00:00Z")?).await?;
    let newer = leaf_at(store, conversation, "newer", at("2026-11-01T00:00:00Z")?).await?;
    let keep = commit(store, &older, "host-a", "Hosts", &[], None).await?;
    let absorb = commit(store, &newer, "host-b", "Hosts", &[], None).await?;
    let mut open = store.lease_entity(keep.id).await?;
    let seen = open.page().await?.seen;
    let merged = timeout(
        RELEASE_WINDOW,
        store.merge_entities(keep.id, absorb.id, newer.start),
    )
    .await??
    .ok_or("merge missing")?;
    assert!(merged.performed);
    let mut body = rewrite::body(&older, "Rewritten.", &[], "Observed the host.");
    body.seen = Some(seen);
    let outcome = open.apply(&body, older.start).await?;
    if matches!(outcome, PublishOutcome::Stale(_)) {
        body.seen = Some(open.page().await?.seen);
        let written = open.apply(&body, older.start).await?;
        assert!(matches!(written, PublishOutcome::Stored { .. }));
    }
    open.release().await?;
    Ok(())
}

pub async fn a_mention_keeps_a_read_page_current_and_a_fact_write_does_not(
    store: &impl EntityScenarioStore,
) -> Outcome {
    let conversation = conversation(store).await?;
    let first = leaf_at(store, conversation, "first", at("2026-11-01T00:00:00Z")?).await?;
    let noted = leaf_at(store, conversation, "noted", at("2026-11-02T00:00:00Z")?).await?;
    let rewritten = leaf_at(store, conversation, "rewrite", at("2026-11-03T00:00:00Z")?).await?;
    let facts = leaf_at(store, conversation, "facts", at("2026-11-04T00:00:00Z")?).await?;
    let late = leaf_at(store, conversation, "late", at("2026-11-05T00:00:00Z")?).await?;
    let entity = commit(store, &first, "host-a", "Hosts", &[], None).await?;
    let mut open = store.lease_entity(entity.id).await?;
    let seen = open.page().await?.seen;
    let mut mention_lease = store.lease_entity(entity.id).await?;
    mention_lease
        .record_mention(
            &MentionNote {
                history: Some(history(&noted, "Mentioned in passing.")),
                session_at: noted.start,
                session_id: noted.id,
                owner: crate::OWNER.to_owned(),
            },
            noted.start,
        )
        .await?;
    mention_lease.release().await?;
    let mut body = rewrite::body(&rewritten, "Rewritten.", &[], "Rewrote the host.");
    body.seen = Some(seen);
    let written = open.apply(&body, rewritten.start).await?;
    assert!(
        matches!(written, PublishOutcome::Stored { .. }),
        "a mention note during the model call must not force a retry: {written:?}"
    );
    let seen = open.page().await?.seen;
    let mut writer = store.lease_entity(entity.id).await?;
    let current = writer.page().await?;
    let mut change = rewrite::body(&facts, "", &[("ram", "64 GB")], "");
    change.summary = current.summary;
    change.article = current.article;
    change.history = None;
    writer.apply(&change, facts.start).await?;
    writer.release().await?;
    let mut stale = rewrite::body(&late, "Late.", &[], "Late rewrite.");
    stale.seen = Some(seen);
    let refused = open.apply(&stale, late.start).await?;
    assert!(
        matches!(refused, PublishOutcome::Stale(_)),
        "a fact written after the page read must make the write stale: {refused:?}"
    );
    open.release().await?;
    Ok(())
}

pub async fn a_rewrite_never_overwrites_prose_it_did_not_read(
    store: &impl EntityScenarioStore,
) -> Outcome {
    let conversation = conversation(store).await?;
    let first_leaf = leaf_at(store, conversation, "first", at("2026-11-01T00:00:00Z")?).await?;
    let second_leaf = leaf_at(store, conversation, "second", at("2026-11-02T00:00:00Z")?).await?;
    let entity = commit(store, &first_leaf, "host-a", "Hosts", &[], None).await?;
    let mut first = store.lease_entity(entity.id).await?;
    let mut second = store.lease_entity(entity.id).await?;
    let seen_first = first.page().await?.seen;
    let seen_second = second.page().await?.seen;
    let mut body = rewrite::body(&first_leaf, "First rewrite.", &[], "");
    body.history = None;
    body.seen = Some(seen_first);
    let written = first.apply(&body, first_leaf.start).await?;
    assert!(matches!(written, PublishOutcome::Stored { .. }));
    first.release().await?;
    let mut late = rewrite::body(&second_leaf, "Second rewrite.", &[], "");
    late.history = None;
    late.seen = Some(seen_second);
    let refused = second.apply(&late, second_leaf.start).await?;
    assert!(
        matches!(refused, PublishOutcome::Stale(_)),
        "a rewrite that read the page before another rewrite's prose landed must not overwrite it: {refused:?}"
    );
    assert_eq!(second.page().await?.summary, "First rewrite.");
    second.release().await?;
    Ok(())
}

pub async fn a_merge_during_a_rewrite_of_the_absorbed_entity_retries_the_job(
    store: &impl EntityScenarioStore,
) -> Outcome {
    let conversation = conversation(store).await?;
    let older = leaf_at(store, conversation, "older", at("2026-10-01T00:00:00Z")?).await?;
    let newer = leaf_at(store, conversation, "newer", at("2026-11-01T00:00:00Z")?).await?;
    let keep = commit(store, &older, "host-a", "Hosts", &[], None).await?;
    let absorb = commit(store, &newer, "host-b", "Hosts", &[], None).await?;
    let mut open = store.lease_entity(absorb.id).await?;
    let seen = open.page().await?.seen;
    let merged = timeout(
        RELEASE_WINDOW,
        store.merge_entities(keep.id, absorb.id, newer.start),
    )
    .await??
    .ok_or("merge missing")?;
    assert_eq!((merged.survivor, merged.absorbed), (keep.id, absorb.id));
    let mut body = rewrite::body(&newer, "Rewritten.", &[], "Observed the host.");
    body.seen = Some(seen);
    let outcome = open.apply(&body, newer.start).await;
    assert!(
        matches!(outcome, Err(EntityStoreError::Changed(id)) if id == absorb.id),
        "a rewrite of an entity merged away must ask the job to retry: {outcome:?}"
    );
    open.release().await?;
    Ok(())
}
