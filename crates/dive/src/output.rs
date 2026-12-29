//! Render public session events only. Observation pixels and the private
//! step prompt never enter this transcript.
use pie_core::event::Topic;
use serde_json::Value;
use std::io::{self, Write};

#[derive(Default)]
pub struct Transcript {
    section: Option<&'static str>,
    reasoning: bool,
    content: bool,
    pub final_streamed: bool,
}

fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

impl Transcript {
    fn delta(&mut self, out: &mut impl Write, section: &'static str, text: &str) -> io::Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if self.section != Some(section) {
            self.finish(out)?;
            writeln!(out, "\n[{section}]")?;
            self.section = Some(section);
        }
        write!(out, "{}", clean(text))?;
        out.flush()
    }

    pub fn finish(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.section.take().is_some() {
            writeln!(out)?;
        }
        Ok(())
    }

    pub fn render(&mut self, out: &mut impl Write, topic: Topic, data: &Value) -> io::Result<()> {
        let field = |key: &str| data[key].as_str().unwrap_or_default();
        match topic {
            Topic::ReasoningDelta => {
                self.reasoning |= !field("delta").is_empty();
                self.delta(out, "reasoning_content", field("delta"))?;
            }
            Topic::MessageDelta => {
                self.content |= !field("delta").is_empty();
                self.delta(out, "content", field("delta"))?;
            }
            Topic::MessageCompleted => {
                let message = &data["message"];
                if message["role"] == "assistant" {
                    if !self.reasoning
                        && let Some(text) = message["reasoning"].as_str()
                    {
                        self.delta(out, "reasoning_content", text)?;
                    }
                    let calls = message["tool_calls"]
                        .as_array()
                        .is_some_and(|c| !c.is_empty());
                    if calls
                        && !self.content
                        && let Some(text) = message["text"].as_str()
                    {
                        self.delta(out, "content", text)?;
                    }
                    // In pipe mode main writes the final answer alone to stdout.
                    self.final_streamed = !calls && self.content;
                }
                // A discarded attempt has a null message. Reset its partial output too.
                self.finish(out)?;
                self.reasoning = false;
                self.content = false;
            }
            Topic::ToolRequested => {
                let raw = field("arguments");
                let args = serde_json::from_str::<Value>(raw).ok();
                let code = args
                    .as_ref()
                    .and_then(|v| v["code"].as_str())
                    .unwrap_or(raw);
                writeln!(
                    out,
                    "\n[tool_call] {} · {}\n{}",
                    clean(field("name")),
                    clean(field("call_id")),
                    clean(code)
                )?;
            }
            Topic::ToolCompleted => {
                writeln!(
                    out,
                    "[tool] {} · {} · {}\n{}",
                    clean(field("name")),
                    clean(field("call_id")),
                    clean(field("status")),
                    clean(field("text")).trim_end()
                )?;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn streaming_joins_chunks_without_repeating_the_completed_message() {
        let mut state = Transcript::default();
        let mut out = Vec::new();
        for (topic, delta) in [
            (Topic::ReasoningDelta, "check"),
            (Topic::ReasoningDelta, " target"),
            (Topic::MessageDelta, "完"),
            (Topic::MessageDelta, "成"),
        ] {
            state
                .render(&mut out, topic, &json!({"delta":delta}))
                .unwrap();
        }
        state
            .render(
                &mut out,
                Topic::MessageCompleted,
                &json!({"message":{
                    "role":"assistant", "reasoning":"check target", "text":"完成"
                }}),
            )
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\n[reasoning_content]\ncheck target\n\n[content]\n完成\n"
        );
        assert!(state.final_streamed);
    }
}
