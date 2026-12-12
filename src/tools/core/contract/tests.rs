use super::*;
use std::collections::HashMap;
use std::path::PathBuf;

// 这些用例测的是**一次调用对外交出来的东西**（头区 / 正文 / 附件 / status / 落盘），所以
// 跟着契约走；四个工具本身（read / edit / writ / bash）住在各自子模块里。
// 这里只补「不在本模块里的名字」（含 edit 的模块级辅助与常量、read 的参数结构体、文件锁）。
use crate::tools::core::edit::{Edit, MAX_ALL_REPLACEMENTS, merge_compatible, unified_diff};
use crate::tools::core::read::Read;
use crate::tools::core::text::file_lock;

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("pie-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// `call-tool` 的两条防线：**不许自调用**、**嵌套深度上限**；不存在的工具文本化（不是 `Err`）。
#[tokio::test]
async fn tool_invoker_refuses_self_call_and_deep_nesting() {
    let invoker = ToolInvoker::new(builtin());

    let me = Ctx {
        name: "read".to_string(),
        ..Ctx::default()
    };
    let err = invoker
        .call("read", json!({"path": "/x"}), &me)
        .await
        .expect_err("自调用要被拒");
    assert!(err.contains("不许直接自调用"), "{err}");

    let deep = Ctx {
        name: "other".to_string(),
        depth: MAX_TOOL_DEPTH,
        ..Ctx::default()
    };
    let err = invoker
        .call("read", json!({"path": "/x"}), &deep)
        .await
        .expect_err("到顶了要拒");
    assert!(err.contains("嵌套调用太深"), "{err}");

    // 不存在的工具：**不是** `Err` —— 对 guest 来说它只是「一段带 [工具错误] 的文本」。
    let shallow = Ctx {
        name: "other".to_string(),
        ..Ctx::default()
    };
    let out = invoker
        .call("no_such_tool", json!({}), &shallow)
        .await
        .expect("不存在的工具也走 Ok");
    assert!(out.contains("[工具错误]"), "{out}");
}

fn builtin() -> Registry {
    Registry::new(HashMap::new())
}

/// 解析 `to_text()` 的头区（`read` / `edit` 的断言用）。
fn headers_of(out: &ToolOutput) -> std::collections::BTreeMap<String, Value> {
    crate::header::split_header_body(&out.to_text())
        .0
        .into_iter()
        .collect()
}

/// **零输出失败**时自动注入的那行头（`ToolOutput::to_text` 生成）。
const SILENT_FAIL: &str = "header! { \"status\": \"failed\" }";

/// 指针行**只有一个来源**（`body.spill`）：序列化后它的出现次数恒等于 `spill.is_some()`。
/// 守住这条是为了防哪天有人在 `body.content` 里又拼一遍指针（那就又变成两处事实）。
#[test]
fn spill_pointer_comes_only_from_body_spill() {
    let inline = ToolOutput::text("hi");
    assert_eq!(inline.to_text(), "hi");
    assert_eq!(inline.to_text().matches("\"saved\"").count(), 0);

    // 落盘 → 头区多出 `saved`（`/tmp/raw-x` 不存在，所以没有 `bytes`）
    let spilled = ToolOutput {
        headers: vec![("exit".into(), json!(1))],
        body: ToolBody {
            content: "head".into(),
            spill: Some(PathBuf::from("/tmp/raw-x")),
        },
        attachments: Vec::new(),
        status: Status::Success,
    };
    assert_eq!(
        spilled.to_text(),
        "header! {\n    \"exit\": 1,\n    \"saved\": \"/tmp/raw-x\"\n}\n\nhead",
    );
    assert_eq!(spilled.to_text().matches("\"saved\"").count(), 1);

    // 正文里自己写了一个「像指针」的行 → 那只是正文，不构成事实来源
    let fake = ToolOutput::text("[工具输出全文已保存: /nope]");
    assert!(fake.body.spill.is_none());
    assert_eq!(fake.to_text(), "[工具输出全文已保存: /nope]");
}

/// `ToolBody::fit`：没超限就是全文、不碰盘；超限落盘（文件名前缀 = `ctx.name`）
/// 且落盘的是**全文**（不是预览）。
#[test]
fn fit_spills_full_text_under_tool_name_prefix() {
    let tmp = tmp("fit");
    let ctx = Ctx {
        storage: crate::config::Storage::at(tmp.join("storage")),
        ..Ctx::default()
    }
    .named("bash");
    let full: String = (1..=50).map(|i| format!("line{i}\n")).collect();

    let plain = ToolBody::fit(&ctx, &full, Limits::default());
    assert_eq!(plain.content, full, "没超限 = 全文");
    assert!(plain.spill.is_none(), "没超限不落盘");

    let cut = ToolBody::fit(
        &ctx,
        &full,
        Limits {
            lines: Some(3),
            bytes: None,
        },
    );
    assert!(
        cut.content.starts_with("line1\nline2\nline3\n"),
        "{}",
        cut.content
    );
    assert!(!cut.content.contains("line50"), "只留开头");
    let path = cut.spill.clone().expect("超限要落盘");
    assert!(
        path.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("bash-"),
        "文件名前缀 = 工具名：{path:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        full,
        "落盘的是全文，不是预览"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// 临时会话（`ctx.session_dir == None`）：超限只能**截断**，不落盘，但必须把“全文没保存”说出来。
#[test]
fn fit_truncates_without_a_session_dir_and_says_so() {
    let ctx = Ctx {
        storage: crate::config::Storage::at(std::env::temp_dir()),
        session_dir: None,
        ..Ctx::default()
    }
    .named("bash");
    // 临时会话的路：`Session` 分发时 `in_session_opt(None)` 就是这个状态
    assert!(ctx.session_dir.is_none());
    let full: String = (1..=50).map(|i| format!("line{i}\n")).collect();
    let cut = ToolBody::fit(
        &ctx,
        &full,
        Limits {
            lines: Some(3),
            bytes: None,
        },
    );
    assert!(cut.spill.is_none(), "没目录就不落盘");
    assert!(!cut.content.contains("line50"), "只留开头");
    assert!(
        cut.content.contains("临时会话不落盘"),
        "截断了就要告诉模型全文不可恢复：{}",
        cut.content
    );
}

/// 图片识别走 **read 的公开路径**（原 `probe_image` 已并进 `Read::call`，没有可单测的内部函数了）。
#[tokio::test]
async fn read_recognizes_real_image_formats() {
    use image::{ImageFormat, RgbImage};
    // 用 image crate 自己编码出真图（13x7）写进文件再 read —— 过的是真实文件头
    let img = RgbImage::from_pixel(13, 7, image::Rgb([200, 30, 90]));
    let reg = builtin();
    for (format, mime) in [
        (ImageFormat::Png, "image/png"),
        (ImageFormat::Jpeg, "image/jpeg"),
        (ImageFormat::Gif, "image/gif"),
        (ImageFormat::WebP, "image/webp"),
        (ImageFormat::Bmp, "image/bmp"),
    ] {
        let mut bytes = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut bytes), format)
            .expect("编码");
        let p = tmp(&format!("image-{format:?}"));
        std::fs::write(&p, &bytes).unwrap();
        let out = reg
            .dispatch(
                "read",
                &json!({"path": p.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        // 头区是契约那套键（`docs/header-protocol.md` §3）：image / mime / size / dim
        let text = out.to_text();
        assert!(text.starts_with("header! {"), "{format:?}: {text}");
        assert!(
            text.contains(&format!("\"image\": {:?}", p.to_str().unwrap())),
            "{format:?}: {text}"
        );
        assert!(
            text.contains(&format!("\"mime\": \"{mime}\"")),
            "{format:?}: {text}"
        );
        assert!(
            text.contains(&format!("\"size\": {}", bytes.len())),
            "{format:?}: {text}"
        );
        assert!(text.contains("\"dim\": \"13x7\""), "{format:?}: {text}");
        // 正文留一句人话（没投递成功时，模型只靠它知道“图被读过”）
        assert!(text.contains("已读取图片"), "{format:?}: {text}");
        // 结构化附件（给模型那条）：与头区**同一份数据**（不用事后嗅探文本）
        let [
            Attachment::Image {
                path: ap,
                mime: am,
                size: asize,
                dim,
            },
        ] = &out.attachments[..]
        else {
            panic!(
                "{format:?}：read 的图该是 `Attachment::Image`：{:?}",
                out.attachments
            )
        };
        assert_eq!(ap, &p);
        assert_eq!(am, mime);
        assert_eq!(*asize, bytes.len() as u64);
        assert_eq!(*dim, Some((13, 7)));
        let _ = std::fs::remove_file(&p);
    }
}

/// 非图片、以及魔数认得出但**不在白名单**的格式（TIFF/ICO）仍走文本/二进制分支。
#[tokio::test]
async fn read_keeps_off_list_formats_as_plain_files() {
    // TIFF/ICO 的魔数 `guess_format` 认得出（这正是必须显式过白名单的原因），但不当图片
    assert!(
        image::guess_format(b"II*\0\x08\0\0\0").is_ok(),
        "guess_format 认得 TIFF"
    );
    // RIFF 但不是 WEBP（WAV/AVI）
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&[0u8; 4]);
    wav.extend_from_slice(b"WAVE");

    let reg = builtin();
    // ⚠ TIFF/ICO/WAV 的魔数全在 ASCII + 控制字符范围 → UTF-8 解得出来，**仍当文本读**；
    // 这里要断言的是「不被当成图片」。真正走二进制分支的是解不出 UTF-8 的字节。
    for (name, bytes, marker) in [
        ("text", b"hello world\n".to_vec(), "header! {"),
        ("tiff", b"II*\0\x08\0\0\0".to_vec(), "header! {"),
        ("ico", b"\x00\x00\x01\x00\x01\x00".to_vec(), "header! {"),
        ("wav", wav, "header! {"),
        // 解不出 UTF-8 → 走二进制分支：头区 `bytes` + 正文说原因（不再用方括号包整条）
        (
            "binary",
            vec![0xff, 0xfe, 0x00, 0x01],
            "header! { \"bytes\":",
        ),
    ] {
        let p = tmp(&format!("plain-{name}"));
        std::fs::write(&p, &bytes).unwrap();
        let out = reg
            .dispatch(
                "read",
                &json!({"path": p.to_str().unwrap()}),
                Ctx::default(),
            )
            .await
            .unwrap();
        assert!(!out.to_text().contains("\"image\""), "{name}: {out}");
        assert!(out.to_text().starts_with(marker), "{name}: {out}");
        let _ = std::fs::remove_file(&p);
    }
}

/// `read` 认文档：PDF / Office 走解析那两档（由 `[files] purpose` 定），表格 / 电子书走
/// `user_data`；`off` 或模型不吃 `file` 块 → 不投递。
///
/// 全是**离线**的：`read` 只产出 `Attachment::File`，上传在 `Session::settle_output` 里 ——
/// 那里才碰网络，这里不碰。
#[tokio::test]
async fn read_recognizes_documents_and_picks_purpose() {
    use crate::llm::Purpose;

    let pdf = tmp("doc.pdf");
    std::fs::write(&pdf, b"%PDF-1.7\nhello").unwrap();
    let read = |purpose: &str, files_api: bool| Read {
        path: pdf.to_str().unwrap().into(),
        offset: None,
        limit: None,
        _max_lines: None,
        _max_bytes: None,
        _max_image_bytes: None,
        _files_api: Some(files_api),
        _document_purpose: Some(purpose.into()),
        _max_document_bytes: None,
        _max_data_bytes: None,
    };

    let out = read("text_recognition", true)
        .call(Ctx::default())
        .await
        .unwrap();
    let text = out.to_text();
    // 头区是文档那套键（`docs/header-protocol.md` §3）：file / mime / size / purpose
    assert!(
        text.contains(&format!("\"file\": {:?}", pdf.to_str().unwrap())),
        "{text}"
    );
    assert!(text.contains("\"mime\": \"application/pdf\""), "{text}");
    assert!(text.contains("\"purpose\": \"text_recognition\""), "{text}");
    assert!(text.contains("已读取文档"), "{text}");
    let [
        Attachment::File {
            mime,
            purpose,
            size,
            ..
        },
    ] = &out.attachments[..]
    else {
        panic!("pdf 该是 `Attachment::File`：{:?}", out.attachments);
    };
    assert_eq!(mime, "application/pdf");
    assert_eq!(*purpose, Purpose::TextRecognition);
    assert_eq!(*size, 14);

    // rich 是用户配置说的，工具照做
    let out = read("rich_layout_recognition", true)
        .call(Ctx::default())
        .await
        .unwrap();
    let [Attachment::File { purpose, .. }] = &out.attachments[..] else {
        panic!("{:?}", out.attachments);
    };
    assert_eq!(*purpose, Purpose::RichLayoutRecognition);

    // `off` / 模型不吃 `file` 块 → 不投递（正文说明），但文件信息仍在头区
    for (purpose, api) in [("off", true), ("text_recognition", false)] {
        let out = read(purpose, api).call(Ctx::default()).await.unwrap();
        let text = out.to_text();
        assert!(out.attachments.is_empty(), "{purpose}/{api}: {text}");
        assert!(text.contains("\"purpose\": \"off\""), "{text}");
        assert!(text.contains("已读取文档"), "{text}");
    }

    // 超限（服务端 100 MiB）直接报错，不投递
    let mut too_big = read("text_recognition", true);
    too_big._max_document_bytes = Some(1);
    assert!(too_big.call(Ctx::default()).await.is_err(), "超限该报错");

    // 表格（xlsx）不是"要解析"那档：走 `user_data`（服务端转 md，且上传不计费）
    let xlsx = tmp("doc.xlsx");
    std::fs::write(&xlsx, b"PK\x03\x04fake").unwrap();
    let out = Read {
        path: xlsx.to_str().unwrap().into(),
        ..read("text_recognition", true)
    }
    .call(Ctx::default())
    .await
    .unwrap();
    let [Attachment::File { purpose, .. }] = &out.attachments[..] else {
        panic!("xlsx 该是 `Attachment::File`：{:?}", out.attachments);
    };
    assert_eq!(*purpose, Purpose::UserData);

    // 纯文本不归文档那一档：照旧读全文（能 offset / limit / 被 edit）
    let md = tmp("doc.md");
    std::fs::write(&md, b"# hello\n").unwrap();
    let out = Read {
        path: md.to_str().unwrap().into(),
        ..read("text_recognition", true)
    }
    .call(Ctx::default())
    .await
    .unwrap();
    assert!(out.attachments.is_empty(), "md 不走文档投递");
    assert!(out.to_text().contains("# hello"), "{}", out.to_text());

    for p in [pdf, xlsx, md] {
        let _ = std::fs::remove_file(&p);
    }
}

// ---------------------------------------------------------------- 注册与分发

/// 工具都通过注册表分发（等于把 serde 解析 + `#[schemars(skip)]` 注入 + `call` 整条链路跑一遍）。
#[tokio::test]
async fn read_paginates_and_reports_truncation() {
    let p = tmp("read.txt");
    std::fs::write(&p, "a\nb\nc\nd\ne\n").unwrap();
    let reg = builtin();
    let path = p.to_str().unwrap();

    let out = reg
        .dispatch("read", &json!({"path": path, "limit": 2}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["lines"], json!("1-2"), "{out}");
    assert_eq!(headers_of(&out)["total"], json!(5), "{out}");
    assert!(out.to_text().ends_with("a\nb"), "{out}");

    // limit 是模型显式分页（不算截断）；_max_lines（配置注入的私有参数）才给续读提示
    let out = reg
        .dispatch(
            "read",
            &json!({"path": path, "_max_lines": 2}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["next"], json!(3), "{out}");

    // 字节预算：行不含换行 → 每行 "a" 算 2 字节（+1）；5 字节装得下 2 行
    let out = reg
        .dispatch(
            "read",
            &json!({"path": path, "_max_bytes": 5}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["lines"], json!("1-2"), "{out}");
    assert_eq!(headers_of(&out)["next"], json!(3), "{out}");
    let _ = std::fs::remove_file(&p);
}

/// **CRLF 文件也能跨行 edit**：`read` 显示的是 LF（`lines()` 吃掉了 `\r`），模型照抄的
/// `oldText` 里只有 `\n` —— 所以匹配在 LF 文本上做，写回时按**每一行自己的**行尾还原。
#[tokio::test]
async fn edit_matches_lf_anchors_in_a_crlf_file_and_keeps_crlf() {
    let reg = builtin();
    let p = tmp("crlf-edit.txt");
    std::fs::write(&p, "alpha\r\nbeta\r\ngamma\r\n").unwrap();

    // 跨行锚点（模型从 `read` 里抄到的就是 LF）
    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "alpha\nbeta", "newText": "X"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "X\r\ngamma\r\n",
        "换行母版必须还是 CRLF"
    );

    // 多行 `newText`：插进去的换行用**匹配处那一行**的行尾
    std::fs::write(&p, "a\r\nb\nc\r\n").unwrap();
    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "a\nb", "newText": "A\nB"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "A\r\nB\nc\r\n",
        "第一行是 CRLF（插进去的也是 CRLF），没动到的第三行保持 CRLF、第二行剩余保持 LF"
    );

    // 硬塞 `\r` 的 oldText 找不到，但要说清楚「这是 CRLF 文件」
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "A\r\nB", "newText": "x"}]}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(out.body.content.contains("CRLF"), "{out}");
    let _ = std::fs::remove_file(&p);
}

/// **BOM 不能挡住第一行**：匹配前剥掉、写回时原样加回。
#[tokio::test]
async fn edit_keeps_the_bom_and_can_touch_the_first_line() {
    let reg = builtin();
    let p = tmp("bom-edit.txt");
    std::fs::write(&p, "\u{feff}alpha\nbeta\n").unwrap();

    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "alpha\nbeta", "newText": "ALPHA\nBETA"}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "\u{feff}ALPHA\nBETA\n",
        "BOM 要原样保留（否则文件从 UTF-8 变成另一种编码语义）"
    );
    let _ = std::fs::remove_file(&p);
}

