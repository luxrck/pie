use super::*;
use crate::config::Config;
use crate::sync::LockExt;

/// `/cd`：切 cwd + 数据目录跟着重解析 + 消息流一条 Notice。
///
/// ⚠ **不往历史里插消息**（旧行为）：模型看到的是 system prompt 末尾那节「运行时状态」，
/// 由 `Session::aturn` 每轮现拼——往历史里插一条 system 会被轮次级压缩卷进摘要，模型就瞎了。
/// 这里只钉「历史没被污染」；那节本身的重拼在 `session::tests` 里钉。
#[test]
fn cd_switches_working_dir_and_announces_it() {
    // cwd 与 `PIE_HOME` 都是进程级的 → **同一个进程级锁**（取一次就够）
    let _cwd = crate::config::cwd_guard();
    let saved_cwd = std::env::current_dir().unwrap();
    let saved_pie = std::env::var_os("PIE_HOME");
    crate::config::unset_env("PIE_HOME");

    let target = std::env::temp_dir().join(format!("pie-cd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&target);
    std::fs::create_dir_all(target.join(".pie")).unwrap();
    // macOS：`/var` 是 `/private/var` 的软链 → 先 canonicalize，才能跟 `current_dir()` 对上
    let target = target.canonicalize().unwrap();
    let shown = target.join(".pie");

    let mut app = test_app();
    app.input.set_text(&format!("/cd {}", target.display()));
    app.submit();

    assert_eq!(std::env::current_dir().unwrap(), target, "cwd 切过去了");
    // 数据根**只由启动决定**：`/cd` 不动它（新目录就算有 `.pie/` 也不切）
    assert_ne!(
        app.storage.root, shown,
        "数据目录不跟着走：`/cd` 只切工作目录"
    );
    {
        let session = app.session.try_lock().unwrap();
        assert_ne!(
            session.config.storage.root, shown,
            "会话那份的数据根同样不动"
        );
        assert_eq!(
            session.messages.len(),
            1,
            "历史里不该多出消息（只剩 system prompt）"
        );
        assert_eq!(session.messages[0].role, "system");
    }
    let text = target.display().to_string();
    assert!(
        matches!(app.transcript.cells.last(), Some(Cell::Notice(t)) if t.contains(&text)),
        "消息流里应有一条带新路径的 Notice"
    );
    // 新目录有 `.pie/` → 必须说明「本次会话仍用旧根，重启才切」
    let notice = last_notice(&app);
    assert!(notice.contains("数据目录不变"), "{notice}");
    assert!(notice.contains("重启"), "{notice}");

    std::env::set_current_dir(&saved_cwd).unwrap();
    match saved_pie {
        Some(v) => crate::config::set_env("PIE_HOME", v),
        None => crate::config::unset_env("PIE_HOME"),
    }
    let _ = std::fs::remove_dir_all(&target);
}

fn test_app() -> App {
    app_with_rx().0
}

/// 建 App + 事件接收端（需要等后台任务（回合 / `!cmd`）回传事件时用）。
///
/// ⚠ 现在**没有**会写配置文件的命令了（`/model` / `/thinking` 是会话级的，见
/// `Session::set_model`）。要验"命令没碰配置文件"的用例自己建
/// `Config { config_file: Some(临时路径), .. }`，见 `thinking_change_shows_up_in_the_status_bar`。
fn app_with_rx() -> (App, UnboundedReceiver<UiEvent>) {
    let config = Config {
        model: "deepseek-flash".into(),
        ..Default::default()
    };
    app_with_rx_for(config)
}

/// 同上，但自己给 `Config`（要试非默认 `theme` 这类字段时用）。
fn app_with_rx_for(config: Config) -> (App, UnboundedReceiver<UiEvent>) {
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let tools = crate::tools::Registry::new(Default::default());
    let (mut app, rx) = App::new(Session::staging(&config, llm, tools), None, None);
    // 测试里别真去起子进程渲染 `/task`（那会跑测试自己的可执行文件）
    app.view_render = false;
    (app, rx)
}

/// 同上，但目录自己指定（要往 `<会话目录>/children` 里造假 task 时用）。
fn durable_app_at(dir: &std::path::Path) -> App {
    let config = Config {
        model: "deepseek-flash".into(),
        storage: crate::config::Storage::at(dir.to_path_buf()),
        ..Default::default()
    };
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let tools = crate::tools::Registry::new(Default::default());
    let (mut app, _) = App::new(
        Session::new(&config, Some(&dir.join("s")), llm, tools),
        None,
        None,
    );
    app.view_render = false;
    app
}

/// 同上，但会话是**落盘**的（`/clear` / 压缩这类要目录的命令用；临时会话会直接报错）。
fn durable_app() -> App {
    let config = Config {
        model: "deepseek-flash".into(),
        ..Default::default()
    };
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let tools = crate::tools::Registry::new(Default::default());
    let (mut app, _) = App::new(Session::new(&config, None, llm, tools), None, None);
    app.view_render = false; // 测试里不起子进程渲染 `/task`
    app
}

/// 断言用：把空白全去掉再比（`TestBackend` buffer 里宽字符占了两格，拼出来带空格）。
/// 护栏 + 过滤：哪些键根本不喂给扩展。**这是「用户永远能停下」的唯一保障**。
#[cfg(feature = "wasm")]
#[test]
fn hotkey_guard_blocks_stop_keys_and_plain_typing() {
    use crossterm::event::KeyEvent;

    let k = |code, m| KeyEvent::new(code, m);

    // 护栏：ctrl+c / ctrl+d / esc 一律不喂（哪怕带别的修饰键）
    assert!(hotkey_input(&k(KeyCode::Char('c'), KeyModifiers::CONTROL)).is_none());
    assert!(hotkey_input(&k(KeyCode::Char('d'), KeyModifiers::CONTROL)).is_none());
    assert!(hotkey_input(&k(KeyCode::Esc, KeyModifiers::NONE)).is_none());

    // 普通打字 / 编辑键不喂（打字路径一帧都别多走）
    assert!(hotkey_input(&k(KeyCode::Char('a'), KeyModifiers::NONE)).is_none());
    assert!(hotkey_input(&k(KeyCode::Enter, KeyModifiers::NONE)).is_none());
    assert!(hotkey_input(&k(KeyCode::Backspace, KeyModifiers::NONE)).is_none());
    assert!(hotkey_input(&k(KeyCode::Up, KeyModifiers::NONE)).is_none());

    // 快捷键才喂：带 ctrl/alt 的组合、F 键
    let t = hotkey_input(&k(KeyCode::Char('t'), KeyModifiers::CONTROL)).expect("ctrl+t 该喂");
    assert_eq!(t.code, "char:t");
    assert!(t.ctrl && !t.alt);
    assert!(hotkey_input(&k(KeyCode::F(5), KeyModifiers::NONE)).is_some());
}

/// 扩展 tab（`ui.tab-*`）：推内容 → `/tab` 切过去 → 渲染出来 → `Esc` 回对话。
///
/// sink 那条路（`ui::send` → `UiEvent::Ui`）另有 `ui` 的单测；
/// 这里直接喂 `on_ui`，钉的是 App 侧的缓存 / 切换 / 渲染 / Esc 语义。
#[test]
fn ext_tab_push_switch_render_and_escape() {
    use crate::ui::{Msg, TabLine, TabOp};

    let mut app = test_app();
    app.on_ui(Msg::Tab {
        key: "board/B".to_string(),
        op: TabOp::Open {
            label: "B".to_string(),
        },
    });
    app.on_ui(Msg::Tab {
        key: "board/B".to_string(),
        op: TabOp::Push {
            lines: vec![
                TabLine {
                    text: "扩展面板第一行".to_string(),
                    style: crate::ui::TabStyle::Accent,
                },
                TabLine {
                    text: "第二行".to_string(),
                    style: crate::ui::TabStyle::Plain,
                },
            ],
        },
    });

    // `/tab` 按最后一段也能切（用户不用记住 owner/ 前缀）
    app.switch_tab("board");
    assert_eq!(app.tabs.active_key(), Some("board/B"));
    let screen = app.render_to_string(80, 24);
    assert!(squash(&screen).contains("扩展面板第一行"), "{screen}");

    // 状态栏上该出现那个标记
    assert_eq!(
        app.status_extra.get("ui:tab").map(String::as_str),
        Some("[B]")
    );

    // Esc 回对话，标记也摘掉
    app.on_escape();
    assert!(app.tabs.active_key().is_none(), "Esc 应退出那个 tab");
    assert!(!app.status_extra.contains_key("ui:tab"));
}

/// `TabClose` 关掉的正好是当前那个 → 也回对话（别停在一个不存在的 tab 上）。
#[test]
fn closing_the_active_ext_tab_falls_back_to_chat() {
    use crate::ui::{Msg, TabOp};

    let mut app = test_app();
    app.on_ui(Msg::Tab {
        key: "x/X".to_string(),
        op: TabOp::Open {
            label: "X".to_string(),
        },
    });
    app.switch_tab("X");
    assert!(app.tabs.active_key().is_some());
    app.on_ui(Msg::Tab {
        key: "x/X".to_string(),
        op: TabOp::Close,
    });
    assert!(app.tabs.active_key().is_none());
    assert!(app.tabs.is_empty());
}

/// 造一个问题并往 App 里塞（返回回执的接收端，用来断言「guest 拿到了什么」）。
fn push_ask(
    app: &mut App,
    prompt: &str,
    options: &[(&str, &str)],
    secret: bool,
) -> std::sync::mpsc::Receiver<crate::ui::Answer> {
    let (tx, rx) = std::sync::mpsc::channel();
    let ask = if options.is_empty() {
        crate::ui::Ask::input("ext", prompt, secret)
    } else {
        crate::ui::Ask::select(
            "ext",
            prompt,
            options
                .iter()
                .map(|(value, label)| crate::ui::Choice {
                    value: (*value).to_string(),
                    label: (*label).to_string(),
                    description: None,
                })
                .collect(),
        )
    };
    app.on_ui(crate::ui::Msg::Ask { ask, reply: tx });
    rx
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// `ui.select`：面板画得出来、`↑↓` 改高亮、`Enter` 把 **value** 回给 guest。
#[test]
fn ask_select_renders_and_answers_with_the_value() {
    let mut app = test_app();
    let rx = push_ask(
        &mut app,
        "允许执行这条命令？",
        &[("once", "允许"), ("no", "拒绝")],
        false,
    );

    let screen = app.render_to_string(80, 24);
    let flat = squash(&screen);
    assert!(flat.contains("ext问：允许执行这条命令？"), "{screen}");
    assert!(flat.contains("允许"), "{screen}");

    // ↑↓ 移高亮（下移到第二项），Enter 回它的 `value`
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(
        rx.recv_timeout(std::time::Duration::from_millis(50))
            .unwrap(),
        crate::ui::Answer::Value("no".to_string())
    );
    assert!(app.asks.is_empty(), "答完就该出队");
}

/// 两个工具同时问（`parallel_tools` 默认开）：**排队**，答完一个弹下一个 ——
/// 第二个不是失败，这正是「并行批次里两个都 ask」的语义。
#[test]
fn two_asks_queue_and_pop_one_at_a_time() {
    let mut app = test_app();
    let first = push_ask(&mut app, "第一个", &[("a", "甲")], false);
    let second = push_ask(&mut app, "第二个", &[("b", "乙")], false);
    assert_eq!(app.asks.len(), 2, "两个都该在队列里，不能被拒");

    // 队首是第一个；标题带 `(1/2)` 让用户知道后面还有
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("第一个") && flat.contains("(1/2)"), "{flat}");

    app.on_key(key(KeyCode::Enter));
    assert_eq!(
        first
            .recv_timeout(std::time::Duration::from_millis(50))
            .unwrap(),
        crate::ui::Answer::Value("a".to_string())
    );
    assert_eq!(app.asks.len(), 1, "答完第一个，第二个顶上来");
    assert!(squash(&app.render_to_string(80, 24)).contains("第二个"));

    app.on_key(key(KeyCode::Enter));
    assert_eq!(
        second
            .recv_timeout(std::time::Duration::from_millis(50))
            .unwrap(),
        crate::ui::Answer::Value("b".to_string())
    );
    assert!(app.asks.is_empty());
}

/// `Esc` **只取消当前那一个**，不是全部（想全推掉就继续按）。
#[test]
fn escape_cancels_only_the_current_question() {
    let mut app = test_app();
    let first = push_ask(&mut app, "一", &[("a", "甲")], false);
    let second = push_ask(&mut app, "二", &[("b", "乙")], false);

    app.on_key(key(KeyCode::Esc));
    assert_eq!(
        first
            .recv_timeout(std::time::Duration::from_millis(50))
            .unwrap(),
        crate::ui::Answer::Cancelled
    );
    assert_eq!(app.asks.len(), 1, "第二个还在等");
    // 第二个没被连带取消（`try_recv` 该是空的）
    assert!(second.try_recv().is_err());
}

/// `Ctrl+C`：撤掉**所有**问题，**不退出进程**（用户再按一下才退，那一下落到 `on_key` 的退出分支）。
#[test]
fn ctrl_c_clears_every_question_without_quitting() {
    let mut app = test_app();
    let first = push_ask(&mut app, "一", &[("a", "甲")], false);
    let second = push_ask(&mut app, "二", &[("b", "乙")], false);

    app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.asks.is_empty(), "全部撤掉");
    assert!(!app.should_quit, "第一下 Ctrl+C 不退出（还有问题挂着时）");
    for rx in [first, second] {
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(50))
                .unwrap(),
            crate::ui::Answer::Cancelled
        );
    }

    // 没有了问题之后，Ctrl+C 恢复成退出
    app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(app.should_quit);
}

/// `input`：单行缓冲 + `secret` 只改**显示**（值照常交给 guest）。
#[test]
fn ask_input_buffers_text_and_masks_only_the_display() {
    let mut app = test_app();
    let rx = push_ask(&mut app, "输入 key", &[], true);
    for c in "sk-1".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    // 屏上是 `****`（掩码），不是明文
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("****"), "secret 该回显成 *：{flat}");
    assert!(!flat.contains("sk-1"), "不该把明文画出来：{flat}");

    app.on_key(key(KeyCode::Backspace));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(
        rx.recv_timeout(std::time::Duration::from_millis(50))
            .unwrap(),
        crate::ui::Answer::Value("sk-".to_string()),
        "交给 guest 的必须是原始值"
    );
}

fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 渲染一帧并留下 `Buffer`（要断言**颜色**时用；`render_to_string` 只留文本）。
fn render_buffer(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    terminal.draw(|frame| app.render(frame)).expect("draw");
    terminal.backend().buffer().clone()
}

#[test]
fn palette_follows_config_theme() {
    // `Config.theme` 现在真的被读了（以前只写不读）：认得出就用它，认不出回 mocha + 一句告警。
    for (name, want) in [
        ("latte", Palette::latte()),
        ("catppuccin-latte", Palette::latte()),
        ("catppuccin-macchiato", Palette::macchiato()),
        ("frappe", Palette::frappe()),
        ("catppuccin", Palette::mocha()),
    ] {
        let config = Config {
            theme: name.into(),
            ..Default::default()
        };
        let (app, _rx) = app_with_rx_for(config);
        assert_eq!(app.palette.assistant, want.assistant, "`{name}` 没接上");
        assert!(app.theme_warning.is_none(), "`{name}` 认得出来，不该提告警");
    }

    let config = Config {
        theme: "dracula".into(),
        ..Default::default()
    };
    let (mut app, _rx) = app_with_rx_for(config);
    assert_eq!(
        app.palette.assistant,
        Palette::mocha().assistant,
        "认不出就用 mocha"
    );
    let warning = app.theme_warning.clone().expect("认不出要留一句告警");
    // 告警等 `run()` 装好日志出口才提（形状与其它告警一致：消息流一条 `· …`）
    app.push_notice(&warning);
    let flat = squash(&app.render_to_string(80, 24));
    assert!(
        flat.contains("[theme]") && flat.contains("dracula"),
        "{flat}"
    );
}

