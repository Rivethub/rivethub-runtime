-- Runtime path: crates/migrate/migrations/0088_fact_claim_order.sql.
-- rh db migrate builds both indexes and drops the old one CONCURRENTLY before this runs, so on a
-- populated table this only records the migration; claim writes never wait on an index build.
DO $rivet$
BEGIN
    IF EXISTS (SELECT 1 FROM _rivetos_migrations WHERE name = '0088_fact_claim_order.sql') THEN
        RETURN;
    END IF;
    PERFORM set_config('rh.maintenance', 'on', true);

    IF to_regclass('rh_entity_fact_claims_order') IS NULL
       OR to_regclass('rh_entity_fact_claims_yours') IS NULL
       OR to_regclass('rh_entity_fact_claims_fact') IS NOT NULL THEN
        IF EXISTS (SELECT 1 FROM rh_entity_fact_claims) THEN
            RAISE EXCEPTION 'migration 0088 requires the concurrent index preparation in rh db migrate';
        END IF;
        CREATE INDEX IF NOT EXISTS rh_entity_fact_claims_order
            ON rh_entity_fact_claims (fact_id, at DESC, recorded_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS rh_entity_fact_claims_yours
            ON rh_entity_fact_claims (fact_id, at DESC, recorded_at DESC, id DESC)
            WHERE actor = 'you';
        DROP INDEX IF EXISTS rh_entity_fact_claims_fact;
    END IF;

    -- Session links read type observations as well as claims, so a reader sees an observation
    -- whenever they could see a claim from the same session: a visible entity and a visible,
    -- non-private conversation.
    DROP POLICY IF EXISTS rh_read ON rh_entity_type_seen;
    CREATE POLICY rh_read ON rh_entity_type_seen FOR SELECT USING (
        (SELECT rh_scope_maintenance()) OR owner_user_id = (SELECT rh_scope_principal())
        OR (EXISTS (SELECT 1 FROM rh_topics t WHERE t.id = entity_id)
            AND EXISTS (SELECT 1 FROM rh_summaries s JOIN rh_conversations c ON c.id = s.conversation_id
                         WHERE s.id = summary_id AND c.visibility <> 'private')));

    INSERT INTO _rivetos_migrations (name) VALUES ('0088_fact_claim_order.sql');
END
$rivet$;
