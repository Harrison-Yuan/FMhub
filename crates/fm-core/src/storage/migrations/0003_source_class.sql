-- v3：按源持久化分类表（class 接口拿到的 type_id / type_name / type_pid）
--
-- 采集站的分类 id 各家自定义，且片子只挂在叶子分类上，只能用每个源自己的 id 查。
-- 而 class 接口最容易超时：个别死源会把「一次性拉全部源」拖成整批失败，
-- 分类浏览随即退回猜标准 id，页面变成 0 资源。存进本地库后，
-- 冷启动也能立刻用上上次学到的映射，新学到的按源覆盖。
CREATE TABLE IF NOT EXISTS source_class (
    source_url TEXT NOT NULL,
    type_id    INTEGER NOT NULL,
    type_name  TEXT NOT NULL,
    type_pid   INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (source_url, type_id)
);

CREATE INDEX IF NOT EXISTS idx_source_class_url ON source_class (source_url);
