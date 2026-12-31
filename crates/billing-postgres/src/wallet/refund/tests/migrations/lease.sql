DO $$
BEGIN
    IF current_schema() !~ '^b[0-9]+_[0-9a-f]+$' THEN
        RAISE EXCEPTION 'requires a local test schema';
    END IF;
END $$;

CREATE TABLE relay_instance_lease (
    id smallint PRIMARY KEY CHECK (id=1),
    holder text NOT NULL, app_name text NOT NULL, expires_at timestamptz NOT NULL
);
INSERT INTO relay_instance_lease
VALUES (1,'owner-internal','b08-writer',clock_timestamp()+interval '5 minutes');

CREATE FUNCTION relay_enforce_instance_lease() RETURNS trigger
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
BEGIN
    IF NOT EXISTS (
        SELECT FROM relay_instance_lease WHERE id=1
        AND app_name=current_setting('application_name',true)
        AND expires_at>clock_timestamp() FOR SHARE
    ) THEN RAISE EXCEPTION 'instance lease lost' USING ERRCODE='P0001'; END IF;
    RETURN NULL;
END
$$;
DO $$
DECLARE tab text;
BEGIN
    FOREACH tab IN ARRAY ARRAY['balances','billing_refund_orders','billing_refund_results',
                              'billing_refund_entries','billing_refund_events'] LOOP
        EXECUTE format('CREATE CONSTRAINT TRIGGER refund_lease AFTER INSERT OR UPDATE OR DELETE ON %I
            DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION relay_enforce_instance_lease()',tab);
    END LOOP;
END
$$;

CREATE VIEW b08_customer_refund AS
SELECT account,payment_id,refund_id,currency,amount,opened_at,status,resolved_at
FROM billing_refund_status WHERE NOT EXISTS(
    SELECT FROM billing_refund_issues i
    WHERE i.refund_id=billing_refund_status.refund_id AND i.reason<>'overdue'
);
