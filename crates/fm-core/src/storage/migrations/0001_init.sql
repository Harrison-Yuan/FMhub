-- 0001: 初始 schema
-- 说明：版本号由 PRAGMA user_version 管理，后续新增迁移请追加 0002_xxx.sql 并登记到 MIGRATIONS。

CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS watch_progress (
    title      TEXT NOT NULL,
    episode    TEXT NOT NULL,
    seconds    REAL NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (title, episode)
);

CREATE TABLE IF NOT EXISTS recent_views (
    api_url     TEXT NOT NULL,
    video_id    TEXT NOT NULL,
    title       TEXT NOT NULL,
    poster      TEXT NOT NULL DEFAULT '',
    source_name TEXT NOT NULL DEFAULT '',
    episode     TEXT NOT NULL DEFAULT '',
    watched_at  INTEGER NOT NULL,
    PRIMARY KEY (api_url, video_id)
);
CREATE INDEX IF NOT EXISTS idx_recent_watched ON recent_views(watched_at DESC);

CREATE TABLE IF NOT EXISTS favorites (
    api_url     TEXT NOT NULL,
    video_id    TEXT NOT NULL,
    title       TEXT NOT NULL,
    poster      TEXT NOT NULL DEFAULT '',
    source_name TEXT NOT NULL DEFAULT '',
    added_at    INTEGER NOT NULL,
    PRIMARY KEY (api_url, video_id)
);
CREATE INDEX IF NOT EXISTS idx_favorites_added ON favorites(added_at DESC);

CREATE TABLE IF NOT EXISTS catalog (
    source_url  TEXT NOT NULL,
    video_id    TEXT NOT NULL,
    source_name TEXT NOT NULL,
    title       TEXT NOT NULL,
    norm_title  TEXT NOT NULL,
    poster      TEXT NOT NULL DEFAULT '',
    remark      TEXT NOT NULL DEFAULT '',
    year        TEXT NOT NULL DEFAULT '',
    area        TEXT NOT NULL DEFAULT '',
    hits        INTEGER NOT NULL DEFAULT 0,
    score       REAL NOT NULL DEFAULT 0,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (source_url, video_id)
);
CREATE INDEX IF NOT EXISTS idx_catalog_norm ON catalog(norm_title);
CREATE INDEX IF NOT EXISTS idx_catalog_updated ON catalog(updated_at DESC);

CREATE TABLE IF NOT EXISTS sources (
    url        TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL DEFAULT 'cms',
    builtin    INTEGER NOT NULL DEFAULT 0,
    enabled    INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tvbox_configs (
    url        TEXT PRIMARY KEY,
    builtin    INTEGER NOT NULL DEFAULT 0,
    enabled    INTEGER NOT NULL DEFAULT 1,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS source_health (
    url        TEXT PRIMARY KEY,
    fail_count INTEGER NOT NULL DEFAULT 0,
    via_proxy  INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS danmaku_cache (
    cache_key  TEXT PRIMARY KEY,
    data       TEXT NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS park_state (
    source_key TEXT PRIMARY KEY,
    data       TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
