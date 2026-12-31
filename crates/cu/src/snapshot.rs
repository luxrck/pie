//! An element index belongs to the exact filtered table that was presented.
//! Native node paths remain local and are checked again at dispatch.
use super::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};

pub fn snapshot_id() -> Result<String> {
    // Vary the first ID across short-lived CLI processes too. Not a secret.
    static SEED: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
        use std::hash::BuildHasher;
        std::hash::RandomState::new().hash_one(std::process::id()) as u32
    });
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_add(1))
        .map_err(|_| "snapshot_exhausted")?;
    Ok(format!("s{:08x}", SEED.wrapping_add(n)))
}

#[derive(Debug, Serialize)]
pub struct Row {
    pub id: String,
    pub role: String,
    pub label: String,
    pub rect: Option<[i32; 4]>,
    pub focused: bool,
    pub disabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layer: Option<&'static str>,
    pub covered: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ancestor: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub dialog: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub value: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub placeholder: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub help: String,
}

#[derive(Debug, Serialize)]
pub struct Table {
    pub nodes: Vec<Row>,
    pub truncated: bool,
}

fn clean(text: &str) -> String {
    // Invisible format and direction controls must not split a control name.
    let text: String = text
        .chars()
        .filter(|c| {
            !matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}')
        })
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

pub(super) fn layer(n: &Node) -> Option<&'static str> {
    match n.role.as_str() {
        "AXMenu" | "UIAMenu" => Some("menu"),
        "AXPopover" | "UIAPopover" => Some("popover"),
        "AXSheet" => Some("sheet"),
        "AXDialog" | "UIADialog" => Some("dialog"),
        _ if matches!(
            n.subrole.as_deref(),
            Some(
                "AXDialog"
                    | "AXSystemDialog"
                    | "AXApplicationDialog"
                    | "AXApplicationAlertDialog"
                    | "UIADialog"
            )
        ) =>
        {
            Some("dialog")
        }
        _ => None,
    }
}

fn project(b: Rect, bounds: Rect, pixels: (i32, i32)) -> Option<[i32; 4]> {
    let axis = |pos: i32, len: i32, start: i32, span: i32, size: i32| {
        let x = i64::from(pos) - i64::from(start);
        let end = x + i64::from(len);
        if len <= 0 || !(0..i64::from(span)).contains(&(x + i64::from(len) / 2)) {
            return None;
        }
        let scale =
            |v: i64| (v as f64 * f64::from(size) / f64::from(span)).round_ties_even() as i32;
        let start = scale(x.max(0)).min(size - 1);
        Some((start, (scale(end.min(i64::from(span))) - start).max(1)))
    };
    let (x, w) = axis(b.x, b.width, bounds.x, bounds.width, pixels.0)?;
    let (y, h) = axis(b.y, b.height, bounds.y, bounds.height, pixels.1)?;
    Some([x, y, w, h])
}

