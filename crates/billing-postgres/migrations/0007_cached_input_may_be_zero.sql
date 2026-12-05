ALTER TABLE model_prices DROP CONSTRAINT model_prices_cached_input_nanos_per_mtok_check;

ALTER TABLE model_prices ADD CONSTRAINT model_prices_cached_input_nonnegative CHECK (cached_input_nanos_per_mtok >= 0);
