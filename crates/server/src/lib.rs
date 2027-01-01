//! Transport-independent JSON-RPC service. A host owns sessions. Clients own subscriptions.
mod attachments;
#[cfg(target_vendor = "apple")]
mod bonjour;
mod devices;
mod dispatch;
mod events;
mod manager;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
mod ssh;
#[cfg(feature = "web")]
mod web;

use pie_core::{config::Config, tools::Registry};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::mpsc,
};

struct Options {
    sessions: std::sync::Mutex<std::collections::BTreeMap<String, manager::Live>>,
    config: Config,
    storage: pie_core::Storage,
    registry: Registry,
    max_steps: Option<usize>,
    stream: bool,
}

#[derive(Clone)]
struct Output {
    id: u64,
    tx: mpsc::Sender<(Value, u64)>,
    stop: pie_core::cancel::Cancel,
}

impl Output {
    fn send(&self, msg: Value) {
        self.queue(msg, 0)
    }
    fn queue(&self, msg: Value, window: u64) {
        // Callbacks may run on a model, shell or WASM thread. Never block a producer.
        if self.tx.try_send((msg, window)).is_err() {
            self.stop.cancel();
        }
    }
    fn ok(&self, id: Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
    fn error(&self, id: Value, code: i32, message: impl ToString) {
        self.send(
            json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message.to_string()}}),
        )
    }
}

fn connection(options: Arc<Options>) -> (dispatch::Connection, mpsc::Receiver<String>) {
    let (tx, mut rx) = mpsc::channel::<(Value, u64)>(512);
    let (lines, out) = mpsc::channel(64);
    let stop = pie_core::cancel::Cancel::new();
    let signal = stop.clone();
    tokio::spawn(async move {
        let mut next = None;
        loop {
            let (mut msg, ms) = match next.take() {
                Some(m) => m,
                None => match rx.recv().await {
                    Some(m) => m,
                    None => break,
                },
            };
            if ms > 0 {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
                while let Ok(Some((other, window))) =
                    tokio::time::timeout_at(deadline, rx.recv()).await
                {
                    if window != ms || !events::merge(&mut msg, &other) {
                        next = Some((other, window));
                        break;
                    }
                }
            }
            if lines.send(msg.to_string()).await.is_err() {
                signal.cancel();
                break;
            }
        }
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (
        dispatch::Connection::new(options, Output { id, tx, stop }),
        out,
    )
}

// Only trusted App hosts supply these defaults, before any RPC connections exist.
fn app_settings(mut config: Config, settings: Option<Value>) -> Config {
    if let Some(data) = settings
        && let (Some(model), Some(effort), Ok(mode)) = (
            data["model"].as_str(),
            data["reasoning_effort"].as_str(),
            serde_json::from_value(data["follow_up"].clone()),
        )
    {
        config.model = model.into();
        config.reasoning_effort = effort.into();
        config.follow_up = mode;
    }
    config
}

pub async fn run(
    config: Config,
    storage: pie_core::Storage,
    mut registry: Registry,
    max_steps: Option<usize>,
    stream: bool,
    listen: Option<SocketAddr>,
    app: bool,
) -> Result<(), String> {
    let config = if app {
        app_settings(
            config,
            std::env::var("PIE_APP_SETTINGS")
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok()),
        )
    } else {
        config
    };
    registry.configure(&config)?;
    let options = Arc::new(Options {
        sessions: Default::default(),
        config,
        storage,
        registry,
        max_steps,
        stream,
    });
    if let Some(addr) = listen {
        #[cfg(feature = "web")]
        return web::serve(options, addr).await;
        #[cfg(not(feature = "web"))]
        return Err(format!("监听 {addr} 需要 cargo build --features web"));
    }
    let (input, mut lines) = host(options, app)?;
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let reader = tokio::spawn(async move {
        while let Ok(Some(line)) = stdin.next_line().await {
            if input.send(line).await.is_err() {
                break;
            }
        }
    });
    let mut out = tokio::io::stdout();

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => reader.abort(),
            line = lines.recv() => {
                let Some(line) = line else { break };
                if out.write_all(format!("{line}\n").as_bytes()).await.is_err()
                    || out.flush().await.is_err() {
                    break;
                }
            }
        }
    }
    reader.abort();
    let _ = out.flush().await;
    Ok(())
}

type Channel = (mpsc::Sender<String>, mpsc::Receiver<String>);