/// Project AX/UIA nodes into the supplied window, display or private crop.
pub fn compact(
    nodes: &[Node],
    bounds: Rect,
    title: &str,
    pixels: (i32, i32),
    limit: usize,
    query: &str,
    truncated: bool,
) -> Result<Table> {
    if limit == 0 {
        return Err("limit must be positive".into());
    }
    if bounds.width <= 0 || bounds.height <= 0 || pixels.0 <= 0 || pixels.1 <= 0 {
        return Err("invalid_capture_size".into());
    }

    // Resolve parents before filtering. A dialog's explanation can FOLLOW its
    // buttons in the native tree, and may not itself match the user's query.
    let index: HashMap<_, _> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.as_str(), i))
        .collect();
    let mut dialogs: HashMap<usize, Vec<String>> = HashMap::new();
    let mut rows = Vec::new();
    let query = clean(query).to_lowercase();
    let secure = |n: &Node| {
        n.protected
            || n.role == "AXSecureTextField"
            || n.subrole.as_deref() == Some("AXSecureTextField")
    };
    'nodes: for (order, n) in nodes.iter().enumerate() {
        if n.offscreen || n.role == "UIATitleBar" {
            continue;
        }
        let protected = secure(n);
        let focused = n.focused == Some(true);
        let subrole = n.subrole.as_deref();
        let parent = |n: &Node| n.parent.as_deref().and_then(|p| index.get(p)).copied();
        if n.role == "UIATextField"
            && n.bounds.is_some()
            && !focused
            && !protected
            && parent(n).is_some_and(|p| {
                nodes[p].subrole.as_deref() == Some("WordDocument") && nodes[p].bounds == n.bounds
            })
        {
            continue;
        }
        let mut surface = layer(n);
        let mut ancestor = String::new();
        let mut dialog = None;
        let mut current = parent(n);
        let mut depth = 0;
        while let Some(i) = current {
            let p = &nodes[i];
            depth += 1;
            if depth > MAX_DEPTH || secure(p) || p.role == "UIATitleBar" {
                continue 'nodes;
            }
            let kind = layer(p);
            surface = surface.or(kind);
            if dialog.is_none() && matches!(kind, Some("dialog" | "sheet")) {
                dialog = Some(i);
            }
            if ancestor.is_empty()
                && !p.offscreen
                && !p.covered
                && !matches!(p.role.as_str(), "AXWindow" | "UIAWindow" | "AXApplication")
            {
                ancestor = clean(if p.name.is_empty() {
                    &p.description
                } else {
                    &p.name
                });
            }
            current = parent(p);
        }
        let role = if n.role == "AXTextField" && subrole == Some("AXSearchField") {
            "SearchField"
        } else {
            n.role
                .strip_prefix("AX")
                .or_else(|| n.role.strip_prefix("UIA"))
                .unwrap_or(&n.role)
        };
        let kind = role.to_ascii_lowercase();
        if (n.depth == 0
            && !matches!(
                n.role.as_str(),
                "AXSheet" | "AXTextField" | "AXMenu" | "AXPopover" | "AXDialog"
            ))
            || matches!(
                subrole,
                Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
            )
            || matches!(kind.as_str(), "application" | "window")
        {
            continue;
        }
        let rect = match n.bounds {
            Some(b) => {
                let Some(r) = project(b, bounds, pixels) else {
                    continue;
                };
                Some(r)
            }
            None if protected || (n.depth == 0 && matches!(role, "Sheet" | "TextField")) => None,
            None => continue,
        };
        let mut help = String::new();
        let mut placeholder = String::new();
        let mut value = String::new();
        let label = if protected {
            ancestor.clear();
            dialog = None;
            "[protected]".to_owned()
        } else {
            help = clean(&n.help);
            placeholder = clean(&n.placeholder);
            value = clean(n.value.as_deref().unwrap_or_default());
            let mut name = [&n.name, &n.description, &placeholder, &help]
                .into_iter()
                .map(|s| clean(s))
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            if !name.is_empty() {
                ancestor.clear();
            }
            if !value.is_empty() && name != value {
                if !name.is_empty() {
                    name.push(' ');
                }
                name.push_str(&value);
            }
            name.chars().take(200).collect::<String>()
        };
        if kind == "statictext" {
            if n.depth == 1 && label == title {
                continue;
            }
            if let Some(d) = dialog
                && !label.is_empty()
                && !n.covered
            {
                let texts = dialogs.entry(d).or_default();
                if texts.len() < 80 && !texts.contains(&label) {
                    texts.push(label.clone());
                }
            }
        }
        let passive = matches!(
            kind.as_str(),
            "group"
                | "pane"
                | "scrollarea"
                | "splitgroup"
                | "layoutarea"
                | "statictext"
                | "text"
                | "generic"
                | "unknown"
                | "image"
                | "dialog"
                | "sheet"
                | "popover"
                | "menu"
                | "document"
                | "webarea"
                | "list"
                | "table"
                | "toolbar"
                | "separator"
                | "progressindicator"
        );
        if label.is_empty()
            && !focused
            && n.depth != 0
            && (passive
                || (ancestor.is_empty()
                    && matches!(kind.as_str(), "button" | "menuitem" | "link" | "image")))
        {
            continue;
        }
        let disabled = protected || n.enabled == Some(false) || n.covered;
        let rank = (if surface.is_some() { 0 } else { 4 })
            + if passive {
                3
            } else if disabled {
                2
            } else {
                1
            };
        let [x, y, ..] = rect.unwrap_or([i32::MAX; 4]);
        rows.push((
            (rank, y / 8, x, order),
            dialog,
            Row {
                id: n.id.clone(),
                role: role.into(),
                label,
                rect,
                focused,
                disabled,
                layer: surface,
                ancestor,
                help,
                placeholder,
                value,
                dialog: String::new(),
                covered: n.covered,
            },
        ));
    }
    let mut rows: Vec<_> = rows
        .into_iter()
        .filter_map(|(key, dialog, mut row)| {
            if let Some(d) = dialog {
                let container = &nodes[d];
                let title = if container.offscreen || container.covered {
                    String::new()
                } else if container.name.is_empty() {
                    clean(&container.description)
                } else {
                    clean(&container.name)
                };
                let parts = dialogs
                    .get(&d)
                    .into_iter()
                    .flatten()
                    .filter(|t| **t != title);
                row.dialog = clean(
                    &std::iter::once(&title)
                        .chain(parts)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                );
            }
            if !query.is_empty()
                && ![
                    &row.role,
                    &row.label,
                    &row.ancestor,
                    &row.help,
                    &row.placeholder,
                    &row.dialog,
                    &row.value,
                ]
                .iter()
                .any(|v| v.to_lowercase().contains(&query))
            {
                return None;
            }
            Some((key, row))
        })
        .collect();
    // Reserve a slot for focus *within* each layer when the table fills.
    // Changing focus alone must not reorder an otherwise identical table.
    let overflow = rows.len() > limit;
    if overflow {
        rows.sort_unstable_by_key(|(key, row)| {
            (row.layer.is_none(), !row.focused || row.disabled, *key)
        });
        rows.truncate(limit);
    }
    rows.sort_unstable_by_key(|r| r.0);
    Ok(Table {
        nodes: rows.into_iter().map(|(_, r)| r).collect(),
        truncated: truncated || overflow,
    })
}

