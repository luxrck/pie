use serde_json::Value;
/// schemars 的 schema → 精简后的 schema，返回 `(工具描述, parameters)`。
///
/// 要归一化的都是**实测出来的**差异：
///   - `$schema` / `title` 删掉（描述本来就在根上，待会儿提到 `function.description` 去）；
///   - `Option<T>` 不要 `["integer","null"]`（schemars 1.x 没那个开关了 → 在 `strip_schema_noise` 里摘）；
///   - `format: "int64"` 这类装饰字段删掉；
///   - 嵌套类型必须内联（`inline_subschemas = true`），否则出 `$ref` + `definitions`。
pub(crate) fn schema_of<T: schemars::JsonSchema>() -> (String, Value) {
    let mut settings = schemars::generate::SchemaSettings::draft07();
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let mut schema = schemars::generate::SchemaGenerator::new(settings)
        .root_schema_for::<T>()
        .to_value();
    strip_schema_noise(&mut schema);
    let description = schema
        .get("description")
        .and_then(|d| d.as_str())
        .unwrap_or_default()
        .to_string();
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("description");
        obj.remove("title");
    }
    (description, schema)
}

/// 递归剔掉 schemars 挂上去的多余装饰字段：
///   - `format`（`int64` / `uint` …）；
///   - `minimum`：无符号整数会被自动加上 `minimum: 0`；而 `read` 的 `offset`
///     实际从 1 起（0 会被工具回错），写 0 反而误导；
///   - `type` 里的 `null`：schemars 1.x 把 `Option<T>` 一律写成 `["integer","null"]`
///     （0.8 有 `option_add_null_type` 开关可以关掉）→ 这里手动删掉，单元素数组再塌回标量。
///     可选性本来就由 `required` 表达（`Option` 不进 `required`），所以删了不丢信息。
fn strip_schema_noise(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("format");
            map.remove("minimum");
            if let Some(Value::Array(types)) = map.get_mut("type") {
                types.retain(|t| t.as_str() != Some("null"));
                if types.len() == 1 {
                    let only = types[0].clone();
                    map.insert("type".to_string(), only);
                } else if types.is_empty() {
                    map.remove("type");
                }
            }
            map.values_mut().for_each(strip_schema_noise);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_schema_noise),
        _ => {}
    }
}

/// 工具失败：回给模型看的一句话（不是 panic）。
#[derive(Debug)]
pub struct OpError(pub String);

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OpError {}

impl From<String> for OpError {
    fn from(reason: String) -> Self {
        Self(reason)
    }
}
impl From<&str> for OpError {
    fn from(reason: &str) -> Self {
        Self(reason.into())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Export {
    Default,
    Alias(String),
}

pub type Exports = std::collections::BTreeMap<String, Export>;