/// **流式读必须与「整份进内存」的旧算法逐字等价**：`total`、窗口正文、行内切、`\r` 处理、
/// 空文件 / 没有收尾换行 / 单行超预算 —— 全都与基准对拍（基准就是旧实现的逻辑）。
#[tokio::test]
async fn read_streaming_matches_the_whole_file_algorithm() {
    /// 旧算法（`read_to_string` + `lines()` + 字节预算 + 行内切）算出来的
    /// `(total, 留下几行, 正文前半段)`。
    fn reference(
        content: &str,
        offset: Option<usize>,
        limit: Option<usize>,
        max_lines: usize,
        max_bytes: usize,
    ) -> (usize, usize, String) {
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let start = offset.unwrap_or(1) - 1;
        let mut want = total - start;
        if let Some(l) = limit {
            want = want.min(l);
        }
        let mut cap = want.min(max_lines);
        let mut cut = None;
        let mut sz = 0usize;
        let mut whole = 0usize;
        for line in lines.iter().skip(start) {
            if sz + line.len() + 1 > max_bytes {
                break;
            }
            sz += line.len() + 1;
            whole += 1;
        }
        if whole == 0 && start < total {
            let line = lines[start];
            let mut end = max_bytes.min(line.len());
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            cut = Some(end);
            whole = 1;
        }
        cap = cap.min(whole);
        let picked = &lines[start..(start + cap).min(lines.len())];
        let head = match cut {
            Some(end) => picked[0][..end].to_string(),
            None => picked.join("\n"),
        };
        (total, picked.len(), head)
    }

    let cases: Vec<String> = vec![
        String::new(),
        "a".into(),
        "a\n".into(),
        "\n".into(),
        "a\n\n".into(),
        "a\n\nb".into(),
        "a\r\nb\r\n".into(),
        "a\r\nb".into(),
        "a\rb\n".into(), // 孤立 `\r`（经典 Mac 行尾）：`lines()` 不切
        "a\r".into(),    // EOF 前孤立 `\r`：`lines()` **不剥**
        "中文\n第二行\n".into(),
        "😀x\n".into(),
        "\n\n\n".into(),
        "x".repeat(300 * 1024), // 单行远超字节预算
    ];
    let reg = builtin();
    for content in cases {
        let p = tmp(&format!("stream-{}.txt", content.len()));
        std::fs::write(&p, &content).unwrap();
        let path = p.to_str().unwrap();
        let total_lines = content.lines().count();
        for (offset, limit, max_lines, max_bytes) in [
            (None, None, 2000usize, 128 * 1024usize),
            (Some(1usize), Some(1usize), 2000, 128 * 1024),
            (Some(2usize), None, 2000, 128 * 1024),
            (None, None, 3, 4), // 极小预算：逼出行内切 / 空窗口
            (None, Some(2usize), 1, 128 * 1024),
        ] {
            if let Some(o) = offset
                && o > total_lines
            {
                continue; // 越界的几条由工具报 `offset 无效`，不在这里对拍
            }
            let (total, picked, head) = reference(&content, offset, limit, max_lines, max_bytes);
            let mut args = json!({
                "path": path,
                "_max_lines": max_lines,
                "_max_bytes": max_bytes,
            });
            if let Some(o) = offset {
                args["offset"] = json!(o);
            }
            if let Some(l) = limit {
                args["limit"] = json!(l);
            }
            let out = reg.dispatch("read", &args, Ctx::default()).await.unwrap();
            let headers = headers_of(&out);
            assert_eq!(
                headers["total"],
                json!(total),
                "total {content:?} offset={offset:?}"
            );
            assert_eq!(
                headers["lines"],
                json!(format!(
                    "{}-{}",
                    offset.unwrap_or(1),
                    offset.unwrap_or(1) + picked - 1
                )),
                "lines {content:?} offset={offset:?} limit={limit:?} lines={max_lines} bytes={max_bytes}"
            );
            assert!(
                out.body.content.starts_with(&head),
                "正文前半段该与旧算法一致：{content:?} offset={offset:?} lines={max_lines} bytes={max_bytes}\n got={:?}\n want={:?}",
                out.body.content,
                head
            );
        }
        let _ = std::fs::remove_file(&p);
    }
}

