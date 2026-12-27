//! 剪贴板：把里面的**图片**变成路径插进输入框（`Ctrl+G`）。
//!
//! **普通文本不在这里处理**：文本粘贴交给终端自己的粘贴键（macOS `⌘V` / Linux
//! `Ctrl+Shift+V`）经 bracketed paste 走 `Event::Paste`。`Ctrl+G` **只认图片**——无图就提示，
//! 不把剪贴板里的文本塞进来。
//!
//! 两条来源，按这个顺序看：
//!   1. **位图**（截图）→ PNG 编码后走 `session::store_blob` 落成本地副本（内容寻址
//!      `img-<sha256[:16]>`、0o600、写临时文件再 rename），返回**副本**路径 —— 与 `read`
//!      用的是同一份副本，所以粘贴后回车 `read` 这个路径是零复制的；PNG 编码用 `image`
//!      crate。
//!   2. **文件列表**（Finder / 资源管理器里 `⌘C` 一个图片文件时剪贴板里是文件引用而非位图）
//!      → 只认图片后缀、且文件确实存在的第一个，返回**原路径、不复制**。
//!
//! `arboard` 在部分环境不可用（Termux/无 X11），拿不到剪贴板就当「没有内容」，不报错。
//!
//! **写入**（消息流框选 / 输入框拖选复制）用 [`Copier`]：句柄要在 `App` 里长活，
//! 每次写完就 drop 会在 Linux 上造成屏幕被 stderr 警告砸花 + 复制没生效（详见 `Copier`）。

use std::path::{Path, PathBuf};

use arboard::Clipboard;

/// 剪贴板里的文件只认这些后缀（含多收的 TIFF）。
/// —— 复制个 `.txt` 过来不算图片（会落回「剪贴板里没有图片」，不往输入框塞路径）。
const IMAGE_SUFFIXES: &[&str] = &["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"];

/// 读剪贴板里的图片：**先看位图**（截图场景），再看**文件列表**；都没有就 `None`
/// —— 文本不在这里兜底（那两个入口只负责图片）。
///
/// 返回的路径插进输入框，回车即普通 `read`：位图是新落盘的副本，文件列表是磁盘上原文件。
pub fn paste_image(
    storage: &pie_core::config::Storage,
    session_dir: Option<&Path>,
) -> Option<String> {
    if let Ok(mut clipboard) = Clipboard::new() {
        if let Ok(image) = clipboard.get_image()
            && let Some(path) = store_image(storage, session_dir, &image)
        {
            return Some(path);
        }
        // 没有位图：macOS 的 furl / Windows 的 CF_HDROP / Linux 的 URI 列表都从这里出来。
        if let Ok(files) = clipboard.get().file_list()
            && let Some(path) = image_from_paths(&files)
        {
            return Some(path.display().to_string());
        }
    }
    // Linux 兜底：`arboard` 那两条都不灵时（WSLg），找 wl-paste / xclip 要图片。
    #[cfg(target_os = "linux")]
    if let Some(bytes) = linux_cli_image()
        && let Some(path) = store_encoded(storage, session_dir, &bytes)
    {
        return Some(path);
    }
    None
}

/// Linux：`arboard` 拿不到图片时的后路。
///
/// 为什么需要它（WSLg 实测，2026-12）：
///   - WSLg 的 **XWayland** 剪贴板不桥接图片（`xclip -t TARGETS` 只有文本），而 `arboard` 没开
///     `wayland-data-control` feature → 它只走 X11 → 永远拿不到图；
///   - 就算开 Wayland，`arboard::get_image()` 写死了要 `image/png`，而 Windows 截图经 WSLg
///     过来只声明 `image/bmp` → 照样拿不到。
///
/// 所以这里按剪贴板**实际声明的 MIME** 取：`wl-paste`（Wayland）/ `xclip`（X11）谁在就用谁。
#[cfg(target_os = "linux")]
fn linux_cli_image() -> Option<Vec<u8>> {
    /// 我们真能解码的 MIME —— 与 Cargo.toml 里 `image` 开的那五个格式对齐（没有 tiff）。
    const MIMES: &[&str] = &[
        "image/png",
        "image/bmp",
        "image/jpeg",
        "image/gif",
        "image/webp",
    ];
    // 两条来源：Wayland 的 wl-paste、X11 的 xclip。谁是活的就先成先得。
    let probes: [(&str, &[&str], &[&str]); 2] = [
        ("wl-paste", &["--list-types"], &["--type"]),
        (
            "xclip",
            &["-o", "-selection", "clipboard", "-t", "TARGETS"],
            &["-o", "-selection", "clipboard", "-t"],
        ),
    ];
    for (prog, list_args, get_args) in probes {
        let Some(types) = run_cli(prog, list_args) else {
            continue;
        };
        let listed = String::from_utf8_lossy(&types);
        let offered = |m: &str| listed.lines().any(|l| l.trim().eq_ignore_ascii_case(m));
        if let Some(mime) = MIMES.iter().find(|m| offered(m)) {
            let mut args = get_args.to_vec();
            args.push(mime);
            if let Some(bytes) = run_cli(prog, &args) {
                return Some(bytes);
            }
        }
    }
    None
}

