//! 按需启用的桌面工具。Python SDK 只在解释器启动时导入。
use pie_core::{repl::PythonRepl, tools::Registry};

/// 桌面工具与 Dive 共用的 pie.cu 初始化代码。
pub const INIT: &str = include_str!("cu.py");

const DESCRIPTION: &str = "在独立、持久的 IPython 中操作本机桌面。用 w = await cu.open(应用名) 获取或启动应用的唯一窗口，或用 ws = await cu.windows(); print(ws) 列出窗口后选择 w = ws[索引]。用 await cu.observe(w) 查看控件树和截图。支持 await cu.tree(w)、cu.screenshot(w)、cu.click(w, 编号)、cu.press(w, 编号)、cu.focus(w, 编号)、cu.click_at(w, x, y)、cu.move(w, x, y)、cu.drag(w, x1, y1, x2, y2)、cu.scroll(w, x, y, 方向)、cu.type(w, 文本)、cu.key(w, 键名)、cu.wait(毫秒)，均需 await。用 help(cu) 查看接口。";
const SYSTEM_NOTE: &str = "已加载基于 pie.cu 的 cu。只操作用户指定的窗口，默认后台操作，后台失败不要自行切到前台。控件编号取自最近一次观察，界面变化后重新观察。输入前确认焦点，优先用 cu.click(w, 编号) 聚焦文本框。坐标点击、拖动和滚动自带移动。按悬停位置接收键盘输入的区域，先用 cu.move 定位再输入。截图会直接发送给模型。";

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

pub fn register(registry: Registry, name: &str) -> Registry {
    PythonRepl::new()
        .fallback_interpreter(default_python())
        .description(DESCRIPTION)
        .init(INIT)
        .system_note(SYSTEM_NOTE)
        .send_images(true)
        .register(registry, name)
}

/// 在解析工具清单前调用，保留已安装的同名扩展。
pub fn for_spec(registry: Registry, spec: Option<&str>) -> Registry {
    if registry.get("cu").is_none()
        && spec.is_some_and(|s| s.split(',').any(|name| name.trim() == "cu"))
    {
        register(registry, "cu")
    } else {
        registry
    }
}

/// 供 SDK 直接构造包含可选桌面工具的工具集。
pub fn from_spec(spec: Option<&str>, registry: Registry) -> Registry {
    pie_core::tools::tools_from_spec(spec, for_spec(registry, spec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pie_core::tools::{Attachment, Ctx, Status};
    use serde_json::json;

    #[test]
    fn cu_is_opt_in() {
        let default = Registry::new(Default::default());
        assert!(from_spec(None, default.clone()).get("cu").is_none());
        assert!(from_spec(Some("core"), default.clone()).get("cu").is_none());
        let custom = PythonRepl::new()
            .description("custom")
            .register(default.clone(), "cu");
        assert_eq!(
            from_spec(Some("cu"), custom).get("cu").unwrap().description,
            "custom"
        );
        let renamed = register(default.clone(), "desktop");
        assert_eq!(from_spec(Some("desktop"), renamed).names(), vec!["desktop"]);
        let reg = from_spec(Some("core,exec,cu"), default.clone());
        assert_eq!(
            reg.get("cu").unwrap().parameters,
            reg.get("exec").unwrap().parameters
        );
        assert_eq!(from_spec(Some("cu"), default).names(), vec!["cu"]);
    }

    #[tokio::test]
    #[ignore = "requires ipython, pie and a graphical desktop with tkinter"]
    async fn cu_observes_a_real_fixture_window() {
        let ctx = Ctx::default();
        let reg = from_spec(Some("exec,cu"), Registry::new(Default::default()));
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
    await cu.observe(w)
    if sys.platform == "win32":
        result = await cu.click(w, 0)
        assert result["window"] == w.id, result
        try:
            await cu.click(w, 0)
        except ValueError:
            pass
        else:
            raise AssertionError("stale index accepted")
finally:
    fixture.terminate()
"#;
        let out = reg
            .dispatch("cu", &json!({"code":code}), ctx.clone())
            .await
            .unwrap();
        assert_eq!(out.status, Status::Success, "{out:?}");
        assert!(out.body.content.contains("Pie fixture"), "{out:?}");
        assert!(
            matches!(out.attachments.as_slice(), [Attachment::Image{path,..}] if image::image_dimensions(path).is_ok()),
            "{out:?}"
        );
        let out = reg
            .dispatch("exec", &json!({"code":"print('cu' in globals())"}), ctx)
            .await
            .unwrap();
        assert_eq!(out.body.content.trim(), "False");
    }
}
