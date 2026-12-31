-- This script belongs only to the isolated test fixture, never to SQLx migrations.
DO $$
BEGIN
    IF current_schema() !~ '^b[0-9]+_[0-9a-f]+$'
       OR EXISTS (TABLE balances) OR EXISTS (TABLE holds) OR EXISTS (TABLE entries)
       OR to_regclass('billing_refund_schema') IS NOT NULL THEN
        RAISE EXCEPTION 'requires an empty test wallet schema';
    END IF;
END $$;

CREATE TABLE b07_ownership (
    basis_id bigint PRIMARY KEY REFERENCES settlement_bases,
    channel text NOT NULL,
    owner_kind text NOT NULL CHECK(owner_kind IN ('self','third_party','unknown')),
    host_due bigint CHECK(host_due>=0),
    evidence text
);
CREATE TABLE b07_approvals (
    ticket text PRIMARY KEY CHECK(btrim(ticket)<>''),
    account text NOT NULL, request text NOT NULL, currency text NOT NULL CHECK(currency='usd'),
    basis_id bigint NOT NULL REFERENCES settlement_bases, amount bigint NOT NULL CHECK(amount>0),
    approver text NOT NULL CHECK(btrim(approver)<>''), reason text NOT NULL CHECK(btrim(reason)<>''),
    approved_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    FOREIGN KEY(account,request) REFERENCES holds
);
CREATE TABLE b07_receipts (
    ticket text PRIMARY KEY REFERENCES b07_approvals,
    account text NOT NULL, request text NOT NULL, currency text NOT NULL CHECK(currency='usd'),
    basis_id bigint UNIQUE NOT NULL REFERENCES b07_ownership,
    original_entry bigint UNIQUE NOT NULL REFERENCES entries,
    amount bigint NOT NULL CHECK(amount>0),
    at bigint NOT NULL DEFAULT floor(extract(epoch FROM clock_timestamp())*1000),
    UNIQUE(account,request)
);
CREATE TABLE b07_entries (
    ticket text NOT NULL REFERENCES b07_receipts,
    account_kind text NOT NULL, account_id text, direction text NOT NULL,
    currency text NOT NULL CHECK(currency='usd'), amount bigint NOT NULL CHECK(amount>0),
    at bigint NOT NULL, PRIMARY KEY(ticket,direction),
    CHECK((direction='debit' AND account_kind='revenue' AND account_id IS NULL)
       OR (direction='credit' AND account_kind='available' AND account_id IS NOT NULL))
);
DO $$
DECLARE tab text;
BEGIN
    FOREACH tab IN ARRAY ARRAY['b07_ownership','b07_approvals','b07_receipts','b07_entries'] LOOP
        EXECUTE format('CREATE TRIGGER b07_keep BEFORE UPDATE OR DELETE OR TRUNCATE ON %I
            FOR EACH STATEMENT EXECUTE FUNCTION burncloud_reject_ledger_mutation()',tab);
        EXECUTE format('ALTER TABLE %I ENABLE ALWAYS TRIGGER b07_keep',tab);
    END LOOP;
END $$;

-- Revenue lines lack an account. Resolve the anonymous leg by the unique basis
-- of the customer's held debit. Match all original legs, including any release.
CREATE VIEW b07_sources AS
SELECT h.account,h.request,h.currency,r.basis_id,r.id AS original_entry,
       r.amount AS charged,r.at AS settled_at,b.channel
FROM holds h JOIN (
    SELECT DISTINCT account_id,reference,basis_id FROM entries
    WHERE account_kind='held' AND direction='debit' AND basis_id IS NOT NULL
) debit ON debit.account_id=h.account AND debit.reference=h.request
JOIN entries r ON r.basis_id=debit.basis_id AND r.account_kind='revenue'
JOIN settlement_bases b ON b.id=r.basis_id
WHERE h.state='settled' AND h.currency='usd' AND h.account LIKE 'b07-test-%'
  AND r.amount BETWEEN 1 AND h.amount AND r.at>=h.created_at AND b.channel='b07-local'
  AND NOT EXISTS (
    WITH actual AS (
        SELECT reference_kind,reference,account_kind,account_id,entry_key,direction,currency,amount,at,basis_id
        FROM entries e WHERE e.basis_id=r.basis_id OR
          (e.reference_kind='request' AND e.reference=h.request AND e.account_id=h.account)
    ), expected AS (
        SELECT 'request',h.request,v.kind,v.holder,h.hold_key,v.side,h.currency,v.n,v.at,v.basis
        FROM (VALUES
            ('available',h.account,'debit',h.amount,h.created_at,NULL::bigint),
            ('held',h.account,'credit',h.amount,h.created_at,NULL),
            ('held',h.account,'debit',r.amount,r.at,r.basis_id),
            ('revenue',NULL,'credit',r.amount,r.at,r.basis_id),
            ('held',h.account,'debit',h.amount-r.amount,r.at,r.basis_id),
            ('available',h.account,'credit',h.amount-r.amount,r.at,r.basis_id)
        ) v(kind,holder,side,n,at,basis) WHERE v.n>0
    )
    (TABLE actual EXCEPT ALL TABLE expected) UNION ALL (TABLE expected EXCEPT ALL TABLE actual)
  );

CREATE VIEW b07_review AS
SELECT a.*,s.original_entry,s.charged,
       coalesce(o.channel=s.channel AND o.owner_kind='self' AND o.host_due=0
                AND btrim(o.evidence)<>'',false) AS host_verified
FROM b07_approvals a JOIN b07_sources s USING(account,request,currency,basis_id)
LEFT JOIN b07_ownership o ON o.basis_id=s.basis_id
WHERE a.amount<=s.charged AND s.settled_at<=extract(epoch FROM a.approved_at)*1000;

CREATE VIEW b07_expected AS
SELECT r.ticket,v.kind AS account_kind,v.holder AS account_id,v.side AS direction,
       r.currency,r.amount,r.at
FROM b07_receipts r CROSS JOIN LATERAL (VALUES
    ('revenue',NULL::text,'debit'), ('available',r.account,'credit')
) v(kind,holder,side);

CREATE VIEW b07_drift AS
WITH journal AS (
    SELECT account_id,currency,account_kind,direction,amount FROM entries
    UNION ALL SELECT account_id,currency,account_kind,direction,amount FROM b07_entries
), totals AS (
    SELECT account_id,currency,account_kind,
           sum(CASE direction WHEN 'credit' THEN amount::numeric ELSE -amount::numeric END) AS net
    FROM journal WHERE account_id IS NOT NULL GROUP BY account_id,currency,account_kind
)
SELECT b.account,b.currency
FROM balances b
LEFT JOIN totals a ON a.account_id=b.account AND a.currency=b.currency AND a.account_kind='available'
LEFT JOIN totals h ON h.account_id=b.account AND h.currency=b.currency AND h.account_kind='held'
WHERE b.available<>coalesce(a.net,0) OR b.held<>coalesce(h.net,0)
   OR b.deposited<>(SELECT coalesce(sum(c.amount),0) FROM credits c
                   WHERE c.account=b.account AND c.currency=b.currency);

CREATE VIEW b07_issues AS
WITH drift AS (
    (TABLE b07_entries EXCEPT ALL TABLE b07_expected)
    UNION ALL (TABLE b07_expected EXCEPT ALL TABLE b07_entries)
)
SELECT ticket,'entries' AS reason FROM drift
UNION SELECT r.ticket,'source' FROM b07_receipts r LEFT JOIN b07_review a
    USING(ticket,account,request,currency,basis_id,original_entry,amount)
WHERE a.ticket IS NULL OR NOT a.host_verified OR r.at<floor(extract(epoch FROM a.approved_at)*1000);

CREATE FUNCTION b07_reverse(t text, a text, req text, c text, n bigint) RETURNS text
LANGUAGE plpgsql SET search_path FROM CURRENT AS $$
DECLARE src b07_review;
BEGIN
    PERFORM 1 FROM b07_approvals
    WHERE ticket=t AND account=a AND request=req AND currency=c AND amount=n;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'approval mismatch' USING ERRCODE='22023';
    END IF;
    PERFORM 1 FROM balances WHERE account=a AND currency=c FOR UPDATE;
    IF NOT FOUND OR EXISTS(SELECT FROM b07_drift WHERE account=a AND currency=c) THEN
        RAISE EXCEPTION 'wallet mismatch' USING ERRCODE='23514';
    END IF;
    SELECT * INTO src FROM b07_review WHERE ticket=t;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'unverified source or excess amount' USING ERRCODE='23514';
    END IF;
    IF NOT src.host_verified THEN
        RAISE EXCEPTION 'host liability unresolved' USING ERRCODE='42501';
    END IF;
    IF EXISTS(SELECT FROM b07_issues WHERE ticket=t) THEN
        RAISE EXCEPTION 'prior receipt mismatch' USING ERRCODE='23514';
    END IF;
    IF EXISTS(SELECT FROM b07_receipts WHERE ticket=t AND account=a AND request=req
              AND basis_id=src.basis_id AND original_entry=src.original_entry AND currency=c AND amount=n) THEN
        RETURN 'replayed';
    END IF;
    INSERT INTO b07_receipts(ticket,account,request,currency,basis_id,original_entry,amount)
        VALUES(t,a,req,c,src.basis_id,src.original_entry,n);
    INSERT INTO b07_entries SELECT * FROM b07_expected WHERE ticket=t;
    UPDATE balances SET available=available+n WHERE account=a AND currency=c;
    IF EXISTS(SELECT FROM b07_drift WHERE account=a AND currency=c)
       OR EXISTS(SELECT FROM b07_issues WHERE ticket=t) THEN
        RAISE EXCEPTION 'reversal imbalance' USING ERRCODE='23514';
    END IF;
    RETURN 'applied';
END $$;
