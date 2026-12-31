//! Resolve installed app names through Windows Shell, not a command interpreter.
use super::*;
use std::{path::Path, sync::OnceLock};
use windows::Win32::{
    Storage::{
        EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_Link_TargetParsingPath},
        Packaging::Appx::GetApplicationUserModelId,
    },
    System::{
        Registry::*,
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    },
    UI::Shell::*,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    name: String,
    path: Option<String>,
    package: Option<String>,
}

fn string(value: windows::core::Result<windows::core::PWSTR>) -> Option<String> {
    let ptr = value.ok()?;
    if ptr.is_null() {
        return None;
    }
    unsafe {
        let value = ptr.to_string().ok();
        CoTaskMemFree(Some(ptr.0.cast()));
        value.filter(|s| !s.is_empty())
    }
}

fn executable(path: &str) -> Option<String> {
    let path = Path::new(path);
    if !path.is_absolute() || !path.extension()?.eq_ignore_ascii_case("exe") {
        return None;
    }
    Some(path.file_stem()?.to_str()?.to_owned())
}

fn catalog() -> windows::core::Result<Vec<Entry>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = Apartment;
        let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        let mut entries = vec![];
        loop {
            let mut next = [None];
            items.Next(&mut next, None)?;
            let Some(item) = next[0].take() else { break };
            let Some(name) = string(item.GetDisplayName(SIGDN_NORMALDISPLAY)) else {
                continue;
            };
            let Ok(props) = item.cast::<IShellItem2>() else {
                continue;
            };
            let package = string(props.GetString(&PKEY_AppUserModel_ID))
                .filter(|s| s.contains('!') && !s.contains(['/', '\\', ':']));
            let path = string(props.GetString(&PKEY_Link_TargetParsingPath))
                .filter(|p| executable(p).is_some());
            if package.is_some() || path.is_some() {
                entries.push(Entry {
                    name,
                    path,
                    package,
                });
            }
        }
        Ok(entries)
    }
}

pub fn installed() -> Result<Vec<String>> {
    let entries = std::thread::spawn(catalog)
        .join()
        .map_err(|_| "catalog_unavailable".to_owned())?
        .map_err(|e| e.to_string())?;
    Ok(entries.into_iter().map(|entry| entry.name).collect())
}

fn registered(exe: &str) -> Option<String> {
    let key = HSTRING::from(format!(
        r"Software\Microsoft\Windows\CurrentVersion\App Paths\{exe}"
    ));
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut buf = [0u16; 32768];
        let mut bytes = size_of_val(&buf) as u32;
        if unsafe {
            RegGetValueW(
                hive,
                &key,
                PCWSTR::null(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
        }
        .is_ok()
        {
            let path = String::from_utf16_lossy(&buf[..(bytes as usize / 2).saturating_sub(1)]);
            let path = path.trim_matches('"');
            if executable(path).is_some() && Path::new(path).is_file() {
                return Some(path.to_owned());
            }
        }
    }
    None
}

// Keep the registered startup command. Some shortcuts run a launcher
// while a sibling executable owns the application's windows.
fn launcher_sibling(path: &str) -> Option<String> {
    let exe = executable(path)?;
    let name = exe.to_lowercase();
    let stem = name.strip_suffix("-launcher").filter(|s| !s.is_empty())?;
    Some(
        Path::new(path)
            .with_file_name(format!("{stem}.exe"))
            .to_string_lossy()
            .into_owned(),
    )
}

fn catalog_match<'a>(entries: &'a [Entry], lower: &str) -> Result<Option<&'a Entry>> {
    let stem = lower.strip_suffix(".exe").unwrap_or(lower);
    let mut best: Option<(u8, &Entry)> = None;
    let mut ambiguous = false;
    for entry in entries {
        let label = entry.name.to_lowercase();
        let rank = if label == lower
            || entry
                .package
                .as_ref()
                .is_some_and(|id| id.to_lowercase() == lower)
        {
            2
        } else if entry.package.is_none()
            && label
                .strip_prefix(stem)
                .and_then(|s| s.strip_prefix(' '))
                .is_some_and(|v| {
                    v.split('.')
                        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
                })
            && entry
                .path
                .as_deref()
                .and_then(executable)
                .is_some_and(|exe| {
                    exe.eq_ignore_ascii_case(stem)
                        || exe.eq_ignore_ascii_case(&format!("{stem}-launcher"))
                })
        {
            1
        } else {
            continue;
        };
        match best {
            Some((score, prior)) if score == rank => {
                ambiguous |= prior.path != entry.path || prior.package != entry.package;
            }
            Some((score, _)) if score > rank => (),
            _ => {
                best = Some((rank, entry));
                ambiguous = false;
            }
        }
    }
    if ambiguous {
        return Err("ambiguous_application".into());
    }
    Ok(best.map(|(_, entry)| entry))
}

