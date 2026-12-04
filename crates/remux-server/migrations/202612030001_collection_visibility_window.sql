-- Seasonal visibility windows for collections: a collection row may carry a
-- yearly recurring month-day window ("MM-DD") during which it appears in
-- browse listings. NULL on either column means no window (always visible).
-- A start later than the end wraps the New Year (e.g. 11-20 -> 01-06 for a
-- Christmas library). Enforcement lives in the listing query path; the
-- columns are inert for every non-collection row.
ALTER TABLE media ADD COLUMN collection_window_start_md TEXT;
ALTER TABLE media ADD COLUMN collection_window_end_md TEXT;