#[cfg(any(target_os = "ios", target_os = "android"))]
pub fn mobile(
    root: std::path::PathBuf,
    workspace: std::path::PathBuf,
    settings: Option<Value>,
) -> Result<Channel, String> {
    // Keep device credentials and session logs outside the user-visible workspace.
    let storage = pie_core::Storage::at(root.clone());
    let layers = pie_core::Storage::at_split(&workspace, root);
    let mut config = app_settings(
        Config::load_in(&layers).map_err(|e| e.to_string())?,
        settings,
    );
    config.cwd = Some(workspace);
    let mut registry = Registry::empty(config.tool_defaults());
    registry.configure(&config)?;
    host(
        Arc::new(Options {
            config,
            storage,
            registry,
            sessions: Default::default(),
            max_steps: None,
            stream: true,
        }),
        true,
    )
}

fn host(options: Arc<Options>, app: bool) -> Result<Channel, String> {
    let (mut client, lines) = connection(options.clone());
    let devices = if app {
        Some(
            devices::Devices::new(options.clone(), client.output.clone())
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };
    let (tx, mut rx) = mpsc::channel::<String>(128);
    let stop = client.output.stop.clone();
    #[cfg(all(unix, not(any(target_os = "ios", target_os = "android"))))]
    if app {
        bridge(options.clone(), stop.clone())
    }
    // Drop the live host only when the owner exits. A remote EOF only detaches.
    tokio::spawn(async move {
        // Keep stdout alive until the leases have been released.
        let _owner = client.output.clone();
        loop {
            let line = tokio::select! {
                _ = stop.cancelled() => break,
                line = rx.recv() => match line { Some(line) => line, None => break },
            };
            if let Some(d) = &devices
                && let Ok(req) = serde_json::from_str::<Value>(&line)
                && req["method"]
                    .as_str()
                    .is_some_and(|m| m.starts_with("device/"))
            {
                d.receive(req);
            } else {
                client.receive(&line);
            }
        }
        client.shutdown().await;
        options.shutdown().await;
    });
    Ok((tx, lines))
}

#[cfg(all(unix, not(any(target_os = "ios", target_os = "android"))))]
fn bridge(options: Arc<Options>, stop: pie_core::cancel::Cancel) {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let dir = options.storage.global.join("run");
    if std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .is_err()
        || !dir
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.permissions().mode() & 0o077 == 0)
    {
        return;
    }
    let path = dir.join("app.sock");
    let Ok(lock) = std::fs::File::create(dir.join("app.lock")) else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = tokio::net::UnixListener::bind(&path) else {
        return;
    };
    tokio::spawn(async move {
        let _lock = lock;
        loop {
            let sock = tokio::select! {
                _ = stop.cancelled() => break,
                s = listener.accept() => s,
            };
            let Ok((stream, _)) = sock else { break };
            let stop = stop.clone();
            let (mut c, mut lines) = connection(options.clone());
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r).lines();
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        _ = c.output.stop.cancelled() => break,
                        line = reader.next_line() => match line {
                            Ok(Some(line)) => c.receive(&line),
                            _ => break,
                        },
                        line = lines.recv() => {
                            let Some(v) = line else { break };
                            if w.write_all(format!("{v}\n").as_bytes()).await.is_err() { break }
                        }
                    }
                }
                c.shutdown().await;
            });
        }
        let _ = std::fs::remove_file(path);
    });
}

#[cfg(unix)]
pub async fn attach(storage: &pie_core::Storage) -> Option<std::io::Result<()>> {
    let mut socket = tokio::net::UnixStream::connect(storage.global.join("run/app.sock"))
        .await
        .ok()?;
    let (mut r, mut w) = socket.split();
    let mut input = tokio::io::stdin();
    let mut output = tokio::io::stdout();
    Some(tokio::select! {
        res=tokio::io::copy(&mut input,&mut w)=>res.map(|_|()),
        res=tokio::io::copy(&mut r,&mut output)=>res.map(|_|()),
    })
}

impl Options {
    async fn shutdown(&self) {
        let sessions =
            std::mem::take(&mut *self.sessions.lock().unwrap_or_else(|e| e.into_inner()));
        for live in sessions.values() {
            live.stop()
        }
        for live in sessions.into_values() {
            if let Err(e) = live.close().await {
                eprintln!("{e}")
            }
        }
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;
    #[test]
    fn app_preferences_do_not_redirect_requests_or_replace_local_credentials() {
        let original = Config::default();
        let config = app_settings(
            original.clone(),
            Some(json!({
                "model":"custom","reasoning_effort":"low","follow_up":"queue",
                "api_key":"other","base_url":"http://127.0.0.1:1","cwd":"/tmp"
            })),
        );
        assert_eq!(config.model, "custom");
        assert_eq!(config.reasoning_effort, "low");
        assert_eq!(config.follow_up, pie_core::config::FollowUpMode::Queue);
        assert_eq!(config.base_url, original.base_url);
        assert_eq!(config.api_key, original.api_key);
        assert_eq!(config.cwd, original.cwd);
    }
}
