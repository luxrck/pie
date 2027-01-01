//! 一个目录混装 bin 工具和 WIT 组件。组件只加载一次，操作和监听器一起合并。
use std::path::{Path, PathBuf};

use crate::sync::LockExt;

/// 同一条告警只打一次（进程级）。
///
/// 配置重载、/ext 和启动扫描可能遇到同一条错误。
#[cfg_attr(not(feature = "wasm"), allow(dead_code))]
fn warn_once(path: &Path, msg: String) {
    static SEEN: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()));
    let fresh = seen.lock_ok().insert(path.to_path_buf());
    if fresh {
        crate::notice::warn(msg);
    }
}

/// 目录里一个**可加载单元**。
#[derive(Debug, Clone)]
pub struct Artefact {
    pub path: PathBuf,
    #[cfg(feature = "wasm")]
    registry: Option<crate::Registry>,
    /// 有操作声明
    pub tool: bool,
    /// 有事件监听器
    pub events: bool,
    /// 是 native 可执行文件（bin 工具，`docs/tool-contract.md`）
    pub bin: bool,
}

impl Artefact {
    /// 给日志 / `/ext` 用的一行描述。
    pub fn kind(&self) -> &'static str {
        match (self.bin, self.tool, self.events) {
            (true, _, _) => "bin",
            (false, true, true) => "tool+events",
            (false, true, false) => "tool",
            (false, false, true) => "events",
            (false, false, false) => "?",
        }
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }
}

/// 扫一遍扩展目录，按 artifact 自己声明的能力分类。
///
/// 坏掉的单个 artifact **不拖累别的**：告警 + 跳过（与「工具失败不拖累同批」同一口径）。
/// 没编 `wasm` feature 时 `.wasm` 一律跳过（没有执行器），**bin 工具照常工作**。
pub fn scan(dir: &Path) -> Vec<Artefact> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    let mut out: Vec<Artefact> = Vec::new();
    for path in paths {
        // 不是 `.wasm` 也没有执行位 → 安静忽略（README / 配置文件是正常的）
        if !path.is_file() {
            continue;
        }
        let is_wasm = path.extension().is_some_and(|e| e == "wasm");
        if !is_wasm {
            // 可执行文件 = **bin 工具**（L1）。`--schema` 说得清自己是工具就装；
            // 说不清就跳过 + 告警（**不降级**到 `--help` 推导 —— L3 还没接）。
            if is_executable(&path) {
                out.push(Artefact {
                    path,
                    tool: true,
                    events: false,
                    bin: true,
                    #[cfg(feature = "wasm")]
                    registry: None,
                });
            }
            continue;
        }
        #[cfg(feature = "wasm")]
        match crate::wasm::load(&path) {
            Ok(r) => out.push(Artefact {
                path,
                tool: !r.operations.is_empty(),
                events: !r.listeners.is_empty() || !r.hotkeys.is_empty(),
                bin: false,
                registry: Some(r),
            }),
            Err(e) => warn_once(&path, format!("[扩展] {} 被跳过：{e}", path.display())),
        }
        #[cfg(not(feature = "wasm"))]
        warn_once(
            &path,
            format!(
                "[扩展] {} 是 wasm 组件，但这个构建没开 `wasm` feature（重新安装时加 --features wasm）",
                path.display()
            ),
        );
    }
    out
}

/// 有没有执行位（Windows 没有这个概念，按后缀认）。
#[cfg_attr(not(feature = "wasm"), allow(dead_code))]
fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        // Windows 没有执行位：按后缀认（`.exe` / `.cmd` / `.bat`）
        path.extension().is_some_and(|e| {
            matches!(
                e.to_string_lossy().to_ascii_lowercase().as_str(),
                "exe" | "cmd" | "bat"
            )
        })
    }
}

/// 把目录里**所有工具 facet** 装进注册表：`.wasm` 导出 `manifest` 的（一个组件可以贡献**多个**）
/// + 可执行的 bin 工具。
///
/// 坏掉 / 说不清自己是什么的由 [`scan`] 告警并跳过；这里只处理「装的时候撞名」这种只有注册表
/// 知道的错 —— 冲突时跳过整组，避免注册半个扩展。
/// 没有 `wasm` feature 时 wasm 那一档自动跳过（bin 工具照常）。
/// 装工具：`dirs` 按**优先级**给（作用域根在前、全局根在后）。
///
/// 同名（`artefact.name`）后到的会被 `install` 判成撞名 → 跳过 —— 也就是“作用域根覆盖全局”。
pub fn install_tools(
    mut registry: crate::tools::Registry,
    dirs: &[std::path::PathBuf],
) -> crate::tools::Registry {
    for dir in dirs {
        registry = install_tools_from(registry, dir);
    }
    registry
}

