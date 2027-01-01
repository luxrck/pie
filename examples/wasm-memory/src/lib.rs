//! A per-session counter shared by a listener and an operation.
use pie::{Ctx, OpResult, Registry};
use serde_json::json;

/// Count prompts in this session.
#[pie::op(command = "/stats", tool, mcp)]
fn stats(ctx: Ctx) -> OpResult {
    Ok(json!({"inputs":ctx.state.get("inputs").unwrap_or(json!(0))}).into())
}

/// Exercise the async host interface without exporting a model tool.
#[pie::op]
async fn probe(ctx: Ctx, method: String) -> OpResult {
    let output = ctx.submit(&method, json!({}))?.await?;
    Ok(json!(output).into())
}

/// A private asynchronous operation that waits for the session's cancellation signal.
#[pie::op]
async fn wait(ctx: Ctx) -> OpResult {
    ctx.cancelled().await;
    Ok(json!({"cancelled":ctx.is_cancelled(),"owner":ctx.owner(),"name":ctx.call.name}).into())
}

#[pie::export]
fn extension() -> Result<Registry, String> {
    let mut r = Registry::new("memory");
    r.register(stats)?;
    r.register(probe)?;
    r.register(wait)?;
    r.on("input/submitted", |_, ctx| {
        Box::pin(async move {
            let n = ctx
                .state
                .get("inputs")
                .and_then(|v| v.as_u64())
                .unwrap_or_default()
                + 1;
            ctx.state.insert("inputs", json!(n));
            ctx.emit("memory/updated", json!({"inputs":n}))
        })
    })?;
    Ok(r)
}
