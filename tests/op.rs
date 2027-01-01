use pie::{Ctx, OpResult, Registry};
use serde_json::json;

/// Search by topic.
#[pie::op(
    tool,
    command = "/lookup",
    mcp = "lookup",
    system_note = "Use for topics."
)]
async fn search(
    ctx: Ctx,
    /// Topic to look up.
    topic: String,
    #[serde(default)] limit: u32,
    #[serde(default)] _secret: String,
) -> OpResult {
    Ok(json!([ctx.owner(), topic, limit]).into())
}

#[pie::op]
fn internal() -> OpResult {
    Ok("private".into())
}

#[tokio::test]
async fn function_declarations_use_the_same_registry_as_typed_operations() {
    let mut r = Registry::new("notes");
    r.register(search).unwrap();
    r.register(internal).unwrap();
    assert!(r.register(search).is_err());
    let def = r.resolve("tool", "notes_search").unwrap();
    assert_eq!(def.name(), "notes/search");
    assert_eq!(def.definition.description, "Search by topic.");
    let schema = &def.definition.parameters;
    assert_eq!(
        schema["properties"]["topic"]["description"],
        "Topic to look up."
    );
    assert_eq!(schema["required"], json!(["topic"]));
    assert!(schema["properties"].get("ctx").is_none());
    assert!(schema["properties"].get("_secret").is_none());
    assert!(r.resolve("command", "/lookup").is_some());
    assert!(r.resolve("mcp", "lookup").is_some());
    assert!(r.operation("notes/internal").unwrap().exports.is_empty());
    assert_eq!(internal::call().unwrap().body(), "private");
    let result = r
        .dispatch("notes_search", &json!({"topic":"rust"}), Ctx::default())
        .await
        .unwrap();
    assert_eq!(result.content, json!(["notes", "rust", 0]));
}
