//! Exercise the actual stdio endpoint without a model or access to the desktop.
mod common;
use common::Sandbox;
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    process::{Child, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Client {
    child: Child,
    lines: mpsc::Receiver<String>,
}

impl Client {
    fn start(s: &Sandbox, args: &[&str]) -> Self {
        let mut child = s
            .pie(args)
            .env("PYTHONPATH", &s.work)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                if send.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        let mut c = Self { child, lines };
        let init = c.call(
            1,
            "initialize",
            json!({
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"pie-test","version":"1"}
            }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "pie");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        c.send(json!({"method":"notifications/initialized"}));
        c
    }
    fn send(&mut self, mut msg: Value) {
        msg["jsonrpc"] = json!("2.0");
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap();
    }
    fn call(&mut self, id: u32, method: &str, params: Value) -> Value {
        self.send(json!({"id":id,"method":method,"params":params}));
        let line = self.lines.recv_timeout(Duration::from_secs(10)).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }
    fn list(&mut self) -> Vec<String> {
        self.call(2, "tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| {
                assert_eq!(t["inputSchema"]["type"], "object");
                t["name"].as_str().unwrap().to_owned()
            })
            .collect()
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_list_reports_declared_and_enabled_tools() {
    let s = Sandbox::new("mcp-list");
    let list = |args: &[&str]| {
        let out = s.run(args);
        assert_eq!(out.code, 0, "{}", out.detail());
        out.stdout.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    assert!(list(&["mcp", "--list"]).contains("cu 6 0"));
    assert!(!s.sessions().exists());
    assert!(!s.home.join("memory.md").exists());
    assert_eq!(list(&["mcp", "--list", "cu"]).matches(" yes").count(), 6);

    fs::create_dir_all(&s.home).unwrap();
    let config = s.home.join("config.toml");
    fs::write(&config, "[mcp]\nspec = ['cu/windows as windows']\n").unwrap();
    assert!(list(&["mcp", "--list"]).contains("cu 6 1"));
    let tools = list(&["mcp", "cu", "--list"]);
    assert!(tools.contains("cu windows yes"));
    assert!(tools.contains("cu cu__act no"));
    assert!(!tools.contains("cu__run"));
    fs::write(&config, "[mcp]\nspec = []\n").unwrap();
    assert_eq!(list(&["mcp", "--list", "cu"]).matches(" no").count(), 6);

    // A bare "list" is an extension name, never a subcommand.
    for args in [&["mcp", "list"][..], &["mcp", "--list", "cu,list"]] {
        let out = s.run(args);
        assert_eq!(out.code, 2, "{}", out.detail());
        assert!(out.stderr.contains("扩展 list"), "{}", out.detail());
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn mcp_exports_only_selected_aliases() {
    let s = Sandbox::new("mcp-exports");
    fs::create_dir_all(&s.home).unwrap();
    let config = s.home.join("config.toml");
    fs::write(&config, "[expose]\ntools = ['cu']\n").unwrap();
    assert!(Client::start(&s, &["mcp"]).list().is_empty());
    let mut all = Client::start(&s, &["mcp", "cu"]);
    assert_eq!(
        all.list(),
        [
            "cu__status",
            "cu__apps",
            "cu__windows",
            "cu__open",
            "cu__observe",
            "cu__act"
        ]
    );
    let invalid = all.call(
        3,
        "tools/call",
        json!({"name":"cu__status","arguments":{"code":"pass"}}),
    );
    assert_eq!(invalid["result"]["isError"], true);
    fs::write(&config, "[mcp]\nspec = ['cu/windows as list_windows']\n").unwrap();
    for args in [&["mcp"][..], &["mcp", "cu"]] {
        let mut c = Client::start(&s, args);
        assert_eq!(c.list(), ["list_windows"]);
        for (i, name) in [
            "cu__windows",
            "cu/windows",
            "cu__run",
            "cu/run",
            "cu__act",
            "bash",
            "session/save",
        ]
        .iter()
        .enumerate()
        {
            let reply = c.call(3 + i as u32, "tools/call", json!({"name":name}));
            assert_eq!(reply["error"]["code"], -32602, "{name}");
        }
    }
    for spec in ["cu,missing", "cu/*", "cu,"] {
        let out = s.run(&["mcp", spec]);
        assert_eq!(out.code, 2, "{}", out.detail());
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn mcp_cu_images_cancellation_and_recovery() {
    if std::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
        .arg("--version")
        .output()
        .is_err()
    {
        return;
    }
    let s = Sandbox::new("mcp-cu");
    let package = s.work.join("pie");
    fs::create_dir(&package).unwrap();
    fs::write(package.join("__init__.py"), "").unwrap();
    fs::write(
        package.join("cu.py"),
        r#"
from pathlib import Path
import time
class Control: pass
def status():
    return {"supported": False, "image":"data:image/png;base64,iVBORw0KGgo="}
def installed():
    Path("started").touch()
    time.sleep(30)
    return []
def windows():
    Path("unexpected").touch()
    return []
"#,
    )
    .unwrap();
    let mut c = Client::start(&s, &["mcp", "cu"]);
    let status = json!({"name":"cu__status"});
    let reply = c.call(2, "tools/call", status.clone());
    let result = &reply["result"];
    assert_eq!(result["isError"], false, "{reply}");
    assert_eq!(result["structuredContent"]["supported"], false);
    assert_eq!(
        result["content"][1],
        json!({"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="})
    );
    c.send(json!({"id":3,"method":"tools/call","params":{"name":"cu__apps"}}));
    let start = Instant::now();
    while !s.work.join("started").exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(10));
    }
    c.send(json!({"id":4,"method":"tools/call","params":{"name":"cu__windows"}}));
    for request in [4, 3] {
        c.send(json!({"method":"notifications/cancelled","params":{"requestId":request}}));
    }
    let next = c.call(5, "tools/call", status);
    assert_eq!(next["result"], *result);
    assert!(!s.work.join("unexpected").exists());
    drop(c.child.stdin.take());
    assert!(
        c.lines
            .recv_timeout(Duration::from_secs(5))
            .is_err_and(|e| e == mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(c.child.wait().unwrap().success());
}

#[cfg(feature = "wasm")]
#[test]
fn mcp_combines_extensions() {
    let guest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples/wasm-memory/target/wasm32-wasip3/debug/wasm_memory.wasm");
    if !guest.exists() {
        return;
    }
    let s = Sandbox::new("mcp-wasm");
    let dir = s.home.join("extensions");
    fs::create_dir_all(&dir).unwrap();
    fs::copy(guest, dir.join("memory.wasm")).unwrap();
    let inventory = s.run(&["mcp", "--list"]);
    assert!(
        inventory.stdout.contains("共 2 个扩展"),
        "{}",
        inventory.detail()
    );
    let details = s.run(&["mcp", "--list", "cu,memory"]);
    assert!(details.stdout.contains("memory__stats"));
    assert_eq!(details.stdout.matches("yes").count(), 7);
    let mut c = Client::start(&s, &["mcp", "cu,memory"]);
    let tools = c.list();
    assert_eq!(tools.len(), 7);
    assert!(tools.iter().any(|name| name == "cu__act"));
    let reply = c.call(3, "tools/call", json!({"name":"memory__stats"}));
    assert_eq!(reply["result"]["structuredContent"]["inputs"], 0, "{reply}");
    assert_eq!(
        Client::start(&s, &["mcp", "memory"]).list(),
        ["memory__stats"]
    );
}