/// 跨块边界的多字节字符（64 KiB 缓冲把它劈成两半）不能把文件误判成二进制。
#[tokio::test]
async fn read_survives_a_multibyte_char_split_across_chunks() {
    let p = tmp("split-utf8.txt");
    let content = format!("{}\n中文\n", "a".repeat(64 * 1024 - 1));
    std::fs::write(&p, &content).unwrap();
    let out = builtin()
        .dispatch(
            "read",
            &json!({"path": p.to_str().unwrap()}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(out.body.content, content.trim_end_matches('\n'), "{out}");
    let _ = std::fs::remove_file(&p);

    // 真的是二进制（非法 UTF-8）→ 与以前一样回「二进制文件」
    let bin = tmp("bin.txt");
    std::fs::write(&bin, [0xff, 0xfe, 0x00, 0x41]).unwrap();
    let out = builtin()
        .dispatch(
            "read",
            &json!({"path": bin.to_str().unwrap()}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert!(out.body.content.contains("二进制文件"), "{out}");
    let _ = std::fs::remove_file(&bin);
}

/// `[tools.read]` **没配**时也要有兜底（与 bash 同一类风险：一条 tool 消息把请求体撑到 413）。
/// 默认 2000 行 / 128 KiB；撞上限零损失 —— 不落盘（内容可再生），`next` 就是续读的 offset。
#[tokio::test]
async fn read_has_a_default_output_budget() {
    let reg = builtin();
    let p = tmp("read-budget.txt");
    let lines: Vec<String> = (1..=2100).map(|i| format!("line{i}")).collect();
    std::fs::write(&p, lines.join("\n") + "\n").unwrap();
    let path = p.to_str().unwrap();

    // 行数：2100 行超了 2000 行的兜底 → 只给前 2000 行 + `next` 指向 2001
    let out = reg
        .dispatch("read", &json!({"path": path}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["lines"], json!("1-2000"), "{out}");
    assert_eq!(headers_of(&out)["total"], json!(2100), "{out}");
    assert_eq!(headers_of(&out)["next"], json!(2001), "{out}");
    assert!(out.body.content.ends_with("line2000"), "只给开头");
    assert!(!out.body.content.contains("line2001"), "{out}");
    assert!(out.body.spill.is_none(), "read 可再生 → 不落盘");

    // 配置里显式写的小值仍然优先（兜底只补 `None`）
    let out = reg
        .dispatch(
            "read",
            &json!({"path": path, "_max_lines": 5}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["lines"], json!("1-5"), "{out}");
    assert_eq!(headers_of(&out)["next"], json!(6), "{out}");

    // 小文件照旧整份读回 —— 没截断就不该给 `next`（那会让人以为还有下文）
    let small = tmp("read-budget-small.txt");
    std::fs::write(&small, "a\nb\nc\n").unwrap();
    let out = reg
        .dispatch(
            "read",
            &json!({"path": small.to_str().unwrap()}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(out.body.content, "a\nb\nc", "{out}");
    assert!(!headers_of(&out).contains_key("next"), "{out}");
    let _ = std::fs::remove_file(&small);

    // **单行超长**：400 KB 的一行（minified js/json 那种）以前整行给出去，等于没兜底
    let long = tmp("read-budget-long.txt");
    std::fs::write(&long, "x".repeat(400 * 1024) + "\n").unwrap();
    let out = reg
        .dispatch(
            "read",
            &json!({"path": long.to_str().unwrap()}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["lines"], json!("1-1"), "{out}");
    assert_eq!(headers_of(&out)["total"], json!(1), "{out}");
    let body = &out.body.content;
    let head = body.split('\n').next().unwrap();
    assert_eq!(head.len(), 128 * 1024, "切到字节上限");
    assert!(
        body.contains("第 1 行共 409600 字节"),
        "半行要说出来：{body}"
    );
    assert!(body.contains("head -c"), "要给取法：{body}");
    let _ = std::fs::remove_file(&long);

    // 多字节字符：切点必须退到字符边界（不退就是非法 UTF-8 / 也害 `edit` 抄不对）
    let cjk = tmp("read-budget-cjk.txt");
    std::fs::write(&cjk, "中".repeat(50_000) + "\n").unwrap(); // 单行 150 KB
    let out = reg
        .dispatch(
            "read",
            &json!({"path": cjk.to_str().unwrap()}),
            Ctx::default(),
        )
        .await
        .unwrap();
    let head = out.body.content.split('\n').next().unwrap();
    assert!(head.len() <= 128 * 1024, "预算内：{}", head.len());
    assert_eq!(head, "中".repeat(head.len() / 3), "切在整字上");
    let _ = std::fs::remove_file(&cjk);
    let _ = std::fs::remove_file(&p);
}

#[tokio::test]
async fn read_errors_are_messages_not_panics() {
    let reg = builtin();
    let e = reg
        .dispatch(
            "read",
            &json!({"path": "/definitely/not/here"}),
            Ctx::default(),
        )
        .await
        .unwrap_err();
    assert!(e.0.contains("文件不存在"), "{e}");

    // 缺必填参数：serde 的话直接回给模型
    let e = reg
        .dispatch("read", &json!({}), Ctx::default())
        .await
        .unwrap_err();
    assert!(e.0.contains("参数解析失败"), "{}", e.0);
    assert!(e.0.contains("missing field `path`"), "{}", e.0);
}

#[tokio::test]
async fn edit_is_atomic_when_any_edit_fails() {
    let p = tmp("edit.txt");
    std::fs::write(&p, "alpha\nbeta\n").unwrap();
    let reg = builtin();
    let path = p.to_str().unwrap();

    // 第二条 oldText 找不到 → 整次不写入
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": path, "edits": [
                {"oldText": "alpha", "newText": "ALPHA"},
                {"oldText": "nope", "newText": "x"}
            ]}),
            Ctx::default(),
        )
        .await
        .expect("找不到 oldText 不是工具故障：应该回 Ok(applied=false)");
    // 不是 `status: failed`，而是“这次没改”：头区两个字段说清楚，正文首行也直说
    assert_eq!(headers_of(&out)["replaced"], json!(0), "{out}");
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(out.to_text().contains("没有写入任何内容"), "{out}");
    assert!(out.to_text().contains("找不到"), "{out}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "alpha\nbeta\n");

    // 正常替换（多条、按原文一次性应用）
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": path, "edits": [
                {"oldText": "alpha", "newText": "ALPHA"},
                {"oldText": "beta", "newText": "BETA"}
            ]}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(2), "{out}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "ALPHA\nBETA\n");

    // 重叠 → **不写入**，回 `applied: false`（不是工具故障）
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": path, "edits": [
                {"oldText": "ALPHA\nBETA", "newText": "x"},
                {"oldText": "ALPHA", "newText": "y"}
            ]}),
            Ctx::default(),
        )
        .await
        .expect("重叠冲突也是“这次没改”，不是工具故障");
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(out.to_text().contains("重叠"), "{out}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "ALPHA\nBETA\n");

    // 空 edits
    let e = reg
        .dispatch("edit", &json!({"path": path, "edits": []}), Ctx::default())
        .await
        .unwrap_err();
    assert!(e.0.contains("不能为空"), "{e}");
    let _ = std::fs::remove_file(&p);
}

#[tokio::test]
async fn all_replaces_every_occurrence_and_reports_the_count() {
    let p = tmp("all.txt");
    std::fs::write(&p, "a.model(1)\nb.model(2)\nc.model(3)\nd\n").unwrap();
    let reg = builtin();
    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": ".model(", "newText": ".with_model(", "all": true}]}),
                Ctx::default(),
            )
            .await
            .unwrap();
    // `replaced` 报的是**实际处数**（不是 edits 条数：这里 1 条 edits、3 处替换）
    assert_eq!(headers_of(&out)["replaced"], json!(3));
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "a.with_model(1)\nb.with_model(2)\nc.with_model(3)\nd\n"
    );
}

/// 环视（回溯引擎）：只看「前面是 `let `」的标识符。
#[tokio::test]
async fn regex_supports_lookaround() {
    let p = tmp("fancy.txt");
    std::fs::write(&p, "let a = 1;\nlet b = 2;\nlet c = 3;\n").unwrap();
    let reg = builtin();
    // 「前面是 `let ` 的那个标识符」→ 只改名字，不动别的
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "(?<=\\blet )\\w+", "newText": "x", "regex": true, "all": true}
            ]}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(3), "{out}");
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "let x = 1;\nlet x = 2;\nlet x = 3;\n"
    );
    let _ = std::fs::remove_file(&p);
}