#[test]
fn empty_input_caret_and_border_follow_window_focus() {
    let mut app = test_app();
    assert!(app.focused, "初值就是聚焦（多数终端不发焦点事件）");
    // 探针：数「背景 = accent」的格（光标）+ 输入框上边框那一格的颜色 + **状态栏**名字首字的颜色。
    // 上边框 = 第一列是 `─` 的那一行（当下只有输入框画这条线）；状态栏是屏幕最后一行。
    let probe = |app: &mut App| {
        let buf = render_buffer(app, 80, 24);
        let carets = (0..24)
            .flat_map(|y| (0..80).map(move |x| (x, y)))
            .filter(|&(x, y)| buf[(x, y)].bg == app.palette.accent)
            .count();
        let border = (0..24)
            .find(|&y| buf[(0, y)].symbol() == "─")
            .map(|y| buf[(0, y)].fg)
            .expect("输入框上边框");
        // 状态栏开头就是模型名（视图指示 `cr` 已移除）
        let status = buf[(0, 23)].fg;
        (carets, border, status)
    };

    // 空输入（只有 placeholder）+ 聚焦：一个 accent 光标块 + accent 边框
    let (carets, border, status) = probe(&mut app);
    assert_eq!(carets, 1, "聚焦时空输入也该有一个 accent 光标块");
    assert_eq!(border, app.palette.accent, "聚焦时上边框是 accent");
    assert_eq!(status, app.palette.accent, "聚焦时状态栏名字是 accent");

    // 窗口失焦：光标 / 边框 / **状态栏**一起降级成 muted
    app.on_terminal_event(Event::FocusLost);
    assert!(!app.focused);
    let (carets, border, status) = probe(&mut app);
    assert_eq!(carets, 0, "失焦后不该再画 accent 光标块");
    assert_eq!(border, app.palette.muted, "失焦后上边框也变暗");
    assert_eq!(status, app.palette.muted, "失焦后状态栏也变灰");

    // 回到前台：三处一起亮回来
    app.on_terminal_event(Event::FocusGained);
    assert!(app.focused);
    let (carets, border, status) = probe(&mut app);
    assert_eq!(carets, 1, "回前台后光标重新亮起");
    assert_eq!(border, app.palette.accent, "回前台后边框也重新亮起");
    assert_eq!(status, app.palette.accent, "回前台后状态栏也重新亮起");

    // `!cmd`（手动 shell）优先工具色；但窗口不在前台时还是按 muted 显示
    app.input.insert("!ls");
    assert_eq!(probe(&mut app).1, app.palette.tool, "shell 模式用工具色");
    app.on_terminal_event(Event::FocusLost);
    assert_eq!(probe(&mut app).1, app.palette.muted, "失焦盖过 shell 色");
}

#[test]
fn lean_hides_successful_tool_body_unless_disabled() {
    let mut app = test_app();
    assert!(app.lean, "配置默认开简洁模式");
    app.transcript.cells.push(Cell::Tool {
        name: "read".into(),
        summary: "a.rs".into(),
        status: Status::Ok,
        body: Some("fn main() {}".into()),
        manual: false,
    });
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("✓read(a.rs)"), "{flat}");
    assert!(!flat.contains("fnmain()"), "简洁模式收起成功正文：{flat}");

    app.lean = false;
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("fnmain()"), "盒子式才展示正文：{flat}");
}

#[test]
fn palette_panel_shows_matches_tab_accepts_and_esc_hides() {
    let mut app = test_app();
    app.input.insert("/co");
    let screen = app.render_to_string(80, 24);
    let flat = squash(&screen);
    assert!(flat.contains("▸/compact"), "面板高亮首项：{screen}");

    // 子命令在**空格之后**才列（`/compact tools|turns|auto`）
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    app.input.set_text("/compact ");
    let screen = app.render_to_string(80, 24);
    let flat = squash(&screen);
    assert!(flat.contains("/compacttools"), "子命令该列出来：{screen}");
    assert!(flat.contains("/compactturns"), "{screen}");

    app.input.set_text("/co");
    let _ = app.render_to_string(80, 24);
    // Tab 接受高亮候选（`/co` 现在只剩 `/compact` 一个 —— 子命令挪到空格之后）
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "/compact");

    // 空格之后 Tab 接受第一个子命令
    app.input.set_text("/compact ");
    app.palette_index = 0;
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "/compact tools");

    // Esc 先收面板（不当停止键），输入一变又回来
    app.input.set_text("/co");
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.palette_visible(), "Esc 收起面板");
    let screen = app.render_to_string(80, 24);
    assert!(
        !squash(&screen).contains("▸/compact"),
        "收起后不渲染：{screen}"
    );
    app.input.insert("m");
    let screen = app.render_to_string(80, 24);
    assert!(
        squash(&screen).contains("▸/compact"),
        "输入一变又回来：{screen}"
    );
}

#[test]
fn enter_completes_partial_command_instead_of_sending_it() {
    let mut app = test_app();
    app.input.insert("/statu");
    app.submit();
    assert!(
        app.transcript
            .cells
            .iter()
            .all(|c| !matches!(c, Cell::User(_))),
        "半截命令不应作为消息发出去"
    );
    assert!(matches!(app.transcript.cells.last(), Some(Cell::Notice(_))));
}

// ---------------------------------------------------------- `@` 文件路径补全

/// `@` 补全用例的 cwd：一个带 `src/tui/app.rs` / `src/session.rs` 的小目录。
fn files_tmp(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pie-tui-files-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src/tui")).expect("建临时目录");
    std::fs::write(dir.join("src/tui/app.rs"), "").expect("写文件");
    std::fs::write(dir.join("src/session.rs"), "").expect("写文件");
    std::fs::write(dir.join("README.md"), "").expect("写文件");
    dir
}

/// 往左挪光标 n 次（走真实按键路径，用来把光标停在 `@` token 中间）。
fn move_left(app: &mut App, n: usize) {
    for _ in 0..n {
        app.input
            .handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
    }
}

/// `@` 补全：候选来自（注入的）索引；接受时**连 `@` 一起**换成干净路径、面板收起。
#[test]
fn at_completion_replaces_the_token_and_drops_the_at() {
    let dir = files_tmp("accept");
    let (mut app, _rx) = app_with_rx();
    app.file_index = Some(Arc::new(files::Index::build(&dir)));
    // 行中的 `@` 也算：光标停在 token 中间
    app.input.insert("看看 @app 的实现");
    move_left(&mut app, 4); // " 的实现" ← 挪回 `app` 后面
    let (items, from) = app.completions();
    assert_eq!(
        items.iter().map(|(i, _)| i.as_str()).collect::<Vec<_>>(),
        ["src/tui/app.rs"]
    );
    assert_eq!(from, Some((0, 3)), "替换起点是 `@` 那一列（连它一起替换）");
    assert!(app.palette_visible());
    let screen = app.render_to_string(80, 24);
    assert!(squash(&screen).contains("▸src/tui/app.rs"), "{screen}");

    // Tab 接受：`@` 被吃掉，尾巴保留，光标落在插入文本末尾
    app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "看看 src/tui/app.rs 的实现");
    assert_eq!(app.input.cursor(), (0, 17), "光标落在插入路径末尾");
    assert!(!app.palette_visible(), "`@` 没了 → 面板自然收起");
}

/// 索引没建好就不弹面板（首次 `@` 到索引回来之前那一下）；邮箱/裸词不误伤。
#[test]
fn at_completion_needs_an_index_and_ignores_emails() {
    let dir = files_tmp("noindex");
    let (mut app, _rx) = app_with_rx();
    app.input.set_text("@app");
    assert!(
        !app.palette_visible(),
        "没索引就不弹：{:?}",
        app.completions().0
    );

    app.file_index = Some(Arc::new(files::Index::build(&dir)));
    assert!(app.palette_visible());
    // 邮箱不弹
    app.input.set_text("mail a@b.com");
    assert_eq!(app.file_token(), None, "邮箱不该被当成 `@` token");
    assert!(!app.palette_visible());
    // 光标在 `@` 左边也不弹
    app.input.set_text("@app");
    app.input
        .handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    assert!(!app.palette_visible());
}

/// 回车：**文件**候选先补全（顺手吃掉 `@`）再发；目录候选不动——那是 Tab 的活，
/// 不然正文里随手打的 `@词` 会被改成 `词/`。
#[test]
fn enter_accepts_a_file_candidate_but_not_a_directory_one() {
    let dir = files_tmp("enter");
    let (mut app, _rx) = app_with_rx();
    app.file_index = Some(Arc::new(files::Index::build(&dir)));

    app.input.set_text("@app");
    assert!(app.enter_accepts_candidate());
    app.palette_accept();
    assert_eq!(app.input.text(), "src/tui/app.rs");

    app.input.set_text("@src");
    assert_eq!(app.completions().0[0].0, "src/", "首个候选是目录自己");
    assert!(
        !app.enter_accepts_candidate(),
        "目录候选回车不动它（那是 Tab 的活）"
    );
    // 已定下来的 `/` 命令不改，半截命令仍要先补全（原有行为）
    app.input.set_text("/status");
    assert!(!app.enter_accepts_candidate());
    app.input.set_text("/statu");
    assert!(app.enter_accepts_candidate());
}

/// 目录候选 Tab 之后**接着列下一层**：`@` 已被吃掉，靠“路径补全会话”的锚点继续。
#[test]
fn tab_on_a_directory_keeps_listing_the_next_level() {
    let dir = files_tmp("drill");
    let (mut app, _rx) = app_with_rx();
    app.file_index = Some(Arc::new(files::Index::build(&dir)));

    app.input.set_text("@src");
    assert_eq!(app.completions().0[0].0, "src/", "首个候选是目录自己");
    app.palette_accept();
    assert_eq!(app.input.text(), "src/");
    // 目录已接受：面板不倒，直接列这一层的子项（都是 `dir/xxx` 的完整相对路径）
    let items: Vec<String> = app.completions().0.into_iter().map(|(i, _)| i).collect();
    assert_eq!(
        items,
        ["src/session.rs", "src/tui/"],
        "接着列 `src/` 的下一层"
    );
    assert!(app.palette_visible());
    let screen = app.render_to_string(80, 24);
    assert!(squash(&screen).contains("▸src/session.rs"), "{screen}");

    // 接着往下打 / 再 Tab：逐层钻进去
    app.input.insert("tu");
    assert_eq!(app.input.text(), "src/tu");
    assert_eq!(app.completions().0[0].0, "src/tui/");
    app.palette_accept();
    assert_eq!(app.input.text(), "src/tui/");
    assert_eq!(app.completions().0[0].0, "src/tui/app.rs");
    // 接受**文件** = 补全结束（面板收起、锚点扔掉）
    app.palette_accept();
    assert_eq!(app.input.text(), "src/tui/app.rs");
    assert!(app.path_session.is_none());
    assert!(!app.palette_visible());
}

/// 三档锚点（`@..` / `@/` / `@~/`）在 App 里：**没索引也弹**、能 Tab 进去接着钻，
/// 而且不会为它们去扫 cwd 索引。
#[test]
fn at_completion_handles_parent_and_root_without_an_index() {
    let dir = files_tmp("anchors"); // dir/{README.md, src/{session.rs, tui/app.rs}}
    let (mut app, _rx) = app_with_rx();
    app.index_root = dir.join("src/tui"); // cwd = dir/src/tui（`..` 就是 dir/src）
    assert!(app.file_index.is_none());

    // `@..`：列上级目录（= dir/src）的直接子项；没索引照样弹
    app.input.set_text("@..");
    let items: Vec<String> = app.completions().0.into_iter().map(|(i, _)| i).collect();
    assert_eq!(items, ["../session.rs", "../tui/"], "{items:?}");
    assert!(app.palette_visible());
    // `..` 自带目录 → 不该为它扫盘（真去 tokio::spawn 了，这里没 runtime 就会炸）
    app.ensure_index();
    assert!(!app.index_building, "三档锚点不建 cwd 索引");

    // 接着钻：`@../tu` → `../tui/` → `../tui/app.rs`（接受文件后收场）
    app.input.set_text("@../tu");
    assert_eq!(app.completions().0[0].0, "../tui/");
    app.palette_accept();
    assert_eq!(app.input.text(), "../tui/");
    assert!(app.palette_visible(), "接受目录后面板不倒");
    app.palette_accept();
    assert_eq!(app.input.text(), "../tui/app.rs");
    assert!(app.path_session.is_none(), "接受文件 = 结束");

    // `@/`：根目录（绝对路径）
    app.input.set_text("@/");
    let items = app.completions().0;
    assert!(!items.is_empty());
    assert!(items.iter().all(|(i, _)| i.starts_with('/')), "{items:?}");
    let screen = app.render_to_string(80, 24);
    assert!(squash(&screen).contains("▸/"), "{screen}");
}

/// 补全会话只活在「那条路径上」：打了空白 / 全选重打就结束，不会在别的文本上乱弹。
#[test]
fn path_session_ends_when_the_text_leaves_it() {
    let dir = files_tmp("session-end");
    let (mut app, _rx) = app_with_rx();
    app.file_index = Some(Arc::new(files::Index::build(&dir)));
    app.input.set_text("@src");
    app.palette_accept();
    assert!(app.palette_visible(), "接受目录后面板不倒");

    // 打了空白 = 去写别的了
    app.input.insert(" 看看");
    assert_eq!(app.file_token(), None);
    assert!(!app.palette_visible());

    // 全选重打（跟那条路径没关系了）也一样
    app.input.select_all();
    app.input.insert("hello");
    assert_eq!(app.file_token(), None);
    assert!(!app.palette_visible());
}

/// 后台索引回来：装上、清 `building`；建失败就静默降级（当作没索引）+ 一句提示。
#[test]
fn files_index_event_installs_the_index() {
    let dir = files_tmp("install");
    let (mut app, _rx) = app_with_rx();
    app.input.set_text("@app");
    app.index_building = true;
    app.on_turn_event(UiEvent::FilesIndex(Some(Arc::new(files::Index::build(
        &dir,
    )))));
    assert!(!app.index_building, "到了就不再算「在建」");
    assert!(!app.index_stale);
    assert!(app.palette_visible(), "索引到了就能弹面板");

    app.on_turn_event(UiEvent::FilesIndex(None));
    assert!(app.file_index.is_none());
    assert!(!app.palette_visible());
    // 降级不再写进消息流（用户没请求、也修不了），改成面板底部一行
    assert!(
        !app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::Notice(_))),
        "索引失败不该进消息流：{:?}",
        last_notice(&app)
    );
    assert!(
        app.file_panel_footer()
            .unwrap_or_default()
            .contains("索引失败"),
        "{:?}",
        app.file_panel_footer()
    );
}

/// 插入符位置每帧都要记下（`run` 用它在 `draw` 之后摆终端光标，IME 的候选框跟着它走）。
#[test]
fn caret_follows_the_input_insertion_point() {
    let mut app = test_app();
    let buf = render_buffer(&mut app, 80, 24);
    let (x, y) = app.caret.expect("渲染一帧就该有插入符位置");
    // 输入框最下面：上边框是最后一条 `─` 线，插入符在它下面一行、行首
    let border_y = (0..24)
        .rev()
        .find(|&y| buf[(0, y)].symbol() == "─")
        .expect("输入框上边框");
    assert_eq!((x, y), (0, border_y + 1));
    // 输入内容后跟着往后走（「你好」占 4 个显示列）
    app.input.insert("你好");
    render_buffer(&mut app, 80, 24);
    assert_eq!(app.caret, Some((4, y)));
}

#[test]
fn renders_header_history_and_hint() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("你好".into()));
    Cell::push_assistant_text(&mut app.transcript.cells, "**在**的");
    app.transcript
        .cells
        .push(Cell::Thought(Duration::from_millis(2100)));
    app.transcript.cells.push(Cell::Tool {
        name: "bash".into(),
        summary: "pwd".into(),
        status: Status::Ok,
        body: Some("/tmp".into()),
        manual: false,
    });
    app.transcript.cells.push(Cell::Notice("粘贴成功".into()));

    let screen = app.render_to_string(80, 24);
    let flat = squash(&screen);
    assert!(flat.contains("deepseek-flash"), "状态栏有模型：{screen}");
    assert!(flat.contains("›你好"), "{screen}");
    assert!(flat.contains("在的"), "助手正文：{screen}");
    assert!(flat.contains("Thoughtfor2.1s"), "思考耗时：{screen}");
    assert!(flat.contains("✓bash(pwd)"), "工具行：{screen}");
    assert!(!flat.contains("/tmp"), "默认简洁模式不展成功正文：{screen}");
    assert!(flat.contains("发送"), "底栏提示：{screen}");
    assert!(flat.contains("粘贴成功"), "{screen}");
}

/// 空白新会话：状态栏就显示 `0/<预算> (0.0%)`，消息流里也不该有键位提示行（键位现在在输入框 placeholder 里）。
#[test]
fn fresh_screen_shows_zero_usage_and_no_notice() {
    let mut app = test_app();
    let screen = app.render_to_string(80, 24);
    let flat = squash(&screen);
    assert!(!flat.contains("0calls"), "不再显示 0 calls：{screen}");
    assert!(flat.contains("0/920,576(0.0%)"), "新会话按 0 算：{screen}");
    assert!(
        !flat.contains("Tab补全命令"),
        "启动不推键位提示行：{screen}"
    );
    assert!(flat.contains("发送"), "底栏提示还在：{screen}");
}

/// resume：已有历史要回放进消息流（否则打开就是一片空白，看着像丢了对话）。
#[test]
fn resume_replays_history_into_the_message_stream() {
    let config = Config {
        model: "deepseek-flash".into(),
        ..Default::default()
    };
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let tools = crate::tools::Registry::new(Default::default());
    let mut session = Session::staging(&config, llm, tools);
    session
        .messages
        .push(crate::llm::Message::user("上次的问题"));
    session.messages.push(crate::llm::Message {
        role: "assistant".into(),
        content: Some(crate::llm::Content::Text("上次的回答".into())),
        ..Default::default()
    });
    let mut app = App::new(session, None, None).0;
    assert!(
        app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::User(_))),
        "历史消息要回放成单元格"
    );
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("›上次的问题"), "{flat}");
    assert!(flat.contains("上次的回答"), "{flat}");
}

