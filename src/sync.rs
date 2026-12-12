//! **锁毒化不当失败**：哪一处 panic 了，不该让整个进程跟着崩。
//!
//! `Mutex::lock()` / `RwLock::{read,write}()` 在持锁线程 panic 之后会返回 `PoisonError`。
//! 本仓的策略一直是“**照样用**”：毒化只说明某处 panic 过，数据本身通常仍然可用，而真坏了
//! 也轮不到取锁这一行来补救。所以全仓 140+ 处都是同一句
//!
//! ```ignore
//! x.lock().unwrap_or_else(|e| e.into_inner())
//! ```
//!
//! 收在这里：`x.lock_ok()` / `x.read_ok()` / `x.write_ok()`。新代码请直接用它们——
//! 那句样板除了噪音之外，还会让人误以为“毒化在这儿被处理了”，其实只是忽略了。
//!
//! ⚠ 这是**进程内**共享状态的语境，不是“数据库锁/文件锁”那种要判活的锁
//! （`.running` 租约、redb、`try_lock` 那些**不要**套进来：它们失败是有语义的）。

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// `Mutex` 的“拿了就用”版本：**忽略毒化**。
pub(crate) trait LockExt<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T>;
}

impl<T> LockExt<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `RwLock` 的读侧：**忽略毒化**。
pub(crate) trait ReadExt<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T>;
}

impl<T> ReadExt<T> for RwLock<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| e.into_inner())
    }
}

/// `RwLock` 的写侧：**忽略毒化**。
pub(crate) trait WriteExt<T> {
    fn write_ok(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T> WriteExt<T> for RwLock<T> {
    fn write_ok(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| e.into_inner())
    }
}
