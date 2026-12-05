CREATE TABLE settlement_bases (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    channel TEXT NOT NULL,
    model TEXT NOT NULL,
    price_version TEXT NOT NULL,
    cost_input_currency TEXT NOT NULL CHECK (cost_input_currency IN ('usd', 'cny')),
    cost_input BIGINT NOT NULL CHECK (cost_input >= 0),
    cost_cached_input_currency TEXT NOT NULL CHECK (cost_cached_input_currency IN ('usd', 'cny')),
    cost_cached_input BIGINT NOT NULL CHECK (cost_cached_input >= 0),
    cost_output_currency TEXT NOT NULL CHECK (cost_output_currency IN ('usd', 'cny')),
    cost_output BIGINT NOT NULL CHECK (cost_output >= 0),
    selling_input_currency TEXT NOT NULL CHECK (selling_input_currency IN ('usd', 'cny')),
    selling_input BIGINT NOT NULL CHECK (selling_input >= 0),
    selling_cached_input_currency TEXT NOT NULL CHECK (selling_cached_input_currency IN ('usd', 'cny')),
    selling_cached_input BIGINT NOT NULL CHECK (selling_cached_input >= 0),
    selling_output_currency TEXT NOT NULL CHECK (selling_output_currency IN ('usd', 'cny')),
    selling_output BIGINT NOT NULL CHECK (selling_output >= 0),
    customer TEXT NOT NULL CHECK (customer IN ('cheapest', 'stable', 'quality')),
    at BIGINT NOT NULL CHECK (at >= 0)
);

ALTER TABLE entries ADD COLUMN basis_id BIGINT NULL REFERENCES settlement_bases (id);