/// resume：已有历史要回放进消息流（否则打开就是一片空白，看着像丢了对话）——
/// 顺带把**用户当初敲的话回填成输入历史**（`↑` / `PgUp` 能翻出来），助手 / 工具 / 合成的消息不算。
#[test]
fn resume_rebuilds_the_input_history_from_user_messages() {
    let config = Config {
        model: "deepseek-flash".into(),
        ..Default::default()
    };
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let tools = crate::tools::Registry::new(Default::default());
    let mut session = Session::staging(&config, llm, tools);
    session.messages.push(crate::llm::Message::user("第一句"));
    session.messages.push(crate::llm::Message::assistant("答"));
    // 注入的图片（`synthetic`）与扩展的 `hidden` 消息都不是用户敲的 → 不进历史
    session.messages.push(crate::llm::Message {
        role: "user".into(),
        synthetic: true,
        ..Default::default()
    });
    session.messages.push(crate::llm::Message {
        role: "user".into(),
        hidden: true,
        content: Some(crate::llm::Content::Text("扩展注入".into())),
        ..Default::default()
    });
    session.messages.push(crate::llm::Message::user("第二句"));
    let mut app = App::new(session, None, None).0;

    assert!(app.input.has_history(), "回填后要能翻历史");
    app.input.history_prev();
    assert_eq!(app.input.text(), "第二句", "最近一次在最前面");
    app.input.history_prev();
    assert_eq!(app.input.text(), "第一句");
    app.input.history_next();
    app.input.history_next();
    assert_eq!(app.input.text(), "", "翻完恢复草稿（这里是空）");
}

/// 有输入历史、输入框又空着时，`PgUp` 翻历史（不再滚消息流）；`PgDn` 在翻历史时往回走。
/// 没历史时那两个键还是滚消息流（`page_keys_and_alt_arrows_scroll_without_mouse_events`）。
#[test]
fn pgup_walks_the_input_history_when_the_box_is_empty() {
    let mut app = test_app();
    let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
    app.transcript.cells.push(Cell::User(long));
    app.render_to_string(60, 12);
    assert!(app.transcript.max_scroll() > 8, "内容得比可视区高");
    app.input.seed_history(["旧问题".to_string()]);

    app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "旧问题", "PgUp 提上历史里的句子");
    assert_eq!(app.transcript.scroll_value(), 0, "翻历史时不该同时滚消息流");
    app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(app.input.text(), "", "PgDn 翻回草稿");
    assert_eq!(app.transcript.scroll_value(), 0);

    // 已经不在翻历史了 → PgUp/PgDn 恢复「滚消息流」的老语义
    app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(app.transcript.scroll_value(), 0, "贴底时 PgDn 夹在 0");
}

#[test]
fn thinking_activity_shows_with_elapsed_time() {
    let mut app = test_app();
    app.activity = Activity::Thinking {
        since: Instant::now() - Duration::from_millis(1500),
    };
    let screen = app.render_to_string(80, 10);
    assert!(screen.contains("Thinking"), "{screen}");
    // `Instant` 没法伪造：机器忙的时候从造 `since` 到渲染可能已经过了几十毫秒，
    // 于是显示成 1.6s。容这两档，但**必须**是从起点算出来的数（不是 0.0s）。
    assert!(
        screen.contains("1.5s") || screen.contains("1.6s"),
        "计数要从计时起点算：{screen}"
    );
}

#[test]
fn paste_normalizes_newlines_and_log_warnings_become_notices() {
    let mut app = test_app();
    // CRLF / 孤立 CR 都当成换行
    app.on_terminal_event(Event::Paste("a\r\nb\rc".into()));
    assert_eq!(app.input.text(), "a\nb\nc");

    app.on_turn_event(UiEvent::Notice("[retry] 第 1 次".into()));
    assert!(
        matches!(app.transcript.cells.last(), Some(Cell::Notice(t)) if t.contains("retry")),
        "告警要进消息流，不是 stderr"
    );
}

#[test]
fn shift_enter_and_ctrl_j_break_line_instead_of_submitting() {
    let mut app = test_app();
    app.input.insert("第一行");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
    app.input.insert("第三行");
    assert_eq!(app.input.text(), "第一行\n\n第三行");
    assert!(
        app.transcript
            .cells
            .iter()
            .all(|c| !matches!(c, Cell::User(_))),
        "换行不该把内容发出去"
    );
}

#[test]
fn input_keeps_multiline_text_and_fills_its_height() {
    let mut app = test_app();
    app.input.insert("第一行");
    app.input.newline();
    app.input.insert("第二行");
    let screen = app.render_to_string(60, 24);
    let flat = squash(&screen);
    assert!(flat.contains("第一行"), "{screen}");
    assert!(flat.contains("第二行"), "输入框是多行的：{screen}");
}

#[test]
fn input_scrolls_to_keep_cursor_visible_when_taller_than_max() {
    let mut app = test_app();
    for i in 0..15 {
        if i > 0 {
            app.input.newline();
        }
        app.input.insert(&format!("第{i}行"));
    }
    let screen = app.render_to_string(60, 24);
    let flat = squash(&screen);
    assert!(
        flat.contains("第14行"),
        "超过高度上限（9 行）时输入框要自己滚到光标：\n{screen}"
    );
}

#[test]
fn ctrl_a_selects_all_so_next_input_replaces_it() {
    let mut app = test_app();
    app.input.insert("第一行\n第二行");
    app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
    app.input.insert("换掉");
    assert_eq!(app.input.text(), "换掉", "Ctrl+A 全选后输入应替换原文");
}

/// 造一个鼠标事件（框选测试用）。
fn mouse(kind: MouseEventKind, x: u16, y: u16) -> MouseEvent {
    MouseEvent {
        kind,
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }
}

/// 拖选从 `(x, y)` 到 `(x2, y2)`（先点后拖，不松手）。
fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
    app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        from.0,
        from.1,
    ));
    app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), to.0, to.1));
}

#[test]
fn copy_toast_floats_at_the_bottom_right_then_expires() {
    let mut app = test_app();
    app.toast("已复制 146 字符到剪贴板", true);
    let screen = app.render_to_string(48, 12);
    let flat = squash(&screen);
    assert!(
        flat.contains("已复制146字符到剪贴板"),
        "弹出提示：\n{screen}"
    );
    // 右下角：盒子最后一行的右端就是屏幕右端，且**不盖住输入框**
    let lines: Vec<&str> = screen.lines().collect();
    let box_bottom = lines.iter().rposition(|l| l.contains('已')).unwrap();
    assert!(
        box_bottom < app.input.rect().y as usize,
        "提示要浮在输入框上方：\n{screen}"
    );
    assert!(
        lines[box_bottom].trim_end().ends_with('│'),
        "贴着屏幕右侧（右边框就在最后一列）：\n{screen}"
    );
    // 到点自消（把截止时间拨到过去，下一帧就没了）
    let past = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    app.toast.as_mut().unwrap().until = past;
    let screen = app.render_to_string(48, 12);
    assert!(
        !squash(&screen).contains("已复制"),
        "3 秒后自动消失：\n{screen}"
    );
    assert!(app.toast.is_none(), "过期就清掉状态");
}

#[test]
fn retry_progress_is_one_block_per_flow_and_clears_at_the_end() {
    let mut app = test_app();
    // 无结构信息的进度（扩展的 `ui.progress`）：进消息流，同 key 一个块
    let retry = |key: &str, n: u32| UiEvent::Retry {
        key: key.into(),
        text: format!("[retry] {key}失败（boom），1.0s 后第 {n}/3 次重试"),
        retry: None,
    };
    app.on_turn_event(retry("流式请求", 1));
    let screen = app.render_to_string(80, 24);
    assert!(squash(&screen).contains("⟳[retry]流式请求失败"), "{screen}");
    assert!(squash(&screen).contains("第1/3次重试"), "{screen}");
    // 标记是半角字（宽度 2）——不能把行挤歪
    assert_eq!(Line::from("⟳ ").width(), 2);

    // 再重试一次：**还是只有一个块**，内容就地改写
    app.on_turn_event(retry("流式请求", 2));
    let screen = app.render_to_string(80, 24);
    assert_eq!(screen.matches('⟳').count(), 1, "只留一个块：\n{screen}");
    assert!(squash(&screen).contains("第2/3次重试"), "{screen}");
    assert!(
        !squash(&screen).contains("第1/3次重试"),
        "旧内容被改写：{screen}"
    );

    // 另一条流程（启动时拉模型列表）**各占一块**，不互相覆盖
    app.on_turn_event(retry("模型列表请求", 1));
    let screen = app.render_to_string(80, 24);
    assert_eq!(screen.matches('⟳').count(), 2, "两条流程各一块：\n{screen}");
    app.on_turn_event(retry("模型列表请求", 2));
    let screen = app.render_to_string(80, 24);
    assert_eq!(
        screen.matches('⟳').count(),
        2,
        "同 key 刷新不新增：\n{screen}"
    );
    let flat = squash(&screen);
    assert!(
        flat.contains("流式请求失败") && flat.contains("模型列表请求失败"),
        "{screen}"
    );

    // 这串进度结束（`with_retry` 出口）→ 只撤自己那块
    app.on_turn_event(UiEvent::RetryDone {
        key: "流式请求".into(),
    });
    let screen = app.render_to_string(80, 24);
    assert_eq!(screen.matches('⟳').count(), 1, "只撤自己那块：\n{screen}");
    let flat = squash(&screen);
    assert!(!flat.contains("流式请求失败"), "结束的那块要撤：{flat}");
    assert!(flat.contains("模型列表请求失败"), "别人的块不动：{flat}");

    // 模型开始出字 = 重试成功 → 所有临时进度块都撤掉
    app.on_turn_event(UiEvent::Turn(TurnEvent::ContentDelta {
        text: "好了".into(),
    }));
    let flat = squash(&app.render_to_string(80, 24));
    assert!(!flat.contains('⟳'), "恢复后不留重试块：{flat}");
    assert!(flat.contains("好了"), "正文照常：{flat}");
}

/// 退避重试（带结构信息）**不进消息流**：它去状态栏右下角（`Retry 1/5 after 2.1s`，
/// 带倒计时）；`RetryDone` 后那一格退回 `Waiting`，消息流从头到尾不多一行。
#[test]
fn llm_retry_shows_in_the_status_bar_instead_of_the_stream() {
    let mut app = test_app();
    let since = Instant::now();
    app.busy = true;
    app.activity = Activity::Waiting { since };
    let retry = |attempt: u32, n: usize| UiEvent::Retry {
        key: "流式请求".into(),
        text: format!("[retry] 流式请求失败（boom），2.1s 后第 {attempt}/{n} 次重试"),
        retry: Some(crate::ui::Retry {
            attempt,
            total: n as u32,
            delay: 2.1,
        }),
    };

    app.on_turn_event(retry(1, 5));
    let screen = app.render_to_string(80, 24);
    let status = screen.lines().last().expect("状态栏在最后一行");
    assert!(status.contains("Retry 1/5"), "状态栏要有重试：{status:?}");
    assert!(status.contains("after "), "带倒计时：{status:?}");
    assert!(!screen.contains('⟳'), "不进消息流：\n{screen}");
    assert!(
        !squash(&screen).contains("[retry]"),
        "不进消息流：\n{screen}"
    );

    // 再重试一次：同一格就地改写（不会多出一行）
    app.on_turn_event(retry(2, 5));
    let screen = app.render_to_string(80, 24);
    let status = screen.lines().last().unwrap();
    assert!(status.contains("Retry 2/5"), "{status:?}");
    assert!(!status.contains("Retry 1/5"), "旧内容被改写：{status:?}");

    // 这串重试结束（成功）→ 那一格退回「等响应」
    app.on_turn_event(UiEvent::RetryDone {
        key: "流式请求".into(),
    });
    let screen = app.render_to_string(80, 24);
    let status = screen.lines().last().unwrap();
    assert!(
        status.contains("Waiting"),
        "退避结束后退回 Waiting：{status:?}"
    );
    assert!(!status.contains("Retry"), "{status:?}");
    assert!(app.retry_key.is_none());
}

/// 两条流程并行时（回合请求 + 启动时拉模型列表）：**别人的 `RetryDone` 不该撤掉这一格**。
#[test]
fn another_flows_retry_done_leaves_the_bar_alone() {
    let mut app = test_app();
    app.busy = true;
    app.activity = Activity::Waiting {
        since: Instant::now(),
    };
    app.on_turn_event(UiEvent::Retry {
        key: "流式请求".into(),
        text: "[retry] …".into(),
        retry: Some(crate::ui::Retry {
            attempt: 1,
            total: 5,
            delay: 2.1,
        }),
    });
    app.on_turn_event(UiEvent::RetryDone {
        key: "模型列表请求".into(),
    });
    let status = app.render_to_string(80, 24);
    assert!(
        status.lines().last().unwrap().contains("Retry 1/5"),
        "别人的收尾不该把这一格撤掉",
    );
}

/// 退避重试只在**回合在跑**时上状态栏；一轮之外的后台重试（余额查询）仍进消息流。
#[test]
fn a_background_retry_stays_in_the_stream() {
    let mut app = test_app();
    assert!(!app.busy, "没回合在跑");
    app.on_turn_event(UiEvent::Retry {
        key: "余额查询".into(),
        text: "[retry] 余额查询失败（boom），1.0s 后第 1/5 次重试".into(),
        retry: Some(crate::ui::Retry {
            attempt: 1,
            total: 5,
            delay: 1.0,
        }),
    });
    let screen = app.render_to_string(80, 24);
    assert_eq!(screen.matches('⟳').count(), 1, "进消息流：\n{screen}");
    assert_eq!(app.activity, Activity::Idle, "不占状态栏那格");
}

/// 回合失败：错下面**不再**贴一句「回车即重试」（那句话已经改成输入框的 placeholder）。
#[test]
fn a_failed_turn_does_not_add_a_retry_hint_below_the_error() {
    let mut app = test_app();
    let snapshot = app.snapshot.clone();
    app.on_turn_event(UiEvent::TurnDone(
        Err(LlmError::Protocol("boom".into())),
        snapshot,
    ));
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("boom"), "错误要看得见：{flat}");
    assert!(!flat.contains("回车即重试"), "那行提示已经去掉：{flat}");
    // 换成输入框的 placeholder（空输入时才显示）
    assert!(
        flat.contains("上一回合失败·⏎重试"),
        "placeholder 里说：{flat}"
    );
}

/// **流式输出**（`UiEvent::ToolStream`）：追加到那条**正在跑**的工具行正文里，
/// 工具结算时被完整结果替换；没有在跑的行（晚到的尾巴）则静默丢弃。
#[test]
fn tool_stream_appends_to_the_running_row() {
    let mut app = test_app();
    app.lean = false; // 简洁模式会隐藏**成功**工具行的正文，这条用例要看正文
    app.on_turn_event(UiEvent::Turn(TurnEvent::ToolCall {
        name: "exec".into(),
        arguments: "{}".into(),
    }));
    app.on_turn_event(UiEvent::ToolStream {
        key: "exec".into(),
        chunk: "tick 0\n".into(),
    });
    app.on_turn_event(UiEvent::ToolStream {
        key: "exec".into(),
        chunk: "tick 1\n".into(),
    });
    let flat = squash(&app.render_to_string(60, 20));
    assert!(flat.contains("tick0"), "跑到一半的输出该看见：{flat}");
    assert!(flat.contains("tick1"), "{flat}");

    // 结算：完整结果替换流式那一段（不是叠加）
    app.on_turn_event(UiEvent::Turn(TurnEvent::ToolResult {
        name: "exec".into(),
        text: "最终结果".into(),
        arguments: "{}".into(),
        status: crate::tools::Status::Success,
    }));
    let flat = squash(&app.render_to_string(60, 20));
    assert!(flat.contains("最终结果"), "{flat}");
    assert!(!flat.contains("tick0"), "流式那一段该被替换：{flat}");

    // 没有在跑的行 → 丢弃，不 panic
    app.on_turn_event(UiEvent::ToolStream {
        key: "exec".into(),
        chunk: "late".into(),
    });
    let flat = squash(&app.render_to_string(60, 20));
    assert!(!flat.contains("late"), "晚到的尾巴该丢掉：{flat}");
}

#[test]
fn retry_block_is_replaced_by_the_error_when_the_turn_gives_up() {
    let mut app = test_app();
    app.on_turn_event(UiEvent::Retry {
        key: "流式请求".into(),
        text: "[retry] 请求失败（boom），1.0s 后第 3/3 次重试".into(),
        retry: None,
    });
    let snapshot = app.snapshot.clone();
    app.on_turn_event(UiEvent::TurnDone(
        Err(LlmError::Protocol("boom".into())),
        snapshot,
    ));
    let screen = app.render_to_string(80, 24);
    let flat = squash(&screen);
    assert!(flat.contains("boom"), "错误要看得见：{screen}");
    assert!(!flat.contains('⟳'), "回合结束不留临时进度：{screen}");
}

