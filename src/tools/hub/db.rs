//! `hub` 的存储：redb（纯 Rust 嵌入式 KV，MVCC + 多进程访问）。
//!
//! 为什么不是 SQLite：`rusqlite` 是 C 依赖；redb 零 C 依赖、单文件、ACID，而且官方明确
//! 支持「多进程访问同一个库（单写或多写）」，正好覆盖「几个 pie 进程共用一个黑板」。
//!
//! 四张表（键/值都是 UTF-8 字符串，值是 JSON 文本 —— 结构留在调用方，库里只当账本）：
//!
//! | 表 | 键 | 值 | 用途 |
//! | --- | --- | --- | --- |
//! | `board` | key | `{"v","by","ts","tags"}` | 共享事实（upsert） |
//! | `announce` | 自增序号 | `{"topic","text","from","ts"}` | 公告（append） |
//! | `cursor` | `<agent>:<feed>` | 已读序号 | 每个 agent 自己的读进度 |
//! | `meta` | `announce_seq` | 下一个序号 | 自增 |

use std::path::{Path, PathBuf};

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};

use crate::tools::core::Ctx;

pub(crate) const BOARD: TableDefinition<&str, &str> = TableDefinition::new("board");
pub(crate) const ANNOUNCE: TableDefinition<u64, &str> = TableDefinition::new("announce");
pub(crate) const CURSOR: TableDefinition<&str, u64> = TableDefinition::new("cursor");
pub(crate) const META: TableDefinition<&str, u64> = TableDefinition::new("meta");

/// 公告序号的键（`meta` 表里唯一一条）。
pub(crate) const ANNOUNCE_SEQ: &str = "announce_seq";

/// 库文件：`<cwd>/.pie/hub.db`，可用私有参数 `_db` 覆盖。
///
/// 放 `cwd` 而不是数据根：黑板是**这批任务**的共享事实，跟着项目走（而且 `.pie/` 能进 git，
/// agent 写进去的“知识”因此可被 review）。
pub(crate) fn path_of(ctx: &Ctx, explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(|| ctx.session.cwd.join(".pie").join("hub.db"))
}

/// 进程内缓存：**同一个库文件在一个进程里只能有一个 `Database`**。
///
/// redb 5.0 在**同进程**第二次 `create` 同一路径会直接报 `Database already open`（进程内的
/// 锁表，不是文件锁）；而工具是可以并行调用的（`parallel_tools` 默认开），所以必须复用。
/// 跨进程不需要我们管：redb 自己用文件锁协调（官方声明支持多进程访问，含多写者）。
static CACHE: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, std::sync::Arc<Database>>>,
> = std::sync::OnceLock::new();

/// 打开（没有就建）并**确保四张表存在**；同进程内按路径复用同一个句柄。
///
/// 每次工具调用都走这里：进程内是 `Arc` 克隆（零成本），跨进程靠 redb 自己的锁。
pub(crate) fn open(path: &Path) -> Result<std::sync::Arc<Database>, String> {
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(db) = map.get(path) {
        return Ok(std::sync::Arc::clone(db));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("hub 目录建不出来 {}: {e}", dir.display()))?;
    }
    let db =
        Database::create(path).map_err(|e| format!("打开 hub {} 失败: {e}", path.display()))?;
    // 建表是幂等的：写事务里 `open_table` 不存在就建。空事务 commit 也不会产生垃圾页。
    let txn = db
        .begin_write()
        .map_err(|e| format!("hub 写事务失败: {e}"))?;
    {
        // 四张表的 key/value 类型各不相同，不能放同一个数组里循环。
        txn.open_table(BOARD)
            .map_err(|e| format!("hub 建表失败（board）: {e}"))?;
        txn.open_table(ANNOUNCE)
            .map_err(|e| format!("hub 建表失败（announce）: {e}"))?;
        txn.open_table(CURSOR)
            .map_err(|e| format!("hub 建表失败（cursor）: {e}"))?;
        txn.open_table(META)
            .map_err(|e| format!("hub 建表失败（meta）: {e}"))?;
    }
    txn.commit().map_err(|e| format!("hub 建表提交失败: {e}"))?;
    let db = std::sync::Arc::new(db);
    map.insert(path.to_path_buf(), std::sync::Arc::clone(&db));
    Ok(db)
}

/// 毫秒时间戳（只用于展示与排序，不要求单调）。
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 读一条 `cursor`（没读过就是 `0`）。
pub(crate) fn read_cursor(db: &Database, who: &str, feed: &str) -> Result<u64, String> {
    let key = format!("{who}:{feed}");
    let txn = db
        .begin_read()
        .map_err(|e| format!("hub 读事务失败: {e}"))?;
    let table = txn
        .open_table(CURSOR)
        .map_err(|e| format!("hub cursor 表打不开: {e}"))?;
    Ok(table
        .get(key.as_str())
        .map_err(|e| format!("hub cursor 读失败: {e}"))?
        .map(|v| v.value())
        .unwrap_or(0))
}

/// 写一条 `cursor`。
pub(crate) fn write_cursor(db: &Database, who: &str, feed: &str, pos: u64) -> Result<(), String> {
    let key = format!("{who}:{feed}");
    let txn = db
        .begin_write()
        .map_err(|e| format!("hub 写事务失败: {e}"))?;
    {
        let mut table = txn
            .open_table(CURSOR)
            .map_err(|e| format!("hub cursor 表打不开: {e}"))?;
        table
            .insert(key.as_str(), pos)
            .map_err(|e| format!("hub cursor 写失败: {e}"))?;
    }
    txn.commit()
        .map_err(|e| format!("hub cursor 提交失败: {e}"))
}

/// 拿下一个公告序号（在**写事务内**调用，否则并发下会重号）。
pub(crate) fn next_announce_seq(txn: &redb::WriteTransaction) -> Result<u64, String> {
    let mut meta = txn
        .open_table(META)
        .map_err(|e| format!("hub meta 表打不开: {e}"))?;
    let next = meta
        .get(ANNOUNCE_SEQ)
        .map_err(|e| format!("hub meta 读失败: {e}"))?
        .map(|v| v.value())
        .unwrap_or(1);
    meta.insert(ANNOUNCE_SEQ, next + 1)
        .map_err(|e| format!("hub meta 写失败: {e}"))?;
    Ok(next)
}
