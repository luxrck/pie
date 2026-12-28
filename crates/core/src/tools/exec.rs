//! 普通 Python 工具，不预加载第三方 SDK。
use super::Registry;
use crate::repl::PythonRepl;

const DESCRIPTION: &str = r#"会话内**持久**的 Python 解释器（IPython）：变量 / import / 定义跨调用保留，本会话后面每次调用都在同一个进程里。
**要跑 Python 就优先用它**，别用 `bash` 反复 `python3 -c`（那每次都是新进程，状态不会留）：
- 分几段写、边看边改（探查数据、调参数、试算法）：import 与读数据做一次，后面反复掏；
- 有贵的准备（加载大文件 / 大表、连服务、起子进程）→ 做一次留着，别每段重来；
- 工作目录就是本会话的 cwd（相对路径直接可用）；包导入用 `sys.path.insert(0, "<仓根>")` 然后 `from x.y import …`（不能按文件路径当模块导：相对导入会失败）；
- 装了 pie 的 Python 绑定就能直接 `import pie` 在这个解释器里写编排（本工具**不预置**任何东西，就是个标准 Python REPL）；
- 要画图：matplotlib 的 figure 会被存成 PNG 文件，路径写在结果末尾（用 `read` 看它）；
- 一次性 shell 命令（grep / 看目录 / 构建 / 测试）用 `bash` 更直接。
- `print` 的输出会**实时**出现在工具行正文里；跑得久就把它当进度用。
要逐条转录与输出，调 `history()`（本会话的完整转录也在里面）。"#;

pub fn register(registry: Registry, name: &str) -> Registry {
    PythonRepl::new()
        .description(DESCRIPTION)
        .register(registry, name)
}