/// 每轮结束都留一枚**居中**的本地时刻（带日期）：正常收尾 / 失败收尾都有，且排在
/// 这次回合的所有产出之后。
#[test]
fn turn_end_appends_a_centered_clock() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::assistant("答完了"));
    let snapshot = app.snapshot.clone();
    app.on_turn_event(UiEvent::TurnDone(Ok(String::new()), snapshot.clone()));

    let stamp = match app.transcript.cells.last() {
        Some(Cell::Clock(t)) => t.clone(),
        _ => panic!("回合收尾要留一枚 Cell::Clock"),
    };
    // `YYYY-MM-DD HH:MM`：四位年 + 月日 + 空格 + 时刻
    assert_eq!(stamp.len(), 16, "`YYYY-MM-DD HH:MM`：{stamp}");
    let wanted = [(4, '-'), (7, '-'), (10, ' '), (13, ':')];
    assert!(
        stamp
            .chars()
            .enumerate()
            .all(|(i, c)| match wanted.iter().find(|(k, _)| *k == i) {
                Some((_, want)) => c == *want,
                None => c.is_ascii_digit(),
            }),
        "`YYYY-MM-DD HH:MM`：{stamp}"
    );
    assert!(
        matches!(
            app.transcript.cells[app.transcript.cells.len() - 2],
            Cell::Assistant { .. }
        ),
        "时刻排在正文后面"
    );

    // 居中：消息流宽 79（右边留 1 列滚动条）→ (79 - 16) / 2 = 31 格补白
    let screen = app.render_to_string(80, 24);
    let row = screen
        .lines()
        .find(|l| l.trim() == stamp)
        .expect("时刻要上屏");
    let start = row.chars().count() - row.trim_start().chars().count();
    assert!(
        (25..40).contains(&start),
        "居中（左边补白 {start} 格）：{row:?}"
    );

    // 失败收尾同样留一枚（那也是一轮的结束）
    app.on_turn_event(UiEvent::TurnDone(
        Err(LlmError::Protocol("boom".into())),
        snapshot,
    ));
    assert!(
        matches!(app.transcript.cells.last(), Some(Cell::Clock(_))),
        "失败收尾也要留时刻"
    );
}

#[test]
fn input_mouse_drag_selects_text_and_copies_on_release() {
    let mut app = test_app();
    app.input.insert("hello world");
    app.render_to_string(80, 12); // 先渲染一帧：控件才会记下区域（命中测试用）
    let rect = app.input.rect();
    assert!(rect.height > 0, "渲染后才有区域");
    // 内容区（上边框下面就是第一行内容）
    let (x, y) = (app.input.inner_rect().x, rect.y + 1);

    // 输入框里按下 + 拖到第 5 格 → 选中 "hello"
    app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), x, y));
    app.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), x + 5, y));
    assert_eq!(app.input.selection_text().as_deref(), Some("hello"));
    assert!(
        app.transcript.selection.is_none(),
        "输入框里拖选不该起消息流选区"
    );

    // 选中的单元格在屏幕上高亮成 accent 底（用的是控件自己的选中样式）
    let buf = render_buffer(&mut app, 80, 12);
    assert_eq!(
        buf[(x, y)].style().bg,
        Some(app.palette.accent),
        "输入框里的选中要高亮"
    );

    // 松开：写剪贴板 + 弹提示（无剪贴板时会提示失败，但提示本身要在）
    app.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), x + 5, y));
    assert!(app.toast.is_some(), "松开鼠标要弹一条提示");
    assert!(app.drag.is_none(), "松手后结束拖选状态");
}

#[test]
fn input_click_moves_cursor_and_escape_clears_selection() {
    let mut app = test_app();
    app.input.insert("第一行\n第二行");
    app.render_to_string(80, 12);
    let rect = app.input.rect();
    // 内容区（上边框下面就是第一行内容）
    let x = app.input.inner_rect().x;
    let (x, y) = (x, rect.y + 1);
    let second = (x, rect.y + 2);

    // 点第二行第 2 格：光标跟着走（上下行都能命中）
    app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        second.0 + 2,
        second.1,
    ));
    app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        second.0 + 2,
        second.1,
    ));
    let (line, col) = app.input.hit(second.0 + 2, second.1).expect("命中第二行");
    assert_eq!((line, col), (1, 1), "点在第 2 行第 2 格");
    assert!(app.input.selection_text().is_none(), "点一下不算选区");

    // 拖选后再按 Esc：先收选区（不是清空输入）
    app.input.insert("abcd");
    app.render_to_string(80, 12);
    drag(&mut app, (x, y), (x + 3, y));
    assert!(app.input.has_selection());
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!app.input.has_selection(), "Esc 收掉输入框选区");
    assert!(!app.input.is_empty(), "不能顺手把输入也清了");
}

#[test]
fn click_outside_the_input_does_not_touch_it() {
    let mut app = test_app();
    app.input.insert("abc");
    app.transcript.cells.push(Cell::User("日志内容".into()));
    app.render_to_string(80, 12);
    let body = app.body;
    // 消息流里拖：走的是消息流框选，输入框不受影响
    drag(&mut app, (body.x, body.y), (body.x + 3, body.y));
    assert!(app.transcript.selection.is_some());
    assert!(app.drag.is_some(), "拖动中记着拖的是哪个面");
    assert!(!app.input.has_selection());
    // 松开：走消息流那条收尾
    app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        body.x + 3,
        body.y,
    ));
    assert!(
        app.drag.is_none() && app.transcript.selection.is_none(),
        "消息流选区松开即取走"
    );
}

#[test]
fn drag_target_is_fixed_when_the_mouse_goes_down() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("日志内容".into()));
    app.input.insert("abc");
    app.render_to_string(80, 12);
    let body = app.body;
    let rect = app.input.rect();
    // 从消息流按下，一路拖到输入框上面：拖的还是消息流（按下那一刻定下的）
    app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        body.x,
        body.y,
    ));
    app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        rect.x + 2,
        rect.y + 1,
    ));
    assert_eq!(app.drag, Some(Surface::Log));
    assert!(!app.input.has_selection(), "没把输入框卷进来：{rect:?}");
}

#[test]
fn mouse_drag_copies_wrapped_line_as_one_line() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User(
        "hello world 这是一个很长的句子用来测试折行".into(),
    ));
    app.render_to_string(30, 12); // 先渲染一帧：App 才会记下区域 / 偏移 / 排版
    let body = app.body;
    drag(
        &mut app,
        (body.x, body.y),
        (body.x + body.width - 1, body.y + body.height - 1),
    );
    let text = app
        .transcript
        .take_selection_text()
        .expect("拖过内容就有选区");
    assert_eq!(
        text.trim_end(),
        "hello world 这是一个很长的句子用来测试折行",
        "软换行的长行复制回来是一行（行首 `› ` 装饰不进内容、字符一个不丢）：{text:?}"
    );
}

/// 从 buffer 里读一行的文本（按终端读法：宽字符占两格，后半格是个空格 → 跳过）。
fn row_text(buf: &ratatui::buffer::Buffer, x: u16, y: u16, width: u16) -> String {
    let mut out = String::new();
    let mut col = x;
    while col < x + width {
        let symbol = buf[(col, y)].symbol();
        let w = Line::from(symbol).width().max(1) as u16;
        out.push_str(symbol);
        col += w;
    }
    out.trim_end().to_string()
}

/// 滚到最上面后继续往更早处滚不该「空转」（用户：滚到最开始之后再往上滚，得先往下滚
/// **同样圈数**才真的动起来）。偏移现在两端都夹。
///
/// 口径：`scroll_from_bottom` = 离底部的行数（0 = 贴底跟随，越大越靠历史开头）。
#[test]
fn scrolling_stops_at_the_top_instead_of_banking_extra_ticks() {
    let mut app = test_app();
    let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
    app.transcript.cells.push(Cell::User(long));
    app.render_to_string(60, 12); // 先渲染一帧：`scroll` 靠上一帧的排版算贴顶位置
    let max = app.transcript.max_scroll();
    assert!(max > 4, "内容得比可视区高：{max}");

    // 一直往历史更早处滚（终端上报的 `ScrollDown`，见 `on_mouse`）：到头就夹住，不越界
    for _ in 0..(max as usize / 3 + 5) {
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 5, 5));
    }
    assert_eq!(app.transcript.scroll_value(), max, "滚到最开始就夹住");

    // 立刻能往回滚（不用先把空转的圈数滚回来）
    app.on_mouse(mouse(MouseEventKind::ScrollUp, 5, 5));
    assert_eq!(app.transcript.scroll_value(), max - 3);
    app.on_mouse(mouse(MouseEventKind::ScrollDown, 5, 5));
    assert_eq!(app.transcript.scroll_value(), max, "再往更早处还是顶");
    // PageUp / PageDown 走同一个 `scroll`：往下翻也一样不会低于贴底
    for _ in 0..(max as usize / 8 + 5) {
        app.transcript.scroll(-8);
    }
    assert_eq!(app.transcript.scroll_value(), 0, "滚到底就夹住");
}

/// 终端不上报鼠标事件时（OHOS 模拟器 / 某些 Windows 控制台）的滚动路径：
/// `PgUp`/`PgDn` 与 `Alt+↑/↓` 都得能用，而且方向得是「↑ = 看更早」。
#[test]
fn page_keys_and_alt_arrows_scroll_without_mouse_events() {
    let mut app = test_app();
    let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
    app.transcript.cells.push(Cell::User(long));
    app.render_to_string(60, 12); // 先渲染一帧：`scroll` 靠上一帧的排版算上限
    assert!(app.transcript.max_scroll() > 16, "内容得比可视区高得多");

    // PgUp = 往更早（正方向）、PgDn = 回底部
    app.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(app.transcript.scroll_value(), 8, "PgUp 该看更早的内容");
    app.on_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(app.transcript.scroll_value(), 0, "PgDn 回到底部跟随");

    // Alt+↑ / Alt+↓ 同向，步长与滚轮一致（3 行）
    app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert_eq!(app.transcript.scroll_value(), 3);
    app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
    assert_eq!(app.transcript.scroll_value(), 0);

    // 裸 ↑/↓ （无 Alt）仍然是输入框的历史 / 光标，不能误伤
    app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(app.transcript.scroll_value(), 0, "不加 Alt 不该滚历史区");
}

/// 内容变短（工具行结算、`/clear` 之类）时，旧的偏移也得跟着夹回去——
/// 否则会「明明已经在最上面，却还得先往下滚几圈」。
#[test]
fn shrinking_the_history_clamps_the_scroll_offset() {
    let mut app = test_app();
    let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
    app.transcript.cells.push(Cell::User(long));
    app.render_to_string(60, 12);
    for _ in 0..20 {
        app.transcript.scroll(3);
    }
    assert!(app.transcript.scroll_value() > 0, "先得真的滚到更早处了");

    app.transcript.cells.clear();
    app.transcript.cells.push(Cell::User("短".into()));
    app.render_to_string(60, 12);
    assert_eq!(
        app.transcript.scroll_value(),
        0,
        "内容变短 → 偏移夹回可用范围"
    );
}

/// 滚轮按位置分派：悬在输入框上且**输入框真的能滚** → 滚输入框（不碰消息流）；
/// 输入框没什么可滚的（或指针在消息流上）→ 滚消息流。
#[test]
fn wheel_over_the_input_scrolls_the_input_unless_it_cannot_scroll() {
    // ① 草稿比框高 → 滚轮给输入框
    let mut app = test_app();
    app.transcript
        .cells
        .push(Cell::User("消息流里的内容".into()));
    let draft: String = (0..20).map(|i| format!("第 {i} 行\n")).collect();
    app.input.set_text(draft.trim_end());
    let buf = render_buffer(&mut app, 40, 24);
    let inner = app.input.inner_rect();
    let input_rows = |buf: &ratatui::buffer::Buffer| -> Vec<String> {
        (0..inner.height)
            .map(|i| row_text(buf, inner.x, inner.y + i, inner.width))
            .collect()
    };
    let before = input_rows(&buf);
    let flow_before = app.transcript.scroll_value();
    app.on_mouse(mouse(MouseEventKind::ScrollUp, inner.x + 1, inner.y));
    let after = input_rows(&render_buffer(&mut app, 40, 24));
    assert_ne!(before, after, "滚轮该滚输入框自己的视口");
    assert_eq!(app.transcript.scroll_value(), flow_before, "消息流不该被滚");

    // ② 草稿装得下 → 滚轮照旧给消息流（光标常停在输入框上，不能变成一块死区）
    let mut app = test_app();
    let long: String = (0..40).map(|i| format!("第 {i} 行\n")).collect();
    app.transcript.cells.push(Cell::User(long));
    app.input.set_text("短");
    app.render_to_string(40, 24);
    assert!(
        app.transcript.max_scroll() > 4,
        "消息流得能滚，否则这条用例没意义"
    );
    app.transcript.scroll(3);
    assert_eq!(app.transcript.scroll_value(), 3);
    let inner = app.input.inner_rect();
    app.on_mouse(mouse(MouseEventKind::ScrollUp, inner.x + 1, inner.y));
    assert_eq!(app.transcript.scroll_value(), 0, "滚轮该给消息流");
}

#[test]
fn dragging_paints_the_selection_in_accent() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("选中我".into()));
    app.render_to_string(30, 12);
    let (x, y) = (app.body.x, app.body.y);
    drag(&mut app, (x, y), (x + 3, y));
    let buf = render_buffer(&mut app, 30, 12);
    assert_eq!(
        buf[(x, y)].style().bg,
        Some(app.palette.accent),
        "选中的单元格换成 accent 底（终端选择的同款）"
    );
    assert_ne!(
        buf[(x + 20, y)].style().bg,
        Some(app.palette.accent),
        "选区外的单元格不受影响"
    );
}

#[test]
fn selection_uses_absolute_rows_so_it_follows_scrolling() {
    let mut app = test_app();
    for i in 0..20 {
        app.transcript.cells.push(Cell::Notice(format!("第{i}行")));
    }
    app.render_to_string(30, 12);
    app.transcript.scroll(-8); // 往上看（PgUp / 滚轮的效果）
    app.render_to_string(30, 12); // 重渲染：App 才会记下新的 scroll_top
    assert!(app.transcript.top > 0, "先真的滚上去了");
    let (x, y) = (app.body.x, app.body.y);
    let bottom = y + app.body.height - 1;
    // 从第二条可见行拖到底：滚上去后可见的已经不是最后几行
    drag(&mut app, (x, y + 1), (x + 5, bottom));
    let text = app.transcript.take_selection_text().unwrap_or_default();
    let first = text
        .lines()
        .find(|l| l.starts_with("· 第"))
        .unwrap_or_default()
        .to_string();
    assert!(
        first.starts_with("· 第"),
        "选到的是当前可见的那一行：{text:?}"
    );
    assert!(
        first != "· 第19行",
        "滚上去之后选到的不该是最后一行：{text:?}"
    );
}

#[test]
fn escape_clears_the_selection_and_click_outside_does_not_start_one() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("abc".into()));
    app.render_to_string(30, 12);
    // 点输入框 / 底栏那一带（消息流区域之外）不该起选区
    app.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 0, 11));
    assert!(app.transcript.selection.is_none(), "区域外按下不算选区");
    // 区域内拖选，然后 Esc 收掉
    let (x, y) = (app.body.x, app.body.y);
    drag(&mut app, (x, y), (x + 2, y));
    assert!(app.transcript.selection.is_some());
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.transcript.selection.is_none(), "Esc 先收选区");
}

#[test]
fn input_border_highlights_focus_and_shell_mode() {
    let mut app = test_app();
    let (w, h) = (40u16, 12u16);
    let accent = app.palette.accent;
    let tool = app.palette.tool;

    let buf = render_buffer(&mut app, w, h);
    let border_y = app.input.rect().y;
    let fg = |x: u16| buf[(x, border_y)].style().fg;
    assert_eq!(fg(0), Some(accent), "聚焦时输入框上边框是强调色");
    assert_eq!(fg(w - 1), Some(accent), "整条边框线都高亮，不只开头");

    app.input.insert("!pwd");
    let buf = render_buffer(&mut app, w, h);
    assert_eq!(
        buf[(0, border_y)].style().fg,
        Some(tool),
        "输入以 `!` 开头（shell 模式）切工具色"
    );
}

/// 键位提示现在住在输入框的 placeholder 里（空输入时才显示），不再单独占一行。
#[test]
fn hint_lives_in_the_input_placeholder() {
    let mut app = test_app();
    let (w, h) = (60u16, 24u16);
    let screen = app.render_to_string(w, h);
    let flat = squash(&screen);
    // ⚠ 末行是空的时候 `str::lines()` 不会多吐一条，所以用屏幕高度当基准，别用 lines().len()
    let rows: Vec<&str> = screen.lines().collect();
    let row = |y: usize| rows.get(y).copied().unwrap_or("");
    assert!(flat.contains("⏎发送"), "空输入时显示键位提示：\n{screen}");
    // 提示在输入框内容的第一行；输入框只在下面留一行（状态栏）
    let rect = app.input.rect();
    assert_eq!(rect.bottom(), h - 1, "输入框下方只剩状态栏：{rect:?}");
    assert!(
        squash(row(rect.y as usize + 1)).contains("⏎发送"),
        "\n{screen}"
    );
    assert!(
        squash(row(rect.y as usize + 2)).is_empty(),
        "最后一行留白：\n{screen}"
    );

    // placeholder 语义：有字就不显示
    app.input.insert("你好");
    let flat = squash(&app.render_to_string(w, h));
    assert!(!flat.contains("⏎发送"), "输入框里有字时不占位：{flat}");

    // 回合进行中换文案（这行字就在光标待的地方，比原来那行更显眼）
    app.busy = true;
    app.input.clear();
    let flat = squash(&app.render_to_string(w, h));
    assert!(flat.contains("Esc停止"), "忙时提示 Esc：{flat}");
}

