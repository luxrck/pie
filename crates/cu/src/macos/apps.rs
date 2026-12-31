//! macOS application identity and launch.
use super::*;

pub(super) fn open_command(target: OpenTarget<'_>) -> std::process::Command {
    let mut cmd = std::process::Command::new("/usr/bin/open");
    match target {
        OpenTarget::App(name) => cmd.arg("-a").arg(name),
        OpenTarget::Path(path) => cmd.arg("--").arg(path),
    };
    cmd
}

/// Visit application folders, including Utilities, without descending into bundles or symlinks.
pub fn installed() -> Result<Vec<String>> {
    use std::path::PathBuf;
    let mut dirs = vec![
        PathBuf::from("/Applications"),
        PathBuf::from("/System/Applications"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join("Applications"));
    }
    let mut names = std::collections::BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = dir.read_dir() else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("app"))
            {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.insert(stem.to_owned());
                }
            } else if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
                dirs.push(path);
            }
        }
    }
    Ok(names.into_iter().collect())
}

pub fn launch_app(name: &str) -> Result<()> {
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-g", "-a", name])
        .status()
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("open_failed".into())
    }
}

pub fn open(target: OpenTarget<'_>) -> Result<()> {
    let output = open_command(target).output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "open_failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Resolve running windows by process name, localized application name or bundle ID.
/// Launch Services handles installed applications when no window exists yet.
pub fn application(name: &str) -> Result<Application> {
    let name = name.trim();
    if name.is_empty()
        || name.starts_with('-')
        || name.contains(['/', '\\', ':', '"'])
        || name.chars().any(char::is_control)
    {
        return Err("invalid_app_name".into());
    }
    let normalized = name.to_lowercase();
    let wanted = normalized.strip_suffix(".app").unwrap_or(&normalized);
    // Keep the same localized aliases when the system language differs
    // from the task. Prefer bundle identity over a translated window title.
    let alias = match wanted {
        "访达" | "訪達" => "com.apple.finder",
        "文本编辑" => "com.apple.textedit",
        "邮件" | "郵件" => "com.apple.mail",
        "计算器" | "計算機" => "com.apple.calculator",
        "备忘录" => "com.apple.notes",
        "预览" | "預覽" => "com.apple.preview",
        _ => wanted,
    };
    let mut identities = std::collections::HashMap::new();
    let mut hits = Vec::new();
    let mut app_id = None;
    let mut executable = None;
    for w in windows()? {
        let (localized, bundle, binary) = identities.entry(w.pid).or_insert_with(|| {
            let app = NSRunningApplication::runningApplicationWithProcessIdentifier(w.pid as i32);
            (
                app.as_ref()
                    .and_then(|a| a.localizedName())
                    .map(|v| v.to_string()),
                app.as_ref()
                    .and_then(|a| a.bundleIdentifier())
                    .map(|v| v.to_string()),
                app.and_then(|a| a.executableURL())
                    .and_then(|v| v.lastPathComponent())
                    .map(|v| v.to_string()),
            )
        });
        let names = [
            Some(&w.app),
            localized.as_ref(),
            bundle.as_ref(),
            binary.as_ref(),
        ];
        if names
            .into_iter()
            .flatten()
            .any(|v| v.to_lowercase() == wanted)
            || bundle
                .as_ref()
                .is_some_and(|v| v.eq_ignore_ascii_case(alias))
        {
            if hits.is_empty() {
                app_id = bundle.clone();
                executable = binary.clone();
            } else if app_id != *bundle || executable != *binary {
                return Err("ambiguous_app".into());
            }
            hits.push(w);
        }
    }
    Ok(Application {
        executable,
        app_id,
        windows: hits,
    })
}
