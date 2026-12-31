//! An element index belongs to the exact filtered table that was presented.
//! Native node paths remain local and are checked again at dispatch.
use super::*;
use std::collections::{HashMap, HashSet};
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
}

#[derive(Debug, Serialize)]
pub struct Table {
    pub nodes: Vec<Row>,
    pub truncated: bool,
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
    let mut rows = Vec::new();
    let mut hidden = HashSet::new();
    let mut documents = HashMap::new();
    let query = query.to_lowercase();
    for (order, n) in nodes.iter().enumerate() {
        let subrole = n.subrole.as_deref();
        let focused = n.focused == Some(true);
        if subrole == Some("WordDocument") {
            documents.insert(&n.id, n.bounds);
        }
        // Outlook also exposes a non-focusable Edit over its Word document.
        if n.role == "UIATextField"
            && n.bounds.is_some()
            && !focused
            && !n.protected
            && n.parent.as_ref().and_then(|p| documents.get(p)) == Some(&n.bounds)
        {
            continue;
        }
        if n.protected {
            hidden.insert(&n.id);
        }
        if n.role == "UIATitleBar" || n.parent.as_ref().is_some_and(|p| hidden.contains(p)) {
            hidden.insert(&n.id);
            continue;
        }
        if (n.depth == 0 && !matches!(n.role.as_str(), "AXSheet" | "AXTextField"))
            || matches!(
                subrole,
                Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
            )
        {
            continue;
        }
        let role = n
            .role
            .strip_prefix("AX")
            .or_else(|| n.role.strip_prefix("UIA"))
            .unwrap_or(&n.role);
        let kind = role.to_ascii_lowercase();
        if matches!(kind.as_str(), "application" | "window") {
            continue;
        }
        let label = if n.protected {
            "[protected]".into()
        } else {
            let clean = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            let mut label = clean(&n.name);
            if let Some(value) = n.value.as_deref() {
                let value = clean(value);
                if !value.is_empty() && value != label {
                    if !label.is_empty() {
                        label.push(' ')
                    }
                    label.push_str(&value);
                }
            }
            label.chars().take(200).collect::<String>()
        };
        if kind == "statictext" && n.depth == 1 && label == title {
            continue;
        }
        if !query.is_empty() && !format!("{role} {label}").to_lowercase().contains(&query) {
            continue;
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
        );
        if passive && label.is_empty() && !focused {
            continue;
        }
        let rect = if let Some(b) = n.bounds {
            let axis = |pos: i32, len: i32, start: i32, span: i32, size: i32| {
                let x = pos.saturating_sub(start);
                let end = x.saturating_add(len).min(span);
                let x = x.max(0);
                let scale = |v: i32| {
                    (f64::from(v) * f64::from(size) / f64::from(span)).round_ties_even() as i32
                };
                (end > x).then(|| (scale(x), scale(end - x)))
            };
            let Some((x, w)) = axis(b.x, b.width, bounds.x, bounds.width, pixels.0) else {
                continue;
            };
            let Some((y, h)) = axis(b.y, b.height, bounds.y, bounds.height, pixels.1) else {
                continue;
            };
            Some([x, y, w, h])
        } else {
            None
        };
        let disabled = n.protected || n.enabled == Some(false);
        let rank = if focused {
            0
        } else if passive || disabled {
            2
        } else {
            1
        };
        rows.push((
            rank,
            order,
            Row {
                id: n.id.clone(),
                role: role.to_string(),
                label,
                rect,
                focused,
                disabled,
            },
        ));
    }
    let overflow = rows.len() > limit;
    if overflow {
        rows.sort_by_key(|r| r.0);
        rows.truncate(limit);
        rows.sort_by_key(|r| r.1);
    }
    Ok(Table {
        nodes: rows.into_iter().map(|r| r.2).collect(),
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
