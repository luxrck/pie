//! Opt-in loopback browser transport. The launch secret is never put in an HTTP request URL.
use super::{Arc, Duration, Options, SocketAddr};
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};

#[derive(Clone)]
struct Web {
    opts: Arc<Options>,
    authority: String,
    token: String,
    halt: pie_core::cancel::Cancel,
    // The last upgraded socket dropping its sender releases shutdown.
    _active: tokio::sync::mpsc::Sender<()>,
}

pub(super) async fn serve(opts: Arc<Options>, addr: SocketAddr) -> Result<(), String> {
    if !addr.ip().is_loopback() {
        return Err("只允许监听回环地址".into());
    }
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| e.to_string())?;
    let authority = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .to_string();
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| e.to_string())?;
    let token = key.iter().map(|b| format!("{b:02x}")).collect::<String>();
    eprintln!("Pie Web  http://{authority}/#{token}");
    let csp = format!(
        "default-src 'self'; img-src 'self' blob: data:; connect-src ws://{authority}; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"
    );
    let halt = pie_core::cancel::Cancel::new();
    let (active, mut done) = tokio::sync::mpsc::channel::<()>(1);
    let router = Router::new()
        .route(
            "/favicon.ico",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    include_bytes!("../../app/icons/icon.png").as_slice(),
                )
            }),
        )
        .route(
            "/",
            get(move || async move {
                (
                    [
                        (header::CONTENT_SECURITY_POLICY, csp),
                        (header::CACHE_CONTROL, "no-store".into()),
                    ],
                    axum::response::Html(include_str!("../../../web/index.html")),
                )
            }),
        )
        .route(
            "/commands.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/commands.js"),
                )
            }),
        )
        .route(
            "/devices.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/devices.js"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/app.js"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../../web/style.css"),
                )
            }),
        )
        .route(
            "/framework7.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/framework7.js"),
                )
            }),
        )
        .route(
            "/framework7.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../../web/framework7.css"),
                )
            }),
        )
        .route(
            "/framework7.LICENSE",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    include_str!("../../../web/framework7.LICENSE"),
                )
            }),
        )
        .route("/ws", get(upgrade))
        .with_state(Web {
            opts: opts.clone(),
            authority,
            token,
            halt: halt.clone(),
            _active: active,
        });
    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            halt.cancel();
        })
        .await
        .map_err(|e| e.to_string())?;
    let _ = done.recv().await;
    opts.shutdown().await;
    Ok(())
}

async fn upgrade(State(web): State<Web>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    let origin = format!("http://{}", web.authority);
    if headers.get(header::HOST).and_then(|v| v.to_str().ok()) != Some(&web.authority)
        || headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) != Some(&origin)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| serve_socket(web, socket))
}

async fn serve_socket(web: Web, mut socket: WebSocket) {
    let Ok(Some(Ok(Message::Text(key)))) =
        tokio::time::timeout(Duration::from_secs(5), socket.recv()).await
    else {
        return;
    };
    if key.as_str() != web.token {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }
    let (mut client, mut lines) = super::connection(web.opts);
    let (mut sink, mut source) = socket.split();
    let stop = client.output.stop.clone();
    let signal = stop.clone();
    let writer = tokio::spawn(async move {
        while let Some(line) = lines.recv().await {
            if sink.send(Message::Text(line.into())).await.is_err() {
                signal.cancel();
                break;
            }
        }
    });
    loop {
        tokio::select! {
            _=stop.cancelled()=>break,
            _=web.halt.cancelled()=>break,
            next=source.next()=>match next{
                Some(Ok(Message::Text(line)))=>client.receive(&line),
                Some(Ok(Message::Ping(_)|Message::Pong(_)))=>{},
                _=>break
            }
        }
    }
    writer.abort();
    client.shutdown().await;
}
