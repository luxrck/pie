//! `hub` 的存储：redb（纯 Rust 嵌入式 KV，MVCC）。
//!
//! 为什么不是 SQLite：`rusqlite` 是 C 依赖；redb 零 C 依赖、单文件、ACID。
//!
//! ⚠ **redb 5 不支持多进程同时打开**：`Database` 一打开就持有整文件的排他锁，直到 `drop`。
//! 所以“几个 pie 进程共用一个黑板”靠的是**开-用-关**（每次工具调用一次）+ 短重试把持锁窗口
//! 压到毫秒级，**不是**共享句柄。见 `open`。
//!
//! 两张表（键/值都是 UTF-8 字符串，值是 JSON 文本 —— 结构留在调用方，库里只当账本）：
//!
//! | 表 | 键 | 值 | 用途 |
//! | --- | --- | --- | --- |
//! | `board` | key | `{"v","by","ts","tags","seq"}` | 共享事实（upsert，每条带单调 `seq`） |
//! | `meta` | `board_seq` | 下一个序号 | 自增（`seq` 的来源） |
//!
//! 老库里可能还留着 `announce` / `cursor` 两张表（那个工具已经删了）：不读不写，
//! redb 不会因为它们存在而报错。

use std::path::{Path, PathBuf};
use std::time::Duration;

use redb::{Database, ReadableTable, TableDefinition};

use crate::tools::core::Ctx;

pub(crate) const BOARD: TableDefinition<&str, &str> = TableDefinition::new("board");
pub(crate) const META: TableDefinition<&str, u64> = TableDefinition::new("meta");

/// 黑板序号的键（`meta` 表里唯一一条）。
///
/// 每条 `board` 写入（含 upsert 同 key）都从这里取一个新号 → 调用方拿
/// `list since=<上次的号>` 就能问“**变了什么**”，不必再单独存一张事件表。
pub(crate) const BOARD_SEQ: &str = "board_seq";

/// 库文件：**作用域根的 `hub.db`**（`<ws>/.pie/hub.db`；没有 workspace 时按作用域根规则），
/// 可用私有参数 `_db` 覆盖。
///
/// 为什么是作用域根而不是 cwd：黑板是**这批任务**的共享事实，跟着项目走 —— 在仓库的任意子目录
/// 跑 pie、包括它 spawn 出来的 subagent，都共用同一块黑板（以前按 cwd 算，子目录里就成了另一份）。
pub(crate) fn path_of(ctx: &Ctx, explicit: Option<&Path>) -> PathBuf {
    explicit
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path_in(&ctx.storage.root))
}

/// 作用域根 → 库文件（TUI 没有 `Ctx`：`/task` 的 `status` 列要读它）。
pub(crate) fn path_in(scope_root: &Path) -> PathBuf {
    scope_root.join("hub.db")
}

/// 打开（没有就建）并确保两张表存在。**没有缓存** —— 拿到就用，函数结束 `drop` 时释放文件锁。
///
/// ⚠ 这一版修的是一个真 bug。以前按路径缓存 `Arc<Database>`，注释还写着“官方声明支持多进程访问”
/// —— **那是错的**：redb 5 的 `Database` 一打开就持有整文件的排他锁，直到 `drop`（见 redb 的
/// `Database` 文档：“Dropping the Database ... the file lock is released”）。于是哪个进程先开过，
/// 就占着锁直到退出 —— 十个 subagent 里只有先开的那个能用黑板，其余全程
/// `Database already open. Cannot acquire lock.`（2026-12-05 实测：10 个里 6 个写进、4 个一次都没成）。
///
/// 现在：**一次工具调用 = 一次开-关**，持锁窗口压到毫秒级，冲突用短重试兜住。
/// 语义仍是**单写者**（redb 的模型），但不再有人占着锁到进程退出。
pub(crate) fn open(path: &Path) -> Result<Database, String> {
    /// 重试次数 × 间隔 ≈ 最多等 1s。黑板操作都是毫秒级，正常一次就过。
    const TRIES: usize = 40;
    const WAIT: Duration = Duration::from_millis(25);

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("hub 目录建不出来 {}: {e}", dir.display()))?;
    }
    let mut last = String::new();
    for attempt in 0..TRIES {
        match Database::create(path) {
            Ok(db) => {
                ensure_tables(&db)?;
                return Ok(db);
            }
            Err(e) => {
                let msg = e.to_string();
                if !msg.contains("already open") {
                    return Err(format!("打开 hub {} 失败: {e}", path.display()));
                }
                last = msg;
                if attempt + 1 < TRIES {
                    std::thread::sleep(WAIT);
                }
            }
        }
    }
    Err(format!(
        "黑板正被别的进程占用（重试 {} 次仍未拿到锁）：{last}",
        TRIES
    ))
}

/// 建表（幂等）：写事务里 `open_table` 不存在就建，空事务 commit 也不产生垃圾页。
fn ensure_tables(db: &Database) -> Result<(), String> {
    let txn = db
        .begin_write()
        .map_err(|e| format!("hub 写事务失败: {e}"))?;
    {
        txn.open_table(BOARD)
            .map_err(|e| format!("hub 建表失败（board）: {e}"))?;
        txn.open_table(META)
            .map_err(|e| format!("hub 建表失败（meta）: {e}"))?;
    }
    txn.commit().map_err(|e| format!("hub 建表提交失败: {e}"))
}

/// 毫秒时间戳（只用于展示与排序，不要求单调）。
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 取下一个黑板序号（在**写事务内**调用，否则并发下会重号）。
///
/// 老库（这个工具加 `seq` 之前建的）里没有这条键 → 从 `1` 开始；那些老条目没有 `seq`，
/// 一律当 `0`：`list since=0` 不会回它们（它们是“旧的”），但 `list`（不带 `since`）照样能看到。
pub(crate) fn next_board_seq(txn: &redb::WriteTransaction) -> Result<u64, String> {
    let mut meta = txn
        .open_table(META)
        .map_err(|e| format!("hub meta 表打不开: {e}"))?;
    let next = meta
        .get(BOARD_SEQ)
        .map_err(|e| format!("hub meta 读失败: {e}"))?
        .map(|v| v.value())
        .unwrap_or(1);
    meta.insert(BOARD_SEQ, next + 1)
        .map_err(|e| format!("hub meta 写失败: {e}"))?;
    Ok(next)
}