/// 状态栏（模型 / 目录 / 用量 / 活动）在最**下**方，屏幕第一行就是消息流。
/// 余额事件 → 状态栏**左边**出现 `¥110.00`（跟在用量后面）；活动指示独占**右边**。
#[test]
fn balance_lands_in_the_status_bar() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("你好".into()));
    // 100 列：名字 + 用量 + 余额 + 右侧的活动指示都放得下，名字不会被截
    let (w, h) = (100u16, 16u16);
    let before = app.render_to_string(w, h);
    assert!(!before.contains('¥'), "还没拿到就不显示：{before}");

    app.on_turn_event(UiEvent::Balance(Ok(crate::llm::Balance {
        is_available: true,
        balance_infos: vec![crate::llm::BalanceInfo {
            currency: "CNY".into(),
            total_balance: "110.00".into(),
            granted_balance: "10.00".into(),
            topped_up_balance: "100.00".into(),
        }],
    })));
    let screen = app.render_to_string(w, h);
    let status = screen.lines().last().expect("状态栏在最后一行");
    assert!(status.starts_with("deepseek-flash high ·"), "{status:?}");
    assert!(
        status.contains("0/920,576 (0.0%) │ ¥110.00"),
        "余额紧跟在用量后面（都在左边）：{status:?}"
    );
    assert!(app.balance_supported, "查成功过 → 以后每回合刷新");

    // 活动指示转圈/计时贴到右边（不会把用量/余额推来推去）
    app.activity = Activity::Waiting {
        since: Instant::now(),
    };
    let screen = app.render_to_string(w, h);
    let status = screen.lines().last().unwrap();
    assert!(status.starts_with("deepseek-flash high ·"), "{status:?}");
    assert!(status.ends_with("Waiting… 0.0s"), "{status:?}");
    assert!(status.contains("¥110.00"), "{status:?}");

    // 查询失败（非 DeepSeek 端点常见）→ 不再自动重试；已显示的值先留着
    app.activity = Activity::Idle;
    app.on_turn_event(UiEvent::Balance(Err(LlmError::Protocol("404".into()))));
    assert!(!app.balance_supported);
    assert!(
        app.render_to_string(w, h)
            .lines()
            .last()
            .unwrap()
            .contains("¥110.00"),
        "拿不到新的就先留旧的"
    );
}

/// `/thinking` 改了深度 → 状态栏（快照）跟着变；补全面板的「← 当前」也读同一份。
///
/// ⚠ 会话的 `Config` 仍显式指定 `config_file`（临时路径）：现在 `/thinking` **不写**配置文件，
/// 这个用例正是靠它钉住那件事（断言文件**没被创建**）。
#[test]
fn thinking_change_shows_up_in_the_status_bar() {
    let dir = std::env::temp_dir().join(format!("pie-tui-thinking-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let config = crate::config::Config {
        model: "deepseek-flash".into(),
        config_file: Some(dir.join("config.toml")),
        ..Default::default()
    };
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let tools = crate::tools::Registry::new(Default::default());
    let mut app = App::new(Session::staging(&config, llm, tools), None, None).0;

    let before = app.render_to_string(90, 16);
    assert!(
        before.contains("deepseek-flash high ·"),
        "起手的深度来自配置：{before}"
    );

    app.command("thinking low");

    let after = app.render_to_string(90, 16);
    assert!(
        after.contains("deepseek-flash low ·"),
        "换了深度状态栏就要变：{after}"
    );
    assert!(!after.contains(" high "), "旧深度要消失：{after}");
    let status = after.lines().last().expect("状态栏在最后一行");
    assert!(
        status.starts_with("deepseek-flash"),
        "模型名紧跟视图指示（不再有 `pie` 前缀）：{status:?}"
    );
    // `/thinking` 是**会话级**的：状态栏变了，但配置文件**不该被写**（否则整个项目的
    // 默认思考深度就被一次会话内的尝试改了）
    assert!(
        !dir.join("config.toml").exists(),
        "`/thinking` 不该写配置文件：{}",
        dir.join("config.toml").display()
    );

    // 补全面板的「← 当前」读的是同一份快照
    app.input.set_text("/thinking ");
    let (matches, replace_from) = app.completions();
    assert!(replace_from.is_none(), "`/` 命令是整条替换");
    assert!(
        matches
            .iter()
            .any(|(cmd, desc)| cmd == "/thinking low" && desc.contains("当前")),
        "{matches:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 正文在流式增量的**首个**分片上开表，后面的分片不许重设（否则永远 0.0s）。
#[test]
fn streaming_timer_starts_once_and_keeps_ticking() {
    fn since_of(app: &App) -> Option<Instant> {
        match app.activity {
            Activity::Streaming { since } => Some(since),
            _ => None,
        }
    }
    let mut app = test_app();
    app.activity = Activity::Thinking {
        since: Instant::now(),
    };
    app.on_turn_event(UiEvent::Turn(TurnEvent::ContentDelta {
        text: "第一".into(),
    }));
    let started = since_of(&app).expect("第一个增量开表");
    std::thread::sleep(std::time::Duration::from_millis(20));
    app.on_turn_event(UiEvent::Turn(TurnEvent::ContentDelta {
        text: "第二".into(),
    }));
    assert_eq!(since_of(&app), Some(started), "第二个增量不能把起点往后挪");
}

#[test]
fn status_bar_lives_at_the_bottom() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("你好".into()));
    let (w, h) = (70u16, 20u16);
    let screen = app.render_to_string(w, h);
    let rows: Vec<&str> = screen.lines().collect();
    let last = squash(rows[h as usize - 1]);
    assert!(last.contains("deepseek-flash"), "状态栏在最下：\n{screen}");
    assert!(last.contains("0/920,576"), "带上下文用量：\n{screen}");
    // 第一行就是消息流内容（没有顶栏了）
    assert!(
        squash(rows[0]).contains("›你好"),
        "消息流从第一行开始：\n{screen}"
    );
    // 输入框在状态栏上方
    assert_eq!(app.input.rect().bottom(), h - 1, "{}", app.input.rect().y);
}

#[test]
fn single_line_input_keeps_one_blank_row_inside_the_box() {
    let mut app = test_app();
    app.input.insert("只有一行");
    let (w, h) = (60u16, 24u16);
    let screen = app.render_to_string(w, h);
    let rows: Vec<&str> = screen.lines().collect();
    let row = |y: usize| rows.get(y).copied().unwrap_or("");
    let rect = app.input.rect();
    assert_eq!(rect.height, 3, "默认 3 行高");
    assert!(
        squash(row(rect.y as usize + 1)).contains("只有一行"),
        "输入文本在内容第一行：\n{screen}"
    );
    assert!(
        squash(row(rect.y as usize + 2)).is_empty(),
        "下方留一行空白（默认 3 行高）：\n{screen}"
    );
}

#[test]
fn long_input_line_wraps_instead_of_scrolling() {
    let mut app = test_app();
    app.input.insert(&"a".repeat(200));
    let screen = app.render_to_string(40, 24);
    let visible = screen.chars().filter(|c| *c == 'a').count();
    assert!(
        visible > 120,
        "长行要折行显示（水平滚动只露 40 个）：
{screen}"
    );
}

#[test]
fn wrapped_input_scrolls_to_keep_cursor_visible() {
    let mut app = test_app();
    // 宽 40 → 25 个显示行，远超 9 行上限 → 控件自己滚到光标（光标在尾部）
    app.input.insert(&"x".repeat(1000));
    let screen = app.render_to_string(40, 24);
    let visible = screen.chars().filter(|c| *c == 'x').count();
    assert!(
        visible > 300,
        "折行后超上限时要滚到光标处（应看到满 9 行）：
{screen}"
    );
}

#[test]
fn bottom_stays_visible_when_lines_wrap() {
    let mut app = test_app();
    // 每条都很长（显示宽度 40 下必然折成多行）：逻辑行数 ≠ 显示行数
    for i in 0..20 {
        app.transcript.cells.push(Cell::Notice(format!(
            "第{i}条 {}",
            "很长很长的中文内容".repeat(8)
        )));
    }
    let screen = app.render_to_string(40, 20);
    assert!(
        squash(&screen).contains("第19条"),
        "折行后底部内容必须可见：\n{screen}"
    );
}

#[test]
fn tool_lines_and_notices_are_compact_by_default() {
    let mut app = test_app();
    // 100 行 ≈ 900 字（**超过 500**）：展示层自己截，不依赖 Session 上游截断
    // （`tool_result` 事件的 text 现在是原样的，见 `Session::tool_call`）
    let long_body: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    assert!(long_body.len() > 500);
    app.transcript.cells.push(Cell::Tool {
        name: "bash".into(),
        summary: "seq 1 100".into(),
        status: Status::Fail,
        body: Some(long_body),
        manual: false,
    });
    let screen = app.render_to_string(80, 60);
    let flat = squash(&screen);
    assert!(flat.contains("✗bash(seq1100)"), "{screen}");
    assert!(flat.contains("line1"), "{screen}");
    assert!(!flat.contains("line100"), "正文截断：{screen}");
    assert!(flat.contains("已省略"), "{screen}");
}

#[test]
fn multiline_notices_break_into_lines() {
    let mut app = test_app();
    app.push_notice("第一行\n第二行");
    let screen = app.render_to_string(40, 10);
    assert!(squash(&screen).contains("·第一行"), "首行带 ·：{screen}");
    let second = screen.lines().find(|l| l.contains('二')).expect("第二行");
    assert!(
        second.starts_with("  ") && !second.trim_start().starts_with('·'),
        "续行缩进对齐且不再带 ·：{screen}"
    );
}

/// 已移除的 `/stop` `/paste` `/quit`：不当事给模型，只提醒改用什么（别静默变成一条消息）。
#[test]
fn removed_commands_are_not_sent_as_messages() {
    let mut app = test_app();
    for (cmd, needle) in [("/stop", "Esc"), ("/paste", "Ctrl+G"), ("/quit", "/exit")] {
        app.input.set_text(cmd);
        app.submit();
        assert!(!app.busy, "{cmd} 不该起回合");
        assert!(
            !app.transcript
                .cells
                .iter()
                .any(|c| matches!(c, Cell::User(_))),
            "{cmd} 不该进消息流（那是发给模型的）"
        );
        let notice = last_notice(&app);
        assert!(
            notice.contains(needle),
            "{cmd} → 提示里该说 {needle}：{notice}"
        );
    }
    assert!(!app.should_quit, "/quit 不再退出（只有 /exit 与 Ctrl+C）");

    // 回合进行中敲任何东西：右下角浮一条就走（不进消息流）
    app.busy = true;
    app.input.set_text("/stop");
    app.submit();
    app.busy = false;
    let toast = app.toast.as_ref().expect("busy 撞回来该有 toast");
    assert!(toast.text.contains("Esc"), "{}", toast.text);
}

/// `/help` 走**面板**而不是消息流：输入框变成 `/`（面板列全部命令），底下一行非 `/` 的入口。
#[test]
fn help_opens_the_panel_instead_of_writing_a_message() {
    let (mut app, _rx) = app_with_rx();
    app.input.set_text("/help");
    app.submit();
    assert!(
        !app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::Notice(_))),
        "帮助不该再进消息流"
    );
    assert_eq!(
        app.input.text(),
        "/",
        "输入框变成 `/`，面板自然列出全部命令"
    );
    assert!(app.help_panel, "底部的非 `/` 入口脚注要挂上");
    assert!(app.palette_visible());
}

/// Esc 停下时**不发 toast、不进消息流**：状态栏已经是 `Stopping`，收尾还有一条「已停止」。
#[test]
fn stopping_does_not_write_a_stream_line() {
    let (mut app, _rx) = app_with_rx();
    app.busy = true;
    app.request_stop();
    assert!(
        matches!(app.activity, Activity::Stopping { .. }),
        "状态栏要进入 Stopping"
    );
    assert!(
        !app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::Notice(_))),
        "停止请求不该进消息流"
    );
    assert!(
        app.toast.is_none(),
        "停回合不该弹 toast（停完还要挂 3 秒的提示只会碍事）"
    );
}

/// 回合在跑时，**看不见的选区不许吐掉 Esc**：鼠标拖到窗口外松开 → `Up` 永远收不到，
/// 高亮可能早就不在屏幕上了，状态里却还揣着一个选区。以前它排在 `busy` 前面，
/// 结果是「工具在跑，按 Esc 没反应」（得按两下）。
#[test]
fn a_stuck_selection_does_not_eat_the_stop_escape() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("abc".into()));
    app.render_to_string(30, 12);
    let (x, y) = (app.body.x, app.body.y);
    drag(&mut app, (x, y), (x + 2, y));
    assert!(app.transcript.selection.is_some(), "先造一个挂着不走的选区");

    app.busy = true;
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(app.activity, Activity::Stopping { .. }),
        "一次 Esc 就该停回合（不能先拿去做选区收尾）"
    );

    // 面板不一样：它在屏幕上，用户看得见自己收起了一个面板 —— 仍旧先收面板
    app.activity = Activity::Idle;
    app.info_panel = Some(("/task".to_string(), PanelBody::Lines(Vec::new())));
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.info_panel.is_none(), "第一下只收面板");
    assert!(app.activity == Activity::Idle, "这一下不该顺带停回合");
}

