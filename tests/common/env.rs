/// 测试专用：把进程级 `PIE_HOME` 改来改去的用例共用这一把锁（跨模块串行化，
/// 否则 `context` / `llm` 两边的测试并行跑会互相覆盖环境变量）。
pub static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 测试专用：改环境变量。
///
/// 2024 edition 起 `std::env::set_var` 是 `unsafe`（多线程下 `setenv` 本身不是线程安全的）——
/// 本仓改 env 的用例都持 [`ENV_LOCK`]，所以把那一层 unsafe 收在这里一处，调用点只写
/// `set_env("PIE_HOME", &dir)`。
pub fn set_env(key: &str, value: impl AsRef<std::ffi::OsStr>) {
    // SAFETY: 调用点都持有 `ENV_LOCK`（见上）
    unsafe { std::env::set_var(key, value) };
}

/// 测试专用：删环境变量，前置条件同 [`set_env`]。
pub fn unset_env(key: &str) {
    // SAFETY: 调用点都持有 `ENV_LOCK`（见 [`set_env`]）
    unsafe { std::env::remove_var(key) };
}