fn resolve(name: &str) -> Result<Entry> {
    let lower = name.to_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    let exe = format!("{stem}.exe");
    if let Some(path) = registered(&exe) {
        return Ok(Entry {
            name: name.to_owned(),
            path: Some(path),
            package: None,
        });
    }
    // Shell extensions expect an STA. Never change the caller's COM apartment.
    static CATALOG: OnceLock<Vec<Entry>> = OnceLock::new();
    let entries = CATALOG.get_or_init(|| {
        std::thread::spawn(catalog)
            .join()
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default()
    });
    // Localized Shell folders may contain a third-party shortcut named
    // "Settings". Prefer the OS package for these specific system aliases.
    let system = match stem {
        "设置" | "設定" | "settings" => Some(
            "windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
        ),
        "计算器" | "計算機" | "calculator" | "calc" => {
            Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App")
        }
        "记事本" | "記事本" | "notepad" => Some("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App"),
        "画图" | "小畫家" | "paint" | "mspaint" => Some("Microsoft.Paint_8wekyb3d8bbwe!App"),
        _ => None,
    };
    if let Some(id) = system
        && let Some(app) = entries.iter().find(|e| {
            e.package
                .as_ref()
                .is_some_and(|p| p.eq_ignore_ascii_case(id))
        })
    {
        return Ok(app.clone());
    }
    if let Some(entry) = catalog_match(entries, &lower)? {
        return Ok(entry.clone());
    }
    // Common localized names can differ from the machine's display language.
    let alias = match stem {
        "记事本" | "記事本" => "notepad",
        "microsoft edge" => "msedge",
        "计算器" | "計算機" | "calculator" => "calc",
        "设置" | "設定" | "settings" => "SystemSettings",
        _ => stem,
    };
    Ok(Entry {
        name: alias.to_owned(),
        path: None,
        package: None,
    })
}

pub(super) fn launch_target(name: &str) -> Result<HSTRING> {
    let entry = resolve(name)?;
    let target = if let Some(id) = entry.package {
        format!(r"shell:AppsFolder\{id}")
    } else {
        entry.path.unwrap_or_else(|| format!("{}.exe", entry.name))
    };
    Ok(HSTRING::from(target))
}

fn package_id(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let result = GetApplicationUserModelId(
            handle,
            &mut len,
            Some(windows::core::PWSTR(buf.as_mut_ptr())),
        );
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        result.ok().ok()?;
        Some(String::from_utf16_lossy(
            &buf[..(len as usize).saturating_sub(1)],
        ))
    }
}

// Several UWP apps can share the same top-level host PID. Only the
// embedded CoreWindow identifies the actual packaged application.
pub(super) fn hosted_app(hwnd: HWND) -> Option<String> {
    unsafe extern "system" fn collect(child: HWND, data: LPARAM) -> BOOL {
        let mut class = [0; 128];
        let len = unsafe { GetClassNameW(child, &mut class) };
        if String::from_utf16_lossy(&class[..len as usize]) == "Windows.UI.Core.CoreWindow"
            && let Some(package) = package_id(id(child).0)
        {
            let ids = unsafe { &mut *(data.0 as *mut std::collections::BTreeSet<String>) };
            ids.insert(package);
        }
        BOOL(1)
    }
    let mut ids = std::collections::BTreeSet::<String>::new();
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(collect), LPARAM((&raw mut ids) as isize)) };
    if ids.len() == 1 {
        ids.pop_first()
    } else {
        None
    }
}

