//! 按需启用的桌面工具。Python SDK 只在解释器启动时导入。
use pie_core::{repl::PythonRepl, tools::Registry};

mod ops;

/// Desktop sampling, routing and settling shared with Dive.
pub const RUNTIME: &str = include_str!("runtime.py");

/// 桌面工具与 Dive 共用的 pie.cu 初始化代码。
pub const INIT: &str = include_str!("cu.py");

const DESCRIPTION: &str = "在独立、持久的 IPython 中用 cu 后台操作本机桌面。传入 Python 代码，用 await cu.open(name) 获取窗口，用 await cu.observe(w) 查看控件树和截图。调用签名和平台限制见系统说明。";

/// Canonical single keys for both the standalone REPL and Dive.
pub fn key_names() -> String {
    format!("a-z, 0-9, {}", crate::NAMED_KEYS.join(", "))
}

fn system_note() -> String {
    let platform = if cfg!(windows) {
        "Windows 后台仅允许无修饰的单键，禁止组合键，也不能分别发送修饰键。需要快捷键时改用可见菜单。拖动的 modifiers 只能包含 ctrl、shift。"
    } else if cfg!(target_os = "macos") {
        r#"macOS 组合键写成 cu.key(w, "cmd+shift+p") 或 cu.key(w, "p", modifiers=["cmd", "shift"])。按键和拖动可用 cmd、ctrl、alt、shift，使用小写且不重复。"#
    } else {
        "本机没有受支持的桌面后端。"
    };
    format!(
        r#"cu 使用持久 IPython，以下方法均需 await。只操作用户指定的窗口，保持后台模式。
用 w = await cu.open(name) 选择或启动应用。多个窗口时用 await cu.windows(query) 按应用名或标题筛选，省略 query 列出所有窗口。
cu.observe(w) 输出控件树和截图，cu.tree(w) 只输出树，cu.screenshot(w) 只输出截图。截图会发给模型。界面变化后重新观察。
cu.key(w, "tab") 每次一个主键，可用 {keys}。单键别名 return 对应 enter，esc 对应 escape。方向键写 left 等，翻页写 pageup 或 pagedown。修饰键不能单独发送。
{platform}
cu.type(w, text) 输入非空文本、标点或小数，最多 4096 个 UTF-8 字节，不含 NUL。输入前确认焦点，按悬停位置接收输入的区域先移动鼠标。
坐标取自最新截图，以左上角为原点，使用整数像素。控件编号不能作为坐标。每次指针操作前先获取截图，坐标点击须连续调用 cu.move(w, x, y) 和 cu.click(w)。
也可用 cu.click(w, element=2) 点击当前可见的第 [2] 行，cu.type(w, text, element=2) 指定输入框，或 cu.type(w, text, x=x, y=y) 指定截图位置。编号只在本次观察有效，完整引用格式为 "s01234567:2"。
cu.drag(w, x1, y1, x2, y2, modifiers=[]) 显式指定起终点。cu.scroll(w, x, y, direction, amount=3) 的方向为 up、down、left、right，行数为 1 到 50 的整数。cu.wait(ms) 等待 0 到 10000 毫秒。"#,
        keys = key_names()
    )
}

/// Shared by Dive and the standalone cu REPL, after explicit configuration.
pub fn default_python() -> String {
    use pie_core::{config::global_dir, repl::host::DEFAULT_PYTHON};
    let path = global_dir().join(if cfg!(windows) {
        "envs/dive/Scripts/python.exe"
    } else {
        "envs/dive/bin/python"
    });
    if path.is_file() {
        path.to_string_lossy().into_owned()
    } else {
        DEFAULT_PYTHON.into()
    }
}

/// Build the same named extension for the CLI and the Python SDK.
pub fn extension(python: String) -> Registry {
    let mut cu = PythonRepl::new()
        .fallback_interpreter(python.clone())
        .description(DESCRIPTION)
        .init(INIT)
        .system_note(system_note())
        .send_images(true)
        .register_as(Registry::new("cu"), "run", "cu");
    ops::install(&mut cu, python);
    cu
}

/// Load CU declarations only when the host has selected this extension.
pub fn configured(
    registry: Registry,
    spec: Option<&str>,
    config: &pie_core::Config,
) -> Result<Registry, String> {
    if config
        .expose
        .mcp
        .iter()
        .any(|source| matches!(source, pie_core::config::McpSource::Local(name) if name == "cu"))
    {
        for_spec(registry, spec, Some(&["cu/*".into()]))
    } else {
        for_spec(registry, spec, config.mcp.spec.as_deref())
    }
}

/// An MCP-only selection must never install the Python code runner.
pub fn for_spec(
    mut registry: Registry,
    spec: Option<&str>,
    mcp: Option<&[String]>,
) -> Result<Registry, String> {
    let selected = spec.unwrap_or_default().split(',').any(|token| {
        matches!(
            token.split_whitespace().next(),
            Some("cu" | "cu/run" | "cu/*")
        )
    });
    if selected && registry.get("cu").is_none() && registry.operation("cu/run").is_none() {
        registry.merge(extension(default_python()))?;
    } else if mcp.is_some_and(|items| {
        items
            .iter()
            .any(|item| item.trim_start().starts_with("cu/"))
    }) && !registry.operations().any(|op| op.owner == "cu")
    {
        let mut cu = Registry::new("cu");
        ops::install(&mut cu, default_python());
        registry.merge(cu)?;
    }
    Ok(registry)
}

