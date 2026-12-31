-- Local acceptance fixture only. Monetary units are CNY fen and USD cents.
DO $$
BEGIN
    IF current_schema() !~ '^b[0-9]+_[0-9a-f]+$'
       OR NOT EXISTS (SELECT FROM console_stripe_payments WHERE session_id='cs_test_123') THEN
        RAISE EXCEPTION 'requires synthetic payment in test schema';
    END IF;
END $$;

CREATE TABLE fx_gate (
    at bigint PRIMARY KEY, enabled boolean NOT NULL, reason text NOT NULL
);
CREATE TABLE fx_quotes (
    id text PRIMARY KEY, source text NOT NULL, observed bigint NOT NULL,
    expires bigint NOT NULL CHECK(expires>observed),
    fen_per_usd bigint NOT NULL CHECK(fen_per_usd>0)
);
CREATE TABLE fx_payments (
    payment text PRIMARY KEY, account text NOT NULL,
    currency text NOT NULL CHECK(currency='cny'), fen bigint NOT NULL CHECK(fen>0),
    original_quote text NOT NULL REFERENCES fx_quotes
);
CREATE TABLE fx_actions (
    payment text NOT NULL REFERENCES fx_payments, ref text NOT NULL,
    action text NOT NULL CHECK(action IN ('start','stop','reserve','returned')),
    fen bigint NOT NULL CHECK(fen>=0), at bigint NOT NULL,
    quote text REFERENCES fx_quotes, net_cents bigint CHECK(net_cents>=0),
    PRIMARY KEY(payment,ref,action)
);
CREATE TABLE fx_legs (
    payment text NOT NULL, ref text NOT NULL, action text NOT NULL,
    bucket text NOT NULL CHECK(bucket IN ('available','held','spent','pending','refunded')),
    delta bigint NOT NULL, PRIMARY KEY(payment,ref,action,bucket),
    FOREIGN KEY(payment,ref,action) REFERENCES fx_actions
);
DO $$
DECLARE tab text;
BEGIN
    FOREACH tab IN ARRAY ARRAY['fx_gate','fx_quotes','fx_payments','fx_actions','fx_legs'] LOOP
        EXECUTE format('CREATE TRIGGER keep_history BEFORE UPDATE OR DELETE OR TRUNCATE ON %I
            FOR EACH STATEMENT EXECUTE FUNCTION burncloud_reject_ledger_mutation()',tab);
    END LOOP;
END $$;

INSERT INTO fx_gate VALUES (10,false,'baseline');
INSERT INTO fx_quotes VALUES ('q1','local-fixture',10,20,720),('q2','local-fixture',20,50,750);
INSERT INTO fx_payments VALUES ('origin','alice','cny',10000,'q1');

CREATE VIEW fx_balances AS
SELECT p.payment,p.currency,p.fen,
       (p.fen+coalesce(sum(delta) FILTER(WHERE bucket='available'),0))::bigint AS available,
       coalesce(sum(delta) FILTER(WHERE bucket='held'),0)::bigint AS held,
       coalesce(sum(delta) FILTER(WHERE bucket='spent'),0)::bigint AS spent,
       coalesce(sum(delta) FILTER(WHERE bucket='pending'),0)::bigint AS pending,
       coalesce(sum(delta) FILTER(WHERE bucket='refunded'),0)::bigint AS refunded
FROM fx_payments p LEFT JOIN fx_legs USING(payment) GROUP BY p.payment;

CREATE VIEW fx_reconciliation AS
SELECT p.payment,p.account,p.currency,a.ref,a.fen,p.original_quote,a.quote,
       book,expected,a.net_cents,expected-book AS fx_cents,expected-a.net_cents AS unmatched_cents
FROM fx_actions a JOIN fx_payments p USING(payment)
JOIN fx_quotes old_rate ON old_rate.id=p.original_quote
JOIN fx_quotes new_rate ON new_rate.id=a.quote
CROSS JOIN LATERAL (SELECT round(a.fen::numeric*100/old_rate.fen_per_usd)::bigint AS book,
                          round(a.fen::numeric*100/new_rate.fen_per_usd)::bigint AS expected) v
WHERE a.action='returned';

CREATE FUNCTION fx_post(
    pay text, item text, op text, amount bigint, ts bigint, rate text, net bigint
) RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE
    balances fx_balances;
    prior fx_actions;
    debit text;
    credit text;
    taken bigint := amount;
BEGIN
    PERFORM FROM fx_payments WHERE payment=pay FOR UPDATE;
    IF NOT FOUND OR amount<0 OR (amount=0 AND op<>'stop') THEN RETURN false; END IF;
    SELECT * INTO prior FROM fx_actions WHERE payment=pay AND ref=item AND action=op;
    IF FOUND THEN
        RETURN (prior.fen,prior.quote,prior.net_cents) IS NOT DISTINCT FROM (amount,rate,net);
    END IF;
    IF op IN ('start','returned') THEN
        IF NOT EXISTS(SELECT FROM fx_quotes WHERE id=rate AND ts>=observed AND ts<expires)
        THEN RETURN false; END IF;
    ELSIF rate IS NOT NULL THEN RETURN false; END IF;
    IF (op='returned')<>(net IS NOT NULL) THEN RETURN false; END IF;

    SELECT * INTO balances FROM fx_balances WHERE payment=pay;
    IF op IN ('start','reserve') THEN
        IF amount>balances.available OR EXISTS(
            SELECT FROM fx_actions WHERE payment=pay AND ref=item
        ) THEN RETURN false; END IF;
        IF op='start' THEN
            IF NOT coalesce((SELECT enabled AND ts>=at FROM fx_gate ORDER BY at DESC LIMIT 1),false)
            THEN RETURN false; END IF;
            credit:='held';
        ELSE
            IF amount>balances.fen-balances.pending-balances.refunded THEN RETURN false; END IF;
            credit:='pending';
        END IF;
        debit:='available';
    ELSIF op IN ('stop','returned') THEN
        SELECT * INTO prior FROM fx_actions WHERE payment=pay AND ref=item AND at<=ts
            AND action=CASE WHEN op='stop' THEN 'start' ELSE 'reserve' END;
        IF NOT FOUND OR amount>prior.fen THEN RETURN false; END IF;
        IF op='stop' THEN
            debit:='held'; credit:='spent'; taken:=prior.fen;
        ELSE
            IF amount<>prior.fen THEN RETURN false; END IF;
            debit:='pending'; credit:='refunded';
        END IF;
    ELSE RETURN false; END IF;
    INSERT INTO fx_actions VALUES(pay,item,op,amount,ts,rate,net);
    INSERT INTO fx_legs VALUES(pay,item,op,debit,-taken),(pay,item,op,credit,amount);
    IF taken>amount THEN
        INSERT INTO fx_legs VALUES(pay,item,op,'available',taken-amount);
    END IF;
    RETURN true;
END $$;