/// 反向引用：`(\w+) \1` 命中重复词。
#[tokio::test]
async fn regex_supports_backreferences() {
    let p = tmp("fancy_ref.txt");
    std::fs::write(&p, "the the cat\nno repeat here\n").unwrap();
    let reg = builtin();
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "\\b(\\w+) \\1\\b", "newText": "$1", "regex": true}
            ]}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(1), "{out}");
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "the cat\nno repeat here\n"
    );
    let _ = std::fs::remove_file(&p);
}

/// `regex: true`：捕获组展开（`$1`）、`all` 全量、`$$` 字面 `$`。
#[tokio::test]
async fn regex_edits_expand_capture_groups() {
    let p = tmp("re.txt");
    std::fs::write(&p, "fn foo(&self) {}\nfn bar(&self) {}\n").unwrap();
    let reg = builtin();
    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [
                    {"oldText": "fn (\\w+)\\(&self\\)", "newText": "fn $1(&no_self)", "regex": true, "all": true}
                ]}),
                Ctx::default(),
            )
            .await
            .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(2), "{out}");
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "fn foo(&no_self) {}\nfn bar(&no_self) {}\n"
    );
    let _ = std::fs::remove_file(&p);
}

/// 零宽正则（`x*`）会被拒，且不写文件。
#[tokio::test]
async fn regex_zero_width_match_is_rejected() {
    let p = tmp("re0.txt");
    std::fs::write(&p, "abc\n").unwrap();
    let reg = builtin();
    let e = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "x*", "newText": "-", "regex": true, "all": true}
            ]}),
            Ctx::default(),
        )
        .await
        .unwrap_err();
    assert!(format!("{e}").contains("零宽"), "{e}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "abc\n", "不写文件");
    let _ = std::fs::remove_file(&p);
}

/// 非法正则 → 逐条报错，不写文件。
#[tokio::test]
async fn regex_compile_error_is_reported() {
    let p = tmp("rebad.txt");
    std::fs::write(&p, "abc\n").unwrap();
    let reg = builtin();
    let e = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "a(b", "newText": "x", "regex": true}
            ]}),
            Ctx::default(),
        )
        .await
        .unwrap_err();
    assert!(format!("{e}").contains("不是合法正则"), "{e}");
    let _ = std::fs::remove_file(&p);
}

#[tokio::test]
async fn all_with_no_match_reports_zero_and_writes_nothing() {
    let p = tmp("all_none.txt");
    std::fs::write(&p, "hello\n").unwrap();
    let reg = builtin();
    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "nothing-here", "newText": "x", "all": true}]}),
                Ctx::default(),
            )
            .await
            .expect("`all` 没命中也是“这次没改”");
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(out.to_text().contains("找不到"), "{out}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "hello\n");
}

#[tokio::test]
async fn all_mixed_with_a_plain_edit_in_one_call() {
    let p = tmp("all_mix.txt");
    std::fs::write(&p, "x = 1\nx = 2\ny = 3\n").unwrap();
    let reg = builtin();
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "x = ", "newText": "X = ", "all": true},
                {"oldText": "y = 3", "newText": "Y = 3"}
            ]}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(headers_of(&out)["replaced"], json!(3));
    assert_eq!(
        std::fs::read_to_string(&p).unwrap(),
        "X = 1\nX = 2\nY = 3\n"
    );
}

#[tokio::test]
async fn all_overlapping_another_edit_rejects_the_whole_call() {
    let p = tmp("all_overlap.txt");
    std::fs::write(&p, "abc abc\n").unwrap();
    let reg = builtin();
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "abc", "newText": "x", "all": true},
                {"oldText": "abc abc", "newText": "y"}
            ]}),
            Ctx::default(),
        )
        .await
        .expect("重叠冲突 = 这次没改，不是工具故障");
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(out.to_text().contains("重叠"), "{out}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "abc abc\n");
}

#[tokio::test]
async fn all_is_capped_so_a_wide_anchor_cannot_mangle_a_file() {
    let p = tmp("all_cap.txt");
    // 用两个字母造 501 处不重叠命中（"ab" × 501）
    let body = "ab".repeat(MAX_ALL_REPLACEMENTS + 1);
    std::fs::write(&p, &body).unwrap();
    let reg = builtin();
    let out = reg
            .dispatch(
                "edit",
                &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "ab", "newText": "AB", "all": true}]}),
                Ctx::default(),
            )
            .await
            .expect("`all` 命中太多 = 锢点太宽，这次没改");
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(out.to_text().contains("上限"), "{out}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), body);
}

