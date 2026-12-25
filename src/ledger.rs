//! `Ledger`：一个**append-only 的 jsonl 数据集**——给「长程任务反复往里写/改」用。
//!
//! 为什么不是 `Vec<Value>` + 最后统一 `write_jsonl`：生产数据的流程是**多轮 + 可中断**的
//! （场景扩充跑 6 轮、扇出 8 路、中途可能 Ctrl-C），所以数据必须**随时落盘**、**重跑幂等**、
//! 并且能回答「这条是哪一轮/哪个子任务写的」。这三条正好是 append-only + 主键 + provenance。
//!
//! 落盘形态（一行一条，**只追加**）：
//!
//! ```jsonl
//! {"id":"s01","title":"…","_prov":{"round":1,"by":"main"}}
//! {"id":"s02","title":"…"}
//! {"id":"s01","title":"…（合并后改写）"}        ← 同主键再来一条 = **更新**（载入时后者胜出）
//! ```
//!
//! 于是：进程被杀最多丢最后半行（`open` 容错）；重跑同一批 `upsert` 不会产生重复行以外的副作用
//! （主键压掉）；`_prov` 是普通字段，随行一起存 —— 不为它单独造一套元数据。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::Value;

/// 一条 `upsert` 的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Upsert {
    /// 主键第一次出现。
    Inserted,
    /// 主键已存在（视图里被替换成新行）。
    Updated,
}

/// 一个以 `key` 为主键的 jsonl 数据集（append-only，载入时“后者胜出”）。
#[derive(Debug)]
pub struct Ledger {
    path: PathBuf,
    key: String,
    /// 视图：按**首次出现顺序**排（更新不会把它挪位置），主键唯一。
    rows: Vec<Value>,
    /// 主键 → `rows` 下标。
    index: HashMap<String, usize>,
    /// 还没落盘的行（**原始追加顺序**：更新也要写一条新行，载入时后者胜出）。
    pending: Vec<Value>,
}

