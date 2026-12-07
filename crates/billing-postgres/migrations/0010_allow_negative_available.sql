ALTER TABLE balances DROP CONSTRAINT balances_available_check;

ALTER TABLE balances ADD CONSTRAINT balances_available_check CHECK (
    (currency = 'usd' AND available >= -5000000000)
    OR (currency <> 'usd' AND available >= 0)
);
