//! Transport-independent JSON-RPC service. A host owns sessions. Clients own subscriptions.
mod attachments;
#[cfg(target_vendor = "apple")]
mod bonjour;
mod devices;
mod dispatch;
mod events;
mod manager;
#[cfg(feature = "mcp")]
pub mod mcp;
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

#[derive(Default)]
struct Runtime {
    sessions: std::collections::BTreeMap<String, manager::Live>,
    config: Config,
    generation: u64,
}

struct Options {
    runtime: std::sync::Mutex<Runtime>,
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

pub async fn run(
    config: Config,
    storage: pie_core::Storage,
    mut registry: Registry,
    max_steps: Option<usize>,
    stream: bool,
    listen: Option<SocketAddr>,
    app: bool,
) -> Result<(), String> {
    registry.configure(&config)?;
    let options = Arc::new(Options {
        runtime: Runtime {
            config,
            ..Default::default()
        }
        .into(),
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

#[cfg(any(target_os = "ios", target_os = "android", test))]
pub struct Mobile {
    pub tx: mpsc::Sender<String>,
    options: Arc<Options>,
}

#[cfg(any(target_os = "ios", target_os = "android", test))]
pub fn mobile(
    root: std::path::PathBuf,
    workspace: std::path::PathBuf,
    setup: impl FnOnce(&mut Config),
) -> Result<(Mobile, mpsc::Receiver<String>), String> {
    // Keep device credentials and session logs outside the user-visible workspace.
    let storage = pie_core::Storage::at(root.clone());
    let layers = pie_core::Storage::at_split(&workspace, root);
    let mut config = Config::load_in(&layers).map_err(|e| e.to_string())?;
    config.cwd = Some(workspace);
    setup(&mut config);
    let mut registry = Registry::empty(config.tool_defaults());
    registry.configure(&config)?;
    let options = Arc::new(Options {
        runtime: Runtime {
            config,
            ..Default::default()
        }
        .into(),
        storage,
        registry,
        max_steps: None,
        stream: true,
    });
    let (tx, rx) = host(options.clone(), true)?;
    Ok((Mobile { tx, options }, rx))
}

// Local host only. Paired clients never have an RPC for reading or replacing credentials.
#[cfg(any(target_os = "ios", test))]
impl Mobile {
    pub fn config(&self) -> Config {
        use pie_core::frontend::LockExt;
        self.options.runtime.lock_ok().config.clone()
    }

    pub fn configure(
        &self,
        config: &Config,
        persist: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        use pie_core::frontend::LockExt;
        let mut runtime = self.options.runtime.lock_ok();
        let provider =
            runtime.config.base_url != config.base_url || runtime.config.api_key != config.api_key;
        let mut idle = Vec::new();
        if provider {
            for live in runtime.sessions.values() {
                idle.push((
                    live,
                    live.exclusive()
                        .map_err(|_| "本机任务正在运行，请结束后再更换服务")?,
                ));
            }
        }
        persist()?;
        for (live, mut pie) in idle {
            pie.provider(&config.base_url, &config.api_key);
            if runtime.config.base_url != config.base_url {
                pie.model(&config.model);
            }
            live.view.lock_ok().refresh(&pie);
        }
        if provider {
            runtime.generation += 1;
        }
        runtime.config.clone_from(config);
        Ok(())
    }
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
        let sessions = std::mem::take(
            &mut self
                .runtime
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sessions,
        );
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
#[tokio::test]
async fn local_provider_update_is_atomic_and_private() {
    use pie_core::frontend::LockExt;
    let root = std::env::temp_dir().join(format!("pie-provider-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&root).unwrap();
    let config = Config {
        cwd: Some(root.clone()),
        api_key: "old-credential".into(),
        ..Default::default()
    };
    let options = Arc::new(Options {
        storage: pie_core::Storage::at(root.clone()),
        registry: Registry::empty(config.tool_defaults()),
        runtime: Runtime {
            config,
            ..Default::default()
        }
        .into(),
        stream: true,
        max_steps: None,
    });
    let (tx, mut rx) = host(options.clone(), false).unwrap();
    let mobile = Mobile { tx, options };
    for (id, method) in [(1, "initialize"), (2, "session/new")] {
        let req = json!({"jsonrpc":"2.0", "id":id, "method":method, "params":{}});
        mobile.tx.send(req.to_string()).await.unwrap();
        loop {
            let line = rx.recv().await.unwrap();
            assert!(!line.contains("old-credential"));
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == id {
                assert!(msg["result"].is_object(), "{msg}");
                break;
            }
        }
    }
    let mut next = mobile.config();
    next.api_key = "new-credential".into();
    next.base_url = "https://example.invalid/v1".into();
    next.model = "test-model".into();
    let session = || {
        mobile
            .options
            .runtime
            .lock_ok()
            .sessions
            .values()
            .next()
            .unwrap()
            .idle()
            .unwrap()
    };
    let busy = session();
    assert!(mobile.configure(&next, || panic!("busy")).is_err());
    drop(busy);
    assert!(mobile.configure(&next, || Err("keychain".into())).is_err());
    assert_eq!(mobile.config().api_key, "old-credential");
    assert_eq!(session().config.api_key, "old-credential");
    mobile.configure(&next, || Ok(())).unwrap();
    assert_eq!(mobile.config().model, next.model);
    assert_eq!(session().config.api_key, next.api_key);
    assert_eq!(session().llm.model, next.model);
    next.model = "new-default".into();
    mobile.configure(&next, || Ok(())).unwrap();
    assert_eq!(session().llm.model, "test-model");
    drop(mobile);
    while let Some(line) = rx.recv().await {
        assert!(!line.contains("new-credential"));
    }
    std::fs::remove_dir_all(root).unwrap();
}
