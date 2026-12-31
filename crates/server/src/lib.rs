//! Transport-independent JSON-RPC service. Only the connection owns live sessions.
mod attachments;
mod dispatch;
mod events;
mod manager;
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
    config: Config,
    storage: pie_core::Storage,
    registry: Registry,
    max_steps: Option<usize>,
    stream: bool,
}

#[derive(Clone)]
struct Output {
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
    (dispatch::Connection::new(options, Output { tx, stop }), out)
}

pub async fn run(
    config: Config,
    storage: pie_core::Storage,
    mut registry: Registry,
    max_steps: Option<usize>,
    stream: bool,
    listen: Option<SocketAddr>,
) -> Result<(), String> {
    registry.configure(&config)?;
    let options = Arc::new(Options {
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
    let (mut client, mut lines) = connection(options);
    let stop = client.output.stop.clone();
    let signal = stop.clone();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(line) = lines.recv().await {
            if out.write_all(format!("{line}\n").as_bytes()).await.is_err()
                || out.flush().await.is_err()
            {
                signal.cancel();
                break;
            }
        }
    });
    let mut input = BufReader::new(tokio::io::stdin()).lines();
    loop {
        tokio::select! {
            _=stop.cancelled()=>break,
            _=tokio::signal::ctrl_c()=>break,
            line=input.next_line()=>match line{
                Ok(Some(line))=>client.receive(&line),
                _=>break
            }
        }
    }
    client.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(3), writer).await;
    Ok(())
}