/// 最后一条 Notice 文本（命令反馈都走它）。
fn last_notice(app: &App) -> String {
    app.transcript
        .cells
        .iter()
        .rev()
        .find_map(|c| match c {
            Cell::Notice(t) => Some(t.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// 面板内容摊平成一行行文本（断言用；两种 body 统一成字符串）。
fn panel_text(app: &App) -> String {
    let (_, body) = app.info_panel.as_ref().expect("面板该开着");
    match body {
        PanelBody::Lines(lines) => lines
            .iter()
            .map(|(t, _)| t.clone())
            .collect::<Vec<_>>()
            .join("\n"),
        PanelBody::Rendered(text) => text
            .lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// `/task` 走**面板**（不进消息流，也不拿会话锁）；带 id 看单个。
#[test]
fn task_command_opens_the_info_panel() {
    let mut app = durable_app();
    let before = app.transcript.cells.len();
    app.command("task");
    let (for_input, _) = app.info_panel.as_ref().expect("面板该开着");
    // 执行命令时输入框已经被清空了 —— 记的该是「触发那一刻」的内容
    assert_eq!(*for_input, app.input.text());
    assert!(!panel_text(&app).trim().is_empty());
    assert_eq!(app.transcript.cells.len(), before, "面板不进消息流");

    // `/info <id>`：找不到就给一句人话，不 panic（`/task` 现在只管创建）
    app.command("info t-nope");
    assert!(
        panel_text(&app).contains("没有这个 agent"),
        "{}",
        panel_text(&app)
    );

    // 输入一变就收起（由 draw 负责；这里直接验证判定条件）
    app.input.set_text("/task x");
    let stale = app
        .info_panel
        .as_ref()
        .is_some_and(|(for_input, _)| *for_input != app.input.text());
    assert!(stale, "输入变了 → 面板该被判定为过期");
}

/// `/task` 只列**在跑的**（监控要看“现在”）；`/task all` 列全部。
#[tokio::test]
async fn task_lists_only_running_by_default() {
    let dir = std::env::temp_dir().join(format!("pie-taskview-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut app = durable_app_at(&dir);
    app.view_render = false; // 测试里不起子进程

    // 造两条：一条已结束（没有租约）、一条在跑（持着租约）
    let children = app.task_children.clone();
    let mut leases = Vec::new();
    for (name, hold) in [("t-done", false), ("t-live", true)] {
        let d = children.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let rt = serde_json::json!({
            "type": "custom", "id": "e1", "timestamp": "2026-12-05T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": 999_999, "started": 1_700_000_000_000u64, "mode": "once"}
        });
        std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n")).unwrap();
        std::fs::write(d.join(".running"), "").unwrap();
        if hold {
            // 持住租约 = 活着（判活只看锁）
            let lease = std::fs::File::create(d.join(".running")).unwrap();
            lease.lock().unwrap();
            leases.push(lease);
        }
    }

    app.command("task");
    let text = panel_text(&app);
    assert!(text.contains("t-live"), "在跑的该出现：{text}");
    assert!(
        !text.contains("t-done"),
        "已结束的不该出现在 `/task`：{text}"
    );

    app.command("task all");
    let text = panel_text(&app);
    assert!(text.contains("t-done") && text.contains("t-live"), "{text}");

    drop(leases);
    let _ = std::fs::remove_dir_all(&dir);
}

/// **第一次**按下 `/task` 时面板是代码兜底（`Lines`）——模型结果到了必须换成 `Rendered`。
///
/// 这一条钉的是一个真 bug：以前用“当前是不是 `Rendered`”来决定要不要刷新面板，
/// 于是第一次的结果永远换不上去，屏幕一直停在「（模型视图渲染中…）」。
#[tokio::test]
async fn task_view_result_replaces_the_code_fallback() {
    let mut app = durable_app();
    app.command("task");
    assert!(
        matches!(app.info_panel, Some((_, PanelBody::Lines(_)))),
        "第一次按下该先给代码兜底"
    );
    assert!(app.info_panel_is_tasks, "面板要记着“我是任务列表”");

    app.apply_task_view(
        Some("| id | state |\n| --- | --- |\n| t-x | running |".into()),
        None,
    );
    assert!(
        matches!(app.info_panel, Some((_, PanelBody::Rendered(_)))),
        "结果到了就该换成渲染后的表"
    );
    assert!(panel_text(&app).contains("t-x"));
    assert!(!app.task_view.inflight);
}

/// 模型视图回来了：面板换成渲染后的 markdown；过期后 `R` 会再发起一次。
#[tokio::test]
async fn task_view_result_replaces_the_panel() {
    let mut app = durable_app();
    app.view_render = false;
    // 先塞一份“旧的”模型视图，让面板走 Rendered 分支
    app.task_view.md = Some("| id | state |\n| --- | --- |\n| t-1 | running |".into());
    app.task_view.at = Some(Instant::now());
    app.command("task");
    assert!(matches!(app.info_panel, Some((_, PanelBody::Rendered(_)))));

    // 新结果到了 → 内容换掉
    app.task_view.inflight = true;
    app.apply_task_view(
        Some("| id | state |\n| --- | --- |\n| t-2 | running |".into()),
        None,
    );
    let text = panel_text(&app);
    assert!(text.contains("t-2"), "{text}");
    assert!(!text.contains("t-1"), "{text}");
    assert!(!app.task_view.inflight, "inflight 该被清掉");
}

/// `Esc` 能手动收掉 `/task` 的面板（第一下只收界面，不当停止键）。
#[test]
fn esc_closes_the_info_panel() {
    let mut app = test_app();
    app.command("task");
    assert!(app.info_panel.is_some(), "面板该开着");

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.info_panel.is_none(), "Esc 该收掉 /task 的面板");
    assert!(!app.busy, "空闲时 Esc 不该开始/停止回合");
    // 消息流里不该多出“当前没有正在跑的回合”那句（Esc 被面板吃掉了）
    assert!(
        !app.transcript.cells.iter().any(|c| matches!(
            c,
            Cell::Notice(t) if t.contains("没有正在跑的回合")
        )),
        "收面板不该顺带触发停止提示"
    );
}

/// 回合进行中：**只读命令**（`/task`）照常能用，普通输入仍被挡（toast，不进消息流）。
#[test]
fn read_only_commands_survive_a_busy_turn() {
    let mut app = test_app();
    app.busy = true;

    app.input.set_text("/task");
    app.submit();
    assert!(
        app.info_panel.is_some(),
        "`/task` 不拿会话锁，回合进行中该能用（监控恰恰那时最需要）"
    );

    // 普通输入照旧被挡：进 toast，不进消息流
    let before = app.transcript.cells.len();
    app.toast = None;
    app.input.set_text("你好");
    app.submit();
    assert_eq!(app.transcript.cells.len(), before, "回合进行中不该发出去");
    assert!(
        app.toast
            .as_ref()
            .is_some_and(|t| t.text.contains("回合进行中")),
        "该给一条 toast"
    );

    // 会拿锁的命令也照旧被挡
    app.toast = None;
    app.input.set_text("/status");
    app.submit();
    assert!(app.toast.is_some(), "`/status` 要锁，busy 时该被挡");
}

/// `/task <文本>` 的前置旋钮：只吃开头连续的 `key=value`，其余整段是任务描述。

/// tab 里的回车是「递话」，但**斜杠命令不是话**（全是给 pie 的）。先递话的话
/// `/info` / `/send` / `/tab` 会被喂给子 agent —— 那个 tab 就再也退不出来了。
#[test]
fn slash_commands_still_work_inside_an_agent_tab() {
    let mut app = durable_app();
    let d = app.task_children.join("t-c");
    std::fs::create_dir_all(&d).unwrap();
    let seed = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), seed).unwrap();

    // 真按键路径：`/tab t-c` + ⏎
    app.input.set_text("/tab t-c");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let key = app.tabs.active_key().expect("tab 该打开").to_string();
    assert!(key.ends_with("/t-c"), "key = agent 全名（{key}）");

    // `/tab`（列出来）在 tab 里也照样当命令跑：不递给孩子、视图不动
    app.input.set_text("/tab");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        app.tabs.active_key().map(str::to_string),
        Some(key.clone()),
        "列 tab 不该把视图收掉"
    );
    assert_eq!(
        app.outbox.get(&key).map_or(0, Vec::len),
        0,
        "命令不该被当话递给孩子 agent"
    );

    // 退出统一走 `Esc`（`/tab off` 已删）：这个 agent 已经结束，没活可取消 → 收掉视图
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        app.tabs.active_key().is_none(),
        "Esc 在没活干的 tab 里该退出去"
    );
    assert!(!app.status_extra.contains_key("ui:tab"));
}

/// `Esc` 在**没活可取消**的 tab 里就是“收掉视图回对话”。
#[test]
fn esc_closes_a_tab_with_nothing_to_cancel() {
    let mut app = durable_app();
    let d = app.task_children.join("t-b");
    std::fs::create_dir_all(&d).unwrap();
    // 只有 runtime 记录、`.running` 没人持锁 → 这个 agent 已经结束（没活可取消）
    let seed = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), seed).unwrap();

    app.command("tab t-b");
    let key = app.tabs.active_key().expect("tab 该打开").to_string();

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.tabs.active_key().is_none(), "Esc 该退出去");
    assert!(!app.tabs.contains(&key), "没活干时 Esc 收掉视图");
    assert!(!app.status_extra.contains_key("ui:tab"));
}

/// `Esc` 在 agent tab 里：**第一下停工具（留在 tab），第二下（没新动静）关闭 tab 回主界面**。
#[cfg(unix)]
#[test]
fn esc_in_agent_tab_stops_then_closes() {
    use std::os::unix::process::CommandExt as _;

    let mut app = durable_app();
    let d = app.task_children.join("t-live");
    std::fs::create_dir_all(&d).unwrap();
    // 一个真进程当“孩子”：**独立进程组**（`kill_group` 打的就是这个组）
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("起 sleep");
    let pid = child.id();
    std::fs::write(
            d.join(crate::entry::FILE),
            format!(
                "{{\"type\":\"custom\",\"id\":\"e1\",\"timestamp\":\"2026-12-05T10:00:00\",\"custom_type\":\"runtime\",\"data\":{{\"pid\":{pid}}}}}\n"
            ),
        )
        .unwrap();
    // `.running` 的独占锁 = “还活着”（`alive` 只看这个，不看 pid）
    let lease = std::fs::File::create(d.join(".running")).unwrap();
    lease.lock().unwrap();

    app.command("tab t-live");
    let key = app.tabs.active_key().expect("tab 该打开").to_string();

    // 第一下：停活，**留在 tab 里**
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(
        app.tabs.active_key().map(str::to_string),
        Some(key.clone()),
        "停工具的那一下不该把视图收掉"
    );
    assert!(
        app.toast.is_none(),
        "打断不发 toast（停完就完了，不要再挂个提示）"
    );

    // 真打断了：sleep 收到 SIGINT（兜底自己 kill，不把测试拖 30 秒）
    let mut died = false;
    for _ in 0..150 {
        if child.try_wait().unwrap().is_some() {
            died = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if !died {
        let _ = child.kill();
    }
    drop(lease);
    assert!(
        died,
        "sleep 该被 SIGINT 带走（kill_group 打的是它的进程组）"
    );

    // 第二下（它没再产出任何东西）：关闭 tab，回主界面
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.tabs.active_key().is_none(), "第二下 Esc 该退出 tab");
    assert!(!app.tabs.contains(&key), "视图收掉");
    assert!(!app.status_extra.contains_key("ui:tab"));
}

/// 它又动了（轨迹里冒出新条目）→ “已经停过”作废，下一发 Esc 又该是“停”。
#[cfg(unix)]
#[test]
fn a_running_child_takes_fresh_esc_after_new_output() {
    let mut app = durable_app();
    let d = app.task_children.join("t-again");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
            d.join(crate::entry::FILE),
            concat!(
                r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
                "\n"
            ),
        )
        .unwrap();

    app.command("tab t-again");
    let key = app.tabs.active_key().expect("tab 该打开").to_string();
    assert!(!app.tabs.get(&key).unwrap().stopped());

    app.tabs.get_mut(&key).unwrap().mark_stopped();
    assert!(app.tabs.get(&key).unwrap().stopped());

    // 追加一条轨迹（= 它又干活了）→ 标记清掉
    let more = concat!(
        r#"{"type":"message","id":"e2","timestamp":"2026-12-05T10:00:05","message":{"role":"assistant","content":"又开工了"}}"#,
        "\n"
    );
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(d.join(crate::entry::FILE))
        .unwrap();
    f.write_all(more.as_bytes()).unwrap();
    drop(f);

    app.tabs
        .get_mut(&key)
        .unwrap()
        .poll(std::time::Instant::now() + std::time::Duration::from_secs(1)); // 越过 200ms 节流
    assert!(
        !app.tabs.get(&key).unwrap().stopped(),
        "有新产出 → 下一发 Esc 又该是“停”"
    );
}

/// `/task follow <id>` 进 tail 视图；`Esc` 退出（这是**唯一**出口：`/tab off` 已删）。
#[test]
fn task_follow_opens_and_escapes_back() {
    let mut app = durable_app();
    // 造一个“子会话目录”：一条 runtime + 一条 assistant
    let d = app.task_children.join("t-y");
    std::fs::create_dir_all(&d).unwrap();
    let body = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n",
        r#"{"type":"message","id":"e2","timestamp":"2026-12-05T10:00:01","message":{"role":"assistant","content":"干完了"}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), body).unwrap();
    std::fs::write(d.join(".running"), "").unwrap();

    app.command("tab t-y");
    assert_eq!(
        app.tabs.active().map(|v| v.label()),
        Some("t-y"),
        "该进 tail 视图（key = agent 全名，label = 短名）"
    );
    assert!(app.tabs.active_key().is_some_and(|k| k.ends_with("/t-y")));
    assert_eq!(
        app.status_extra.get("ui:tab").map(String::as_str),
        Some("[t-y]"),
        "状态栏上有标记（短名不截断）"
    );

    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.tabs.active_key().is_none(), "Esc 该退出 tail");
    assert!(!app.status_extra.contains_key("ui:tab"));

    // `/tab off` 已经删了：敲了也不会把视图弄没，只给一句“改用 Esc”
    app.command("tab t-y");
    assert!(app.tabs.active_key().is_some());
    let before = app.tabs.active_key().map(str::to_string);
    app.command("tab off");
    assert!(
        last_notice(&app).contains("已移除") && last_notice(&app).contains("Esc"),
        "要找一句人话：{}",
        last_notice(&app)
    );
    assert_eq!(
        app.tabs.active_key().map(str::to_string),
        before,
        "`/tab off` 不应再能关掉视图"
    );

    // 收掉之后 `/tab` 还能再打开一个（视图是窗口，不是状态）
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.tabs.active_key().is_none());
    assert!(
        app.tabs.resolve("t-y").is_none(),
        "Esc 是收掉视图（不是只切回对话）"
    );
    app.command("tab t-y");
    assert!(app.tabs.active_key().is_some(), "`/tab` 能再打开");

    // `/task` 现在只管创建：follow 这类子命令已经没了（/tab /info /cancel /send 各管一摊）
}

/// 在 `task:<id>` 的 tab 里回车 = **给那个子 agent 递话**（不是给主 agent 发问），
/// 那句话先进 tab 的**出站队列**（画面板区）、等它读到才从队列里摘掉。
#[test]
fn enter_in_a_task_tab_sends_to_the_task() {
    let mut app = durable_app();
    let d = app.task_children.join("t-s");
    std::fs::create_dir_all(&d).unwrap();
    // `scan` 只认“有轨迹”的目录：给一条 runtime + 一条 assistant（与别的 tail 用例同形）
    let seed = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n",
        r#"{"type":"message","id":"e2","timestamp":"2026-12-05T10:00:01","message":{"role":"assistant","content":"在跑"}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), seed).unwrap();
    // 让 `send_to` 认为它**还在跑**：`.running` 被别人持着独占锁（同进程自己持即可）
    let lease = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(d.join(".running"))
        .unwrap();
    let _ = lease.try_lock();

    app.command("tab t-s");
    assert_eq!(app.tabs.active().map(|v| v.label()), Some("t-s"));

    app.input.set_text("先别改 tests");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

    // ① 递到了它的 inbox
    let inbox = std::fs::read_to_string(d.join("inbox.jsonl")).unwrap_or_default();
    assert!(inbox.contains("先别改 tests"), "该投进 inbox：{inbox}");
    // ② **没有**进对话消息流（那不是给主 agent 的）
    assert!(
        !app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::User(t) if t.contains("先别改"))),
        "不该进对话消息流"
    );
    // ③ 出站队列 → 面板区（`› ` + 文本）：**只有那句话本身**，不再补“待 x 读到”那种说明行
    let key = app.tabs.active_key().unwrap().to_string();
    assert_eq!(app.outbox.get(&key).map_or(0, Vec::len), 1);
    let out = app.outbox_lines(&key);
    assert_eq!(out.len(), 1, "只画那句话本身，不额外补说明行：{out:?}");

    // ④ 它读到了（轨迹里冒出同文本的 user 消息）→ 队列摸空
    let line = serde_json::json!({
        "type": "message", "id": "m1", "timestamp": "2026-12-09T10:00:00",
        "message": {"role": "user", "content": "先别改 tests"}
    });
    // **追加**（不是重写）：tail 按字节偏移读，重写成更短的文件会让它一直停在 EOF 之后
    use std::io::Write as _;
    let mut fh = std::fs::OpenOptions::new()
        .append(true)
        .open(d.join(crate::entry::FILE))
        .unwrap();
    writeln!(fh, "{line}").unwrap();
    let key = app.tabs.active_key().unwrap().to_string();
    app.tabs
        .get_mut(&key)
        .unwrap()
        .poll(std::time::Instant::now() + std::time::Duration::from_millis(500));
    // 队列的真相在 `App.outbox`：`tabs.poll` 返回“读到了哪几条”，由 `App` 摸掉
    let read = app
        .tabs
        .get_mut(&key)
        .unwrap()
        .poll(std::time::Instant::now() + std::time::Duration::from_millis(500));
    assert!(read.is_empty(), "已经读过一次了：第二发不该再报");
}

/// `/info` / `/exit` 这几条 agent 级命令：解析、拒绝、列表形态。
#[test]
fn agent_commands_resolve_and_refuse_sensibly() {
    let mut app = durable_app();
    // 造两条 agent（扁平账本 + parent 字段）
    for (name, parent, mode) in [("a1", "", "resident"), ("a2", "", "once")] {
        let d = app.task_children.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let line = serde_json::json!({
            "type": "custom", "id": "e1", "timestamp": "2026-12-09T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": 1, "started": 1, "mode": mode, "prompt": "盯一下", "parent": parent}
        });
        std::fs::write(d.join(crate::entry::FILE), format!("{line}\n")).unwrap();
    }

    // `/info main`：主会话进面板
    app.command("info main");
    let text = panel_text(&app);
    assert!(text.contains("main") && text.contains("chat"), "{text}");

    // `/info a1`：那条 agent（mode=resident）
    app.command("info a1");
    let text = panel_text(&app);
    assert!(text.contains("a1") && text.contains("resident"), "{text}");

    // `/info *`：列表形态
    app.command("info *");
    let text = panel_text(&app);
    assert!(text.contains("a1") && text.contains("a2"), "{text}");

    // `/exit main`：拒绝，并且**不**退出 pie
    app.command("exit main");
    assert!(!app.should_quit, "`/exit main` 不该退出");
    assert!(last_notice(&app).contains("/exit"), "{}", last_notice(&app));

    // `/send` 只收单个：`*` 命中 2 个 → 拒
    app.command("send * hi");
    assert!(
        last_notice(&app).contains("只收单个"),
        "{}",
        last_notice(&app)
    );
}

