CREATE TABLE foreground_app_spans (
    pc_id TEXT NOT NULL,
    id TEXT NOT NULL,
    app TEXT NOT NULL,
    start_ms INTEGER NOT NULL,
    end_ms INTEGER NOT NULL CHECK (end_ms > start_ms),
    PRIMARY KEY (pc_id, id)
) WITHOUT ROWID;
CREATE INDEX foreground_app_spans_start ON foreground_app_spans(start_ms);
CREATE INDEX foreground_app_spans_pc_start ON foreground_app_spans(pc_id, start_ms);
CREATE INDEX foreground_app_spans_end ON foreground_app_spans(end_ms);

CREATE TABLE foreground_app_daily (
    day TEXT NOT NULL,
    pc_id TEXT NOT NULL,
    app TEXT NOT NULL,
    duration_ms INTEGER NOT NULL CHECK (duration_ms > 0),
    PRIMARY KEY (day, pc_id, app)
) WITHOUT ROWID;
CREATE INDEX foreground_app_daily_pc_day ON foreground_app_daily(pc_id, day);