#[tokio::test]
async fn edit_reports_non_unique_old_text_and_writes_nothing() {
    let p = tmp("dup.txt");
    std::fs::write(&p, "x\nx\n").unwrap();
    let reg = builtin();
    let out = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [{"oldText": "x", "newText": "y"}]}),
            Ctx::default(),
        )
        .await
        .expect("命中多处 = 需要更长锢点，这次没改");
    let text = out.to_text();
    assert_eq!(headers_of(&out)["applied"], json!(false), "{out}");
    assert!(text.contains("出现 2 次"), "{text}");
    // 每一处都给行号 + 上下文（不必再 read 一遍就能判断该给哪一处加长）
    assert!(text.contains("出现在 2 处"), "{text}");
    assert!(text.contains("#1 第 1-1 行"), "{text}");
    assert!(text.contains("#2 第 2-2 行"), "{text}");
    assert!(text.contains("▸    1| x"), "{text}");
    assert_eq!(std::fs::read_to_string(&p).unwrap(), "x\nx\n", "不写文件");
    let _ = std::fs::remove_file(&p);
}

/// `oldText` 找不到时，会话级 read 快照要区分四种情形：没读过 / 读过且内容未变 / 读过但文件已被改 /
/// **只读过别的行段**。它们的下一步不一样（光看 diff 会去猜缩进，而那是最没用的动作）。
#[tokio::test]
async fn edit_tells_you_when_your_copy_is_stale() {
    let p = tmp("stale.txt");
    std::fs::write(&p, "alpha\nbeta\n").unwrap();
    let reg = builtin();
    let ctx = Ctx::default(); // 同一个 ctx = 同一个会话状态（read 记、edit 查）
    let path = p.to_str().unwrap();
    let miss = json!({"path": path, "edits": [{"oldText": "nope", "newText": "x"}]});

    // ① 本会话没（用 `read`）读过这个文件
    let e = reg
        .dispatch("edit", &miss, ctx.clone())
        .await
        .expect("没命中 = applied:false")
        .to_text();
    assert!(e.contains("还没（用 `read`）读过"), "{e}");

    // ② read 过、且文件没变 → 只能是自己凭记忆写的；提示里要带上「你读过的是哪几行」
    reg.dispatch("read", &json!({"path": path}), ctx.clone())
        .await
        .unwrap();
    let out = reg
        .dispatch("edit", &miss, ctx.clone())
        .await
        .expect("没命中 = applied:false");
    let text = out.to_text();
    assert!(text.contains("完全一致"), "{text}");
    assert!(text.contains("那次读到的是第 1-2 行"), "{text}");
    assert!(text.contains("凭记忆"), "{text}");

    // ③ read 之后文件被改过 → 手上那段是旧副本
    std::fs::write(&p, "alpha\nbeta\ngamma\n").unwrap();
    let out = reg
        .dispatch("edit", &miss, ctx.clone())
        .await
        .expect("applied:false");
    let text = out.to_text();
    assert!(text.contains("已被改动"), "{text}");
    assert!(text.contains("旧副本"), "{text}");

    // ④ 只读过一部分（`limit`）：点出「你读到的是第 1 行」—— 这比单说「凭记忆」有用得多
    let ctx3 = Ctx::default();
    std::fs::write(&p, "one\ntwo\nthree\n").unwrap();
    reg.dispatch("read", &json!({"path": path, "limit": 1}), ctx3.clone())
        .await
        .unwrap();
    let out = reg
        .dispatch("edit", &miss, ctx3.clone())
        .await
        .expect("applied:false");
    let text = out.to_text();
    assert!(text.contains("那次读到的是第 1 行"), "{text}");
    assert!(text.contains("从没读过它"), "{text}");

    // 多次局部 read 会把行段拼起来（读 3-4 行后，前面读过的 1-2 行不能丢）
    reg.dispatch("read", &json!({"path": path, "offset": 3}), ctx3.clone())
        .await
        .unwrap();
    let out = reg
        .dispatch("edit", &miss, ctx3)
        .await
        .expect("applied:false");
    assert!(out.to_text().contains("第 1 行、第 3 行"), "{out}");

    // 另一种写法（相对/绝对混用）也要对得上同一个文件：这里用 canonicalize 后的路径读
    let ctx2 = Ctx::default();
    let canon = std::fs::canonicalize(&p).unwrap();
    reg.dispatch(
        "read",
        &json!({"path": canon.to_str().unwrap()}),
        ctx2.clone(),
    )
    .await
    .unwrap();
    std::fs::write(&p, "changed\n").unwrap();
    let out = reg
        .dispatch("edit", &miss, ctx2)
        .await
        .expect("applied:false");
    assert!(out.to_text().contains("已被改动"), "{out}");

    let _ = std::fs::remove_file(&p);
}

/// 找不到时给「最接近的位置 + unified diff」（缩进少两个空格的典型场景）。
#[tokio::test]
async fn edit_hints_nearest_fragment_with_diff() {
    let p = tmp("nearest.txt");
    std::fs::write(
        &p,
        "fn main() {\n    let a = 1;\n    println!(\"{a}\");\n}\n",
    )
    .unwrap();
    let reg = builtin();
    let e = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [
                {"oldText": "  let a = 1;\n  println!(\"{a}\");", "newText": "x"}
            ]}),
            Ctx::default(),
        )
        .await
        .expect("没命中 = applied:false")
        .to_text();
    assert!(e.contains("找不到"), "{e}");
    // 锚行 = oldText 里最长的那行（println 那行）→ 定位到原文第 3 行，窗口从第 2 行起
    assert!(e.contains("原文里最接近的位置在第 2 行"), "{e}");
    assert!(e.contains("相似度 100%"), "{e}");
    assert!(e.contains("--- 你的 oldText"), "{e}");
    assert!(e.contains("+    let a = 1;"), "{e}"); // 原文实际（四个空格）
    let _ = std::fs::remove_file(&p);
}

/// 诊断 diff 要与 `git diff` 同形：`@@` 头 + ` `/`-`/`+` 三类行；**不按位置配对** ——
/// 漏抄 / 多抄一行时，后面本来就相同的行不该跟着变成 `-`/`+`。
#[test]
fn unified_diff_is_a_real_diff_not_positional_pairing() {
    // 漏抄了 `c`：只有 `+c`，`d` 仍是上下文（老实现会把 `d` 也报成 -/+/+）
    assert_eq!(
        unified_diff(&["a", "b", "d"], &["a", "b", "c", "d"], 0),
        "--- 你的 oldText\n+++ 原文实际内容\n@@ -1,3 +1,4 @@\n a\n b\n+c\n d"
    );
    // 多抄了 `b`：只有 `-b`
    assert_eq!(
        unified_diff(&["a", "b", "c"], &["a", "c"], 0),
        "--- 你的 oldText\n+++ 原文实际内容\n@@ -1,3 +1,2 @@\n a\n-b\n c"
    );
    // 大文件里的单行改动：只给 ±3 行上下文；`+` 侧报**原文真实行号**（`offset` 也算进去）
    let old: Vec<String> = (1..=20).map(|i| format!("line{i}")).collect();
    let mut content = old.clone();
    content[9] = "CHANGED".into();
    let (o, c): (Vec<&str>, Vec<&str>) = (
        old.iter().map(String::as_str).collect(),
        content.iter().map(String::as_str).collect(),
    );
    assert_eq!(
        unified_diff(&o, &c, 0),
        "--- 你的 oldText\n+++ 原文实际内容\n@@ -7,7 +7,7 @@\n line7\n line8\n line9\n-line10\n+CHANGED\n line11\n line12\n line13"
    );
    assert!(unified_diff(&o, &c, 100).contains("@@ -7,7 +107,7 @@"));

    // 改动比总预算（60 行）还大：也要给开头，不能只剩两行文件头
    let old: Vec<String> = (0..200).map(|i| format!("old{i}")).collect();
    let new: Vec<String> = (0..200).map(|i| format!("new{i}")).collect();
    let (o, n): (Vec<&str>, Vec<&str>) = (
        old.iter().map(String::as_str).collect(),
        new.iter().map(String::as_str).collect(),
    );
    let d = unified_diff(&o, &n, 0);
    assert!(d.contains("diff 已截断"), "{d}");
    assert_eq!(
        d.lines().count(),
        2 + 1 + 60 + 1,
        "头 + @@ + 60 行 + 截断提示：{d}"
    );
    assert!(d.contains("\n@@ -1,60 +0,0 @@\n"), "{d}");
}