pub fn from_spec(spec: Option<&str>, registry: Registry) -> Result<Registry, String> {
    pie_core::tools::tools_from_spec(spec, for_spec(registry, spec, None)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pie_core::tools::{Attachment, Ctx, Status};
    use serde_json::json;

    #[test]
    fn standalone_note_describes_the_window_api() {
        let note = system_note();
        assert!(note.contains(&key_names()));
        for signature in [
            "cu.click(w)",
            "cu.drag(w, x1, y1, x2, y2",
            "cu.scroll(w, x, y",
            "4096",
            "10000",
        ] {
            assert!(note.contains(signature), "{signature}");
        }
        assert!(!note.contains("cu.wheel("));
        if cfg!(windows) {
            assert!(note.contains("无修饰的单键"));
            assert!(!note.contains("cmd+"));
        }
    }

    #[test]
    fn structured_exports_are_independent_of_model_tools() {
        let mut config = pie_core::Config::default();
        config.mcp.spec = Some(vec![
            "cu/windows as list_windows".into(),
            "cu/observe".into(),
        ]);
        let mut registry = for_spec(Registry::default(), None, config.mcp.spec.as_deref()).unwrap();
        registry.configure(&config).unwrap();
        assert!(registry.operation("cu/run").is_none());
        assert!(registry.names().is_empty());
        assert_eq!(
            registry.resolve("mcp", "list_windows").unwrap().name(),
            "cu/windows"
        );
        assert!(registry.resolve("mcp", "cu__observe").is_some());
        assert!(registry.resolve("mcp", "cu__act").is_none());
        let full = from_spec(Some("cu/*"), Registry::default()).unwrap();
        assert_eq!(full.get("cu").unwrap().name, "cu/run");
        assert_eq!(
            full.operations()
                .filter(|r| r.alias("mcp").is_some())
                .count(),
            6
        );
        assert!(full.resolve("mcp", "cu__run").is_none());
        assert!(full.resolve("tool", "cu__act").is_none());
    }

    #[test]
    fn cu_is_opt_in() {
        let default = Registry::builtins(Default::default());
        assert!(
            from_spec(None, default.clone())
                .unwrap()
                .get("cu")
                .is_none()
        );
        assert!(
            from_spec(Some("core"), default.clone())
                .unwrap()
                .get("cu")
                .is_none()
        );
        let custom = PythonRepl::new()
            .description("custom")
            .register(default.clone(), "cu");
        assert_eq!(
            from_spec(Some("cu"), custom)
                .unwrap()
                .get("cu")
                .unwrap()
                .description,
            "custom"
        );
        let renamed = from_spec(Some("cu as desktop"), default.clone()).unwrap();
        assert_eq!(
            from_spec(Some("desktop"), renamed).unwrap().names(),
            vec!["desktop"]
        );
        let reg = from_spec(Some("core,exec,cu"), default.clone()).unwrap();
        assert_eq!(
            reg.get("cu").unwrap().parameters,
            reg.get("exec").unwrap().parameters
        );
        assert_eq!(from_spec(Some("cu"), default).unwrap().names(), vec!["cu"]);
    }

    #[tokio::test]
    #[ignore = "requires ipython, pie and a graphical desktop with tkinter"]
    async fn cu_observes_a_real_fixture_window() {
        let ctx = Ctx::default();
        let reg = from_spec(Some("exec,cu"), Registry::builtins(Default::default())).unwrap();
        let setup = r#"
import subprocess, sys, time, uuid
fixture_title = "Pie fixture " + uuid.uuid4().hex
fixture = subprocess.Popen([sys.executable, "-c", '''
import tkinter as tk, sys
root = tk.Tk()
root.title(sys.argv[1])
tk.Button(root, text="Pie test").pack()
root.after(30000, root.destroy)
root.mainloop()
''', fixture_title])
"#;
        let first = reg
            .dispatch("cu", &json!({"code": setup}), ctx.clone())
            .await
            .unwrap();
        assert_eq!(first.status, Status::Success, "{first:?}");
        let code = r#"
try:
    for _ in range(50):
        windows = await cu.windows(fixture_title)
        if windows:
            break
        time.sleep(0.1)
    w, = windows
    # Tk may expose a focused pane before its button.
    await cu.observe(w, query="Button" if sys.platform == "win32" else None)
    if sys.platform == "win32":
        # The screenshot includes the Windows title bar and non-client borders.
        rows = cu._observations[w][0].rows
        x, y, width, height = next(r["rect"] for r in rows if r["role"] == "Button" and r["rect"])
        await cu.move(w, x + width // 2, y + height // 2)
        result = await cu.click(w)
        assert result["window"] == w.id, result
        try:
            await cu.click(w)
        except ValueError:
            pass
        else:
            raise AssertionError("click without move accepted")
finally:
    fixture.terminate()
"#;
        let out = reg
            .dispatch("cu", &json!({"code":code}), ctx.clone())
            .await
            .unwrap();
        assert_eq!(out.status, Status::Success, "{out:?}");
        assert!(out.body().contains("Pie fixture"), "{out:?}");
        assert!(
            matches!(out.attachments.as_slice(), [Attachment{path,..}] if image::image_dimensions(path).is_ok()),
            "{out:?}"
        );
        let out = reg
            .dispatch("exec", &json!({"code":"print('cu' in globals())"}), ctx)
            .await
            .unwrap();
        assert_eq!(out.body().trim(), "False");
    }
}
