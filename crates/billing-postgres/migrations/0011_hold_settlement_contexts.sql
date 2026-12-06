CREATE TABLE hold_settlement_contexts (
    account TEXT NOT NULL,
    request TEXT NOT NULL,
    basis_id BIGINT NOT NULL REFERENCES settlement_bases (id),
    resolved_currency TEXT NULL CHECK (resolved_currency = 'usd'),
    resolved_amount BIGINT NULL CHECK (resolved_amount >= 0),
    PRIMARY KEY (account, request),
    FOREIGN KEY (account, request) REFERENCES holds (account, request),
    CHECK ((resolved_currency IS NULL) = (resolved_amount IS NULL))
);