impl Ledger {
    /// 打开（文件不存在 = 空数据集，不急着建）。
    pub fn open(path: impl AsRef<Path>, key: impl Into<String>) -> Result<Self, String> {
        let path = path.as_ref().to_path_buf();
        let key = key.into();
        let mut ledger = Self {
            path,
            key,
            rows: Vec::new(),
            index: HashMap::new(),
            pending: Vec::new(),
        };
        let read_err = |e| format!("读 {}: {e}", ledger.path.display());
        let file = match std::fs::File::open(&ledger.path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ledger),
            Err(e) => return Err(read_err(e)),
        };
        file.lock_shared().map_err(read_err)?;
        // 逐行解码，崩溃留下的半个 UTF-8 字符只影响所在行。
        for (n, line) in BufReader::new(file).split(b'\n').enumerate() {
            let line = line.map_err(|e| format!("读 {}: {e}", ledger.path.display()))?;
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let Ok(row) = serde_json::from_slice::<Value>(&line) else {
                crate::notice::warn(format!(
                    "{} 第 {} 行不是合法 JSON，已跳过",
                    ledger.path.display(),
                    n + 1
                ));
                continue;
            };
            if let Err(e) = ledger.apply(row) {
                crate::notice::warn(format!(
                    "{} 第 {} 行已跳过: {e}",
                    ledger.path.display(),
                    n + 1
                ));
            }
        }
        Ok(ledger)
    }

    /// 主键字段名。
    pub fn key(&self) -> &str {
        &self.key
    }

    /// 落盘路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 视图（首次出现顺序，主键唯一）。
    pub fn all(&self) -> &[Value] {
        &self.rows
    }

    /// 按主键取一条。
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.index.get(key).map(|i| &self.rows[*i])
    }

    /// 行数（= 主键个数，不是文件行数）。
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// 写一条（同主键 = 更新）。**不立刻落盘**——批量写完调 [`Ledger::flush`]；
    /// 也可以每写一条就 flush（代价是一次 `write_all` + `sync_data`，几 KB 级别可以忽略）。
    pub fn upsert(&mut self, row: Value) -> Result<Upsert, String> {
        let outcome = self.apply(row.clone())?;
        self.pending.push(row);
        Ok(outcome)
    }

    /// 同上，并注入 provenance（`_prov`）。已带 `_prov` 的行不覆盖（自己写的更具体）。
    pub fn upsert_with(&mut self, mut row: Value, prov: Value) -> Result<Upsert, String> {
        if let Some(obj) = row.as_object_mut()
            && !obj.contains_key("_prov")
        {
            obj.insert("_prov".to_string(), prov);
        }
        self.upsert(row)
    }

    /// 只把**新的**那几行追加到文件（`sync_data`；崩溃最多丢最后半行）。
    pub fn flush(&mut self) -> Result<(), String> {
        if self.pending.is_empty() {
            return Ok(());
        }
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("建目录 {}: {e}", dir.display()))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("打开 {}: {e}", self.path.display()))?;
        // 锁住整批追加，包括检查行尾和失败时截掉本批的残留。
        let err = |e| format!("写 {}: {e}", self.path.display());
        file.lock().map_err(err)?;
        let start = file.metadata().map_err(err)?.len();
        let append = (|| -> std::io::Result<()> {
            if start > 0 {
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                if last != *b"\n" {
                    file.write_all(b"\n")?;
                }
            }
            for row in &self.pending {
                let line = escape_line_breaks(&serde_json::to_string(row)?);
                writeln!(file, "{line}")?;
            }
            file.sync_data()
        })();
        if let Err(e) = append {
            let cause = err(e);
            file.set_len(start)
                .map_err(|rollback| format!("{cause}，回滚失败: {rollback}"))?;
            return Err(cause);
        }
        self.pending.clear();
        Ok(())
    }

    /// 主键取值（缺字段 / 不是标量 → 报错：宁可吵，也别让两行悄悄共用主键）。
    fn key_of(&self, row: &Value) -> Result<String, String> {
        match row.get(&self.key) {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(Value::Number(n)) => Ok(n.to_string()),
            Some(Value::Bool(b)) => Ok(b.to_string()),
            Some(_) => Err(format!("主键 `{}` 必须是字符串、数字或布尔值", self.key)),
            None => Err(format!("这一行缺主键 `{}`：{row}", self.key)),
        }
    }

    fn apply(&mut self, row: Value) -> Result<Upsert, String> {
        let key = self.key_of(&row)?;
        if let Some(i) = self.index.get(&key) {
            self.rows[*i] = row;
            Ok(Upsert::Updated)
        } else {
            self.index.insert(key, self.rows.len());
            self.rows.push(row);
            Ok(Upsert::Inserted)
        }
    }
}