/// 收掉视图不丢“待读”：`Esc` 退出 tab 之后 `/tab` 再打开，队列还在。
///
/// 这里用一个**真进程**当孩子（不只是占位 pid）：第一发 `Esc` 会向它的进程组发 SIGINT，
/// 第二发（没新动静）才把视图收掉——收掉时才把待读队列暂存到 `app.outbox`。
#[cfg(unix)]
#[test]
fn closing_a_tab_stashes_the_outbox_until_reopened() {
    use std::os::unix::process::CommandExt as _;

    let mut app = durable_app();
    let d = app.task_children.join("t-o");
    std::fs::create_dir_all(&d).unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .expect("起 sleep");
    std::fs::write(
            d.join(crate::entry::FILE),
            format!(
                "{{\"type\":\"custom\",\"id\":\"e1\",\"timestamp\":\"2026-12-05T10:00:00\",\"custom_type\":\"runtime\",\"data\":{{\"pid\":{}}}}}\n",
                child.id()
            ),
        )
        .unwrap();
    let lease = std::fs::File::create(d.join(".running")).unwrap();
    lease.lock().unwrap();

    app.command("tab t-o");
    app.input.set_text("先别改 tests");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let key = app.tabs.active_key().unwrap().to_string();
    assert_eq!(app.outbox.get(&key).map_or(0, Vec::len), 1);

    // 第一发 `Esc`：停活（留在 tab）；第二发：收掉视图（队列**留在 outbox**）
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.tabs.active_key().is_some(), "第一发只停活");
    app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.tabs.active_key().is_none(), "第二发退出 tab");
    assert_eq!(app.outbox.get(&key).map(Vec::len), Some(1));

    let _ = child.kill();
    drop(lease);

    // 再打开同一个 agent → 队列还在（它根本就没动过：真相只有 `outbox` 一份）
    app.command("tab t-o");
    let key2 = app.tabs.active_key().unwrap().to_string();
    assert_eq!(key, key2);
    assert_eq!(
        app.outbox.get(&key2).map_or(0, Vec::len),
        1,
        "收掉再打开，待读队列不该丢"
    );
}

/// 扩展推的 tab 与主界面、agent tab **共用同一块正文实现**：折行、滚动、拖选复制都白拿。
///
/// 以前它是另一套（`LinesTab`）：长行截断、不能滚、不能拖选。
#[test]
fn an_extension_tab_gets_the_same_body_as_the_main_view() {
    use crate::ui::{Msg, TabLine, TabOp};

    let mut app = test_app();
    let long = "长".repeat(200); // 远超 80 列：走“按宽度折行”那条路
    let mut lines: Vec<TabLine> = (0..40)
        .map(|i| TabLine {
            text: format!("第 {i} 行"),
            style: crate::ui::TabStyle::Plain,
        })
        .collect();
    lines.push(TabLine {
        text: long.clone(),
        style: crate::ui::TabStyle::Accent,
    });

    app.on_ui(Msg::Tab {
        key: "board:B".into(),
        op: TabOp::Open { label: "B".into() },
    });
    app.on_ui(Msg::Tab {
        key: "board:B".into(),
        op: TabOp::Push { lines },
    });
    app.command("tab board:B");
    assert_eq!(app.tabs.active_key(), Some("board:B"));

    app.render_to_string(80, 20);
    let total = app.body().total();
    assert!(
        total > 41,
        "长行该折成多行（与消息流同一个 `Pane`），实际 {total}"
    );
    assert!(app.body().max_scroll() > 0, "内容超过一屏 → 能滚");

    // 滚一下：真的离开贴底（以前扩展 tab 根本没有滚动这个概念）
    app.body_mut().scroll(5);
    assert_eq!(app.body().scroll_value(), 5);

    // 拖选能取到文本（与消息流同一套 `slice_text`）：先重画一次，让几何与 `top` 对齐
    app.render_to_string(80, 20);
    let (x, y) = (app.body.x, app.body.y);
    drag(&mut app, (x, y), (x + 3, y));
    assert!(app.body().selection.is_some(), "扩展 tab 里也能起选区");
    let text = app.body_mut().take_selection_text();
    assert!(
        text.is_some_and(|t| !t.is_empty()),
        "扩展 tab 里也能拖选复制"
    );

    // `TabPush` 是**整份替换**
    app.on_ui(Msg::Tab {
        key: "board:B".into(),
        op: TabOp::Push {
            lines: vec![TabLine {
                text: "只剩一行".into(),
                style: crate::ui::TabStyle::Dim,
            }],
        },
    });
    let mut app2 = app;
    let screen = squash(&app2.render_to_string(80, 20));
    assert_eq!(
        app2.body().cells.len(),
        1,
        "push 是整份替换（旧的 41 行没了）"
    );
    assert!(screen.contains("只剩一行"), "新内容该画出来：{screen}");
    assert!(!screen.contains("第0行"), "旧内容不该还留着");
}

/// 跟着文件的 tab **不吃** `ui.tab-push`（那会和孩子写的轨迹打架）。
#[test]
fn a_followed_agent_tab_ignores_pushes() {
    use crate::ui::{Msg, TabLine, TabOp};

    let mut app = durable_app();
    let d = app.task_children.join("t-p");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
            d.join(crate::entry::FILE),
            concat!(
                r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
                "\n"
            ),
        )
        .unwrap();

    app.command("tab t-p");
    let key = app.tabs.active_key().unwrap().to_string();
    let before = app.tabs.get(&key).unwrap().body.cells.len();
    app.on_ui(Msg::Tab {
        key: key.clone(),
        op: TabOp::Push {
            lines: vec![TabLine {
                text: "外部想盖掉它".into(),
                style: crate::ui::TabStyle::Plain,
            }],
        },
    });
    assert_eq!(
        app.tabs.get(&key).unwrap().body.cells.len(),
        before,
        "跟文件的 tab 不接受 push"
    );
}

/// **`/tab exec` 里能看到每格代码与输出**：driver 每跑完一格写一条 `custom{exec}`
/// （不进 `messages`，所以只有这条 tail 看得到）。
#[test]
fn exec_cells_show_up_in_the_tab() {
    let mut app = durable_app();
    let d = app.task_children.join("t-x");
    std::fs::create_dir_all(&d).unwrap();
    let body = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n",
        r#"{"type":"custom","id":"e2","timestamp":"2026-12-05T10:00:01","custom_type":"exec","data":{"code":"print(20+1)","stdout":"21\n","status":"ok","ms":3}}"#,
        "\n",
        r#"{"type":"custom","id":"e3","timestamp":"2026-12-05T10:00:02","custom_type":"exec","data":{"code":"1/0","stdout":"","error":"ZeroDivisionError: division by zero","status":"error","ms":1}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), body).unwrap();

    app.command("tab t-x");
    let flat = squash(&app.render_to_string(60, 20));
    assert!(flat.contains("»print(20+1)"), "代码首行要看得到：{flat}");
    assert!(flat.contains("21"), "输出尾巴也要：{flat}");
    assert!(
        flat.contains("ZeroDivisionError"),
        "失败那格给最后一行：{flat}"
    );
    // 不是 `exec` 的 custom（runtime）不该混进来
    assert!(!flat.contains("pid"), "{flat}");
}

/// **`Cell::Plain` 不带尾部空行**：一条 exec 里代码/输出紧挨着，只在**条目之间**空一行。
#[test]
fn exec_cells_have_no_double_spacing() {
    let mut app = durable_app();
    let d = app.task_children.join("t-spacing");
    std::fs::create_dir_all(&d).unwrap();
    let body = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n",
        r#"{"type":"custom","id":"e2","timestamp":"2026-12-05T10:00:01","custom_type":"exec","data":{"code":"a = 1","stdout":"1\n2\n","status":"ok","ms":1}}"#,
        "\n",
        r#"{"type":"custom","id":"e3","timestamp":"2026-12-05T10:00:02","custom_type":"exec","data":{"code":"b = 2","stdout":"3\n","status":"ok","ms":1}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), body).unwrap();

    app.command("tab t-spacing");
    app.render_to_string(60, 20);
    // 条目 1：代码 1 行 + 输出 2 行 = 3 行；空 1 行；条目 2：代码 1 + 输出 1 = 2 行
    assert_eq!(
        app.tabs.active().unwrap().body.total(),
        3 + 1 + 2,
        "一条条目内不该有空行，只在条目之间空一行"
    );
}

/// 代码 **前 200 行**（多了给 `...`），输出只留**尾巴 50 行**（截断时先说省了多少）。
#[test]
fn exec_cells_truncate_code_and_output() {
    let mut app = durable_app();
    let d = app.task_children.join("t-trunc");
    std::fs::create_dir_all(&d).unwrap();
    let code: String = (1..=250).map(|i| format!("code_line_{i}\n")).collect();
    let out: String = (1..=80).map(|i| format!("out_line_{i}\n")).collect();
    let entry = serde_json::json!({
        "type": "custom", "id": "e2", "timestamp": "2026-12-05T10:00:01",
        "custom_type": "exec",
        "data": {"code": code, "stdout": out, "status": "ok", "ms": 1}
    });
    let seed = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), format!("{seed}{entry}\n")).unwrap();

    app.command("tab t-trunc");
    let cells = &app.tabs.active().unwrap().body.cells;
    let text: Vec<String> = cells
        .iter()
        .map(|c| match c {
            crate::tui::pane::Cell::Plain { text, .. } => text.clone(),
            _ => String::new(),
        })
        .collect();
    // 代码：200 行 + 一行 `...`
    assert!(
        text.iter().any(|t| t.contains("code_line_200")),
        "第 200 行要看得到"
    );
    assert!(
        !text.iter().any(|t| t.contains("code_line_201")),
        "第 201 行该被截掉"
    );
    assert!(
        text.iter().any(|t| t.trim() == "..."),
        "代码截断要留一行 `...`"
    );
    // 输出：没说省了多少 + 只留最后 50 行
    assert!(
        text.iter().any(|t| t.contains("前 30 行省略")),
        "80 行输出 → 省 30 行：{text:?}"
    );
    assert!(
        text.iter().any(|t| t.contains("out_line_80")),
        "最后一行要看得到"
    );
    assert!(
        !text.iter().any(|t| t.contains("out_line_30")),
        "第 30 行该被截掉"
    );
}

/// tab 里**不自造 placeholder**：输入框就是主界面那一个（在哪个 tab 由状态栏的标记说明）。
#[test]
fn a_tab_does_not_have_its_own_placeholder() {
    let mut app = durable_app();
    let d = app.task_children.join("t-d");
    std::fs::create_dir_all(&d).unwrap();
    let seed = concat!(
        r#"{"type":"custom","id":"e1","timestamp":"2026-12-05T10:00:00","custom_type":"runtime","data":{"pid":7}}"#,
        "\n"
    );
    std::fs::write(d.join(crate::entry::FILE), seed).unwrap();
    // 没有 `.running` = 已结束

    app.command("tab t-d");
    let key = app.tabs.active_key().unwrap().to_string();
    // 视图不自造 placeholder：`Tab` 没有 `hint()`，落回 `status::hint_text`（主界面那句）
    assert!(app.tabs.get(&key).is_some());
}

/// `/info` `/cancel` `/exit` `/send` 的第一个参数补 agent 名；**通配字符一出现就停**。
#[test]
fn agent_arg_completion_stops_at_globs() {
    let mut app = durable_app();
    for name in ["c01", "c02", "c0a"] {
        let d = app.task_children.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let line = serde_json::json!({
            "type": "custom", "id": "e1", "timestamp": "2026-12-09T10:00:00",
            "custom_type": "runtime",
            "data": {"pid": 1, "started": 1, "mode": "once", "prompt": "", "parent": ""}
        });
        std::fs::write(d.join(crate::entry::FILE), format!("{line}\n")).unwrap();
    }

    // `/send c0` → 三个候选（+ main 不合前缀，不出现）
    app.input.set_text("/send c0");
    let items = app.agent_arg_completions().expect("该接管");
    let names: Vec<&str> = items.iter().map(|(c, _)| c.as_str()).collect();
    assert_eq!(
        names,
        vec!["/send c01", "/send c02", "/send c0a"],
        "{names:?}"
    );

    // `/info c0` 同理
    app.input.set_text("/info c0");
    assert_eq!(app.agent_arg_completions().unwrap().len(), 3);

    // 已经在写通配 → 不补
    for pat in ["/send c0*", "/cancel c0?", "/info c0[0-9]", "/exit **"] {
        app.input.set_text(pat);
        assert!(
            app.agent_arg_completions().is_none(),
            "`{pat}` 是在写 pattern，不该补"
        );
    }

    // `/send` 进了正文 → 不补
    app.input.set_text("/send c01 先别改 tests");
    assert!(app.agent_arg_completions().is_none());

    // `/cancel *`（只列一个通配）也不补
    app.input.set_text("/cancel *");
    assert!(app.agent_arg_completions().is_none());

    // main 只有一个字母时能补到
    app.input.set_text("/info ma");
    let items = app.agent_arg_completions().unwrap();
    assert_eq!(items[0].0, "/info main", "{items:?}");
}

/// `/tab ` 的补全：已打开的 tab + 树里的 agent，都是**真实名字**。
#[test]
fn tab_completion_lists_real_names() {
    let mut app = durable_app();
    let d = app.task_children.join("a1");
    std::fs::create_dir_all(&d).unwrap();
    let line = serde_json::json!({
        "type": "custom", "id": "e1", "timestamp": "2026-12-09T10:00:00",
        "custom_type": "runtime",
        "data": {"pid": 1, "started": 1, "mode": "resident", "prompt": "", "parent": ""}
    });
    std::fs::write(d.join(crate::entry::FILE), format!("{line}\n")).unwrap();

    app.input.set_text("/tab ");
    let items = app.tab_completions().expect("该接管 /tab 的补全");
    let names: Vec<&str> = items.iter().map(|(c, _)| c.as_str()).collect();
    assert!(
        !names.contains(&"/tab off"),
        "`/tab off` 已删（退出统一走 Esc）：{names:?}"
    );
    // agent 用**全名**（含会话段），描述里带短名
    assert!(
        names.contains(&"/tab a1"),
        "补**短名**（树内唯一、最好打）：{names:?}"
    );
    assert!(
        items
            .iter()
            .any(|(_, d)| d.contains("/") && d.contains("a1")),
        "描述里给全名（`/chat-…/a1`）：{items:?}"
    );

    // 敲了 `of` 也不给 `off`（那个子命令没了），也不硬去匹配名字
    app.input.set_text("/tab of");
    let items = app.tab_completions().unwrap();
    assert!(items.is_empty(), "`off` 不再是子命令：{items:?}");
}

/// `/cancel` 在主会话上 = **Esc 的语义**：没有回合就什么也不做（不弹消息）。
#[test]
fn cancel_on_main_is_silent_when_idle() {
    let mut app = test_app();
    let before = app.transcript.cells.len();
    app.command("cancel");
    assert_eq!(app.transcript.cells.len(), before, "不该往消息流里塞一句话");
}

/// `/cancel <id>`：找不到那个 agent 就给一句人话，并且让状态栏下一帧重算。
#[test]
fn cancel_reports_unknown_agent() {
    let mut app = durable_app();
    app.command("cancel nope");
    let last = last_notice(&app);
    assert!(last.contains("没有这个 agent"), "{last}");
}

/// 状态栏那段：`N tasks` / `R/T tasks`，没有 task 时摘掉。
#[test]
fn task_hint_counts_and_clears() {
    let mut app = durable_app();
    app.refresh_task_hint(std::time::Instant::now());
    assert!(!app.status_extra.contains_key("tasks"), "没 task 就不占位");

    // 磁盘上放一条“已结束”的记录 → scan 认它（`.running` 没人持锁 = ended）
    let d = app.task_children.join("t-x");
    std::fs::create_dir_all(&d).unwrap();
    let rt = serde_json::json!({
        "type": "custom", "id": "e2", "timestamp": "2026-12-05T10:00:00",
        "custom_type": "runtime",
        "data": {"pid": 999_999, "started": 1_700_000_000_000u64}
    });
    std::fs::write(d.join(crate::entry::FILE), format!("{rt}\n")).unwrap();
    std::fs::write(d.join(".running"), "").unwrap();

    // 已结束的不占状态栏（只显示在跑的）
    app.task_hint_at = None;
    app.refresh_task_hint(std::time::Instant::now());
    assert!(
        !app.status_extra.contains_key("tasks"),
        "ended 的不该上状态栏"
    );

    // 持住租约 = 在跑 → 才有那一段
    let lease = std::fs::OpenOptions::new()
        .write(true)
        .open(d.join(".running"))
        .unwrap();
    lease.lock().unwrap();
    app.task_hint_at = None;
    app.refresh_task_hint(std::time::Instant::now());
    assert_eq!(
        app.status_extra.get("tasks").map(String::as_str),
        Some("1 running")
    );
    drop(lease);

    // 清掉 → 段摘掉
    std::fs::remove_dir_all(&d).unwrap();
    app.task_hint_at = None;
    app.refresh_task_hint(std::time::Instant::now());
    assert!(!app.status_extra.contains_key("tasks"));
}

