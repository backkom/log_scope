use std::sync::Mutex;
use tauri::AppHandle;

/// Version announced by the latest update check. The native menu reads this to
/// display the red update badge without opening a dialog.
static AVAILABLE_UPDATE: Mutex<Option<String>> = Mutex::new(None);

#[derive(serde::Serialize)]
pub struct DesktopBuildInfo {
    pub build_time_unix: u64,
    pub pub_date: Option<String>,
}

#[derive(serde::Serialize)]
pub struct DesktopLatestManifestInfo {
    pub version: Option<String>,
    pub pub_date: Option<String>,
    pub notes: Option<String>,
}

#[cfg(any(target_os = "macos", windows))]
#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopUpdateProgress {
    stage: &'static str,
    downloaded: u64,
    content_length: Option<u64>,
}

#[cfg(any(target_os = "macos", windows))]
mod desktop_guard {
    use std::sync::atomic::{AtomicBool, Ordering};

    static UPDATE_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

    pub struct UpdateInProgressGuard;

    impl UpdateInProgressGuard {
        pub fn acquire() -> Result<Self, String> {
            if UPDATE_IN_PROGRESS.swap(true, Ordering::SeqCst) {
                return Err(String::from("Another desktop update is already in progress."));
            }
            Ok(Self)
        }
    }

    impl Drop for UpdateInProgressGuard {
        fn drop(&mut self) {
            UPDATE_IN_PROGRESS.store(false, Ordering::SeqCst);
        }
    }
}

/// Returns the newer version or same-version rebuild recorded by the frontend check.
pub fn available_version() -> Option<String> {
    match AVAILABLE_UPDATE.lock() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn set_available_version(version: Option<String>) {
    match AVAILABLE_UPDATE.lock() {
        Ok(mut guard) => *guard = version,
        Err(poisoned) => *poisoned.into_inner() = version,
    }
}

#[tauri::command]
pub fn set_available_desktop_update(app: AppHandle, version: Option<String>) {
    let normalized = version
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    set_available_version(normalized);
    crate::deferred_update_app_menu(&app);
}

#[tauri::command]
pub fn get_desktop_build_info() -> DesktopBuildInfo {
    DesktopBuildInfo {
        build_time_unix: option_env!("DESKTOP_BUILD_TIME_UNIX")
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0),
        pub_date: option_env!("DESKTOP_PUB_DATE")
            .filter(|value| !value.is_empty())
            .map(String::from),
    }
}

#[cfg(any(target_os = "macos", windows))]
#[tauri::command]
pub async fn get_desktop_latest_manifest_info(
    app: AppHandle,
) -> Result<DesktopLatestManifestInfo, String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = app
        .updater_builder()
        .header("Cache-Control", "no-cache")
        .map_err(|error| format!("Failed to set updater header: {error}"))?
        .version_comparator(|_, _| true)
        .build()
        .map_err(|error| format!("Failed to prepare desktop updater: {error}"))?;

    let update = updater
        .check()
        .await
        .map_err(|error| format!("Failed to fetch desktop update manifest: {error}"))?;

    let Some(update) = update else {
        return Ok(DesktopLatestManifestInfo {
            version: None,
            pub_date: None,
            notes: None,
        });
    };

    let pub_date = update
        .raw_json
        .get("pub_date")
        .and_then(|value| value.as_str())
        .map(String::from);

    Ok(DesktopLatestManifestInfo {
        version: Some(update.version),
        pub_date,
        notes: update.body,
    })
}

#[cfg(not(any(target_os = "macos", windows)))]
#[tauri::command]
pub async fn get_desktop_latest_manifest_info(
    _app: AppHandle,
) -> Result<DesktopLatestManifestInfo, String> {
    Err(String::from(
        "Automatic updates are only available in the Windows and macOS desktop app.",
    ))
}

#[cfg(any(target_os = "macos", windows))]
#[tauri::command]
pub async fn force_desktop_reinstall(app: AppHandle) -> Result<String, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tauri::Emitter;
    use tauri_plugin_updater::UpdaterExt;

    /// Minimum interval between progress events so fast downloads cannot flood the bridge.
    const PROGRESS_INTERVAL: Duration = Duration::from_millis(150);

    let _guard = desktop_guard::UpdateInProgressGuard::acquire()?;

    let updater = app
        .updater_builder()
        .header("Cache-Control", "no-cache")
        .map_err(|error| format!("Failed to set updater header: {error}"))?
        .version_comparator(|_, _| true)
        .build()
        .map_err(|error| format!("Failed to prepare desktop updater: {error}"))?;

    let update = updater
        .check()
        .await
        .map_err(|error| format!("Failed to check desktop update package: {error}"))?
        .ok_or_else(|| String::from("No desktop update package was found."))?;
    let version = update.version.clone();

    let progress_app = app.clone();
    let install_app = app.clone();
    let downloaded = Arc::new(AtomicU64::new(0));
    let install_downloaded = Arc::clone(&downloaded);
    let mut last_emit = Instant::now()
        .checked_sub(PROGRESS_INTERVAL)
        .unwrap_or_else(Instant::now);

    update
        .download_and_install(
            move |chunk_length, content_length| {
                let total = downloaded
                    .fetch_add(chunk_length as u64, Ordering::Relaxed)
                    .saturating_add(chunk_length as u64);
                if last_emit.elapsed() < PROGRESS_INTERVAL {
                    return;
                }
                last_emit = Instant::now();

                let _ = progress_app.emit(
                    "desktop-update-progress",
                    DesktopUpdateProgress {
                        stage: "downloading",
                        downloaded: total,
                        content_length,
                    },
                );
            },
            move || {
                let _ = install_app.emit(
                    "desktop-update-progress",
                    DesktopUpdateProgress {
                        stage: "installing",
                        downloaded: install_downloaded.load(Ordering::Relaxed),
                        content_length: None,
                    },
                );
            },
        )
        .await
        .map_err(|error| format!("Failed to reinstall desktop update package: {error}"))?;

    Ok(version)
}

#[cfg(not(any(target_os = "macos", windows)))]
#[tauri::command]
pub async fn force_desktop_reinstall(_app: AppHandle) -> Result<String, String> {
    Err(String::from(
        "Automatic updates are only available in the Windows and macOS desktop app.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_info_returns_valid_timestamp() {
        let info = get_desktop_build_info();
        assert!(info.build_time_unix > 0);
    }

    #[test]
    fn available_version_round_trips() {
        let previous = available_version();
        set_available_version(Some(String::from("1.2.3")));
        assert_eq!(available_version().as_deref(), Some("1.2.3"));
        set_available_version(None);
        assert_eq!(available_version(), None);
        set_available_version(previous);
    }
}
