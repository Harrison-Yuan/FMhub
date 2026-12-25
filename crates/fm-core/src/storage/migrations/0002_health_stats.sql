-- v2：源健康不再只有「连失败几次」
--
-- 判定逻辑搬到了 fm_media::health::HealthTracker（延迟 EWMA、连续失败冷却、
-- 出片率），它需要一份可持久化快照才能跨重启保住观测。整份快照按 JSON 存，
-- 以后追踪器加指标不必再改表结构。
ALTER TABLE source_health ADD COLUMN stats TEXT NOT NULL DEFAULT '';
