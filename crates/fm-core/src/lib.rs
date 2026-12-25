// ═══════════════════════════════════════════════════════════════════════════════
// fm-core：与 UI 无关的核心层
//
// 数据模型、采集源接入、搜索/详情编排、本地 SQLite 存储、播放决策与诊断
// 都放在这里；Tauri 命令层（src-tauri）只做参数转换与事件转发。
// 这样核心逻辑可以被单元测试直接覆盖，也可以复用到未来的移动端 / Web 端。
// ═══════════════════════════════════════════════════════════════════════════════

pub mod categories;
pub mod client;
pub mod danmaku;
pub mod danmaku_match;
pub mod detail;
pub mod diagnostics;
pub mod mapping;
pub mod models;
pub mod m3u8;
pub mod net;
pub mod parser;
pub mod playback;
pub mod quality;
pub mod search;
pub mod source_handlers;
pub mod sources;
pub mod storage;