/// 跑一个剪贴板工具、把 stdout 收回来（stderr 吞掉 —— TUI 期间任何一行字节都会砸屏）。
///
/// 带 2s 看门狗：剪贴板持有者不答话时 `wl-paste` 会一直等，不能把 TUI 卡死。
#[cfg(target_os = "linux")]
fn run_cli(prog: &str, args: &[&str]) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    // 读端放线程里：子进程不退出时阻塞在 read，主线程照旧能看门。
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        let _ = tx.send(buf);
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    }
    let buf = rx.recv_timeout(Duration::from_secs(1)).ok()?;
    if buf.is_empty() { None } else { Some(buf) }
}

/// 系统剪贴板的**长活**写入句柄（由 `App` 持有）。
///
/// 为什么不能每次 `Clipboard::new()` 写完就 drop：Linux（X11）下剪贴板内容的提供者就是本
/// 进程，写完 100ms 内 drop 有两个后果——
///   1. arboard 会往 **stderr** 打一行警告；TUI 期间是 raw mode + 交替屏，这行字节落在当前
///      光标处、而 ratatui 只重画变化的格子 → 屏幕被砸花且**再也修不回来**；
///   2. 剪贴板管理器可能来不及取走内容，复制其实没生效。
///
/// 所以持有一个进程级的长活句柄，每次写复用它。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// 有 SSH / tmux / 没图形环境 就用 OSC 52，否则走系统剪贴板（默认）
    #[default]
    Auto,
    /// 只用 OSC 52（`ESC ] 52 ; c ; <base64> BEL`）：走**终端自己的**剪贴板，
    /// 所以 SSH / 容器 / 无 X11 也能复制 —— 前提是终端支持（iTerm2 / WezTerm / kitty /
    /// Windows Terminal / Alacritty … 大多数现代终端都支持，可在设置里关掉）。
    Osc52,
    /// 只用系统剪贴板（`arboard`：X11 / Wayland / macOS / Windows 的原生接口）
    System,
    /// 不复制（框选只高亮，`Ctrl+C` 也不写剪贴板）
    Off,
}

impl Mode {
    /// 从配置里的字符串解析（`auto` / `osc52` / `system` / `off`）。
    pub fn parse(s: &str) -> Mode {
        match s.trim().to_ascii_lowercase().as_str() {
            "osc52" | "osc-52" | "terminal" => Mode::Osc52,
            "system" | "native" | "arboard" => Mode::System,
            "off" | "none" | "false" => Mode::Off,
            _ => Mode::Auto,
        }
    }
}

/// 要不要用 OSC 52：SSH / tmux / 没有图形会话时优先（那时 `arboard` 多半拿不到剪贴板）。
fn auto_prefers_osc52() -> bool {
    let env = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    if env("TMUX") || env("STY") || env("SSH_TTY") || env("SSH_CONNECTION") {
        return true;
    }
    !env("DISPLAY") && !env("WAYLAND_DISPLAY") && !cfg!(target_os = "macos") && !cfg!(windows)
}

/// OSC 52 那段字节（**纯函数**，方便单测）：`ESC ] 52 ; c ; <base64> BEL`。
///
/// `tmux` 里要再包一层 passthrough（`ESC P tmux ; ESC ESC ] 52 ; … BEL ESC \\`），
/// 否则 tmux 会把序列吃掉。
pub fn osc52_sequence(text: &str, tmux: bool) -> String {
    let b64 = base64(text.as_bytes());
    if tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{b64}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{b64}\x07")
    }
}

/// 把文本写进**终端**的剪贴板（OSC 52）。返回是否写成功（写 stderr，flush）。
fn write_osc52(text: &str) -> bool {
    use std::io::Write;
    if text.is_empty() {
        return false;
    }
    let tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let seq = osc52_sequence(text, tmux);
    // 写 stderr：TUI 的帧是 stdout，OSC 走另一条流不会被打断；且终端只看字节流。
    let mut err = std::io::stderr().lock();
    err.write_all(seq.as_bytes()).is_ok() && err.flush().is_ok()
}