pub fn launch_app(name: &str) -> Result<()> {
    shell_open(OpenTarget::App(name), SW_SHOWNOACTIVATE)
}

pub fn open(target: OpenTarget<'_>) -> Result<()> {
    shell_open(target, SW_SHOWNORMAL)
}

fn shell_open(target: OpenTarget<'_>, show: SHOW_WINDOW_CMD) -> Result<()> {
    let path = match target {
        OpenTarget::Path(path) => HSTRING::from(path.as_path()),
        OpenTarget::App(name) => launch_target(name)?,
    };
    let null = PCWSTR::null();
    let code = unsafe { ShellExecuteW(None, w!("open"), &path, null, null, show) }.0 as isize;
    if code <= 32 {
        return Err(format!("open_failed: {code}"));
    }
    Ok(())
}

pub fn application(name: &str) -> Result<Application> {
    let OpenTarget::App(name) = open_target(name)? else {
        return Err("app_name_required".into());
    };
    let entry = resolve(name)?;
    let sibling = entry
        .path
        .as_deref()
        .and_then(launcher_sibling)
        .filter(|p| Path::new(p).is_file());
    let executable = sibling
        .as_deref()
        .or(entry.path.as_deref())
        .and_then(executable)
        .or_else(|| entry.package.is_none().then_some(entry.name));
    let mut ids = std::collections::HashMap::new();
    let windows = super::windows()?
        .into_iter()
        .filter(|w| {
            if let Some(id) = &entry.package {
                if w.app.contains('!') {
                    return w.app.eq_ignore_ascii_case(id);
                }
                return ids
                    .entry(w.pid)
                    .or_insert_with(|| package_id(w.pid))
                    .as_ref()
                    .is_some_and(|candidate| candidate.eq_ignore_ascii_case(id));
            }
            if let Some(path) = &sibling {
                if !executable
                    .as_ref()
                    .is_some_and(|exe| w.app.eq_ignore_ascii_case(exe))
                {
                    return false;
                }
                let (image, start) = app_info(w.pid);
                return start.is_some()
                    && start == w.process_start
                    && image.eq_ignore_ascii_case(path);
            }
            executable.as_ref().is_some_and(|exe| {
                w.app.eq_ignore_ascii_case(exe)
                    || (exe == "calc"
                        && matches!(
                            w.app.to_lowercase().as_str(),
                            "calculatorapp" | "calculator"
                        ))
            })
        })
        .collect();
    Ok(Application {
        executable,
        app_id: entry.package,
        windows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shortcut(version: &str) -> Entry {
        Entry {
            name: format!("Blender {version}"),
            path: Some(format!(r"C:\Apps\Blender {version}\blender-launcher.exe")),
            package: None,
        }
    }

    #[test]
    fn versioned_shortcuts_resolve_without_guessing_a_version() {
        let apps = [shortcut("5.3"), shortcut("4.5")];
        for query in ["blender", "blender.exe"] {
            let found = catalog_match(&apps[..1], query).unwrap().unwrap();
            assert_eq!(found, &apps[0]);
            assert_eq!(
                launcher_sibling(found.path.as_ref().unwrap()).unwrap(),
                r"C:\Apps\Blender 5.3\blender.exe"
            );
            assert_eq!(
                catalog_match(&apps, query).unwrap_err(),
                "ambiguous_application"
            );
        }
        assert_eq!(catalog_match(&apps, "blender 4.5").unwrap(), Some(&apps[1]));
        assert_eq!(catalog_match(&apps, "blender 4.4").unwrap(), None);
        assert_eq!(
            catalog_match(&[shortcut("Uninstall")], "blender").unwrap(),
            None
        );
        let mut wrong = shortcut("5.3");
        wrong.path = Some(r"C:\Apps\uninstall.exe".into());
        assert_eq!(catalog_match(&[wrong], "blender").unwrap(), None);
    }
}
