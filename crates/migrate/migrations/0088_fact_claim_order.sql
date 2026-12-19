DO $rivet$
BEGIN
    IF EXISTS (SELECT 1 FROM _rivetos_migrations WHERE name = '0088_fact_claim_order.sql') THEN
        RETURN;
    END IF;
    PERFORM set_config('rh.maintenance', 'on', true);

    CREATE INDEX IF NOT EXISTS rh_entity_fact_claims_order
        ON rh_entity_fact_claims (fact_id, at DESC, recorded_at DESC, id DESC);
    CREATE INDEX IF NOT EXISTS rh_entity_fact_claims_yours
        ON rh_entity_fact_claims (fact_id, at DESC, recorded_at DESC, id DESC)
        WHERE actor = 'you';
    DROP INDEX IF EXISTS rh_entity_fact_claims_fact;

    INSERT INTO _rivetos_migrations (name) VALUES ('0088_fact_claim_order.sql');
END
$rivet$;
