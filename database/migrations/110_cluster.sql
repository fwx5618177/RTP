-- Administrative intent only. The trusted connector address list remains local.
CREATE TABLE media_drain (
    address text PRIMARY KEY,
    started_at timestamptz NOT NULL DEFAULT now()
);