#[derive(Debug)]
pub struct Snapshot {
    pub id: String,
    pub window: Window,
    pub table: Table,
}

// Table rows keep their original lookup key locally. A published snapshot
// always exposes tokens, even when a Rust caller serializes it directly.
impl Serialize for Snapshot {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("Snapshot", 4)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("window", &self.window)?;
        state.serialize_field("truncated", &self.table.truncated)?;
        let rows = self
            .table
            .nodes
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut data = serde_json::to_value(row).map_err(serde::ser::Error::custom)?;
                data["id"] = format!("{}:{i}", self.id).into();
                Ok(data)
            })
            .collect::<std::result::Result<Vec<_>, S::Error>>()?;
        state.serialize_field("nodes", &rows)?;
        state.end()
    }
}

impl Tree {
    pub fn snapshot(&self, width: Option<i32>, limit: usize, query: &str) -> Result<Snapshot> {
        let w = &self.window;
        let pixels = dimensions(w.bounds, width)?;
        let table = compact(
            &self.nodes,
            w.bounds,
            &w.title,
            pixels,
            limit,
            query,
            self.truncated,
        )?;
        Ok(Snapshot {
            id: snapshot_id()?,
            window: w.clone(),
            table,
        })
    }
}

pub fn observe(window: &str) -> Result<Snapshot> {
    tree(window, MAX_DEPTH)?.snapshot(None, 150, "")
}

impl Snapshot {
    pub fn element(&self, token: &str) -> Result<&Row> {
        let (id, n) = token.split_once(':').ok_or("invalid_element")?;
        if id != self.id {
            return Err("stale_element".into());
        }
        let index = n.parse::<usize>().map_err(|_| "invalid_element")?;
        if n != index.to_string() {
            return Err("invalid_element".into());
        }
        let row = self.table.nodes.get(index).ok_or("unknown_element")?;
        if row.disabled {
            return Err("disabled_node".into());
        }
        Ok(row)
    }
}