/// 标准 base64（`A-Za-z0-9+/`，带 `=` 填充）—— 只为我们自己用，别引入新依赖。
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub struct Copier {
    slot: Option<Clipboard>,
    mode: Mode,
    /// `Auto` 在构造时定下来到底走哪条（避免每次复制都看环境变量）
    use_osc52: bool,
}

impl Default for Copier {
    fn default() -> Self {
        Self::with_mode(Mode::Auto)
    }
}

impl Copier {
    pub fn with_mode(mode: Mode) -> Self {
        let use_osc52 = match mode {
            Mode::Osc52 => true,
            Mode::System | Mode::Off => false,
            Mode::Auto => auto_prefers_osc52(),
        };
        Self {
            slot: None,
            mode,
            use_osc52,
        }
    }

    /// 把文本写进剪贴板（消息流框选 / 输入框拖选共用）。
    ///
    /// 顺序：**OSC 52**（终端自己的剪贴板，SSH/容器里也能用）→ 失败再退 `arboard`。
    /// 两种都不可用时返回 `false`（界面会提示「复制失败」）。
    pub fn copy(&mut self, text: &str) -> bool {
        if self.mode == Mode::Off {
            return false;
        }
        if self.use_osc52 && write_osc52(text) {
            return true;
        }
        if self.mode == Mode::Osc52 {
            return false; // 明确只走 OSC 52：失败就是失败，别偷偷换剪贴板
        }
        if self.slot.is_none() {
            self.slot = Clipboard::new().ok();
        }
        match self.slot.as_mut() {
            Some(clipboard) => clipboard.set_text(text.to_string()).is_ok(),
            None => false,
        }
    }
}

/// 「剪贴板里没有图片」时按平台补一句怎么把图弄进剪贴板。
pub fn no_image_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "（macOS：截图要按 ⌃⇧⌘4 才会进剪贴板；⇧⌘4 是存成文件——在 Finder 里 ⌘C 复制也行）"
    } else if cfg!(target_os = "linux") {
        "（Linux 下还需装 wl-clipboard 或 xclip）"
    } else {
        "（图片要先进系统剪贴板）"
    }
}

/// 文件列表 → 第一个「存在的图片文件」；**不复制**，直接用用户磁盘上那个文件。
fn image_from_paths(storage: &[PathBuf]) -> Option<PathBuf> {
    storage.iter().find(|p| is_image_file(p)).cloned()
}

fn is_image_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| IMAGE_SUFFIXES.contains(&ext.to_ascii_lowercase().as_str()))
        && path.is_file()
}

/// arboard 的 RGBA 位图 → PNG 字节 → 内容寻址落盘。
fn store_image(
    storage: &pie_core::config::Storage,
    session_dir: Option<&Path>,
    image: &arboard::ImageData<'_>,
) -> Option<String> {
    store_rgba(
        storage,
        session_dir,
        u32::try_from(image.width).ok()?,
        u32::try_from(image.height).ok()?,
        &image.bytes,
    )
}

/// 已编码的图片字节（PNG / BMP / JPEG / GIF / WebP）→ 解码成 RGBA → PNG 落盘。
///
/// 给 Linux 那条 `wl-paste` / `xclip` 后路用：它们给的是原始文件字节（如 `image/bmp`）。
#[cfg(any(target_os = "linux", test))]
fn store_encoded(
    storage: &pie_core::config::Storage,
    session_dir: Option<&Path>,
    bytes: &[u8],
) -> Option<String> {
    let decoded = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (width, height) = decoded.dimensions();
    store_rgba(storage, session_dir, width, height, &decoded)
}

