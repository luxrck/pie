//! System notes belong to the active tool set, independently of persisted state ownership.
use super::Registry;
use crate::context::{xml_escape_attr, xml_escape_text};
use std::{collections::BTreeMap, path::Path, sync::Arc};

pub struct SystemNoteContext<'a> {
    pub name: &'a str,
    pub cwd: &'a Path,
    pub config: &'a toml::Table,
    pub(crate) state: &'a crate::state::State,
}

pub type SystemNote = Arc<dyn Fn(&SystemNoteContext<'_>) -> Option<String> + Send + Sync>;

#[derive(Clone, Default)]
pub(super) struct Notes {
    pub(super) tools: BTreeMap<String, SystemNote>,
    // Keep the declaration on each contributing tool so filtering the last one removes the group.
    pub(super) groups: BTreeMap<String, (String, Option<String>)>,
    pub(super) extensions: BTreeMap<String, SystemNote>,
}

impl std::fmt::Debug for Notes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notes")
            .field("tools", &self.tools.keys())
            .field("extensions", &self.extensions.keys())
            .finish()
    }
}

fn evaluate(f: &SystemNote, ctx: &SystemNoteContext<'_>) -> Option<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(ctx)))
        .unwrap_or_else(|_| {
            crate::notice::warn(format!("{}: system_note panicked", ctx.name));
            None
        })
        .filter(|s| !s.trim().is_empty())
}

impl Registry {
    pub fn note(mut self, name: &str, note: SystemNote) -> Self {
        assert!(self.operation(name).is_some(), "unknown tool: {name}");
        self.notes.tools.insert(name.to_owned(), note);
        self
    }

    pub(crate) fn with_static_note(self, name: &str, note: Option<String>) -> Self {
        match note {
            Some(note) => self.note(name, Arc::new(move |_| Some(note.clone()))),
            None => self,
        }
    }

    pub fn extension_note(mut self, name: &str, note: SystemNote) -> Self {
        self.notes.extensions.insert(name.to_owned(), note);
        self
    }

    #[cfg(feature = "wasm")]
    pub(crate) fn in_extension(mut self, tool: &str, name: &str, note: Option<String>) -> Self {
        self.notes.groups.insert(tool.into(), (name.into(), note));
        self
    }

    pub(crate) fn capabilities(&self, cwd: &Path, state: &crate::state::State) -> String {
        let empty = toml::Table::new();
        let mut lines = Vec::new();
        let mut groups = BTreeMap::<&str, (Option<String>, Vec<String>)>::new();
        for (name, f) in &self.notes.extensions {
            let note = evaluate(
                f,
                &SystemNoteContext {
                    name,
                    cwd,
                    config: &empty,
                    state,
                },
            );
            groups.entry(name).or_default().0 = note;
        }
        #[cfg(feature = "wasm")]
        let events = state.extension_notes();
        #[cfg(feature = "wasm")]
        for (name, note) in &events {
            groups.entry(name).or_default().0 = Some(note.clone());
        }
        for alias in self.names() {
            let name = &self.get(&alias).unwrap().name;
            let dst = if let Some((ext, note)) = self.notes.groups.get(name) {
                let group = groups.entry(ext).or_default();
                if group.0.is_none() {
                    group.0 = note.clone();
                }
                &mut group.1
            } else {
                &mut lines
            };
            let Some(f) = self.notes.tools.get(name) else {
                continue;
            };
            let ctx = SystemNoteContext {
                name: &alias,
                cwd,
                config: self.defaults.get(name).unwrap_or(&empty),
                state,
            };
            if let Some(note) = evaluate(f, &ctx) {
                dst.push(format!(
                    r#"<tool name="{}">{}</tool>"#,
                    xml_escape_attr(&alias),
                    xml_escape_text(note.trim())
                ));
            }
        }
        for (name, (note, tools)) in groups {
            let note = note.filter(|s| !s.trim().is_empty());
            if tools.is_empty() && note.is_none() {
                continue;
            }
            lines.push(format!(r#"<extension name="{}">"#, xml_escape_attr(name)));
            if let Some(note) = note {
                lines.push(format!("  <note>{}</note>", xml_escape_text(note.trim())));
            }
            lines.extend(tools.iter().map(|t| format!("  {t}")));
            lines.push("</extension>".into());
        }
        lines.join("\n")
    }
}