/// 行分隔符转义（与 `entry` / `json_line` 同口径：U+0085 / U+2028 / U+2029 / C1）。
fn escape_line_breaks(line: &str) -> String {
    if !line
        .chars()
        .any(|c| matches!(c, '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}'))
    {
        return line.to_string();
    }
    let mut out = String::with_capacity(line.len());
    for c in line.chars() {
        match c {
            '\u{80}'..='\u{9f}' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pie-ledger-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("data.jsonl")
    }

    #[test]
    fn upsert_is_idempotent_and_last_wins() {
        let path = tmp("upsert");
        let mut l = Ledger::open(&path, "id").unwrap();
        assert_eq!(
            l.upsert(json!({"id": "a", "t": 1})).unwrap(),
            Upsert::Inserted
        );
        assert_eq!(
            l.upsert(json!({"id": "b", "t": 1})).unwrap(),
            Upsert::Inserted
        );
        assert_eq!(
            l.upsert(json!({"id": "a", "t": 2})).unwrap(),
            Upsert::Updated
        );
        l.flush().unwrap();

        // 视图：主键唯一、位置不挪（a 还在第一位）、值取最后一条
        assert_eq!(l.len(), 2);
        assert_eq!(l.get("a").unwrap()["t"], 2);
        assert_eq!(l.all()[0]["id"], "a");

        // 重新打开：同一份视图（“后者胜出”）
        let back = Ledger::open(&path, "id").unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back.get("a").unwrap()["t"], 2);
        // 文件是 append-only：三行（两条插入 + 一条更新）
        let lines = std::fs::read_to_string(&path).unwrap().lines().count();
        assert_eq!(lines, 3);
    }

    #[test]
    fn reopening_and_flushing_does_not_rewrite_the_file() {
        // 回退过：`open` 里每一行都经 `apply` 进了 `pending`，第一次 `flush` 就把整个文件重写一遍
        let path = tmp("reopen");
        let mut l = Ledger::open(&path, "id").unwrap();
        l.upsert(json!({"id": "a"})).unwrap();
        l.upsert(json!({"id": "b"})).unwrap();
        l.flush().unwrap();
        let before = std::fs::read_to_string(&path).unwrap();

        let mut back = Ledger::open(&path, "id").unwrap();
        back.flush().unwrap(); // 什么都没写：不能落任何行
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            before,
            "重开 + flush 不能把旧行重写一遍"
        );

        back.upsert(json!({"id": "c"})).unwrap();
        back.flush().unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&before), "旧内容逐字节保留：\n{after}");
        assert_eq!(after.lines().count(), 3);
    }

    #[test]
    fn flush_only_appends_new_rows() {
        let path = tmp("flush");
        let mut l = Ledger::open(&path, "id").unwrap();
        l.upsert(json!({"id": "a"})).unwrap();
        l.flush().unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        l.upsert(json!({"id": "b"})).unwrap();
        l.flush().unwrap();
        l.flush().unwrap(); // 幂等：没有新行就不写
        let after = std::fs::read_to_string(&path).unwrap();
        assert!(after.starts_with(&first), "旧内容必须逐字节保留：\n{after}");
        assert_eq!(after.lines().count(), 2);
    }

    #[test]
    fn failed_flush_can_be_retried() {
        let path = tmp("retry");
        let mut l = Ledger::open(&path, "id").unwrap();
        l.upsert(json!({"id": "ok"})).unwrap();
        std::fs::create_dir_all(&path).unwrap();
        assert!(Ledger::open(&path, "id").is_err());
        assert!(l.flush().is_err());
        std::fs::remove_dir(&path).unwrap();
        l.flush().unwrap();
        assert_eq!(Ledger::open(&path, "id").unwrap().all(), l.all());
    }

    #[test]
    fn append_after_unterminated_or_torn_line() {
        let path = tmp("torn");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for prefix in [b"{\"id\":1}".as_slice(), b"{\"id\":1}\n{\"id\":\"\xe4"] {
            std::fs::write(&path, prefix).unwrap();
            let mut l = Ledger::open(&path, "id").unwrap();
            assert!(l.get("1").is_some());
            l.upsert(json!({"id": 2})).unwrap();
            l.flush().unwrap();
            assert_eq!(Ledger::open(&path, "id").unwrap().all(), l.all());
        }
    }

    #[test]
    fn concurrent_append_keeps_every_row() {
        let path = tmp("concurrent");
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let path = &path;
                scope.spawn(move || {
                    let mut l = Ledger::open(path, "id").unwrap();
                    for n in 0..50 {
                        l.upsert(json!({"id": worker * 50 + n})).unwrap();
                    }
                    l.flush().unwrap();
                });
            }
        });
        assert_eq!(Ledger::open(path, "id").unwrap().len(), 200);
    }

    #[test]
    fn provenance_is_injected_once() {
        let path = tmp("prov");
        let mut l = Ledger::open(&path, "id").unwrap();
        l.upsert_with(json!({"id": "a"}), json!({"round": 3}))
            .unwrap();
        l.upsert_with(
            json!({"id": "b", "_prov": {"by": "child"}}),
            json!({"round": 9}),
        )
        .unwrap();
        assert_eq!(l.get("a").unwrap()["_prov"]["round"], 3);
        assert_eq!(
            l.get("b").unwrap()["_prov"]["by"],
            "child",
            "自己的 _prov 不覆盖"
        );
    }

    #[test]
    fn half_line_and_missing_key_are_tolerated() {
        let path = tmp("tolerance");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            "{\"id\":\"a\"}\n{\"id\":\"b\"}\n{\"id\":\"c\",\"x\":\n",
        )
        .unwrap();
        let l = Ledger::open(&path, "id").unwrap();
        assert_eq!(l.len(), 2, "半截末行丢掉，其余照读");

        let mut l = l;
        for id in [json!([]), json!({}), Value::Null] {
            assert!(l.upsert(json!({"id": id})).is_err());
        }
        assert!(l.upsert(json!({"t": 1})).is_err(), "缺主键要报错");
    }
}