/// RGBA 位图 → PNG 字节 → 内容寻址落盘（`store_image` / `store_encoded` 共用）。
fn store_rgba(
    storage: &pie_core::config::Storage,
    session_dir: Option<&Path>,
    width: u32,
    height: u32,
    bytes: &[u8],
) -> Option<String> {
    let rgba = image::RgbaImage::from_raw(width, height, bytes.to_vec())?;
    let mut png = std::io::Cursor::new(Vec::new());
    rgba.write_to(&mut png, image::ImageFormat::Png).ok()?;
    let path = storage
        .store(
            session_dir,
            pie_core::config::StoreType::Blob {
                data: &png.into_inner(),
                ext: ".png",
            },
        )
        .ok()?;
    Some(path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pie_core::frontend::LockExt;

    /// 真剪贴板不可控（CI/无 X11），这里只验证「图片 → PNG → 内容寻址落盘」这段纯逻辑。
    #[test]
    fn rgba_is_encoded_to_png_and_stored_content_addressed() {
        let _g = crate::test_env::ENV_LOCK.lock_ok();
        let dir = std::env::temp_dir().join(format!("pie-paste-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::test_env::set_env("PIE_HOME", &dir);

        // 2x2 红色 RGBA
        let bytes = [255u8, 0, 0, 255].repeat(4);
        let data = arboard::ImageData {
            width: 2,
            height: 2,
            bytes: std::borrow::Cow::Owned(bytes),
        };
        let path =
            store_image(&pie_core::config::Storage::default(), None, &data).expect("编码 + 落盘");
        assert!(path.contains("file-"), "{path}");
        assert!(std::path::Path::new(&path).exists());
        // 同内容再来一次 → 同一份副本（内容寻址）
        let again =
            store_image(&pie_core::config::Storage::default(), None, &data).expect("再来一次");
        assert_eq!(path, again);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Linux 后路拿到的**已编码字节**（不是 RGBA）也能解：BMP 3×2 → RGBA → PNG 落盘。
    /// （WSLg 的 Windows 截图就只给 `image/bmp`）
    #[test]
    fn encoded_bmp_bytes_are_decoded_and_stored_as_png() {
        let _g = crate::test_env::ENV_LOCK.lock_ok();
        let dir = std::env::temp_dir().join(format!("pie-paste-bmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::test_env::set_env("PIE_HOME", &dir);

        let bmp = image::RgbImage::from_pixel(3, 2, image::Rgb([10, 200, 30]));
        let mut raw = std::io::Cursor::new(Vec::new());
        bmp.write_to(&mut raw, image::ImageFormat::Bmp).unwrap();
        let path = store_encoded(&pie_core::config::Storage::default(), None, raw.get_ref())
            .expect("BMP 解码 + 落盘");
        assert!(path.contains("file-"), "{path}");
        // 落盘的是 PNG（不是原样的 BMP）
        let stored = std::fs::read(&path).unwrap();
        assert_eq!(
            image::guess_format(&stored).unwrap(),
            image::ImageFormat::Png
        );
        // 垃圾字节 → None（不 panic）
        assert!(
            store_encoded(&pie_core::config::Storage::default(), None, b"not an image").is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// OSC 52 的字节形状：`ESC ] 52 ; c ; <base64> BEL`；tmux 里再包一层 passthrough。
    #[test]
    fn osc52_sequence_is_esc_52_c_base64_bel() {
        assert_eq!(osc52_sequence("hello", false), "\x1b]52;c;aGVsbG8=\x07");
        // tmux：ESC P tmux ; ESC ESC ] 52 ; … BEL ESC \
        assert_eq!(
            osc52_sequence("hi", true),
            "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"
        );
    }

    /// base64 的边界：空 / 1 字节 / 2 字节 / 3 字节（含填充）。
    #[test]
    fn base64_pads_like_the_standard() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"hello"), "aGVsbG8=");
        assert_eq!(base64("中文".as_bytes()), "5Lit5paH");
    }

    /// 模式解析：`auto` 是默认，认错别字也退回 auto。
    #[test]
    fn mode_parses_aliases() {
        assert_eq!(Mode::parse("osc52"), Mode::Osc52);
        assert_eq!(Mode::parse("OSC-52"), Mode::Osc52);
        assert_eq!(Mode::parse("system"), Mode::System);
        assert_eq!(Mode::parse("off"), Mode::Off);
        assert_eq!(Mode::parse("whatever"), Mode::Auto);
    }

    /// 文件列表：跳过「非图片」与「不存在」的项，取第一个真图片；扩展名大小写不敏感。
    #[test]
    fn file_list_keeps_first_existing_image() {
        let dir = std::env::temp_dir().join(format!("pie-paste-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"x").unwrap();
        let upper = dir.join("Shot.JPEG");
        std::fs::write(&upper, b"x").unwrap();
        let png = dir.join("shot.png");
        std::fs::write(&png, b"x").unwrap();

        let storage = vec![
            txt,                     // 存在但不是图片
            dir.join("missing.png"), // 图片后缀但不存在
            upper.clone(),           // 大写扩展名也算
            png.clone(),             // 已经有更靠前的了，取不到
        ];
        assert_eq!(image_from_paths(&storage), Some(upper));
        // 一条都没有图片 → None（不再退回文本：复制个 .txt 不该往输入框里塞路径）
        assert_eq!(image_from_paths(&storage[..2]), None);
        assert_eq!(image_from_paths(&[]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