/// 漏抄一行时要出**真正的 diff**：只有那一行是 `+`，后面的行仍是上下文。
/// （老实现按位置配对，会把「少了一行」放大成后面全变了。）
#[tokio::test]
async fn edit_diff_aligns_lines_instead_of_pairing_by_position() {
    let p = tmp("align-diff.txt");
    std::fs::write(
        &p,
        "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{a} {b}\");\n}\n",
    )
    .unwrap();
    let reg = builtin();
    let e = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [{
                "oldText": "fn main() {\n    let a = 1;\n    println!(\"{a} {b}\");\n}",
                "newText": "x"
            }]}),
            Ctx::default(),
        )
        .await
        .expect("没命中 = applied:false")
        .to_text();
    assert!(e.contains("@@ -1,4 +1,5 @@"), "{e}");
    assert_eq!(
        e.matches("+    let b = 2;").count(),
        1,
        "只有漏抄的行是 +：{e}"
    );
    assert!(
        e.contains("     println!(\"{a} {b}\");"),
        "后面的 println 应是上下文：{e}"
    );
    assert!(
        !e.contains("-    println!") && !e.contains("+    println!"),
        "println 不该进 `-`/`+`：{e}"
    );
    let _ = std::fs::remove_file(&p);
}

/// 文件大到 LCS 表装不下时只在锚点附近开窗口：`@@` 的 `+` 侧仍是**原文真实行号**
/// （模型拿它去 `read` 才对得上）。
#[tokio::test]
async fn edit_diff_on_a_huge_file_still_reports_absolute_lines() {
    let p = tmp("huge-diff.txt");
    let lines: Vec<String> = (1..=5000).map(|i| format!("line{i}")).collect();
    std::fs::write(&p, lines.join("\n") + "\n").unwrap();
    // 500 行 × 5000 行 = 250 万格 > `DIFF_MAX_CELLS` → 走窗口分支
    let mut old: Vec<String> = lines[2999..3499].to_vec();
    old[100] = "CHANGED".into();
    let reg = builtin();
    let e = reg
        .dispatch(
            "edit",
            &json!({"path": p.to_str().unwrap(), "edits": [{
                "oldText": old.join("\n"),
                "newText": "x"
            }]}),
            Ctx::default(),
        )
        .await
        .expect("没命中 = applied:false")
        .to_text();
    // 改动在原文第 3100 行：hunk 头是 `+3097,7`（±3 行上下文），不是相对窗口的行号
    assert!(e.contains("@@ -98,7 +3097,7 @@"), "{e}");
    assert!(e.contains("-CHANGED") && e.contains("+line3100"), "{e}");
    let _ = std::fs::remove_file(&p);
}

/// 动态工具的 `timeout_seconds` 取参：整数 / `30.0` / `"30"` 都认，别的当没给（但要告警）；
/// 无论认得认不得，都得从工具的 `args` 里摘干净。
#[test]
fn timeout_param_accepts_float_and_string_forms() {
    let take = |v: Value| {
        let mut args = json!({ "timeout_seconds": v, "keep": 1 });
        let got = take_timeout_param(&mut args);
        (got, args)
    };
    assert_eq!(take(json!(5)).0, Some(5));
    assert_eq!(take(json!(5.0)).0, Some(5), "模型常把 30 发成 30.0");
    assert_eq!(take(json!("5")).0, Some(5));
    assert_eq!(take(json!(-3)).0, Some(-3), "负数 = 不限时，原样交给调用方");
    assert_eq!(take(json!(5.5)).0, None, "半秒不猜");
    let (got, rest) = take(json!("soon"));
    assert_eq!(got, None);
    assert_eq!(rest, json!({"keep": 1}), "摘掉了，工具看不到它");
}

/// 句柄（`Registry::handle`）把该注册项的私有默认值一起带上、名字错了给 `None`——
/// `Session::tool` 就给扩展这个东西，`ToolHandle::call` 靠它跟 `dispatch` 对齐。
#[test]
fn handle_carries_the_private_defaults_of_its_plugin() {
    let mut defaults: HashMap<String, toml::Table> = HashMap::new();
    let mut table = toml::Table::new();
    table.insert("_max_lines".into(), toml::Value::Integer(7));
    defaults.insert("read".into(), table);
    let reg = Registry::new(defaults);

    let handle = reg.handle("read", Ctx::default()).expect("read 已注册");
    assert_eq!(handle.name, "read");
    assert_eq!(
        handle.defaults.get("_max_lines"),
        Some(&toml::Value::Integer(7))
    );
    assert!(reg.handle("没这个工具", Ctx::default()).is_none());
}

// ---------------------------------------------------------------- shell

