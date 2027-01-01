//! Payloads shared by the WIT host and Rust guest.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub contract: u32,
    pub name: String,
    pub system_note: Option<String>,
    #[serde(default)]
    pub operations: Vec<Declaration>,
    #[serde(default)]
    pub events: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declaration {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub system_note: Option<String>,
    #[serde(default)]
    pub exports: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub content: Value,
    pub status: String,
    pub timeout_secs: Option<i64>,
    #[serde(default)]
    pub headers: Vec<(String, Value)>,
    pub spill: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Value>,
    #[serde(default)]
    pub previews: Vec<Value>,
}