fn install_tools_from(mut registry: crate::tools::Registry, dir: &Path) -> crate::tools::Registry {
    for artefact in scan(dir) {
        if artefact.bin {
            // `install` 吃掉一个 `Registry`、成功才还回来（失败 = 撞名，那个注册表就没了）。
            // 克隆一次的代价只在启动时、每个动态工具一次 —— 换来「撞名只跳过这一个」。
            match crate::tools::bintool::BinTool::load(&artefact.path)
                .and_then(|tool| tool.install(registry.clone()))
            {
                Ok(next) => registry = next,
                Err(e) => warn_once(
                    &artefact.path,
                    format!("[扩展] {} 被跳过：{e}", artefact.path.display()),
                ),
            }
            continue;
        }
        #[cfg(feature = "wasm")]
        if let Some(r) = artefact.registry
            && let Err(e) = registry.merge(r)
        {
            warn_once(
                &artefact.path,
                format!("[扩展] {} 被跳过：{e}", artefact.path.display()),
            );
        }
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 目录里放 README / 配置文件都不该 panic，也不该被当成 wasm。
    #[test]
    fn non_wasm_entries_are_ignored() {
        let dir = std::env::temp_dir().join(format!("pie-ext-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("README.md"), "hi").unwrap();
        std::fs::write(dir.join("foo.json"), "{}").unwrap();
        let out = scan(&dir);
        assert!(out.is_empty(), "什么都不该加载：{out:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一个目录里**混装**时各归各位：`.wasm` 按导出的 facet 分类，可执行文件不算 wasm。
    ///
    #[test]
    #[cfg(feature = "wasm")]
    fn a_mixed_directory_sorts_itself_out() {
        let tool_guest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/wasm-safe-bash/target/wasm32-wasip3/debug/wasm_safe_bash.wasm");
        if !tool_guest.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("pie-ext-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(&tool_guest, dir.join("a.wasm")).unwrap();
        std::fs::write(dir.join("README.md"), "hi").unwrap();
        let mut bin = std::fs::File::create(dir.join("b")).unwrap();
        use std::io::Write;
        bin.write_all(b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("b"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let found = scan(&dir);
        // 两个可加载单元：`a.wasm`（tool facet）+ `b`（bin 工具）；README 不算。
        assert_eq!(found.len(), 2, "该认出 wasm 与可执行文件各一个：{found:?}");
        let wasm = found.iter().find(|a| !a.bin).expect("wasm 那个");
        assert!(wasm.tool && !wasm.events, "safe 仅注册工具");
        assert_eq!(wasm.kind(), "tool");
        let bin = found.iter().find(|a| a.bin).expect("bin 那个");
        assert!(bin.tool && !bin.events);
        assert_eq!(bin.kind(), "bin");

        // 导出 events 的那个（有就给）
        let ext = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/wasm-memory/target/wasm32-wasip3/debug/wasm_memory.wasm");
        if ext.exists() {
            std::fs::copy(ext, dir.join("c.wasm")).unwrap();
            let found = scan(&dir);
            assert_eq!(
                found.iter().find(|a| a.name() == "c.wasm").unwrap().kind(),
                "tool+events"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 装工具的接线：`install_tools` 该把组件 `manifest` 里报的工具装进注册表（名字**不由文件名**）。
    #[test]
    #[cfg(feature = "wasm")]
    fn install_registers_the_tools_a_component_declares() {
        let tool_guest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/wasm-memory/target/wasm32-wasip3/debug/wasm_memory.wasm");
        if !tool_guest.exists() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("pie-ext-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wasm = dir.join("a.wasm");
        std::fs::copy(&tool_guest, &wasm).unwrap();

        // 期望值来自组件自己的 `manifest`（拷成 `a.wasm` 也不影响名字）。
        let expected = crate::wasm::load(&wasm).unwrap().names();
        assert!(
            !expected.is_empty(),
            "冒烟 guest 的 manifest 里该至少报一条工具"
        );

        let registry = install_tools(
            crate::tools::Registry::empty(Default::default()),
            &[dir.clone()],
        );
        for name in &expected {
            assert!(
                registry.get(name.as_str()).is_some(),
                "组件报的工具该装进注册表：期望 {expected:?}，实际 {:?}",
                registry.names()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 混装目录里的**可执行文件**要真的装成 bin 工具（`--schema` 说清自己是什么）。
    #[test]
    fn an_executable_is_loaded_as_a_bin_tool() {
        let dir = std::env::temp_dir().join(format!("pie-ext-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hello");
        std::fs::write(
            &path,
            "#!/bin/sh\nif [ \"$1\" = \"--schema\" ]; then\n  echo '{\"contract\":1,\"name\":\"hello\",\"description\":\"打招呼\",\"parameters\":{\"type\":\"object\",\"properties\":{}}}'\n  exit 0\nfi\ncat >/dev/null\necho ok\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let found = scan(&dir);
        assert_eq!(
            found.len(),
            1,
            "可执行文件该被当成一个可加载单元：{found:?}"
        );
        assert!(
            found[0].bin && found[0].tool,
            "bin 工具是 tool facet 的一档"
        );

        let registry = install_tools(
            crate::tools::Registry::empty(Default::default()),
            std::slice::from_ref(&dir),
        );
        assert!(
            registry.get("hello").is_some(),
            "bin 工具该装进注册表：{:?}",
            registry.names()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 不是组件的 `.wasm`：告警 + 跳过（不能把整次扫描带崩）。
    #[test]
    #[cfg(feature = "wasm")]
    fn a_broken_wasm_is_skipped() {
        let dir = std::env::temp_dir().join(format!("pie-ext-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("junk.wasm"), b"not a component").unwrap();
        assert!(scan(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
