//! Ask before a literal rm. This example is not a shell parser or a security boundary.
use pie::{Ctx, OpResult, Registry};
use serde_json::json;

fn looks_dangerous(command: &str) -> bool {
    command
        .split(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '$' | '>' | '<')
        })
        .map(|token| token.trim_matches(|c| c == '"' || c == '\'' || c == '\\'))
        .any(|token| token.rsplit('/').next().is_some_and(|name| name == "rm"))
}

/// Run a command, confirming literal rm commands with the user.
#[pie::op(tool, system_note = "Ask before running rm.")]
async fn bash(ctx: Ctx, command: String) -> OpResult {
    if looks_dangerous(&command) {
        let answer = ctx
            .submit(
                "ui/confirm",
                json!({"prompt":"允许执行删除命令吗？","message":command}),
            )?
            .await?;
        if answer.content != "true" {
            return Err("用户拒绝执行".into());
        }
    }
    ctx.submit("bash", json!({"command":command}))?.await
}

#[pie::export]
fn extension() -> Result<Registry, String> {
    let mut r = Registry::new("safe");
    r.register(bash)?;
    Ok(r)
}
