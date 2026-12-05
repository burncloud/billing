CREATE INDEX entries_held_debit_by_account ON entries (account_id, at DESC, id DESC)
WHERE account_kind = 'held' AND direction = 'debit' AND reference_kind = 'request';

CREATE INDEX entries_request_by_account ON entries (account_id, reference)
WHERE reference_kind = 'request';

CREATE INDEX entries_credit_by_account ON entries (account_id, at DESC, id DESC)
WHERE account_kind = 'available' AND reference_kind = 'credit';
