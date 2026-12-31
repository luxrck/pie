//! A per-session counter shared by an operation and a listener.
wit_bindgen::generate!({path: "../../wit/v2", world: "extension"});
use pie::operations::host;
use serde_json::{Value, json};
use std::cell::Cell;

thread_local! { static INPUTS:Cell<u32> = const { Cell::new(0) }; }
struct Memory;
impl Guest for Memory {
    fn manifest() -> String {
        json!({"contract":2,"name":"memory","events":["input/submitted"],"operations":[
            {"name":"stats","description":"Count prompts","parameters":{"type":"object"},"exports":{"command":"/stats","tool":true,"mcp":true}},
            {"name":"probe","description":"Exercise host imports","parameters":{"type":"object"}}
        ]}).to_string()
    }
    fn invoke(input: String) -> Result<String, String> {
        let input: Value = serde_json::from_str(&input).map_err(|e| e.to_string())?;
        if input["event"] == "input/submitted" {
            INPUTS.set(INPUTS.get() + 1);
            host::emit("memory/updated", "{}")?;
            return Ok("null".into());
        }
        match input["method"].as_str() {
            Some("memory/stats") => Ok(json!({"inputs":INPUTS.get()}).to_string()),
            Some("memory/probe") => {
                let method = input["params"]["method"].as_str().ok_or("missing method")?;
                host::submit(method, "{}")
            }
            _ => Err("unknown operation".into()),
        }
    }
}
export!(Memory);