#[tokio::test]
async fn shell_merges_stderr_and_reports_exit() {
    let out = builtin()
        .dispatch(
            "bash",
            &json!({"command": "echo out; echo err 1>&2"}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        out.to_text(),
        "out\nerr\n",
        "成功：纯正文、没有退出码头：{out:?}"
    );
    // stderr 已合并到 stdout（顺序稳定：同一个管道）
}

/// **会话级 cwd**：`ctx.session.cwd` 决定 `bash` 在哪跑、`read`/`writ`/`edit` 的相对路径
/// 按哪解析（`Pie::open(dir)` / `Pie::attach(dir)` 设的就是它；以前一律用进程 cwd）。
#[tokio::test]
async fn tools_use_the_session_cwd() {
    let dir = std::env::temp_dir().join(format!("pie-cwd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "hello cwd\n").unwrap();
    let dir = dir.canonicalize().unwrap();

    let ctx = || Ctx {
        session: SessionView {
            cwd: dir.clone(),
            ..SessionView::default()
        },
        ..Ctx::default()
    };

    let out = builtin()
        .dispatch("bash", &json!({"command": "pwd"}), ctx())
        .await
        .unwrap();
    assert_eq!(
        out.to_text().trim(),
        dir.display().to_string(),
        "bash 该在会话 cwd 里跑：{out:?}"
    );

    let out = builtin()
        .dispatch("read", &json!({"path": "a.txt"}), ctx())
        .await
        .unwrap();
    assert!(
        out.to_text().contains("hello cwd"),
        "read 的相对路径该按会话 cwd 解析：{out:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// 非 0 退出且**零输出**：`to_text` 自动补一行 `status: "failed"`（否则模型只拿到空串）。
#[tokio::test]
async fn shell_nonzero_exit_with_no_output_gets_the_status_header() {
    let out = builtin()
        .dispatch("bash", &json!({"command": "exit 3"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(out.to_text(), SILENT_FAIL, "{out}");
    assert_eq!(out.status, Status::Failed);
}

/// 被信号杀掉也是 `Failed`：不再把 `128+n` 编进正文（它与「程序自己 exit 137」不可区分）。
#[cfg(unix)]
#[tokio::test]
async fn signal_killed_command_is_a_failure() {
    let out = builtin()
        .dispatch("bash", &json!({"command": "kill -9 $$"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(
        out.to_text(),
        SILENT_FAIL,
        "零输出失败：只给自动注入的 status 头"
    );
    assert_eq!(out.status, Status::Failed);
}

/// `bash` 跑命令时**没有终端**：stdin 是空的（读到 EOF 就走）、`/dev/tty` 打不开。
///
/// 这是「交互式命令不能抢键盘 / 不会卡死」的根：TUI 的 fd 0 是 raw mode 终端，
/// 不隔绝的话 `vim` / `git commit` 会把按键吃走。
#[tokio::test]
async fn shell_has_no_tty_and_a_closed_stdin() {
    let reg = builtin();
    let out = reg
            .dispatch(
                "bash",
                &json!({"command": "if [ -t 0 ]; then echo tty; else echo notty; fi; read x; echo got:$x"}),
                Ctx::default(),
            )
            .await
            .unwrap();
    assert!(out.to_text().contains("notty"), "{}", out.to_text());
    assert!(
        out.to_text().contains("got:"),
        "stdin 是空的 → read 立刻 EOF：{}",
        out.to_text()
    );

    // 无控制终端：`/dev/tty` 打不开（ENXIO），不是阻塞等输入
    let tty = reg
        .dispatch(
            "bash",
            &json!({"command": "echo hi > /dev/tty"}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(tty.status, Status::Failed, "{}", tty.to_text());
}

/// 超时（四个执行器共用一份）：参数 `timeout_seconds`（模型给的 / 配置注入的默认值）>
/// 工具自报的 `timeout_seconds` > 缺省；**显式 0 / 负数 = 不限时**（两档同义）。
#[test]
fn shell_timeout_falls_back_to_a_default() {
    let d = |secs: u64| Some(std::time::Duration::from_secs(secs));
    // 都没给 → 内置缺省（不再“不限时”，否则卡在人身上就永远挂着）
    assert_eq!(
        effective_timeout(None, None),
        d(DEFAULT_TIMEOUT_SECS as u64)
    );
    // 参数优先于工具自报的 `timeout_seconds`（bin / wasm）
    assert_eq!(effective_timeout(Some(5), Some(7)), d(5));
    // 只有工具自报的
    assert_eq!(effective_timeout(None, Some(7)), d(7));
    // 显式 0 / 负数 = 不限时（两档同义）
    assert_eq!(effective_timeout(Some(0), Some(7)), None);
    assert_eq!(effective_timeout(Some(-1), None), None);
    assert_eq!(effective_timeout(None, Some(0)), None);
}

/// **只有「失败且没输出」才补 `status` 头**（有输出时原因已在正文里）。
#[tokio::test]
async fn shell_status_header_only_when_failure_is_silent() {
    let reg = builtin();
    let ok = reg
        .dispatch("bash", &json!({"command": "echo hi"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(ok.to_text(), "hi\n", "成功：只有正文");

    let silent = reg
        .dispatch("bash", &json!({"command": "true"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(
        silent.to_text(),
        "",
        "成功且没输出：结果为空（成功不写 status 头）"
    );

    let want = SILENT_FAIL;
    let bad = reg
        .dispatch("bash", &json!({"command": "exit 3"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(bad.to_text(), want, "失败且没输出：只给 status 头");

    // 失败但有输出：**一个字都不加**（原因在命令自己的输出里），只把 `status` 置上
    let loud = reg
        .dispatch(
            "bash",
            &json!({"command": "echo boom; exit 3"}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(loud.to_text(), "boom\n", "有输出的失败：正文原样");
    assert_eq!(loud.status, Status::Failed, "界面靠它画 ✗");

    // 成功：`status` 是 Success
    assert_eq!(
        (ok.status, silent.status),
        (Status::Success, Status::Success)
    );
}

/// 失败**且没输出**（`grep -q` / `test` / `false` 这类）→ 自动补一行 status。
#[tokio::test]
async fn silent_failure_gets_the_status_header() {
    let out = builtin()
        .dispatch("bash", &json!({"command": "false"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(out.to_text(), SILENT_FAIL);
    assert_eq!(out.status, Status::Failed);
}

/// 被信号干掉（`code()` 拿不到）→ 按 **shell 的口径** 记 `128 + 信号号`：
/// `kill -TERM $$` → 143（在自己终端里 `echo $?` 也是这个数），不是一句 `-1`。
#[cfg(unix)]
#[tokio::test]
async fn killed_shell_is_a_failure() {
    // 子 shell 会**继承进程 cwd**：别的用例把 cwd 改到一个随后被删掉的目录时，
    // `/bin/sh` 一起就报 `getcwd: cannot access parent directories`（假红，见过多次）。
    let _cwd = crate::config::cwd_guard();
    let out = builtin()
        .dispatch("bash", &json!({"command": "kill -TERM $$"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(out.to_text(), SILENT_FAIL, "{out}");
    assert_eq!(out.status, Status::Failed);
}

#[tokio::test]
async fn shell_truncates_head_and_spills_full_output() {
    let out = builtin()
        .dispatch(
            "bash",
            &json!({"command": "seq 1 200", "_max_lines": 5}),
            Ctx::default(),
        )
        .await
        .unwrap();
    // 超限 → 只留**开头** + 独立的 `saved` 键（shell 的 stdout 不可再生，是唯一该落盘的）
    assert!(out.to_text().contains("\"saved\""), "{out}");
    let full = out.to_text();
    let body = full.split("\n\n").nth(1).expect("有 body");
    assert!(body.starts_with("1\n"), "{body}");
    assert!(body.contains("5\n") && !body.contains("6\n"), "{body}");

    // 但全文仍然落盘（从 `body.spill` 取回）——「取头部」丢的只是可见性，不是信息
    let spill = out.body.spill.clone().expect("落盘 → body.spill 有值");
    let full = std::fs::read_to_string(&spill).expect("落盘文件可读");
    assert!(
        full.starts_with("1\n") && full.contains("200\n"),
        "落盘内容不完整"
    );
}

/// 未超限不动原文、也不落盘；字节预算与 `read` 同一套口径。
/// （原 `head_output` 的用例——它已并进 `Shell::call`，所以从 shell 的公开路径测。）
#[tokio::test]
async fn shell_truncation_uses_line_and_byte_budgets() {
    let reg = builtin();
    // 未超限 → 原文照回，没有落盘指针
    let out = reg
        .dispatch(
            "bash",
            &json!({"command": "seq 1 5", "_max_lines": 100}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        out.to_text(),
        "1\n2\n3\n4\n5\n",
        "成功且未超限：纯正文，没有头也没有指针"
    );

    // 字节预算：每行 "1\n" 实打实 2 字节 → 6 字节装 3 行
    let out = reg
        .dispatch(
            "bash",
            &json!({"command": "seq 1 100", "_max_bytes": 6}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert!(out.to_text().contains("\"saved\""), "{out}");
    assert_eq!(
        out.to_text().split("\n\n").nth(1).unwrap(),
        "1\n2\n3\n",
        "{out}"
    );
}

/// `[tools.bash]` **没配**时也要有兜底（否则一条几十 MB 的工具结果会把请求体撑到网关 413）。
/// 默认 1000 行 / 128 KiB，两个旋钮各自生效；显式 `0` 仍是「正文空、全文落盘」。
#[tokio::test]
async fn bash_has_a_default_output_budget() {
    // 子 shell 会**继承进程 cwd**，而 `/cd` 类用例会把进程 cwd 改到随后被删的目录
    // （并发的 spawn 用例就报 `getcwd: cannot access parent directories`，见 `cwd_guard`）
    let _cwd = crate::config::cwd_guard();
    let reg = builtin();

    // 行数：1001 行超了 1000 行的兜底 → 只留前 1000 行 + 落盘
    let out = reg
        .dispatch("bash", &json!({"command": "seq 1 1001"}), Ctx::default())
        .await
        .unwrap();
    assert!(out.to_text().contains("\"saved\""), "{out}");
    let text = out.to_text();
    let body = text.split("\n\n").nth(1).expect("有 body");
    assert!(body.starts_with("1\n"), "{body}");
    assert!(body.contains("999\n") && !body.contains("1001\n"), "{body}");
    let spill = out.body.spill.clone().expect("超兜底要落盘");
    let full = std::fs::read_to_string(&spill).expect("落盘件可读");
    assert!(full.contains("1001\n"), "落盘的是全文");

    // 字节：3 行 x 60 KB = 180 KB > 128 KiB → 只留得下 2 行
    let out = reg
            .dispatch(
                "bash",
                &json!({"command": r#"for n in 1 2 3; do head -c 60000 /dev/zero | tr '\0' "$n"; echo; done"#}),
                Ctx::default(),
            )
            .await
            .unwrap();
    assert!(out.to_text().contains("\"saved\""), "{out}");
    let text = out.to_text();
    let body = text.split("\n\n").nth(1).expect("有 body");
    assert_eq!(body.lines().count(), 2, "128 KiB 装得下两行");
    assert!(body.starts_with("111"), "{body}");

    // 未超兜底 → 原文照回，没有落盘指针
    let out = reg
        .dispatch("bash", &json!({"command": "seq 1 5"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(out.to_text(), "1\n2\n3\n4\n5\n", "{out}");

    // 显式 0 = 「正文空、全文落盘」（不要拿它表示「不限」）
    let out = reg
        .dispatch(
            "bash",
            &json!({"command": "seq 1 5", "_max_lines": 0}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert!(out.to_text().contains("\"saved\""), "{out}");
    assert_eq!(out.to_text().split("\n\n").nth(1).unwrap_or(""), "");

    // **单行超长**也得受限：320 KB 的一条长行（没有换行）以前整行放过去，等于没兜底
    let out = reg
        .dispatch(
            "bash",
            &json!({"command": r#"head -c 320000 /dev/zero | tr '\0' x"#}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert!(out.to_text().contains("\"saved\""), "{out}");
    assert!(
        !out.body.content.is_empty() && out.body.content.len() <= 128 * 1024,
        "单行不能整行放过去：正文 {} 字节",
        out.body.content.len()
    );
    let spill = out.body.spill.clone().expect("超兜底要落盘");
    assert_eq!(
        std::fs::read(&spill).expect("落盘件可读").len(),
        320_000,
        "落盘的是全文（一个字都不少）"
    );
}

/// 字节预算**对第一行也生效**：一行都装不下时在行内切，且切点落在字符边界。
///
/// 以前「至少保留一行」意味着一条几百 KB 的长行整行过去 —— 一次 `tr -d '\n'` / base64 就能
/// 把请求体撑到网关 413（实测 400 KB 单行：`spill=None`、正文 400001 字节，两个上限都没生效）。
#[test]
fn head_prefix_cuts_inside_an_oversized_first_line() {
    // 单行 320 KB、没有换行 → 正好切到预算，且是原文前缀
    let line = "x".repeat(320 * 1024);
    let head = head_prefix(&line, None, Some(8 * 1024)).expect("超限要切");
    assert_eq!(head.len(), 8 * 1024, "正好切到预算");
    assert!(line.starts_with(&head), "必须是原文前缀");

    // 中文单行：预算落在某个字的中间 → 退到字符边界（不退就是 `&line[..end]` 直接 panic）
    let cjk = "中".repeat(10_000); // 30 KB
    let head = head_prefix(&cjk, None, Some(4096)).expect("超限要切");
    assert!(head.len() <= 4096, "预算内：{}", head.len());
    assert_eq!(head, "中".repeat(head.len() / 3), "切在整字上");

    // 第一行放不下时仍由字节预算说话（行数预算管不着行内）
    assert_eq!(
        head_prefix("pppppppppp\n2\n", Some(5), Some(4)).as_deref(),
        Some("pppp")
    );

    // 行数预算仍是主口径：够行就到此为止；未超限 → `None`（原文照回）
    assert_eq!(head_prefix("a\nb\nc\n", Some(2), None).unwrap(), "a\nb\n");
    assert_eq!(head_prefix("a\nb\n", Some(2), Some(100)), None);
}

/// **stderr 必须被读掉**：unix 上它被 dup2 并进了 stdout，Windows 上它是**另一根**管道 ——
/// 后者不读就会在命令写满管道缓冲（约 64KB）时把自己卡死，而且那些字一个都看不到。
///
/// 带 `timeout` 是为了把「卡死」变成一条失败的断言（而不是挂住整个测试套件）；
/// 在 unix 上这条主要盯的是「同时读两根流没把原来的合并顺序搞坏」。
#[tokio::test]
async fn stderr_is_drained_even_when_it_is_a_separate_pipe() {
    #[cfg(unix)]
    let command = "i=0; while [ $i -lt 30000 ]; do echo err-line-$i 1>&2; i=$((i+1)); done";
    #[cfg(not(unix))]
    let command = "for /L %i in (0,1,30000) do @echo err-line-%i 1>&2";

    let out = builtin()
        .dispatch(
            "bash",
            // 这条瞄的是「stderr 有没有被读干净」，不该被输出上限干扰 → 把预算调到远大于这次输出
            &json!({
                "command": command,
                "timeout_seconds": 20,
                "_max_lines": 100_000,
                "_max_bytes": 8 * 1024 * 1024
            }),
            Ctx::default(),
        )
        .await
        .unwrap();
    let text = out.to_text();
    assert!(!text.contains("超时"), "stderr 没被读掉 → 卡住了：{text}");
    assert!(
        text.contains("err-line-29999"),
        "尾巴要收全：{}",
        &text[..200.min(text.len())]
    );
    assert_eq!(out.status, Status::Success, "命令本身是成功的");
}

#[tokio::test]
async fn shell_timeout_kills_the_whole_process_group() {
    // 后台子进程持有 stdout 管道写端：只杀 shell 本体的话，等管道 EOF 会卡满 30s。
    // 这条测试断言「超时路径真的没被卡住」。
    let started = std::time::Instant::now();
    let out = builtin()
        .dispatch(
            "bash",
            &json!({"command": "sleep 30 & wait", "timeout_seconds": 1}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert!(out.to_text().contains("超时"), "{out}");
    assert_eq!(out.status, Status::Timeout { secs: 1 }, "超时是一等状态");
    assert!(
        started.elapsed().as_secs() < 10,
        "超时路径被卡住了: {:?}",
        started.elapsed()
    );
}

/// 超时前已经打出来的东西要留着（否则「报错后才卡住」的原因就永远看不到）。
#[tokio::test]
async fn timeout_keeps_the_output_already_read() {
    let out = builtin()
        .dispatch(
            "bash",
            &json!({"command": "echo BEFORE; echo EBEFORE 1>&2; sleep 30", "timeout_seconds": 1}),
            Ctx::default(),
        )
        .await
        .unwrap();
    assert_eq!(out.status, Status::Timeout { secs: 1 });
    let text = out.to_text();
    assert!(text.contains("BEFORE"), "{text}");
    assert!(text.contains("EBEFORE"), "stderr 也已并进正文：{text}");
    assert!(text.contains("\"status\": \"timeout\""), "{text}");
    assert!(text.contains("\"timeout_secs\": 1"), "{text}");
}

/// 用户给的例子：`bcd`→`b1d` 与 `cdef`→`cdez`（只改 c 与 f）**不冲突** → 合并。
#[test]
fn compatible_overlapping_ops_merge() {
    let content = "abcdefg";
    let mut reps = vec![
        (1usize, 4usize, "b1d".to_string()),
        (2, 6, "cdez".to_string()),
    ];
    let mut labels = vec!["edits[0]".to_string(), "edits[1]".to_string()];
    merge_compatible(content, &mut reps, &mut labels);
    assert_eq!(reps.len(), 1, "两条合成一条：{reps:?}");
    let (s, e, text) = &reps[0];
    let merged = format!("{}{}{}", &content[..*s], text, &content[*e..]);
    assert_eq!(merged, "ab1dezg", "两边改动都生效");
}

/// 同一个字符被两边改成**不同**的东西 → 仍然冲突（不合并，交给外层报错）。
#[test]
fn incompatible_overlap_stays_conflicting() {
    let content = "abc";
    // 两边都把 'b' 换掉，但换成不同字符 → 改动区间相同、内容不同
    let mut reps = vec![
        (0usize, 3usize, "aXc".to_string()),
        (0, 3, "aYc".to_string()),
    ];
    let mut labels = vec!["edits[0]".to_string(), "edits[1]".to_string()];
    merge_compatible(content, &mut reps, &mut labels);
    assert_eq!(reps.len(), 2, "冲突时保持原样，交给外层报错");
}

/// `edits` 的两种常见误发：整个字段是 JSON 字符串 / 直接一个对象（不是数组）。
/// 都该被接受 —— 否则意图明确却白花一次往返。
#[test]
fn edits_accepts_a_json_string_or_a_single_object() {
    let one: Edit = serde_json::from_value(json!({
        "path": "a.txt",
        "edits": {"oldText": "x", "newText": "y"}
    }))
    .expect("单个对象该被包成单元素数组");
    assert_eq!(one.edits.len(), 1);
    assert_eq!(one.edits[0].oldText, "x");

    let text: Edit = serde_json::from_value(json!({
        "path": "a.txt",
        "edits": "[{\"oldText\":\"x\",\"newText\":\"y\"}]"
    }))
    .expect("JSON 字符串该被解析");
    assert_eq!(text.edits.len(), 1);

    let bad = match serde_json::from_value::<Edit>(json!({"path": "a.txt", "edits": 7})) {
        Err(e) => e.to_string(),
        Ok(_) => panic!("数字不该被接受"),
    };
    assert!(
        bad.contains("edits 必须是数组"),
        "乱发的形状要给一句人话：{bad}"
    );
}

/// 同一文件的两条 edit 必须串行（否则各读一份原文、后写的覆盖先写的），不同文件互不影响。
/// 测机制本身：真并发能不能撞上看调度，拿它当断言不稳定。
#[tokio::test]
async fn the_file_lock_serializes_one_path_only() {
    let dir = std::env::temp_dir().join(format!("pie-test-{}-lock", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "x").unwrap();
    std::fs::write(&b, "y").unwrap();

    let held = file_lock(&a).lock_owned().await;
    assert!(file_lock(&a).try_lock().is_err(), "同一路径该互斥");
    // `dir/./a.txt` 是同一个文件 —— key 走 canonicalize
    let dotted = dir.join(".").join("a.txt");
    assert!(
        file_lock(&dotted).try_lock().is_err(),
        "同一文件的两种写法该是同一把锁"
    );
    assert!(file_lock(&b).try_lock().is_ok(), "不同文件该并行");
    drop(held);
    assert!(file_lock(&a).try_lock().is_ok(), "放锁之后能拿到");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 并发改同一个文件：两个改动都要落地。回归网（没锁时不一定每次都撞上）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_edits_to_one_file_both_land() {
    let p = tmp("concurrent.txt");
    std::fs::write(&p, "alpha\nbeta\ngamma\n").unwrap();
    let path = p.to_str().unwrap().to_string();
    let reg = Arc::new(builtin());

    let make = |old: &'static str, new: &'static str| {
        let reg = Arc::clone(&reg);
        let path = path.clone();
        tokio::spawn(async move {
            let args = json!({"path": path, "edits": [{"oldText": old, "newText": new}]});
            reg.dispatch("edit", &args, Ctx::default()).await
        })
    };
    let (a, b) = tokio::join!(make("alpha", "ALPHA"), make("gamma", "GAMMA"));
    a.unwrap().unwrap();
    b.unwrap().unwrap();

    let text = std::fs::read_to_string(&p).unwrap();
    assert!(
        text.contains("ALPHA") && text.contains("GAMMA"),
        "两个改动都该在：{text:?}"
    );
    let _ = std::fs::remove_file(&p);
}