/// `/clear` 归档当前窗口（**消息流不动**，刚归档的东西还能往上翻），
/// `/reset` 只清历史（消息流也清）。
///
/// ⚠ 走 `PIE_HOME` 临时目录：会话（含它下面的 `windows/`）与配置都写在那下面，
/// 不重定向就落到用户真实的 `~/.pie/`。
#[test]
fn clear_archives_window_and_reset_wipes_history() {
    let _g = crate::config::ENV_LOCK.lock_ok();
    let dir = std::env::temp_dir().join(format!("pie-tui-clear-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    crate::config::set_env("PIE_HOME", &dir);

    let mut app = durable_app();
    app.transcript.cells.push(Cell::User("旧消息".into()));
    app.session.try_lock().expect("空闲").push_user("旧问题");

    app.command("clear");
    let notice = last_notice(&app);
    assert!(notice.contains("窗口块"), "{notice}");
    assert!(
        dir.join("sessions").exists(),
        "窗口块落在会话目录下的 windows/"
    );
    assert!(
        notice.contains(&*dir.join("sessions").display().to_string())
            && !notice.contains(".pie/windows"),
        "提示要给真实目录（会话目录下的 windows/）：{notice}"
    );
    assert!(
        app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::User(_))),
        "clear 不该清屏：{}",
        last_notice(&app)
    );
    {
        let guard = app.session.try_lock().expect("空闲");
        assert_eq!(guard.compaction.windows.len(), 1, "会话手上多了一个窗口块");
        assert_eq!(guard.messages.len(), 2, "system + 窗口摘要");
    }

    app.command("reset");
    assert!(
        !app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::User(_))),
        "reset 清屏（只剩命令反馈那条 Notice）"
    );
    assert!(
        last_notice(&app).contains("已清空"),
        "{}",
        last_notice(&app)
    );
    assert_eq!(app.session.try_lock().expect("空闲").messages.len(), 1);
}

#[test]
fn bang_alone_does_nothing() {
    let mut app = test_app();
    app.input.insert("!");
    app.submit();
    assert!(app.transcript.cells.is_empty(), "空命令不产生行");
    assert!(!app.busy);
}

/// 上一回合失败（重试用完 / 网络 / 服务端错）后：**空输入回车 = 重试**，
/// 不用再手打一句「继续」。重试**不新增提问**，历史里那条报错也会先被清掉。
#[tokio::test]
async fn enter_on_an_empty_input_retries_the_failed_turn() {
    // 故意给个 reqwest 解析不了的地址：回合立刻失败、不联网、不重试
    let config = crate::config::Config {
        base_url: "不是地址".into(),
        max_retries: 0,
        ..Default::default()
    };
    let (mut app, mut rx) = app_with_rx_for(config);

    // 先真发一句：它必定失败
    app.input.set_text("看一下这个 bug");
    app.submit();
    assert!(app.busy, "发送后进回合");
    pump_until_turn_done(&mut app, &mut rx).await;
    assert_eq!(
        app.pending,
        status::Pending::Retry,
        "失败后该进入「回车即重试」状态"
    );
    assert!(
        squash(&app.render_to_string(80, 24)).contains("⏎重试"),
        "输入框提示该说回车重试：{}",
        squash(&app.render_to_string(80, 24))
    );

    // **空输入**按回车：重试（不新增用户消息）
    app.input.set_text("");
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.busy, "空输入回车也要起一回合（重试）");
    assert_eq!(app.pending, status::Pending::None, "起手后提示该收掉");
    assert_eq!(
        app.transcript
            .cells
            .iter()
            .filter(|c| matches!(c, Cell::User(_)))
            .count(),
        1,
        "重试不该再画一条用户消息"
    );

    pump_until_turn_done(&mut app, &mut rx).await;
    // 重试也失败了：但历史里提问仍只有一条、报错也仍只一条（旧的先被清掉）
    {
        let guard = app.session.try_lock().expect("回合已结束");
        let roles: Vec<&str> = guard.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["system", "user", "assistant"], "{roles:?}");
        assert_eq!(guard.turn_count, 1, "重试不是新的一问");
    }
    assert_eq!(
        app.pending,
        status::Pending::Retry,
        "又失败了 → 还能接着按回车重试"
    );
}

/// `-r` 载入的会话末尾悬着一轮没跑完（最后一条是没人回答的 user）：
/// **不该自动发请求**，但空输入按 ⏎ 就是「继续」（不新增提问）。
#[tokio::test]
async fn enter_on_an_empty_input_continues_a_resumed_turn() {
    let config = crate::config::Config {
        base_url: "不是地址".into(),
        max_retries: 0,
        ..Default::default()
    };
    let llm = crate::llm::LlmClient::new(&config).expect("client");
    let mut session = Session::staging(
        &config,
        llm,
        crate::tools::Registry::new(Default::default()),
    );
    // 模拟 `-r`：历史末尾是一句没人回答的提问
    session.push_user("接着上次那个 channel 配置的事");
    let (mut app, mut rx) = App::new(session, None, None);
    // 载入即进「可继续」状态，但**没有**起回合（不花钱）
    assert_eq!(
        app.pending,
        status::Pending::Continue,
        "末尾悬着一轮 → 回车该能继续"
    );
    assert!(!app.busy, "`-r` 不该自动发请求");
    assert!(
        squash(&app.render_to_string(80, 24)).contains("⏎继续"),
        "输入框提示该说继续：{}",
        squash(&app.render_to_string(80, 24))
    );

    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.busy, "空输入回车要起回合（继续那一轮）");
    assert_eq!(app.pending, status::Pending::None);
    // 界面上不该多出一条用户消息（历史里那句提问还在）
    assert_eq!(
        app.transcript
            .cells
            .iter()
            .filter(|c| matches!(c, Cell::User(_)))
            .count(),
        1,
        "继续不该再画一条用户消息"
    );
    pump_until_turn_done(&mut app, &mut rx).await;
    {
        let guard = app.session.try_lock().expect("回合已结束");
        let users = guard.messages.iter().filter(|m| m.role == "user").count();
        assert_eq!(users, 1, "仍然只有原来那一句提问（失败收尾也不算提问）");
    }
}

/// 等到一次 `TurnDone` 并落到界面上（顺带吃掉沿途的模型列表 / 余额事件）。
async fn pump_until_turn_done(app: &mut App, rx: &mut UnboundedReceiver<UiEvent>) {
    while let Some(event) = rx.recv().await {
        let done = matches!(event, UiEvent::TurnDone(..));
        app.on_turn_event(event);
        if done {
            return;
        }
    }
    panic!("没等到 TurnDone");
}

/// `!!` 是「让出终端」的入口：空命令给一句提示（这条路径**不碰 tty 判定**，用例里也能跑）。
#[test]
fn bang_bang_asks_for_a_command() {
    let mut app = test_app();
    app.input.insert("!!");
    app.submit();
    assert!(
        last_notice(&app).contains("`!!` 后面要跟命令"),
        "{}",
        last_notice(&app)
    );
    assert!(!app.busy, "空 `!!` 不该占住 busy");
    assert!(app.pending_foreground.is_none());
}

/// 管道下跑不了「等人输入」的命令：要从失败正文里认出来并提示改用 `!!`（不自动重跑）。
#[test]
fn tty_hints_are_recognised() {
    assert!(looks_like_needs_tty(
        "Vim: Warning: Input is not from a terminal"
    ));
    assert!(looks_like_needs_tty(
        "Aborting commit due to empty commit message."
    ));
    assert!(looks_like_needs_tty(
        "sudo: no tty present and no askpass program specified"
    ));
    assert!(looks_like_needs_tty(
        "bash: /dev/tty: No such device or address"
    ));
    // 误伤检查：普通失败不该提「需要终端」
    assert!(!looks_like_needs_tty("error[E0308]: mismatched types"));
    assert!(!looks_like_needs_tty("test result: FAILED. 3 passed"));
}

/// `!cmd` 是**手动 shell**：直接执行、不进会话上下文，且结果不吃简洁模式。
#[tokio::test]
async fn bang_runs_shell_and_stays_out_of_the_context() {
    let (mut app, mut rx) = app_with_rx();
    app.input.insert("!echo hi");
    app.submit();
    // 命令行回显立刻就位（运行中 = `•`），期间算忙（Esc 可中断）
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("•bash($echohi)"), "{flat}");
    assert!(app.busy, "跑 shell 期间 busy");

    let event = rx.recv().await.expect("ShellDone 事件");
    app.on_turn_event(event);
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("✓bash($echohi)"), "{flat}");
    // 手动 shell 不吃简洁模式（配置默认 lean=true），且**只给 body、不给头区**
    assert!(flat.contains("hi"), "{flat}");
    assert!(!flat.contains("[exit="), "`!cmd` 结果只有 body：{flat}");
    assert!(!app.busy);
    let guard = app.session.try_lock().expect("没人握着锁");
    assert!(
        !guard.messages.iter().any(|m| m.role == "user"),
        "!cmd 不进会话上下文"
    );
}

/// `!cmd` 跑长命令时 `Esc` 要能中断（杀整个进程组，不是干等）。
#[tokio::test]
async fn bang_shell_can_be_stopped() {
    let (mut app, mut rx) = app_with_rx();
    app.input.insert("!sleep 30");
    app.submit();
    app.request_stop();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("取消要立刻生效（不能等命令跑完）")
        .expect("ShellDone 事件");
    app.on_turn_event(event);
    let flat = squash(&app.render_to_string(80, 24));
    assert!(flat.contains("⏹bash($sleep30)"), "{flat}");
    assert!(flat.contains("用户手动终止"), "{flat}");
    assert!(!app.busy);
}

/// 队列里积压的回合事件要在**同一轮**全部落到状态上（不是一帧一个）——
/// 这是「工具已经在跑、界面还停在思考中」那个现象的根因，见 `App::drain_turn_events`。
#[test]
fn queued_turn_events_all_land_in_one_pass() {
    let (mut app, mut rx) = app_with_rx();
    for ev in [
        TurnEvent::ReasoningDelta { text: "…".into() },
        TurnEvent::ContentDelta {
            text: "正在".into(),
        },
        TurnEvent::ContentDelta {
            text: "改文件".into(),
        },
        TurnEvent::ToolCall {
            name: "edit".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        },
    ] {
        app.tx.send(UiEvent::Turn(ev)).expect("send");
    }
    assert_eq!(app.drain_turn_events(&mut rx), 4, "四个事件一轮吃完");
    assert!(rx.try_recv().is_err(), "队列被吃空");
    // 状态追到了**最后一个**事件：状态栏显示工具在跑，消息流里那条工具行已经在了
    assert!(
        matches!(app.activity, Activity::Tool { .. }),
        "末事件是工具调用 → 状态栏就该是工具"
    );
    assert!(
        app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::Tool { name, .. } if name == "edit")),
        "工具行进了消息流"
    );
    assert!(
        app.transcript
            .cells
            .iter()
            .any(|c| matches!(c, Cell::Assistant { text, .. } if text == "正在改文件")),
        "正文增量都攒在同一条上"
    );
    // 队列空着时不吃任何东西
    assert_eq!(app.drain_turn_events(&mut rx), 0);
}

/// per-cell 缓存的直接收益：**同一帧再画一次不重排任何 cell**（tick / 打字 / 滚轮 / 框选那些帧）。
#[test]
fn a_second_identical_frame_relays_out_nothing() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("问题".into()));
    app.transcript.cells.push(Cell::assistant("**答**"));
    app.render_to_string(80, 24);
    assert!(app.transcript.relaid() > 0, "第一帧得真的排过");
    app.render_to_string(80, 24);
    assert_eq!(app.transcript.relaid(), 0, "输入没变：一条都不该重排");

    // 流式追加 → 只重排被改的那一条（历史那部分不动）
    Cell::push_assistant_text(&mut app.transcript.cells, "的补充");
    render_buffer(&mut app, 80, 24);
    assert_eq!(app.transcript.relaid(), 1, "流式只该重排尾巴那一条");
}

/// 滚动条：右缘那列**一直**留着（宽度固定 → 不会因跨越溢出阈值而重排），
/// 但只有真的溢出才画 thumb。
#[test]
fn scrollbar_appears_only_when_the_stream_overflows() {
    const W: u16 = 40;
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("短消息".into()));
    let buf = render_buffer(&mut app, W, 12);
    assert_eq!(app.body.width, W - 1, "右缘固定留 1 列给滚动条");
    let bar_x = app.body.right();
    assert_eq!(
        app.bar,
        Rect {
            x: bar_x,
            width: 1,
            ..app.body
        },
        "滚动条那列在消息流右缘"
    );
    let bar_col: Vec<&str> = (0..app.body.height)
        .map(|y| buf[(bar_x, app.body.y + y)].symbol())
        .collect();
    assert!(
        bar_col.iter().all(|s| *s == " "),
        "没溢出就不画：{bar_col:?}"
    );

    // 撑到溢出（行数 > 视口高）→ 出现 thumb
    for i in 0..40 {
        app.transcript.cells.push(Cell::User(format!("第 {i} 行")));
    }
    let buf = render_buffer(&mut app, W, 12);
    let drawn = (0..app.body.height)
        .filter(|y| buf[(bar_x, app.body.y + y)].symbol() == "▐")
        .count();
    assert!(drawn > 0, "溢出时该画出 thumb");
    assert!(
        drawn < app.body.height as usize,
        "thumb 不该铺满整条：{drawn}"
    );
}

/// **滚到底时 thumb 必须贴住轨道底**（贴顶时贴住轨道顶）。
///
/// ratatui 的 `position` 满量程是 `content_length - 1`（`thumb_start = position*track/(content-1+viewport)`）
/// —— 直接拿「总行数」当 `content_length` 会把分母多算 `height - 1`：内容只比视口大一点时，
/// 滚到底 thumb 只到轨道中段（用户实测到的那一条）。
#[test]
fn the_thumb_reaches_the_track_bottom_when_scrolled_to_the_end() {
    const W: u16 = 40;
    let mut app = test_app();
    for i in 0..6 {
        app.transcript.cells.push(Cell::User(format!("第 {i} 行")));
    }
    let buf = render_buffer(&mut app, W, 12);
    let bar_x = app.body.right();
    let total = app.transcript.total();
    let height = app.body.height as usize;
    assert!(total > height, "该溢出：total={total} height={height}");
    assert!(
        total < 2 * height + 2,
        "要挑「内容只比视口多一点」的场景（V/C 大，分母算错才看得出来）：total={total}"
    );
    assert_eq!(app.transcript.scroll_value(), 0, "默认贴底");
    assert_eq!(
        buf[(bar_x, app.body.bottom() - 1)].symbol(),
        "▐",
        "贴底时 thumb 该占住轨道最后一行"
    );
    assert_ne!(
        buf[(bar_x, app.body.y)].symbol(),
        "▐",
        "贴底时轨道第一行不该是 thumb"
    );

    let max = app.transcript.max_scroll() as i32;
    app.transcript.scroll(max);
    let buf = render_buffer(&mut app, W, 12);
    assert_eq!(
        buf[(bar_x, app.body.y)].symbol(),
        "▐",
        "贴顶时 thumb 该占住轨道第一行"
    );
    assert_ne!(
        buf[(bar_x, app.body.bottom() - 1)].symbol(),
        "▐",
        "贴顶时轨道最后一行不该是 thumb"
    );
}

/// 点/拖滚动条**只改消息流的滚动偏移**：输入框（含它自己的视口与草稿）一点不动，
/// 也不产生选区/复制提示。
#[test]
fn dragging_the_scrollbar_scrolls_only_the_stream() {
    let mut app = test_app();
    app.transcript.cells.push(Cell::User("顶部".into()));
    for i in 0..60 {
        app.transcript.cells.push(Cell::User(format!("第 {i} 行")));
    }
    app.input.set_text("草稿");
    render_buffer(&mut app, 40, 12);
    let bar_x = app.body.right();
    let input_before = app.input.rect();
    assert_eq!(app.surface_at(bar_x, app.body.y), Some(Surface::Scrollbar));
    assert_eq!(app.surface_at(bar_x - 1, app.body.y), Some(Surface::Log));

    // 点在滚动条**顶部** → 跳到最早处
    app.on_mouse(mouse(
        MouseEventKind::Down(MouseButton::Left),
        bar_x,
        app.body.y,
    ));
    assert_eq!(
        app.transcript.scroll_value(),
        app.transcript.max_scroll(),
        "顶部 = 贴顶"
    );
    assert!(app.transcript.selection.is_none(), "滚动条上不起选区");
    render_buffer(&mut app, 40, 12); // `scroll_top` 只在渲染时重算
    assert_eq!(app.transcript.top, 0, "重新渲染后 scroll_top 也跟着到顶");

    // 拖到底 → 贴底
    app.on_mouse(mouse(
        MouseEventKind::Drag(MouseButton::Left),
        bar_x,
        app.body.bottom() - 1,
    ));
    assert_eq!(app.transcript.scroll_value(), 0, "拖到底 = 贴底跟随");

    // 松手：不产生复制提示（滚动条上没有文本）
    app.on_mouse(mouse(
        MouseEventKind::Up(MouseButton::Left),
        bar_x,
        app.body.bottom() - 1,
    ));
    render_buffer(&mut app, 40, 12);
    assert!(app.toast.is_none(), "滚动条不该弹复制提示");
    assert_eq!(app.input.rect(), input_before, "输入框位置/尺寸不受影响");
    assert_eq!(app.input.text(), "草稿", "输入框内容不受影响");
}
