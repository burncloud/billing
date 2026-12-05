CREATE INDEX entries_revenue_by_hold ON entries (reference, entry_key)
WHERE account_kind = 'revenue' AND reference_kind = 'request';

CREATE INDEX entries_credit_by_account ON entries (account_id, at DESC, id DESC)
WHERE account_kind = 'available' AND reference_kind = 'credit';
